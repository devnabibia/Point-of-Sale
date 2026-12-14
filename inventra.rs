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

    // Never silently publish an empty catalogue when upstream pagination or
    // decoding fails: any failure above aborts the entire response.
    let product_count = products.len();
    let stock_row_count = stock.len();
    Ok(serde_json::json!({
        "source": "inventra",
        "branch": branch,
        "products": products,
        "stock": stock,
        "product_count": product_count,
        "stock_row_count": stock_row_count
    }))
}
