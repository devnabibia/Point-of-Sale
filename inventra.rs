//! Read-only, server-side catalog synchronisation from Inventra.
//! Credentials are read only from the POS process environment and are never
//! returned to the browser or included in error messages.
use serde_json::Value;

#[derive(Debug)]
pub struct InventraError(pub String);

impl std::fmt::Display for InventraError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for InventraError {}

fn setting(name: &str) -> Result<String, InventraError> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .ok_or_else(|| InventraError(format!("{name} is not configured")))
}

async fn get_json(
    client: &reqwest::Client,
    base: &str,
    token: &str,
    path: &str,
    query: &[(&str, String)],
) -> Result<Value, InventraError> {
    let url = format!("{}{}", base.trim_end_matches('/'), path);
    let response = client.get(url)
        .bearer_auth(token)
        .query(query)
        .send().await
        .map_err(|_| InventraError("Could not reach Inventra API".into()))?;
    let status = response.status();
    if !status.is_success() {
        // Do not echo remote response bodies: they may contain tenant data.
        return Err(InventraError(format!("Inventra API returned HTTP {}", status.as_u16())));
    }
    response.json::<Value>().await
        .map_err(|_| InventraError("Inventra returned an invalid JSON response".into()))
}

async fn get_pages(
    client: &reqwest::Client,
    base: &str,
    token: &str,
    path: &str,
    branch_id: Option<i64>,
    limit: usize,
) -> Result<Vec<Value>, InventraError> {
    let mut all = Vec::new();
    let mut offset = 0usize;
    loop {
        if offset / limit >= 1000 {
            return Err(InventraError("Inventra catalogue exceeds the safe pagination limit".into()));
        }
        let mut query = vec![
            ("limit", limit.to_string()),
            ("offset", offset.to_string()),
        ];
        if path == "/products" {
            query.push(("active_only", "true".into()));
        }
        if let Some(id) = branch_id {
            query.push(("branch_id", id.to_string()));
        }
        let page = get_json(client, base, token, path, &query).await?;
        let rows = page.as_array()
            .ok_or_else(|| InventraError("Inventra returned an unexpected catalogue format".into()))?;
        let count = rows.len();
        all.extend(rows.iter().cloned());
        if count < limit { break; }
        offset += limit;
    }
    Ok(all)
}

