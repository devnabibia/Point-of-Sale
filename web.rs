use crate::{cart::{Cart, Discount}, db::{PosStore, Store, UserAccount}};
use axum::{
    extract::{Extension, Path, Query, State},
    http::{header::{HeaderValue, SET_COOKIE}, HeaderMap, HeaderName, Request, StatusCode},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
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
    payment_reference: Option<String>,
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

async fn security_headers(
    request: Request<axum::body::Body>,
    next: Next,
) -> Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert(
        HeaderName::from_static("cache-control"),
        HeaderValue::from_static("no-store, private"),
    );
    headers.insert(
        HeaderName::from_static("pragma"),
        HeaderValue::from_static("no-cache"),
    );
    headers.insert(
        HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        HeaderName::from_static("x-frame-options"),
        HeaderValue::from_static("DENY"),
    );
    headers.insert(
        HeaderName::from_static("referrer-policy"),
        HeaderValue::from_static("no-referrer"),
    );
    // The dashboard currently uses inline CSS and JavaScript, so retain those
    // sources while blocking plugins, framing, foreign connections and bases.
    headers.insert(
        HeaderName::from_static("content-security-policy"),
        HeaderValue::from_static(
            "default-src 'self'; base-uri 'self'; object-src 'none'; frame-ancestors https://inventra-staging-dashboard.onrender.com https://inventra-dashboard.onrender.com; form-action 'self'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; img-src 'self' data: blob:; media-src 'self' blob:; connect-src 'self'"
        ),
    );
    // Camera access is needed only by the same-origin barcode scanner.
    headers.insert(
        HeaderName::from_static("permissions-policy"),
        HeaderValue::from_static("camera=(self), microphone=(), geolocation=()"),
    );
    headers.insert(
        HeaderName::from_static("strict-transport-security"),
        HeaderValue::from_static("max-age=31536000; includeSubDomains"),
    );
    response
}

async fn require_session(
    mut request: Request<axum::body::Body>,
    next: Next,
) -> Response {
    let path = request.uri().path();
    if path.ends_with("/health") || path.ends_with("/sso/exchange") || path.ends_with("/sso/me") || path.ends_with("/sso/logout") {
        return next.run(request).await;
    }
    // All checkout, catalogue, payment and history requests require an Inventra-issued POS cookie.
    if path.starts_with("/integrations/pos/") || path.starts_with("/api/integrations/pos/") {
        let Some(token) = cookie_value(request.headers(), "inventra_pos") else {
            return (StatusCode::UNAUTHORIZED, Json(serde_json::json!({"error":"Open Point of Sale from your signed-in Inventra account"}))).into_response();
        };
        return match crate::inventra::get_pos_identity(&token).await {
            Ok(identity) => {
                request.extensions_mut().insert(PosSsoSession { token, identity });
                next.run(request).await
            }
            Err(_) => (StatusCode::UNAUTHORIZED, Json(serde_json::json!({"error":"Inventra POS session expired"}))).into_response(),
        };
    }
    (StatusCode::FORBIDDEN, Json(serde_json::json!({"error":"This POS is accessed through Inventra SSO only"}))).into_response()
}

#[derive(Deserialize)]
struct SsoExchangeInput { handoff_code: String }

#[derive(Clone)]
struct PosSsoSession {
    token: String,
    identity: serde_json::Value,
}

fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    headers.get(axum::http::header::COOKIE)?.to_str().ok()?
        .split(';')
        .filter_map(|part| part.trim().split_once('='))
        .find(|(key, _)| *key == name)
        .map(|(_, value)| value.to_string())
}

