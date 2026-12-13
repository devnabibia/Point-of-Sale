use crate::{cart::{Cart, Discount}, db::{PosStore, Store, UserAccount}};
use axum::{
    extract::{Extension, Path, Query, State},
    http::{HeaderMap, Request, StatusCode},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use chrono::Local;
use rand::RngCore;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{collections::HashMap, sync::{Arc, Mutex}, time::{SystemTime, UNIX_EPOCH}};
use tokio::net::TcpListener;

#[derive(Clone)]
struct WebState {
    store: Arc<Mutex<Box<dyn PosStore>>>,
    shop: String,
    currency: String,
    tax_bps: i64,
}

#[derive(Deserialize)]
struct LoginInput { email: String, password: String }

#[derive(Deserialize)]
struct UserInput { email: String, password: String, role: String }

#[derive(Deserialize)]
struct ActiveInput { active: bool }

#[derive(Deserialize)]
struct ProductInput {
    sku: String,
    name: String,
    category: Option<String>,
    price_cents: i64,
    stock: i64,
    min_stock: Option<i64>,
}

#[derive(Deserialize)]
struct StockInput { delta: i64 }

#[derive(Deserialize)]
struct SaleLine { sku: String, qty: i64 }

#[derive(Deserialize)]
struct SaleInput {
    items: Vec<SaleLine>,
    method: String,
    tendered_cents: i64,
    discount_cents: Option<i64>,
}

fn unix_now() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as i64
}