/// Fetch a complete branch catalogue. This operation is read-only and does not
/// write to the POS database or Inventra.
pub async fn fetch_catalog() -> Result<Value, InventraError> {
    let base = setting("INVENTRA_API_URL")?;
    let token = setting("INVENTRA_API_TOKEN")?;
    let parsed_base = reqwest::Url::parse(&base)
        .map_err(|_| InventraError("INVENTRA_API_URL must be a valid HTTPS URL".into()))?;
    if parsed_base.scheme() != "https" || parsed_base.host_str().is_none() {
        return Err(InventraError("INVENTRA_API_URL must use HTTPS".into()));
    }
    let branch_id = setting("INVENTRA_BRANCH_ID")?.parse::<i64>()
        .ok().filter(|id| *id > 0)
        .ok_or_else(|| InventraError("INVENTRA_BRANCH_ID must be a positive integer".into()))?;

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(concat!("Nabibia-POS/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|_| InventraError("Could not initialise secure Inventra connection".into()))?;

    let branch_path = format!("/branches/{branch_id}");
    let branch = get_json(&client, &base, &token, &branch_path, &[]).await?;
    let products = get_pages(&client, &base, &token, "/products", None, 500).await?;
    let stock = get_pages(&client, &base, &token, "/stock", Some(branch_id), 5000).await?;
    let tax_settings = get_json(&client, &base, &token, "/settings/tax", &[]).await?;

    // Never silently publish an empty catalogue when upstream pagination or
    // decoding fails: any failure above aborts the entire response.
    let product_count = products.len();
    let stock_row_count = stock.len();
    Ok(serde_json::json!({
        "source": "inventra",
        "branch": branch,
        "products": products,
        "stock": stock,
        "tax_settings": tax_settings,
        "product_count": product_count,
        "stock_row_count": stock_row_count
    }))
}


/// Create a sale in Inventra. Product prices, stock and tax policy are read
/// from Inventra immediately before checkout; the POS database is not mutated.
pub async fn create_sale(
    lines: &[(String, i64)],
    method: &str,
    tendered_cents: i64,
    discount_cents: i64,
    idempotency_key: &str,
    payment_reference: Option<&str>,
) -> Result<serde_json::Value, InventraError> {
    if lines.is_empty() { return Err(InventraError("Cart cannot be empty".into())); }
    if idempotency_key.trim().is_empty() || idempotency_key.len() > 128 {
        return Err(InventraError("A valid checkout idempotency key is required".into()));
    }
    if discount_cents < 0 || tendered_cents < 0 {
        return Err(InventraError("Discount and tendered amount cannot be negative".into()));
    }
    let method = match method {
        "cash" => "cash",
        "card" => "card",
        "mobile" => "mpesa",
        _ => return Err(InventraError("Unsupported payment method".into())),
    };
    if method == "mpesa" && !payment_reference.unwrap_or("").starts_with("INVENTRA-PAY:") {
        return Err(InventraError("A confirmed Inventra M-Pesa payment is required before checkout".into()));
    }
    if method != "mpesa" && payment_reference.is_some() {
        return Err(InventraError("Payment reference is only valid for M-Pesa checkout".into()));
    }
    let base = setting("INVENTRA_API_URL")?;
    let token = setting("INVENTRA_API_TOKEN")?;
    let branch_id = setting("INVENTRA_BRANCH_ID")?.parse::<i64>()
        .ok().filter(|id| *id > 0)
        .ok_or_else(|| InventraError("INVENTRA_BRANCH_ID must be a positive integer".into()))?;
    let parsed = reqwest::Url::parse(&base)
        .map_err(|_| InventraError("INVENTRA_API_URL must be a valid HTTPS URL".into()))?;
    if parsed.scheme() != "https" || parsed.host_str().is_none() {
        return Err(InventraError("INVENTRA_API_URL must use HTTPS".into()));
    }
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(25))
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(concat!("Nabibia-POS/", env!("CARGO_PKG_VERSION")))
        .build().map_err(|_| InventraError("Could not initialise secure Inventra connection".into()))?;

    // Resolve a previously committed checkout before checking live stock or
    // prices. This is essential when Inventra committed the sale but the POS
    // lost the response: the same key must return the original sale.
    let mut lookup_url = parsed.clone();
    lookup_url.path_segments_mut().map_err(|_| InventraError("Invalid Inventra API URL path".into()))?
        .push("pos").push("idempotency").push(idempotency_key);
    let lookup = client.get(lookup_url).bearer_auth(&token).send().await
        .map_err(|_| InventraError("Could not reconcile the previous Inventra checkout. Retry with the same checkout key.".into()))?;
    if lookup.status().is_success() {
        let sale = lookup.json::<serde_json::Value>().await
            .map_err(|_| InventraError("Inventra returned an invalid reconciliation response".into()))?;
        let cents = |name: &str| sale.get(name).and_then(serde_json::Value::as_f64)
            .map(|v| (v * 100.0).round() as i64).unwrap_or(0);
        let total = cents("total");
        return Ok(serde_json::json!({
            "source":"inventra",
            "sale_id": sale.get("id"),
            "subtotal_cents": cents("subtotal"),
            "discount_cents": cents("discount"),
            "tax_cents": cents("tax"),
            "total_cents": total,
            "change_cents": if method == "cash" { tendered_cents.saturating_sub(total) } else { 0 },
            "sale": sale,
            "reconciled": true
        }));
    }
    if lookup.status() != reqwest::StatusCode::NOT_FOUND {
        return Err(InventraError(format!("Inventra reconciliation returned HTTP {}", lookup.status().as_u16())));
    }

    let catalog = fetch_catalog().await?;
    let products = catalog.get("products").and_then(serde_json::Value::as_array)
        .ok_or_else(|| InventraError("Inventra catalogue is unavailable".into()))?;
    let stock = catalog.get("stock").and_then(serde_json::Value::as_array)
        .ok_or_else(|| InventraError("Inventra stock is unavailable".into()))?;
    let mut stock_by_id = std::collections::HashMap::<i64, i64>::new();
    for row in stock {
        if let (Some(id), Some(qty)) = (row.get("product_id").and_then(serde_json::Value::as_i64), row.get("quantity").and_then(serde_json::Value::as_i64)) {
            stock_by_id.insert(id, qty);
        }
    }
    let mut merged = std::collections::HashMap::<i64, i64>::new();
    let mut ordered = Vec::<i64>::new();
    let mut subtotal: i64 = 0;
    for (sku, qty) in lines {
        if *qty <= 0 { return Err(InventraError("Item quantities must be positive".into())); }
        let matches: Vec<&serde_json::Value> = products.iter().filter(|p| {
            p.get("sku").and_then(serde_json::Value::as_str) == Some(sku.as_str())
                && p.get("is_active").and_then(serde_json::Value::as_bool).unwrap_or(false)
        }).collect();
        if matches.len() != 1 {
            return Err(InventraError(if matches.is_empty() {
                format!("Inventra has no active product with SKU '{sku}'")
            } else {
                format!("SKU '{sku}' is ambiguous in Inventra; use unique SKUs before checkout")
            }));
        }
        let product = matches[0];
        let id = product.get("id").and_then(serde_json::Value::as_i64)
            .ok_or_else(|| InventraError("Inventra returned a product without a valid ID".into()))?;
        let price = product.get("unit_price").and_then(serde_json::Value::as_f64)
            .filter(|v| v.is_finite() && *v >= 0.0 && *v <= (i64::MAX as f64 / 100.0))
            .map(|v| (v * 100.0).round() as i64)
            .ok_or_else(|| InventraError(format!("Inventra price for SKU '{sku}' is invalid")))?;
        let current = stock_by_id.get(&id).copied().unwrap_or(0);
        let next = merged.get(&id).copied().unwrap_or(0).checked_add(*qty)
            .ok_or_else(|| InventraError("Combined quantity is too large".into()))?;
        if next > current {
            return Err(InventraError(format!("Insufficient Inventra stock for SKU '{sku}': {current} available")));
        }
        if !merged.contains_key(&id) { ordered.push(id); }
        merged.insert(id, next);
        let line_total = price.checked_mul(*qty)
            .ok_or_else(|| InventraError("Sale subtotal is too large".into()))?;
        subtotal = subtotal.checked_add(line_total)
            .ok_or_else(|| InventraError("Sale subtotal is too large".into()))?;
    }
    if discount_cents > subtotal {
        return Err(InventraError("Discount cannot exceed the Inventra sale subtotal".into()));
    }

    let tax_settings = get_json(&client, &base, &token, "/settings/tax", &[]).await?;
    let tax_bps = tax_settings.get("tax_rate_bps").and_then(serde_json::Value::as_i64)
        .ok_or_else(|| InventraError("Inventra tax policy is unavailable".into()))?;
    let taxable = subtotal - discount_cents;
    let tax = taxable.checked_mul(tax_bps)
        .and_then(|v| v.checked_add(5000))
        .map(|v| v / 10000)
        .ok_or_else(|| InventraError("Sale tax is too large".into()))?;
    let total = taxable.checked_add(tax)
        .ok_or_else(|| InventraError("Sale total is too large".into()))?;
    if method == "cash" && tendered_cents < total {
        return Err(InventraError(format!("Cash received is short by {} cents", total - tendered_cents)));
    }

    let items: Vec<serde_json::Value> = ordered.iter().map(|id| serde_json::json!({
        "product_id": id,
        "quantity": merged[id]
    })).collect();
    let payload = serde_json::json!({
        "branch_id": branch_id,
        "items": items,
        "discount_cents": discount_cents,
        "payments": [{
            "method": method,
            "amount": (total as f64) / 100.0,
            "reference": payment_reference
        }]
    });
    let url = format!("{}/sales", base.trim_end_matches('/'));
    let response = client.post(url).bearer_auth(&token)
        .header("Idempotency-Key", idempotency_key)
        .json(&payload).send().await
        .map_err(|_| InventraError("Inventra checkout outcome is unknown. Retry with the same checkout key; do not start a new sale.".into()))?;
    let status = response.status();
    if !status.is_success() {
        return Err(InventraError(format!("Inventra rejected checkout with HTTP {}", status.as_u16())));
    }
    let sale = response.json::<serde_json::Value>().await
        .map_err(|_| InventraError("Inventra checkout response was invalid; reconcile using the same checkout key".into()))?;
    Ok(serde_json::json!({
        "source":"inventra",
        "sale_id": sale.get("id"),
        "total_cents": total,
        "subtotal_cents": subtotal,
        "discount_cents": discount_cents,
        "tax_cents": tax,
        "change_cents": if method == "cash" { tendered_cents - total } else { 0 },
        "sale": sale
    }))
}


async fn remote_json(
    method: reqwest::Method,
    path: &str,
    body: Option<Value>,
    idempotency_key: Option<&str>,
) -> Result<Value, InventraError> {
    let base = setting("INVENTRA_API_URL")?;
    let token = setting("INVENTRA_API_TOKEN")?;
    let parsed = reqwest::Url::parse(&base)
        .map_err(|_| InventraError("INVENTRA_API_URL must be a valid HTTPS URL".into()))?;
    if parsed.scheme() != "https" || parsed.host_str().is_none() {
        return Err(InventraError("INVENTRA_API_URL must use HTTPS".into()));
    }
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(25))
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(concat!("Nabibia-POS/", env!("CARGO_PKG_VERSION")))
        .build().map_err(|_| InventraError("Could not initialise secure Inventra connection".into()))?;
    let mut url = parsed;
    {
        let mut segments = url.path_segments_mut()
            .map_err(|_| InventraError("Invalid Inventra API URL path".into()))?;
        for segment in path.trim_start_matches('/').split('/') {
            segments.push(segment);
        }
    }
    let mut request = client.request(method, url).bearer_auth(token);
    if let Some(key) = idempotency_key { request = request.header("Idempotency-Key", key); }
    if let Some(value) = body { request = request.json(&value); }
    let response = request.send().await
        .map_err(|_| InventraError("Could not reach Inventra API".into()))?;
    let status = response.status();
    if !status.is_success() {
        return Err(InventraError(format!("Inventra API returned HTTP {}", status.as_u16())));
    }
    response.json::<Value>().await
        .map_err(|_| InventraError("Inventra returned an invalid JSON response".into()))
}