async fn sso_exchange(
    Json(input): Json<SsoExchangeInput>,
) -> Response {
    match crate::inventra::exchange_handoff(&input.handoff_code).await {
        Ok(data) => {
            let token = data.get("access_token").and_then(serde_json::Value::as_str).unwrap_or("");
            if token.len() != 64 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
                return (StatusCode::BAD_GATEWAY, Json(serde_json::json!({"error":"Inventra returned an invalid POS credential"}))).into_response();
            }
            let mut response = Json(serde_json::json!({
                "message":"Inventra sign-in successful",
                "user":data.get("user"),
                "business_id":data.get("business_id"),
                "branch_id":data.get("branch_id")
            })).into_response();
            let cookie = format!("inventra_pos={token}; Path=/api; HttpOnly; Secure; SameSite=None; Partitioned; Max-Age=28800");
            if let Ok(value) = HeaderValue::from_str(&cookie) {
                response.headers_mut().insert(SET_COOKIE, value);
            } else {
                return (StatusCode::INTERNAL_SERVER_ERROR, "Could not establish secure POS session").into_response();
            }
            response
        }
        Err(error) => (StatusCode::UNAUTHORIZED, Json(serde_json::json!({"error":error.to_string()}))).into_response()
    }
}

async fn sso_me(headers: HeaderMap) -> Response {
    let Some(token) = cookie_value(&headers, "inventra_pos") else {
        return (StatusCode::UNAUTHORIZED, Json(serde_json::json!({"error":"Inventra session is missing"}))).into_response();
    };
    match crate::inventra::get_pos_identity(&token).await {
        Ok(identity) => Json(identity).into_response(),
        Err(error) => {
            let message = error.to_string();
            let status = if message.contains("HTTP 401") || message.contains("HTTP 403") {
                StatusCode::UNAUTHORIZED
            } else { StatusCode::BAD_GATEWAY };
            (status, Json(serde_json::json!({"error":message}))).into_response()
        }
    }
}

async fn sso_logout() -> Response {
    let mut response = Json(serde_json::json!({"message":"Signed out"})).into_response();
    response.headers_mut().insert(SET_COOKIE, HeaderValue::from_static(
        "inventra_pos=; Path=/api; HttpOnly; Secure; SameSite=None; Partitioned; Max-Age=0"
    ));
    response
}


async fn sso_proxy_me(
    Extension(session): Extension<PosSsoSession>,
) -> Json<serde_json::Value> {
    Json(session.identity)
}

async fn sso_proxy_catalog(
    Extension(session): Extension<PosSsoSession>,
) -> Response {
    match crate::inventra::pos_api(&session.token, reqwest::Method::GET, "integrations/pos/catalog", None, None).await {
        Ok(data) => Json(data).into_response(),
        Err(error) => (StatusCode::BAD_GATEWAY, Json(serde_json::json!({"error":error.to_string()}))).into_response(),
    }
}

async fn sso_proxy_checkout(
    Extension(session): Extension<PosSsoSession>,
    headers: HeaderMap,
    Json(body): Json<serde_json::Value>,
) -> Response {
    let key = headers.get("Idempotency-Key").and_then(|v| v.to_str().ok()).unwrap_or("").trim();
    if key.is_empty() || key.len() > 128 {
        return (StatusCode::BAD_REQUEST, Json(serde_json::json!({"error":"A valid checkout idempotency key is required"}))).into_response();
    }
    match crate::inventra::pos_api(&session.token, reqwest::Method::POST, "integrations/pos/sales", Some(body), Some(key)).await {
        Ok(data) => Json(data).into_response(),
        Err(error) => {
            let message = error.to_string();
            let status = if message.contains("HTTP 401") || message.contains("HTTP 403") { StatusCode::FORBIDDEN }
                else if message.contains("HTTP 409") { StatusCode::CONFLICT }
                else if message.contains("HTTP 422") { StatusCode::UNPROCESSABLE_ENTITY }
                else { StatusCode::BAD_GATEWAY };
            (status, Json(serde_json::json!({"error":message}))).into_response()
        }
    }
}


async fn sso_proxy_payment_config(
    Extension(session): Extension<PosSsoSession>,
) -> Response {
    match crate::inventra::pos_api(
        &session.token,
        reqwest::Method::GET,
        "integrations/pos/payments/config",
        None,
        None,
    ).await {
        Ok(data) => Json(data).into_response(),
        Err(error) => (StatusCode::BAD_GATEWAY, Json(serde_json::json!({"error":error.to_string()}))).into_response(),
    }
}