fn token_hash(token: &str) -> String {
    let digest = Sha256::digest(token.as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

fn new_token() -> String {
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

async fn require_session(
    State(state): State<WebState>,
    mut request: Request<axum::body::Body>,
    next: Next,
) -> Response {
    let path = request.uri().path();
    if path.ends_with("/health") || path.ends_with("/auth/login") {
        return next.run(request).await;
    }
    let supplied = request.headers().get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or("");
    if supplied.is_empty() {
        return (StatusCode::UNAUTHORIZED, Json(serde_json::json!({"error":"Sign in to continue"}))).into_response();
    }
    let user = {
        let store = match state.store.lock() {
            Ok(s) => s,
            Err(_) => return (StatusCode::INTERNAL_SERVER_ERROR, "Database lock unavailable").into_response(),
        };
        match store.user_for_session(&token_hash(supplied), unix_now()) {
            Ok(Some(user)) => user,
            Ok(None) => return (StatusCode::UNAUTHORIZED, Json(serde_json::json!({"error":"Session expired or invalid. Sign in again."}))).into_response(),
            Err(_) => return (StatusCode::INTERNAL_SERVER_ERROR, "Unable to validate session").into_response(),
        }
    };
    request.extensions_mut().insert(user);
    next.run(request).await
}

async fn index() -> Html<&'static str> {
    Html(include_str!("dashboard.html"))
}

async fn health() -> Json<serde_json::Value> {
    Json(serde_json::json!({"status":"ok"}))
}

async fn login(
    State(state): State<WebState>,
    Json(input): Json<LoginInput>,
) -> std::result::Result<Json<serde_json::Value>, (StatusCode, String)> {
    if input.email.len() > 254 || input.password.len() > 1024 {
        return Err((StatusCode::BAD_REQUEST, "Invalid credentials".into()));
    }
    let user = {
        let store = state.store.lock().map_err(internal)?;
        store.verify_user(&input.email, &input.password).map_err(internal)?
    };
    let Some(user) = user else {
        return Err((StatusCode::UNAUTHORIZED, "Email or password is incorrect".into()));
    };
    let token = new_token();
    let now = unix_now();
    let expires = now + 12 * 60 * 60;
    {
        let store = state.store.lock().map_err(internal)?;
        store.create_session(user.id, &token_hash(&token), now, expires).map_err(internal)?;
    }
    Ok(Json(serde_json::json!({
        "token":token,
        "expires_at":expires,
        "user":{"id":user.id,"email":user.email,"role":user.role}
    })))
}

async fn logout(
    State(state): State<WebState>,
    headers: HeaderMap,
) -> std::result::Result<Json<serde_json::Value>, (StatusCode, String)> {
    if let Some(token) = headers.get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("Bearer ")) {
        let store = state.store.lock().map_err(internal)?;
        store.delete_session(&token_hash(token)).map_err(internal)?;
    }
    Ok(Json(serde_json::json!({"message":"Signed out"})))
}

async fn me(Extension(user): Extension<UserAccount>) -> Json<serde_json::Value> {
    Json(serde_json::json!({"id":user.id,"email":user.email,"role":user.role}))
}

async fn list_users(
    State(state): State<WebState>,
    Extension(user): Extension<UserAccount>,
) -> std::result::Result<Json<Vec<crate::db::UserSummary>>, (StatusCode,String)> {
    if user.role != "admin" { return Err((StatusCode::FORBIDDEN, "Administrator access required".into())); }
    let store = state.store.lock().map_err(internal)?;
    Ok(Json(store.list_users().map_err(internal)?))
}

async fn create_user(
    State(state): State<WebState>,
    Extension(user): Extension<UserAccount>,
    Json(input): Json<UserInput>,
) -> std::result::Result<Json<serde_json::Value>, (StatusCode,String)> {
    if user.role != "admin" { return Err((StatusCode::FORBIDDEN, "Only administrators can add staff".into())); }
    let store = state.store.lock().map_err(internal)?;
    let id = store.create_user(&input.email, &input.password, &input.role).map_err(internal)?;
    Ok(Json(serde_json::json!({"id":id,"message":"Staff account created"})))
}

async fn set_user_active(
    State(state): State<WebState>,
    Path(id): Path<i64>,
    Extension(user): Extension<UserAccount>,
    Json(input): Json<ActiveInput>,
) -> std::result::Result<Json<serde_json::Value>, (StatusCode,String)> {
    if user.role != "admin" { return Err((StatusCode::FORBIDDEN, "Administrator access required".into())); }
    if user.id == id && !input.active {
        return Err((StatusCode::BAD_REQUEST, "You cannot deactivate your own account".into()));
    }
    let store = state.store.lock().map_err(internal)?;
    store.set_user_active(id, input.active).map_err(internal)?;
    Ok(Json(serde_json::json!({"message":"Staff account updated"})))
}

async fn overview(State(state): State<WebState>) -> std::result::Result<Json<serde_json::Value>, (StatusCode, String)> {
    let store = state.store.lock().map_err(internal)?;
    let (products, units, value) = store.inventory_summary().map_err(internal)?;
    let low_stock = store.low_stock().map_err(internal)?;
    let date = Local::now().format("%Y-%m-%d").to_string();
    let report = store.report(&date).map_err(internal)?;
    Ok(Json(serde_json::json!({
        "shop":state.shop,"currency":state.currency,"products":products,"units":units,
        "inventory_value_cents":value,"low_stock_count":low_stock.len(),
        "today_sales":report.sales_count,"today_revenue_cents":report.total,
        "tax_bps":state.tax_bps
    })))
}

async fn products(
    State(state): State<WebState>,
    Query(query): Query<HashMap<String,String>>,
) -> std::result::Result<Json<Vec<crate::db::Product>>, (StatusCode,String)> {
    let store=state.store.lock().map_err(internal)?;
    let list=match query.get("q").map(|s|s.trim()).filter(|s|!s.is_empty()) {
        Some(q)=>store.search_products(q),
        None=>store.list_products(true),
    }.map_err(internal)?;
    Ok(Json(list))
}

async fn add_product(
    State(state): State<WebState>,
    Extension(user): Extension<UserAccount>,
    Json(input): Json<ProductInput>,
) -> std::result::Result<Json<serde_json::Value>,(StatusCode,String)> {
    if user.role != "admin" { return Err((StatusCode::FORBIDDEN,"Administrator access required".into())); }
    let store=state.store.lock().map_err(internal)?;
    let id=store.add_product_with_details(&input.sku,&input.name,input.category.as_deref().unwrap_or("General"),input.price_cents,input.stock,input.min_stock.unwrap_or(5)).map_err(internal)?;
    Ok(Json(serde_json::json!({"id":id,"message":"Product created"})))
}

async fn adjust_stock(
    State(state): State<WebState>,
    Path(sku): Path<String>,
    Extension(user): Extension<UserAccount>,
    Json(input): Json<StockInput>,
) -> std::result::Result<Json<serde_json::Value>,(StatusCode,String)> {
    if user.role != "admin" { return Err((StatusCode::FORBIDDEN,"Administrator access required".into())); }
    let store=state.store.lock().map_err(internal)?;
    store.adjust_stock(&sku,input.delta).map_err(internal)?;
    Ok(Json(serde_json::json!({"message":"Stock updated"})))
}

async fn sales(State(state): State<WebState>) -> std::result::Result<Json<Vec<crate::db::Sale>>,(StatusCode,String)> {
    let store=state.store.lock().map_err(internal)?;
    Ok(Json(store.recent_sales(100).map_err(internal)?))
}

async fn today_report(State(state): State<WebState>) -> std::result::Result<Json<crate::db::Report>,(StatusCode,String)> {
    let store=state.store.lock().map_err(internal)?;
    let date=Local::now().format("%Y-%m-%d").to_string();
    Ok(Json(store.report(&date).map_err(internal)?))
}

async fn checkout(
    State(state): State<WebState>,
    Json(input): Json<SaleInput>,
) -> std::result::Result<Json<serde_json::Value>,(StatusCode,String)> {
    if input.items.is_empty() { return Err((StatusCode::BAD_REQUEST,"Cart cannot be empty".into())); }
    let mut store=state.store.lock().map_err(internal)?;
    let mut cart=Cart::new(state.tax_bps);
    for line in input.items {
        let product=store.get_product(&line.sku).map_err(internal)?
            .ok_or((StatusCode::NOT_FOUND,format!("Unknown SKU {}",line.sku)))?;
        cart.add(&product,line.qty).map_err(internal)?;
    }
    if let Some(discount)=input.discount_cents {
        if discount < 0 { return Err((StatusCode::BAD_REQUEST,"Discount cannot be negative".into())); }
        cart.discount=Discount::Fixed(discount);
    }
    let method=match input.method.as_str() {
        "cash"|"card"|"mobile" => input.method.as_str(),
        _ => return Err((StatusCode::BAD_REQUEST,"Payment method must be cash, card or mobile".into())),
    };
    let id=store.record_sale(&cart,method,input.tendered_cents).map_err(internal)?;
    let total=cart.totals().total;
    Ok(Json(serde_json::json!({"sale_id":id,"total_cents":total,"change_cents":input.tendered_cents-total})))
}

fn internal<E: std::fmt::Display>(error:E)->(StatusCode,String) {
    (StatusCode::BAD_REQUEST,error.to_string())
}

pub async fn serve(path:String, shop:String, currency:String, tax_bps:i64)->std::result::Result<(),Box<dyn std::error::Error>> {
    let storage = std::env::var("POS_STORAGE").unwrap_or_else(|_| "sqlite".into());
    let store: Box<dyn PosStore> = match storage.as_str() {
        "sqlite" => Box::new(Store::open(&path)?),
        "postgres" => {
            let url = std::env::var("DATABASE_URL")
                .map_err(|_| "DATABASE_URL is required when POS_STORAGE=postgres")?;
            let database = crate::postgres_db::PostgresDatabase::connect(&url)?;
            if std::env::var("POS_AUTO_MIGRATE").unwrap_or_default() == "true" {
                database.migrate()?;
            }
            Box::new(database)
        }
        _ => return Err("POS_STORAGE must be either sqlite or postgres".into()),
    };
    if store.user_count()? == 0 {
        let email = std::env::var("POS_ADMIN_EMAIL").map_err(|_|"Set POS_ADMIN_EMAIL for the first administrator account")?;
        let password = std::env::var("POS_ADMIN_PASSWORD").map_err(|_|"Set POS_ADMIN_PASSWORD for the first administrator account")?;
        store.create_user(&email, &password, "admin")?;
        println!("Created initial administrator account for {}", email);
    }
    store.delete_expired_sessions(unix_now())?;
    let state=WebState {store:Arc::new(Mutex::new(store)),shop,currency,tax_bps};
    let api=Router::new()
        .route("/health",get(health))
        .route("/auth/login",post(login))
        .route("/auth/logout",post(logout))
        .route("/auth/me",get(me))
        .route("/users",get(list_users).post(create_user))
        .route("/users/:id/active",post(set_user_active))
        .route("/overview",get(overview))
        .route("/products",get(products).post(add_product))
        .route("/products/:sku/stock",post(adjust_stock))
        .route("/sales",get(sales).post(checkout))
        .route("/reports/today",get(today_report))
        .with_state(state.clone())
        .layer(middleware::from_fn_with_state(state.clone(),require_session));
    let app=Router::new().route("/",get(index)).nest("/api",api);
    let port=std::env::var("PORT").unwrap_or_else(|_|"8080".into());
    let listener=TcpListener::bind(format!("0.0.0.0:{port}")).await?;
    println!("{} POS dashboard listening on port {}",state.shop,port);
    axum::serve(listener,app).await?;
    Ok(())
}
