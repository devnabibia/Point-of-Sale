use crate::{cart::{Cart, Discount}, db::Store};
use axum::{
    extract::{Path, Query, State},
    http::{Request, StatusCode},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use chrono::Local;
use serde::Deserialize;
use std::{collections::HashMap, sync::{Arc, Mutex}};
use tokio::net::TcpListener;

#[derive(Clone)]
struct WebState {
    store: Arc<Mutex<Store>>,
    token: String,
    shop: String,
    currency: String,
    tax_bps: i64,
}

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

async fn require_bearer(
    State(state): State<WebState>,
    request: Request<axum::body::Body>,
    next: Next,
) -> Response {
    let expected = format!("Bearer {}", state.token);
    let supplied = request.headers().get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok()).unwrap_or("");
    if supplied.as_bytes() != expected.as_bytes() {
        return (StatusCode::UNAUTHORIZED, Json(serde_json::json!({"error":"A valid POS_API_TOKEN bearer token is required"}))).into_response();
    }
    next.run(request).await
}

async fn index() -> Html<&'static str> {
    Html(include_str!("dashboard.html"))
}

async fn health() -> Json<serde_json::Value> {
    Json(serde_json::json!({"status":"ok"}))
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
    Json(input): Json<ProductInput>,
) -> std::result::Result<Json<serde_json::Value>,(StatusCode,String)> {
    let store=state.store.lock().map_err(internal)?;
    let id=store.add_product_with_details(&input.sku,&input.name,input.category.as_deref().unwrap_or("General"),input.price_cents,input.stock,input.min_stock.unwrap_or(5)).map_err(internal)?;
    Ok(Json(serde_json::json!({"id":id,"message":"Product created"})))
}

async fn adjust_stock(
    State(state): State<WebState>,
    Path(sku): Path<String>,
    Json(input): Json<StockInput>,
) -> std::result::Result<Json<serde_json::Value>,(StatusCode,String)> {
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
    let token=std::env::var("POS_API_TOKEN").map_err(|_|"POS_API_TOKEN must be set before starting the web server")?;
    if token.len()<24 { return Err("POS_API_TOKEN must contain at least 24 characters".into()); }
    let store=Store::open(&path)?;
    let state=WebState {store:Arc::new(Mutex::new(store)),token,shop,currency,tax_bps};
    let api=Router::new()
        .route("/health",get(health))
        .route("/overview",get(overview))
        .route("/products",get(products).post(add_product))
        .route("/products/:sku/stock",post(adjust_stock))
        .route("/sales",get(sales).post(checkout))
        .route("/reports/today",get(today_report))
        .with_state(state.clone())
        .layer(middleware::from_fn_with_state(state.clone(),require_bearer));
    let app=Router::new().route("/",get(index)).nest("/api",api);
    let port=std::env::var("PORT").unwrap_or_else(|_|"8080".into());
    let listener=TcpListener::bind(format!("0.0.0.0:{port}")).await?;
    println!("{} POS dashboard listening on port {}",state.shop,port);
    axum::serve(listener,app).await?;
    Ok(())
}