async fn sso_proxy_sales_list(
    Extension(session): Extension<PosSsoSession>,
) -> Response {
    match crate::inventra::pos_api(&session.token, reqwest::Method::GET, "integrations/pos/sales", None, None).await {
        Ok(data) => Json(data).into_response(),
        Err(error) => (StatusCode::BAD_GATEWAY, Json(serde_json::json!({"error":error.to_string()}))).into_response(),
    }
}

async fn sso_proxy_sale_void(
    Extension(session): Extension<PosSsoSession>,
    Path(id): Path<String>,
) -> Response {
    if id.parse::<i64>().ok().filter(|v| *v > 0).is_none() {
        return (StatusCode::BAD_REQUEST, Json(serde_json::json!({"error":"Invalid sale ID"}))).into_response();
    }
    let path = format!("integrations/pos/sales/{id}/void");
    match crate::inventra::pos_api(&session.token, reqwest::Method::POST, &path, Some(serde_json::json!({})), None).await {
        Ok(data) => Json(data).into_response(),
        Err(error) => {
            let message=error.to_string();
            let status=if message.contains("HTTP 403"){StatusCode::FORBIDDEN}else if message.contains("HTTP 404"){StatusCode::NOT_FOUND}else if message.contains("HTTP 409"){StatusCode::CONFLICT}else{StatusCode::BAD_GATEWAY};
            (status,Json(serde_json::json!({"error":message}))).into_response()
        }
    }
}

async fn sso_proxy_sale_return(
    Extension(session): Extension<PosSsoSession>,
    Path(id): Path<String>,
    Json(body): Json<serde_json::Value>,
) -> Response {
    if id.parse::<i64>().ok().filter(|v| *v > 0).is_none() {
        return (StatusCode::BAD_REQUEST, Json(serde_json::json!({"error":"Invalid sale ID"}))).into_response();
    }
    let path = format!("integrations/pos/sales/{id}/returns");
    match crate::inventra::pos_api(&session.token, reqwest::Method::POST, &path, Some(body), None).await {
        Ok(data) => Json(data).into_response(),
        Err(error) => {
            let message=error.to_string();
            let status=if message.contains("HTTP 403"){StatusCode::FORBIDDEN}else if message.contains("HTTP 404"){StatusCode::NOT_FOUND}else if message.contains("HTTP 409"){StatusCode::CONFLICT}else if message.contains("HTTP 422"){StatusCode::UNPROCESSABLE_ENTITY}else{StatusCode::BAD_GATEWAY};
            (status,Json(serde_json::json!({"error":message}))).into_response()
        }
    }
}

async fn sso_proxy_card_start(
    Extension(session): Extension<PosSsoSession>,
    Json(body): Json<serde_json::Value>,
) -> Response {
    match crate::inventra::pos_api(
        &session.token,
        reqwest::Method::POST,
        "integrations/pos/payments/card",
        Some(body),
        None,
    ).await {
        Ok(data) => Json(data).into_response(),
        Err(error) => {
            let message=error.to_string();
            let status=if message.contains("HTTP 422"){StatusCode::UNPROCESSABLE_ENTITY}else if message.contains("HTTP 503"){StatusCode::SERVICE_UNAVAILABLE}else{StatusCode::BAD_GATEWAY};
            (status,Json(serde_json::json!({"error":message}))).into_response()
        }
    }
}