/// Recent sales are always read from Inventra when connected; the local POS
/// sales table is not a source of truth for this deployment.
pub async fn list_sales() -> Result<Value, InventraError> {
    let branch = setting("INVENTRA_BRANCH_ID")?;
    if branch.parse::<i64>().ok().filter(|id| *id > 0).is_none() {
        return Err(InventraError("INVENTRA_BRANCH_ID must be a positive integer".into()));
    }
    let base = setting("INVENTRA_API_URL")?;
    let mut url = reqwest::Url::parse(&format!("{}/sales", base.trim_end_matches('/')))
        .map_err(|_| InventraError("Invalid Inventra API URL".into()))?;
    if url.scheme() != "https" || url.host_str().is_none() {
        return Err(InventraError("INVENTRA_API_URL must use HTTPS".into()));
    }
    url.query_pairs_mut()
        .append_pair("branch_id", &branch)
        .append_pair("limit", "100")
        .append_pair("offset", "0");
    let token = setting("INVENTRA_API_TOKEN")?;
    let client = reqwest::Client::builder().timeout(std::time::Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::none()).build()
        .map_err(|_| InventraError("Could not initialise secure Inventra connection".into()))?;
    let response = client.get(url).bearer_auth(token).send().await
        .map_err(|_| InventraError("Could not reach Inventra API".into()))?;
    let status = response.status();
    if !status.is_success() { return Err(InventraError(format!("Inventra API returned HTTP {}", status.as_u16()))); }
    response.json::<Value>().await
        .map_err(|_| InventraError("Inventra returned an invalid sales response".into()))
}

