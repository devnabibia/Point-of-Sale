use crate::{cart::{Cart, Discount}, db::{PosStore, Store, UserAccount}};
use axum::{
    extract::{Extension, Path, Query, State},
    http::{HeaderMap, Request, StatusCode},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use rand::RngCore;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{collections::HashMap, sync::{Arc, Mutex, OnceLock}, time::{Instant, SystemTime, UNIX_EPOCH}};
use tokio::net::TcpListener;

#[derive(Clone)]
struct InventraSession { token: String }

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
    payment_reference: Option<String>,
    shift_id: Option<i64>,
}

fn classify_inventra_session_error(detail: &str) -> (StatusCode, &'static str) {
    if detail.contains("HTTP 401") || detail.contains("Invalid Inventra session") {
        (StatusCode::UNAUTHORIZED, "Your Inventra session has expired. Sign in again.")
    } else if detail.contains("HTTP 403") || detail.contains("does not belong to this POS tenant") {
        (StatusCode::FORBIDDEN, "This Inventra account cannot access the POS terminal. Check that the account, business and configured branch match.")
    } else if detail.contains("not configured") || detail.contains("must be a positive integer") {
        (StatusCode::SERVICE_UNAVAILABLE, "The POS connection is not fully configured. Contact your administrator.")
    } else if detail.contains("Could not reach Inventra API") {
        (StatusCode::SERVICE_UNAVAILABLE, "Inventra is temporarily unreachable. Your session is being kept; retry in a moment.")
    } else {
        (StatusCode::BAD_GATEWAY, "Inventra could not verify the session because its service returned an error. Your session has been kept; retry shortly.")
    }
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

// The postgres crate uses a synchronous runtime internally. Never call PosStore
// directly from an async Axum task: move the complete DB operation to Tokio's
// blocking pool, and never hold the std mutex guard across an await.
async fn with_store<T, F>(
    state: WebState,
    operation: F,
) -> std::result::Result<T, (StatusCode, String)>
where
    T: Send + 'static,
    F: FnOnce(&mut dyn PosStore) -> std::result::Result<T, String> + Send + 'static,
{
    let store = state.store.clone();
    tokio::task::spawn_blocking(move || {
        let mut guard = store.lock().map_err(|_| "Database lock unavailable".to_string())?;
        operation(guard.as_mut())
    })
    .await
    .map_err(|error| internal(format!("Database worker failed: {error}")))?
    .map_err(internal)
}

async fn require_session(
    State(state): State<WebState>,
    mut request: Request<axum::body::Body>,
    next: Next,
) -> Response {
    let path = request.uri().path();
    let is_sso_check = path.ends_with("/auth/me");
    if is_sso_check { println!("POS SSO: Inventra session verification started"); }
    if path.ends_with("/health") {
        return next.run(request).await;
    }
    let supplied = request.headers().get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or("");
    if supplied.is_empty() {
        return (StatusCode::UNAUTHORIZED, Json(serde_json::json!({"error":"Sign in to continue"}))).into_response();
    }
    // Cache successful identity checks briefly. Every POS request still carries
    // the signed Inventra bearer token, but catalog/shift requests no longer make
    // duplicate upstream auth + branch calls within the short cache window.
    // Keys are SHA-256 token hashes; raw bearer tokens are never retained here.
    static IDENTITY_CACHE: OnceLock<Mutex<HashMap<String, (Instant, serde_json::Value)>>> = OnceLock::new();
    let cache = IDENTITY_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let session_token = supplied.to_string();
    let cache_key = token_hash(&session_token);
    let cached_identity = cache.lock().ok().and_then(|mut entries| {
        let now = Instant::now();
        entries.retain(|_, (expires, _)| *expires > now);
        entries.get(&cache_key).map(|(_, identity)| identity.clone())
    });
    let identity = if let Some(identity) = cached_identity {
        identity
    } else {
        match crate::inventra::validate_pos_user(&session_token).await {
            Ok(identity) => {
                if let Ok(mut entries) = cache.lock() {
                    entries.insert(cache_key, (Instant::now() + std::time::Duration::from_secs(15), identity.clone()));
                }
                identity
            }
            Err(error) => {
                let detail = error.to_string();
                eprintln!("Inventra SSO validation failed: {detail}");
                // Only a definitive upstream 401 means the user's Inventra session
                // has expired. Network failures, timeouts and upstream 5xx errors
                // must not clear the browser session or send the cashier to login.
                let (status, message) = classify_inventra_session_error(&detail);
                return (status, Json(serde_json::json!({"error":message}))).into_response();
            },
        }
    };
    let user = UserAccount {
        id: identity.get("user_id").and_then(serde_json::Value::as_i64).unwrap_or(0),
        email: identity.get("email").and_then(serde_json::Value::as_str).unwrap_or("").to_string(),
        role: match identity.get("role").and_then(serde_json::Value::as_str).unwrap_or("") {
            "owner" | "manager" => "admin",
            "staff" => "cashier",
            _ => return (StatusCode::FORBIDDEN, Json(serde_json::json!({"error":"Your Inventra role is not allowed to use POS."}))).into_response(),
        }.to_string(),
    };
    if is_sso_check { println!("POS SSO: Inventra session verification succeeded"); }
    request.extensions_mut().insert(user);
    request.extensions_mut().insert(InventraSession { token: session_token });
    next.run(request).await
}

async fn index() -> Html<&'static str> { Html(include_str!("dashboard.html")) }
async fn health() -> Json<serde_json::Value> { Json(serde_json::json!({"status":"ok"})) }

// Inventra credentials stay on the server. Cashier browsers receive catalogue
// data only; they never receive the upstream bearer token.
async fn current_shift(Extension(session): Extension<InventraSession>) -> std::result::Result<Json<serde_json::Value>,(StatusCode,String)> {
    crate::inventra::current_shift(&session.token).await.map(Json).map_err(|e| (StatusCode::BAD_GATEWAY,e.to_string()))
}

#[derive(Deserialize)]
struct OpenShiftInput { opening_float: f64 }
#[derive(Deserialize)]
struct CloseShiftInput { closing_count: f64 }

async fn open_shift(Extension(session): Extension<InventraSession>, Json(input): Json<OpenShiftInput>) -> std::result::Result<Json<serde_json::Value>,(StatusCode,String)> {
    crate::inventra::open_shift(&session.token,input.opening_float).await.map(Json).map_err(|e| {
        let message=e.to_string();
        let status=if message.contains("HTTP 403") { StatusCode::FORBIDDEN }
            else if message.contains("HTTP 409") { StatusCode::CONFLICT }
            else if message.contains("amount") || message.contains("valid") { StatusCode::UNPROCESSABLE_ENTITY }
            else { StatusCode::BAD_GATEWAY };
        (status,message)
    })
}

async fn close_shift(Extension(session): Extension<InventraSession>, Path(id): Path<i64>, Json(input): Json<CloseShiftInput>) -> std::result::Result<Json<serde_json::Value>,(StatusCode,String)> {
    crate::inventra::close_shift(&session.token,id,input.closing_count).await.map(Json).map_err(|e| {
        let message=e.to_string();
        let status=if message.contains("HTTP 403") { StatusCode::FORBIDDEN }
            else if message.contains("HTTP 409") { StatusCode::CONFLICT }
            else { StatusCode::BAD_GATEWAY };
        (status,message)
    })
}

async fn inventra_catalog(Extension(session): Extension<InventraSession>) -> std::result::Result<Json<serde_json::Value>, (StatusCode, String)> {
    match crate::inventra::fetch_catalog(&session.token).await {
        Ok(catalog) => Ok(Json(catalog)),
        Err(error) => {
            let message = error.to_string();
            let status = if message.contains("not configured") || message.contains("must be a positive integer") {
                StatusCode::SERVICE_UNAVAILABLE
            } else {
                StatusCode::BAD_GATEWAY
            };
            Err((status, message))
        }
    }
}

#[derive(serde::Deserialize)]
struct InventraMpesaInput { items: Vec<SaleLine>, phone: String }

async fn start_inventra_mpesa(
    Extension(session): Extension<InventraSession>,
    Json(input): Json<InventraMpesaInput>,
) -> std::result::Result<Json<serde_json::Value>, (StatusCode,String)> {
    let lines: Vec<(String,i64)> = input.items.iter().map(|line|(line.sku.clone(),line.qty)).collect();
    crate::inventra::start_mpesa_payment(&session.token,&lines,&input.phone).await.map(Json).map_err(|e| {
        let message=e.to_string();
        let status=if message.contains("not configured") { StatusCode::SERVICE_UNAVAILABLE }
            else if message.contains("whole-KES") || message.contains("stock") || message.contains("SKU") || message.contains("phone") { StatusCode::UNPROCESSABLE_ENTITY }
            else { StatusCode::BAD_GATEWAY };
        (status,message)
    })
}

async fn get_inventra_payment(
    Extension(session): Extension<InventraSession>,
    Path(id): Path<String>,
) -> std::result::Result<Json<serde_json::Value>,(StatusCode,String)> {
    crate::inventra::get_payment_intent(&session.token,&id).await.map(Json).map_err(|e| {
        let message=e.to_string();
        let status=if message.contains("HTTP 404") { StatusCode::NOT_FOUND }
            else if message.contains("not configured") { StatusCode::SERVICE_UNAVAILABLE }
            else { StatusCode::BAD_GATEWAY };
        (status,message)
    })
}

async fn login(
    State(state): State<WebState>,
    Json(input): Json<LoginInput>,
) -> std::result::Result<Json<serde_json::Value>, (StatusCode, String)> {
    if input.email.len() > 254 || input.password.len() > 1024 {
        return Err((StatusCode::BAD_REQUEST, "Invalid credentials".into()));
    }
    let LoginInput { email, password } = input;
    let user = with_store(state.clone(), move |store| {
        store.verify_user(&email, &password).map_err(|e| e.to_string())
    }).await?;
    let Some(user) = user else {
        return Err((StatusCode::UNAUTHORIZED, "Email or password is incorrect".into()));
    };
    let token = new_token();
    let now = unix_now();
    let expires = now + 12 * 60 * 60;
    let hash = token_hash(&token);
    with_store(state, move |store| {
        store.create_session(user.id, &hash, now, expires).map_err(|e| e.to_string())
    }).await?;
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
        let hash = token_hash(token);
        with_store(state, move |store| {
            store.delete_session(&hash).map_err(|e| e.to_string())
        }).await?;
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
    let users = with_store(state, |store| store.list_users().map_err(|e| e.to_string())).await?;
    Ok(Json(users))
}

async fn create_user(
    State(state): State<WebState>,
    Extension(user): Extension<UserAccount>,
    Json(input): Json<UserInput>,
) -> std::result::Result<Json<serde_json::Value>, (StatusCode,String)> {
    if user.role != "admin" { return Err((StatusCode::FORBIDDEN, "Only administrators can add staff".into())); }
    let id = with_store(state, move |store| {
        store.create_user(&input.email, &input.password, &input.role).map_err(|e| e.to_string())
    }).await?;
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
    with_store(state, move |store| {
        store.set_user_active(id, input.active).map_err(|e| e.to_string())
    }).await?;
    Ok(Json(serde_json::json!({"message":"Staff account updated"})))
}

async fn overview(State(state): State<WebState>) -> std::result::Result<Json<serde_json::Value>, (StatusCode, String)> {
    let shop = state.shop.clone();
    let currency = state.currency.clone();
    let tax_bps = state.tax_bps;
    let result = with_store(state, move |store| {
        let (products, units, value) = store.inventory_summary().map_err(|e| e.to_string())?;
        let low_stock = store.low_stock().map_err(|e| e.to_string())?;
        let date = store.business_date().map_err(|e| e.to_string())?;
        let report = store.report(&date).map_err(|e| e.to_string())?;
        Ok((products, units, value, low_stock.len(), report.sales_count, report.total))
    }).await?;
    let (products, units, value, low_stock_count, sales_count, revenue) = result;
    Ok(Json(serde_json::json!({
        "shop":shop,"currency":currency,"products":products,"units":units,
        "inventory_value_cents":value,"low_stock_count":low_stock_count,
        "today_sales":sales_count,"today_revenue_cents":revenue,"tax_bps":tax_bps
    })))
}

async fn products(
    State(state): State<WebState>,
    Query(query): Query<HashMap<String,String>>,
) -> std::result::Result<Json<Vec<crate::db::Product>>, (StatusCode,String)> {
    let term = query.get("q").map(|s| s.trim().to_owned()).filter(|s| !s.is_empty());
    let list = with_store(state, move |store| match term {
        Some(q) => store.search_products(&q).map_err(|e| e.to_string()),
        None => store.list_products(true).map_err(|e| e.to_string()),
    }).await?;
    Ok(Json(list))
}

async fn add_product(
    State(state): State<WebState>,
    Extension(user): Extension<UserAccount>,
    Json(input): Json<ProductInput>,
) -> std::result::Result<Json<serde_json::Value>,(StatusCode,String)> {
    if user.role != "admin" { return Err((StatusCode::FORBIDDEN,"Administrator access required".into())); }
    let id = with_store(state, move |store| {
        store.add_product_with_details(
            &input.sku, &input.name, input.category.as_deref().unwrap_or("General"),
            input.price_cents, input.stock, input.min_stock.unwrap_or(5)
        ).map_err(|e| e.to_string())
    }).await?;
    Ok(Json(serde_json::json!({"id":id,"message":"Product created"})))
}

async fn adjust_stock(
    State(state): State<WebState>,
    Path(sku): Path<String>,
    Extension(user): Extension<UserAccount>,
    Json(input): Json<StockInput>,
) -> std::result::Result<Json<serde_json::Value>,(StatusCode,String)> {
    if user.role != "admin" { return Err((StatusCode::FORBIDDEN,"Administrator access required".into())); }
    with_store(state, move |store| store.adjust_stock(&sku, input.delta).map_err(|e| e.to_string())).await?;
    Ok(Json(serde_json::json!({"message":"Stock updated"})))
}

async fn sales(State(state): State<WebState>, Extension(session): Extension<InventraSession>) -> std::result::Result<Json<serde_json::Value>,(StatusCode,String)> {
    if !session.token.is_empty() {
        return crate::inventra::list_sales(&session.token).await.map(Json).map_err(|e| (StatusCode::BAD_GATEWAY, e.to_string()));
    }
    let result = with_store(state, |store| store.recent_sales(100).map_err(|e| e.to_string())).await?;
    serde_json::to_value(result).map(Json).map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "Could not encode sales".into()))
}