async fn sso_proxy_mpesa_start(
    Extension(session): Extension<PosSsoSession>,
    Json(body): Json<serde_json::Value>,
) -> Response {
    match crate::inventra::pos_api(
        &session.token,
        reqwest::Method::POST,
        "integrations/pos/payments/mpesa",
        Some(body),
        None,
    ).await {
        Ok(data) => Json(data).into_response(),
        Err(error) => {
            let message = error.to_string();
            let status = if message.contains("HTTP 401") || message.contains("HTTP 403") {
                StatusCode::FORBIDDEN
            } else if message.contains("HTTP 422") {
                StatusCode::UNPROCESSABLE_ENTITY
            } else if message.contains("HTTP 503") {
                StatusCode::SERVICE_UNAVAILABLE
            } else {
                StatusCode::BAD_GATEWAY
            };
            (status, Json(serde_json::json!({"error":message}))).into_response()
        }
    }
}

async fn sso_proxy_payment_status(
    Extension(session): Extension<PosSsoSession>,
    Path(id): Path<String>,
) -> Response {
    if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return (StatusCode::BAD_REQUEST, Json(serde_json::json!({"error":"Invalid payment reference"}))).into_response();
    }
    let path = format!("integrations/pos/payments/{id}");
    match crate::inventra::pos_api(
        &session.token,
        reqwest::Method::GET,
        &path,
        None,
        None,
    ).await {
        Ok(data) => Json(data).into_response(),
        Err(error) => {
            let message = error.to_string();
            let status = if message.contains("HTTP 404") {
                StatusCode::NOT_FOUND
            } else if message.contains("HTTP 401") || message.contains("HTTP 403") {
                StatusCode::FORBIDDEN
            } else {
                StatusCode::BAD_GATEWAY
            };
            (status, Json(serde_json::json!({"error":message}))).into_response()
        }
    }
}

async fn index() -> Html<&'static str> { Html(include_str!("dashboard.html")) }
async fn service_worker() -> impl IntoResponse { ([(axum::http::header::CONTENT_TYPE, "application/javascript; charset=utf-8")], include_str!("service-worker.js")) }
async fn health() -> Json<serde_json::Value> { Json(serde_json::json!({"status":"ok"})) }