pub async fn void_sale(sale_id: i64) -> Result<Value, InventraError> {
    if sale_id < 1 { return Err(InventraError("Sale ID must be positive".into())); }
    remote_json(reqwest::Method::POST, &format!("sales/{sale_id}/void"), Some(serde_json::json!({}))).await
}

pub async fn create_return(sale_id: i64, payload: Value) -> Result<Value, InventraError> {
    if sale_id < 1 { return Err(InventraError("Sale ID must be positive".into())); }
    remote_json(reqwest::Method::POST, &format!("sales/{sale_id}/returns"), Some(payload)).await
}


/// Start a Daraja STK Push through Inventra after deriving the amount from
/// Inventra's current branch catalogue and tenant tax policy.
pub async fn start_mpesa_payment(lines: &[(String, i64)], phone: &str) -> Result<serde_json::Value, InventraError> {
    if lines.is_empty() { return Err(InventraError("Cart cannot be empty".into())); }
    let catalog = fetch_catalog().await?;
    let products = catalog.get("products").and_then(serde_json::Value::as_array)
        .ok_or_else(|| InventraError("Inventra catalogue is unavailable".into()))?;
    let stock = catalog.get("stock").and_then(serde_json::Value::as_array)
        .ok_or_else(|| InventraError("Inventra stock is unavailable".into()))?;
    let mut stock_by_id = std::collections::HashMap::<i64, i64>::new();
    for row in stock {
        if let (Some(id), Some(qty)) = (row.get("product_id").and_then(serde_json::Value::as_i64), row.get("quantity").and_then(serde_json::Value::as_i64)) {
            stock_by_id.insert(id, qty);
        }
    }
    let mut quantities = std::collections::HashMap::<i64, i64>::new();
    let mut subtotal = 0i64;
    for (sku, qty) in lines {
        if *qty <= 0 { return Err(InventraError("Item quantities must be positive".into())); }
        let matches: Vec<&serde_json::Value> = products.iter().filter(|p| {
            p.get("sku").and_then(serde_json::Value::as_str) == Some(sku.as_str())
                && p.get("is_active").and_then(serde_json::Value::as_bool).unwrap_or(false)
        }).collect();
        if matches.len() != 1 {
            return Err(InventraError(if matches.is_empty() {
                format!("Inventra has no active product with SKU '{sku}'")
            } else { format!("SKU '{sku}' is ambiguous in Inventra") }));
        }
        let product = matches[0];
        let id = product.get("id").and_then(serde_json::Value::as_i64)
            .ok_or_else(|| InventraError("Inventra returned an invalid product ID".into()))?;
        let price = product.get("unit_price").and_then(serde_json::Value::as_f64)
            .filter(|v| v.is_finite() && *v >= 0.0 && *v <= (i64::MAX as f64 / 100.0))
            .map(|v| (v * 100.0).round() as i64)
            .ok_or_else(|| InventraError(format!("Inventra price for SKU '{sku}' is invalid")))?;
        let next = quantities.get(&id).copied().unwrap_or(0).checked_add(*qty)
            .ok_or_else(|| InventraError("Combined quantity is too large".into()))?;
        if next > stock_by_id.get(&id).copied().unwrap_or(0) {
            return Err(InventraError(format!("Insufficient Inventra stock for SKU '{sku}'")));
        }
        quantities.insert(id, next);
        subtotal = subtotal.checked_add(price.checked_mul(*qty)
            .ok_or_else(|| InventraError("Sale subtotal is too large".into()))?)
            .ok_or_else(|| InventraError("Sale subtotal is too large".into()))?;
    }
    let tax_bps = catalog.get("tax_settings").and_then(|v| v.get("tax_rate_bps"))
        .and_then(serde_json::Value::as_i64).ok_or_else(|| InventraError("Inventra tax policy is unavailable".into()))?;
    let tax = subtotal.checked_mul(tax_bps).and_then(|v| v.checked_add(5000))
        .map(|v| v / 10000).ok_or_else(|| InventraError("Sale tax is too large".into()))?;
    let total = subtotal.checked_add(tax).ok_or_else(|| InventraError("Sale total is too large".into()))?;
    if total <= 0 || total % 100 != 0 {
        return Err(InventraError("Daraja STK Push requires a positive whole-KES sale total. Adjust the cart or use cash.".into()));
    }
    let mut result = remote_json(reqwest::Method::POST, "payments/mpesa/stkpush", Some(serde_json::json!({
        "amount": (total as f64) / 100.0,
        "phone": phone,
        "reference": "POS",
        "description": "POS checkout"
    }))).await?;
    if let Some(object) = result.as_object_mut() {
        object.insert("amount_cents".into(), serde_json::json!(total));
    }
    Ok(result)
}

