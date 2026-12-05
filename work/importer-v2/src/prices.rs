//! Steam store price cache.
//!
//! Mirrors the Go `prices.go`: each app is fetched from the CN storefront's
//! `appdetails` endpoint and cached in `prices.json`. Previous publisher /
//! developer / app-type values are preserved across refreshes so a transient
//! store miss does not erase metadata we already knew.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use crate::shared::write_json_atomic;

const DEFAULT_STORE_BASE: &str = "https://store.steampowered.com";
const MAX_REFRESH: usize = 500;
const REFRESH_CONCURRENCY: usize = 8;

fn is_zero_f64(n: &f64) -> bool {
    *n == 0.0
}

fn is_zero_i64(n: &i64) -> bool {
    *n == 0
}

/// Cached price / metadata for a single app.
///
/// The JSON field names are part of the on-disk cache format and must stay
/// stable across the Go and Rust implementations.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct PriceInfo {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub publishers: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub developers: Vec<String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub app_type: String,
    pub appid: i64,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub name: String,
    pub available: bool,
    pub free: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub currency: String,
    #[serde(skip_serializing_if = "is_zero_f64")]
    pub final_cny: f64,
    #[serde(skip_serializing_if = "is_zero_f64")]
    pub original_cny: f64,
    #[serde(skip_serializing_if = "is_zero_i64")]
    pub discount_percent: i64,
    pub checked_at: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub error: String,
}

impl PriceInfo {
    /// Build a fresh entry stamped with the current local time.
    pub fn new(appid: i64) -> Self {
        PriceInfo {
            appid,
            checked_at: now_rfc3339(),
            ..Default::default()
        }
    }
}

/// RFC3339 timestamp with an explicit offset, second precision (matching Go's
/// `time.RFC3339`). Evidence dates must stay explicit.
pub fn now_rfc3339() -> String {
    chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, false)
}

fn default_base(base_url_override: Option<&str>) -> &str {
    base_url_override
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_STORE_BASE)
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct AppDetailsWrapper {
    success: bool,
    data: AppDetailsData,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct AppDetailsData {
    publishers: Vec<String>,
    developers: Vec<String>,
    #[serde(rename = "type")]
    app_type: String,
    name: String,
    is_free: bool,
    price_overview: Option<AppPriceOverview>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct AppPriceOverview {
    currency: String,
    initial: i64,
    #[serde(rename = "final")]
    final_price: i64,
    discount_percent: i64,
}

fn parse_price(id: i64, body: &[u8]) -> PriceInfo {
    let mut result = PriceInfo::new(id);
    let raw: HashMap<String, AppDetailsWrapper> = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(_) => {
            result.error = "Steam 商店返回不是 JSON".to_string();
            return result;
        }
    };
    let key = id.to_string();
    let entry = match raw.get(&key) {
        Some(e) if e.success => e,
        _ => {
            result.error = "中国区商店无公开报价或已下架".to_string();
            return result;
        }
    };
    result.available = true;
    result.free = entry.data.is_free;
    result.name = entry.data.name.clone();
    result.publishers = entry.data.publishers.clone();
    result.developers = entry.data.developers.clone();
    result.app_type = entry.data.app_type.clone();
    if let Some(po) = &entry.data.price_overview {
        result.currency = po.currency.clone();
        result.final_cny = po.final_price as f64 / 100.0;
        result.original_cny = po.initial as f64 / 100.0;
        result.discount_percent = po.discount_percent;
    }
    result
}

/// Fetch a single app's CN store data. `client` is supplied by the caller so a
/// refresh can share one connection pool; `base_url_override` exists for tests.
pub async fn fetch_price(
    client: &reqwest::Client,
    id: i64,
    base_url_override: Option<&str>,
) -> PriceInfo {
    let base = default_base(base_url_override);
    let url = format!(
        "{}/api/appdetails?appids={}&cc=cn&l=schinese",
        base.trim_end_matches('/'),
        id
    );
    let resp = match client
        .get(&url)
        .timeout(Duration::from_secs(12))
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            let mut result = PriceInfo::new(id);
            result.error = e.to_string();
            return result;
        }
    };
    let status = resp.status();
    let body = match resp.bytes().await {
        Ok(b) => b,
        Err(_) => {
            let mut result = PriceInfo::new(id);
            result.error = format!("Steam 商店 HTTP {}", status.as_u16());
            return result;
        }
    };
    if !status.is_success() {
        let mut result = PriceInfo::new(id);
        result.error = format!("Steam 商店 HTTP {}", status.as_u16());
        return result;
    }
    parse_price(id, &body)
}

/// Refresh the given appids and persist the merged cache to `path`.
///
/// At most 500 ids are processed; concurrency is bounded to 8 by a tokio
/// semaphore. Prior publishers / developers / app-type survive an empty result.
pub async fn refresh_prices(
    ids: &[i64],
    current: &HashMap<i64, PriceInfo>,
    path: &Path,
    base_url_override: Option<&str>,
) -> HashMap<i64, PriceInfo> {
    let ids: Vec<i64> = ids.iter().copied().take(MAX_REFRESH).collect();
    let mut out: HashMap<i64, PriceInfo> = current.clone();
    let previous = current.clone();

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(12))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new());
    let sem = Arc::new(Semaphore::new(REFRESH_CONCURRENCY));
    let base = base_url_override.map(|s| s.to_string());

    let mut set: JoinSet<(i64, PriceInfo)> = JoinSet::new();
    for id in ids {
        let client = client.clone();
        let sem = Arc::clone(&sem);
        let base = base.clone();
        set.spawn(async move {
            let _permit = sem.acquire_owned().await.ok();
            let p = fetch_price(&client, id, base.as_deref()).await;
            (id, p)
        });
    }

    while let Some(joined) = set.join_next().await {
        if let Ok((id, mut p)) = joined {
            if let Some(prev) = previous.get(&id) {
                if p.publishers.is_empty() {
                    p.publishers = prev.publishers.clone();
                }
                if p.developers.is_empty() {
                    p.developers = prev.developers.clone();
                }
                if p.app_type.is_empty() {
                    p.app_type = prev.app_type.clone();
                }
            }
            out.insert(id, p);
        }
    }

    let _ = write_json_atomic(path, &out);
    out
}

/// Load the price cache, returning an empty map when the file is missing or
/// malformed (matching the Go behaviour).
pub fn load_prices<P: AsRef<Path>>(path: P) -> HashMap<i64, PriceInfo> {
    match std::fs::read(path.as_ref()) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
        Err(_) => HashMap::new(),
    }
}

/// Cache file location inside the per-user report home.
pub fn price_path(home: &Path) -> PathBuf {
    home.join("prices.json")
}