// Inventra credentials stay on the server. Cashier browsers receive catalogue
// data only; they never receive the upstream bearer token.
async fn inventra_catalog() -> std::result::Result<Json<serde_json::Value>, (StatusCode, String)> {
    match crate::inventra::fetch_catalog().await {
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
    Json(input): Json<InventraMpesaInput>,
) -> std::result::Result<Json<serde_json::Value>, (StatusCode,String)> {
    let lines: Vec<(String,i64)> = input.items.iter().map(|line|(line.sku.clone(),line.qty)).collect();
    crate::inventra::start_mpesa_payment(&lines,&input.phone).await.map(Json).map_err(|e| {
        let message=e.to_string();
        let status=if message.contains("not configured") { StatusCode::SERVICE_UNAVAILABLE }
            else if message.contains("whole-KES") || message.contains("stock") || message.contains("SKU") || message.contains("phone") { StatusCode::UNPROCESSABLE_ENTITY }
            else { StatusCode::BAD_GATEWAY };
        (status,message)
    })
}

async fn get_inventra_payment(
    Path(id): Path<String>,
) -> std::result::Result<Json<serde_json::Value>,(StatusCode,String)> {
    crate::inventra::get_payment_intent(&id).await.map(Json).map_err(|e| {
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

async fn sales(State(state): State<WebState>) -> std::result::Result<Json<serde_json::Value>,(StatusCode,String)> {
    if std::env::var("INVENTRA_API_TOKEN").map(|v| !v.trim().is_empty()).unwrap_or(false) {
        return crate::inventra::list_sales().await.map(Json).map_err(|e| (StatusCode::BAD_GATEWAY, e.to_string()));
    }
    let result = with_store(state, |store| store.recent_sales(100).map_err(|e| e.to_string())).await?;
    serde_json::to_value(result).map(Json).map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "Could not encode sales".into()))
}

async fn void_sale(
    Path(id): Path<i64>,
) -> std::result::Result<Json<serde_json::Value>,(StatusCode,String)> {
    crate::inventra::void_sale(id).await.map(Json).map_err(|e| {
        let message=e.to_string();
        let status=if message.contains("HTTP 403") { StatusCode::FORBIDDEN }
            else if message.contains("HTTP 404") { StatusCode::NOT_FOUND }
            else if message.contains("HTTP 409") { StatusCode::CONFLICT }
            else { StatusCode::BAD_GATEWAY };
        (status,message)
    })
}

async fn create_return(
    Path(id): Path<i64>,
    Json(payload): Json<serde_json::Value>,
) -> std::result::Result<Json<serde_json::Value>,(StatusCode,String)> {
    crate::inventra::create_return(id,payload).await.map(Json).map_err(|e| {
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
    if std::env::var("INVENTRA_API_TOKEN").map(|v| !v.trim().is_empty()).unwrap_or(false) {
        let key = headers.get("Idempotency-Key").and_then(|v| v.to_str().ok()).unwrap_or("");
        let lines: Vec<(String, i64)> = input.items.iter().map(|line| (line.sku.clone(), line.qty)).collect();
        return match crate::inventra::create_sale(
            &lines, &input.method, input.tendered_cents,
            input.discount_cents.unwrap_or(0), key, input.payment_reference.as_deref()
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
        // The hosted browser POS is authenticated exclusively through Inventra SSO.
        // Do not require or create local POS administrator accounts at startup.
        // This keeps a fresh PostgreSQL database deployable without a second login system.
        store.delete_expired_sessions(unix_now()).map_err(|e| e.to_string())?;
        Ok(store)
    }).await.map_err(|e| format!("Database initialization worker failed: {e}"))?
      .map_err(std::io::Error::other)?;

    let state = WebState {store:Arc::new(Mutex::new(store)),shop,currency,tax_bps};
    let api = Router::new()
        .route("/health",get(health))
        .route("/sso/exchange",post(sso_exchange))
        .route("/sso/me",get(sso_me))
        .route("/sso/logout",post(sso_logout))
        .route("/integrations/pos/me",get(sso_proxy_me))
        .route("/integrations/pos/catalog",get(sso_proxy_catalog))
        .route("/integrations/pos/sales",get(sso_proxy_sales_list).post(sso_proxy_checkout))
        .route("/integrations/pos/sales/:id/void",post(sso_proxy_sale_void))
        .route("/integrations/pos/sales/:id/returns",post(sso_proxy_sale_return))
        .route("/integrations/pos/payments/config",get(sso_proxy_payment_config))
        .route("/integrations/pos/payments/mpesa",post(sso_proxy_mpesa_start))
        .route("/integrations/pos/payments/card",post(sso_proxy_card_start))
        .route("/integrations/pos/payments/:id",get(sso_proxy_payment_status))
        .route("/integrations/inventra/catalog",get(inventra_catalog))
        .route("/integrations/inventra/mpesa",post(start_inventra_mpesa))
        .route("/integrations/inventra/payments/:id",get(get_inventra_payment))
        .route("/auth/login",post(login))
        .route("/auth/logout",post(logout))
        .route("/auth/me",get(me))
        .route("/users",get(list_users).post(create_user))
        .route("/users/:id/active",post(set_user_active))
        .route("/overview",get(overview))
        .route("/products",get(products).post(add_product))
        .route("/products/:sku/stock",post(adjust_stock))
        .route("/sales",get(sales).post(checkout))
        .route("/sales/:id/void",post(void_sale))
        .route("/sales/:id/returns",post(create_return))
        .route("/reports/today",get(today_report))
        .with_state(state.clone())
        .layer(middleware::from_fn_with_state(state.clone(),require_session));
    let app = Router::new()
        .route("/",get(index))
        .route("/service-worker.js",get(service_worker))
        .nest("/api",api)
        .layer(middleware::from_fn(security_headers));
    let port = std::env::var("PORT").unwrap_or_else(|_| "8080".into());
    let listener = TcpListener::bind(format!("0.0.0.0:{port}")).await?;
    println!("Point of Sale listening on port {}",port);
    axum::serve(listener,app).await?;
    Ok(())
}