pub async fn get_payment_intent(id: &str) -> Result<serde_json::Value, InventraError> {
    if id.is_empty() || id.len() > 64 || !id.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(InventraError("Invalid payment intent ID".into()));
    }
    remote_json(reqwest::Method::GET, &format!("payments/{id}"), None).await
}


/// Exchange a one-time Inventra handoff code from the POS server. The service
/// secret and returned scoped token never leave this backend process.
pub async fn exchange_handoff(code: &str) -> Result<Value, InventraError> {
    if code.len() != 64 || !code.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(InventraError("Invalid POS handoff code".into()));
    }
    let base = setting("INVENTRA_API_URL")?;
    let parsed = reqwest::Url::parse(&base)
        .map_err(|_| InventraError("INVENTRA_API_URL must be a valid HTTPS URL".into()))?;
    if parsed.scheme() != "https" || parsed.host_str().is_none() {
        return Err(InventraError("INVENTRA_API_URL must use HTTPS".into()));
    }
    let secret = setting("POS_SSO_SHARED_SECRET")?;
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| InventraError("Could not initialise secure Inventra connection".into()))?;
    let response = client
        .post(format!("{}/integrations/pos/exchange", base.trim_end_matches('/')))
        .header("x-pos-sso-secret", secret)
        .json(&serde_json::json!({"handoff_code": code}))
        .send().await
        .map_err(|_| InventraError("Could not reach Inventra SSO service".into()))?;
    if !response.status().is_success() {
        return Err(InventraError(format!("Inventra SSO exchange returned HTTP {}", response.status().as_u16())));
    }
    response.json::<Value>().await
        .map_err(|_| InventraError("Inventra SSO returned an invalid response".into()))
}