async fn sale_detail(
    Extension(session): Extension<InventraSession>,
    Path(id): Path<i64>,
) -> std::result::Result<Json<serde_json::Value>,(StatusCode,String)> {
    crate::inventra::get_sale(&session.token,id).await.map(Json).map_err(|e| {
        let message=e.to_string();
        let status=if message.contains("HTTP 403") { StatusCode::FORBIDDEN }
            else if message.contains("HTTP 404") { StatusCode::NOT_FOUND }
            else { StatusCode::BAD_GATEWAY };
        (status,message)
    })
}

async fn sales_summary(
    Extension(session): Extension<InventraSession>,
) -> std::result::Result<Json<serde_json::Value>,(StatusCode,String)> {
    crate::inventra::sales_summary(&session.token).await.map(Json).map_err(|e| {
        let message=e.to_string();
        let status=if message.contains("HTTP 403") { StatusCode::FORBIDDEN }
            else if message.contains("not configured") { StatusCode::SERVICE_UNAVAILABLE }
            else { StatusCode::BAD_GATEWAY };
        (status,message)
    })
}

async fn void_sale(
    Extension(session): Extension<InventraSession>,
    Path(id): Path<i64>,
) -> std::result::Result<Json<serde_json::Value>,(StatusCode,String)> {
    crate::inventra::void_sale(&session.token,id).await.map(Json).map_err(|e| {
        let message=e.to_string();
        let status=if message.contains("HTTP 403") { StatusCode::FORBIDDEN }
            else if message.contains("HTTP 404") { StatusCode::NOT_FOUND }
            else if message.contains("HTTP 409") { StatusCode::CONFLICT }
            else { StatusCode::BAD_GATEWAY };
        (status,message)
    })
}