/// Validate the POS-only credential against Inventra. The credential is sent
/// only server-to-server and is never returned to browser JavaScript.
pub async fn get_pos_identity(token: &str) -> Result<Value, InventraError> {
    if token.len() != 64 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(InventraError("Invalid POS session".into()));
    }
    let base = setting("INVENTRA_API_URL")?;
    let parsed = reqwest::Url::parse(&base)
        .map_err(|_| InventraError("INVENTRA_API_URL must be a valid HTTPS URL".into()))?;
    if parsed.scheme() != "https" || parsed.host_str().is_none() {
        return Err(InventraError("INVENTRA_API_URL must use HTTPS".into()));
    }
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(8))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| InventraError("Could not initialise secure Inventra connection".into()))?;
    let response = client.get(format!("{}/integrations/pos/me", base.trim_end_matches('/')))
        .bearer_auth(token)
        .send().await
        .map_err(|_| InventraError("Could not validate POS session with Inventra".into()))?;
    if !response.status().is_success() {
        return Err(InventraError(format!("POS session validation returned HTTP {}", response.status().as_u16())));
    }
    response.json::<Value>().await
        .map_err(|_| InventraError("Inventra returned an invalid POS identity response".into()))
}


/// Proxy one POS operation to Inventra using the user's branch-scoped token.
pub async fn pos_api(
    token: &str,
    method: reqwest::Method,
    path: &str,
    body: Option<Value>,
) -> Result<Value, InventraError> {
    if token.len() != 64 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(InventraError("Invalid POS session".into()));
    }
    let base = setting("INVENTRA_API_URL")?;
    let mut url = reqwest::Url::parse(&base)
        .map_err(|_| InventraError("INVENTRA_API_URL must be a valid HTTPS URL".into()))?;
    if url.scheme() != "https" || url.host_str().is_none() {
        return Err(InventraError("INVENTRA_API_URL must use HTTPS".into()));
    }
    {
        let mut segments = url.path_segments_mut()
            .map_err(|_| InventraError("Invalid Inventra API URL path".into()))?;
        for segment in path.trim_start_matches('/').split('/') {
            segments.push(segment);
        }
    }
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(concat!("Nabibia-POS/", env!("CARGO_PKG_VERSION")))
        .build()
        .map_err(|_| InventraError("Could not initialise secure Inventra connection".into()))?;
    let mut request = client.request(method, url).bearer_auth(token);
    if let Some(value) = body { request = request.json(&value); }
    let response = request.send().await
        .map_err(|_| InventraError("Could not reach Inventra".into()))?;
    let status = response.status();
    if !status.is_success() {
        return Err(InventraError(format!("Inventra POS request returned HTTP {}", status.as_u16())));
    }
    response.json::<Value>().await
        .map_err(|_| InventraError("Inventra returned an invalid POS response".into()))
}