async fn create_return(
    Extension(session): Extension<InventraSession>,
    Path(id): Path<i64>,
    Json(payload): Json<serde_json::Value>,
) -> std::result::Result<Json<serde_json::Value>,(StatusCode,String)> {
    crate::inventra::create_return(&session.token,id,payload).await.map(Json).map_err(|e| {
        let message=e.to_string();
        let status=if message.contains("HTTP 403") { StatusCode::FORBIDDEN }
            else if message.contains("HTTP 404") { StatusCode::NOT_FOUND }
            else if message.contains("HTTP 409") { StatusCode::CONFLICT }
            else if message.contains("HTTP 422") { StatusCode::UNPROCESSABLE_ENTITY }
            else { StatusCode::BAD_GATEWAY };
        (status,message)
    })
}

async fn today_report(State(state): State<WebState>) -> std::result::Result<Json<crate::db::Report>,(StatusCode,String)> {
    let report = with_store(state, |store| {
        let date = store.business_date().map_err(|e| e.to_string())?;
        store.report(&date).map_err(|e| e.to_string())
    }).await?;
    Ok(Json(report))
}

async fn checkout(
    State(state): State<WebState>,
    Extension(session): Extension<InventraSession>,
    headers: HeaderMap,
    Json(input): Json<SaleInput>,
) -> std::result::Result<Json<serde_json::Value>,(StatusCode,String)> {
    if input.items.is_empty() { return Err((StatusCode::BAD_REQUEST,"Cart cannot be empty".into())); }
    if input.discount_cents.unwrap_or(0) < 0 {
        return Err((StatusCode::BAD_REQUEST,"Discount cannot be negative".into()));
    }
    if !matches!(input.method.as_str(), "cash" | "card" | "mobile") {
        return Err((StatusCode::BAD_REQUEST,"Payment method must be cash, card or mobile".into()));
    }
    // When an Inventra integration token is configured, checkout is remote-only.
    // Never fall back to the local stock ledger on an upstream failure.
    if !session.token.is_empty() {
        let key = headers.get("Idempotency-Key").and_then(|v| v.to_str().ok()).unwrap_or("");
        let lines: Vec<(String, i64)> = input.items.iter().map(|line| (line.sku.clone(), line.qty)).collect();
        return match crate::inventra::create_sale(
            &session.token, &lines, &input.method, input.tendered_cents,
            input.discount_cents.unwrap_or(0), key, input.payment_reference.as_deref(), input.shift_id
        ).await {
            Ok(result) => Ok(Json(result)),
            Err(error) => {
                let message = error.to_string();
                let status = if message.contains("not configured") || message.contains("must be") {
                    StatusCode::SERVICE_UNAVAILABLE
                } else if message.contains("unknown") || message.contains("ambiguous") || message.contains("Insufficient") || message.contains("Discount") || message.contains("short by") {
                    StatusCode::UNPROCESSABLE_ENTITY
                } else if message.contains("unknown. Retry") || message.contains("reconcile") {
                    StatusCode::GATEWAY_TIMEOUT
                } else {
                    StatusCode::BAD_GATEWAY
                };
                Err((status, message))
            }
        };
    }
    let tax_bps = state.tax_bps;
    let result = with_store(state, move |store| {
        let mut cart = Cart::new(tax_bps);
        for line in input.items {
            let product = store.get_product(&line.sku).map_err(|e| e.to_string())?
                .ok_or_else(|| format!("Unknown SKU {}", line.sku))?;
            cart.add(&product, line.qty).map_err(|e| e.to_string())?;
        }
        if let Some(discount) = input.discount_cents {
            cart.discount = Discount::Fixed(discount);
        }
        let total = cart.totals().total;
        let id = store.record_sale(&cart, &input.method, input.tendered_cents).map_err(|e| e.to_string())?;
        Ok((id, total, input.tendered_cents - total))
    }).await.map_err(|(status, message)| {
        if message.starts_with("Unknown SKU ") { (StatusCode::NOT_FOUND, message) } else { (status, message) }
    })?;
    Ok(Json(serde_json::json!({"sale_id":result.0,"total_cents":result.1,"change_cents":result.2})))
}

fn internal<E: std::fmt::Display>(error:E)->(StatusCode,String) {
    (StatusCode::INTERNAL_SERVER_ERROR,error.to_string())
}

pub async fn serve(path:String, shop:String, currency:String, tax_bps:i64)->std::result::Result<(),Box<dyn std::error::Error>> {
    let storage = std::env::var("POS_STORAGE").unwrap_or_else(|_| "sqlite".into());
    // Initialize/connect/migrate/bootstrap off the Tokio runtime as well. The
    // synchronous postgres client must never start a nested runtime.
    let store = tokio::task::spawn_blocking(move || -> std::result::Result<Box<dyn PosStore>, String> {
        let store: Box<dyn PosStore> = match storage.as_str() {
            "sqlite" => Box::new(Store::open(&path).map_err(|e| e.to_string())?),
            "postgres" => {
                let url = std::env::var("DATABASE_URL")
                    .map_err(|_| "DATABASE_URL is required when POS_STORAGE=postgres".to_string())?;
                let database = crate::postgres_db::PostgresDatabase::connect(&url).map_err(|e| e.to_string())?;
                if std::env::var("POS_AUTO_MIGRATE").unwrap_or_default() == "true" {
                    database.migrate().map_err(|e| e.to_string())?;
                }
                Box::new(database)
            }
            _ => return Err("POS_STORAGE must be either sqlite or postgres".into()),
        };
        if store.user_count().map_err(|e| e.to_string())? == 0 {
            let email = std::env::var("POS_ADMIN_EMAIL")
                .map_err(|_| "Set POS_ADMIN_EMAIL for the first administrator account".to_string())?;
            let password = std::env::var("POS_ADMIN_PASSWORD")
                .map_err(|_| "Set POS_ADMIN_PASSWORD for the first administrator account".to_string())?;
            store.create_user(&email, &password, "admin").map_err(|e| e.to_string())?;
            println!("Created initial administrator account for {}", email);
        }
        store.delete_expired_sessions(unix_now()).map_err(|e| e.to_string())?;
        Ok(store)
    }).await.map_err(|e| format!("Database initialization worker failed: {e}"))?
      .map_err(std::io::Error::other)?;

    let state = WebState {store:Arc::new(Mutex::new(store)),shop,currency,tax_bps};
    let api = Router::new()
        .route("/health",get(health))
        .route("/integrations/inventra/catalog",get(inventra_catalog))
        .route("/shifts/current",get(current_shift))
        .route("/shifts",post(open_shift))
        .route("/shifts/:id/close",post(close_shift))
        .route("/integrations/inventra/mpesa",post(start_inventra_mpesa))
        .route("/integrations/inventra/payments/:id",get(get_inventra_payment))
        .route("/auth/logout",post(logout))
        .route("/auth/me",get(me))
        .route("/users",get(list_users).post(create_user))
        .route("/users/:id/active",post(set_user_active))
        .route("/overview",get(overview))
        .route("/products",get(products).post(add_product))
        .route("/products/:sku/stock",post(adjust_stock))
        .route("/sales",get(sales).post(checkout))
        .route("/sales/:id",get(sale_detail))
        .route("/sales/:id/void",post(void_sale))
        .route("/sales/:id/returns",post(create_return))
        .route("/reports/today",get(today_report))
        .route("/reports/sales-summary",get(sales_summary))
        .with_state(state.clone())
        .layer(middleware::from_fn_with_state(state.clone(),require_session));
    let app = Router::new().route("/",get(index)).nest("/api",api);
    let port = std::env::var("PORT").unwrap_or_else(|_| "8080".into());
    let listener = TcpListener::bind(format!("0.0.0.0:{port}")).await?;
    println!("{} POS dashboard listening on port {}",state.shop,port);
    axum::serve(listener,app).await?;
    Ok(())
}


#[cfg(test)]
mod session_error_tests {
    use super::*;

    #[test]
    fn only_definitive_auth_failure_expires_the_browser_session() {
        assert_eq!(classify_inventra_session_error("Inventra API returned HTTP 401").0, StatusCode::UNAUTHORIZED);
        assert_eq!(classify_inventra_session_error("Could not reach Inventra API").0, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(classify_inventra_session_error("Inventra API returned HTTP 500").0, StatusCode::BAD_GATEWAY);
        assert_eq!(classify_inventra_session_error("Inventra API returned HTTP 403").0, StatusCode::FORBIDDEN);
        assert_eq!(classify_inventra_session_error("INVENTRA_BRANCH_ID must be a positive integer").0, StatusCode::SERVICE_UNAVAILABLE);
    }
}
