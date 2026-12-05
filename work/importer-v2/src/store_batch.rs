//! Batched CN store lookup used by the free-license removal gate.
//!
//! The per-app `appdetails` endpoint rate-limits aggressively (HTTP 403 for the
//! whole host after a few hundred requests), which made batch removal unusable.
//! `IStoreBrowseService/GetItems` returns the same facts for 50 appids per
//! request and is not affected by that limit. Field semantics mirror the old
//! `appdetails` mapping:
//!
//! * `success != 1`         -> 中国区商店无公开报价或已下架
//! * `is_free`              -> free
//! * `best_purchase_option` -> final / original CNY (the app's own price)
//! * `type`                 -> app type, only `0` counts as a "game"

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::prices::PriceInfo;
use crate::shared::version;

/// Apps per GetItems request.
pub const STORE_BATCH_SIZE: usize = 50;

/// Official CN batch endpoint; overridable for tests.
pub const STORE_ITEMS_URL: &str = "https://api.steampowered.com/IStoreBrowseService/GetItems/v1/";

const CHUNK_DELAY_MS: u64 = 250;
const REQUEST_TIMEOUT_SECS: u64 = 30;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct StorePurchaseOption {
    pub final_price_in_cents: String,
    pub original_price_in_cents: String,
    pub discount_pct: i64,
    pub package_group: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct StoreNamed {
    pub name: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct StoreBasicInfo {
    pub publishers: Vec<StoreNamed>,
    pub developers: Vec<StoreNamed>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct StoreItem {
    pub appid: i64,
    pub id: i64,
    pub success: i64,
    pub visible: bool,
    pub name: String,
    #[serde(rename = "type")]
    pub app_type: Option<i64>,
    pub is_free: bool,
    pub best_purchase_option: Option<StorePurchaseOption>,
    pub basic_info: StoreBasicInfo,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct StoreBatchResponse {
    response: StoreBatchItems,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct StoreBatchItems {
    store_items: Vec<StoreItem>,
}

/// Map a store `type` id to the app-type string used by `PriceInfo`.
pub fn store_app_type(t: Option<i64>) -> String {
    match t {
        None => "unknown".to_string(),
        Some(0) => "game".to_string(),
        Some(other) => format!("type_{other}"),
    }
}

/// Convert an integer-cents string to CNY. Empty or non-positive input is 0.
pub fn cents_to_cny(raw: &str) -> f64 {
    if raw.is_empty() {
        return 0.0;
    }
    match raw.parse::<f64>() {
        Ok(n) if n > 0.0 => n / 100.0,
        _ => 0.0,
    }
}

/// Convert one batch item into the same `PriceInfo` shape the per-app endpoint
/// produced, so `removal_reason` needs no changes.
pub fn price_from_store_item(it: &StoreItem) -> PriceInfo {
    let id = if it.appid != 0 { it.appid } else { it.id };
    let mut p = PriceInfo::new(id);
    p.name = it.name.clone();
    if it.success != 1 {
        p.error = "中国区商店无公开报价或已下架".to_string();
        return p;
    }
    p.available = true;
    p.free = it.is_free;
    p.app_type = store_app_type(it.app_type);
    p.publishers = it
        .basic_info
        .publishers
        .iter()
        .map(|v| v.name.clone())
        .collect();
    p.developers = it
        .basic_info
        .developers
        .iter()
        .map(|v| v.name.clone())
        .collect();
    if let Some(opt) = &it.best_purchase_option {
        p.currency = "CNY".to_string();
        p.final_cny = cents_to_cny(&opt.final_price_in_cents);
        p.original_cny = cents_to_cny(&opt.original_price_in_cents);
        p.discount_percent = opt.discount_pct;
    }
    p
}

/// Build the `input_json` request body for one batch.
pub fn store_batch_payload(ids: &[i64]) -> Value {
    let entries: Vec<Value> = ids.iter().map(|&id| json!({ "appid": id })).collect();
    json!({
        "ids": entries,
        "context": { "language": "schinese", "country_code": "CN", "steam_realm": 1 },
        "data_request": {
            "include_basic_info": true,
            "include_all_purchase_options": true
        }
    })
}

/// Ask the public store for CN availability, one request per 50 appids with a
/// 250 ms pause between chunks. Any transport failure is returned as an error so
/// callers can mark every item as unverified instead of guessing.
pub async fn fetch_store_batch(
    ids: &[i64],
    url_override: Option<&str>,
) -> Result<HashMap<i64, PriceInfo>, String> {
    let mut out: HashMap<i64, PriceInfo> = HashMap::new();
    if ids.is_empty() {
        return Ok(out);
    }
    let base = url_override.filter(|s| !s.is_empty()).unwrap_or(STORE_ITEMS_URL);
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(REQUEST_TIMEOUT_SECS))
        .build()
        .map_err(|e| e.to_string())?;
    let user_agent = format!("SteamCollectionImporter/{}", version());
    let total = ids.len();
    let mut start = 0;
    while start < total {
        let end = (start + STORE_BATCH_SIZE).min(total);
        let payload = store_batch_payload(&ids[start..end]);
        let raw = serde_json::to_string(&payload).map_err(|e| e.to_string())?;
        let encoded: String = url::form_urlencoded::byte_serialize(raw.as_bytes()).collect();
        let target = format!("{base}?input_json={encoded}");

        let resp = client
            .get(&target)
            .header("User-Agent", user_agent.clone())
            .send()
            .await
            .map_err(|e| e.to_string())?;
        let status = resp.status();
        let body = resp.bytes().await.map_err(|e| e.to_string())?;
        if !status.is_success() {
            return Err(format!("Steam 批量商店接口 HTTP {}", status.as_u16()));
        }
        let parsed: StoreBatchResponse = serde_json::from_slice(&body)
            .map_err(|e| format!("Steam 批量商店接口返回不是 JSON：{e}"))?;
        for it in &parsed.response.store_items {
            let p = price_from_store_item(it);
            out.insert(p.appid, p);
        }

        start = end;
        if start < total {
            tokio::time::sleep(Duration::from_millis(CHUNK_DELAY_MS)).await;
        }
    }
    Ok(out)
}

/// Prefetch CN store data for the given appids and return the per-app lookup the
/// removal gate expects. Apps absent from the response (or when the batch call
/// failed) are reported as unverified, so the gate skips them.
pub async fn store_fetcher_for(
    ids: &[i64],
    url_override: Option<&str>,
) -> Arc<dyn Fn(i64) -> PriceInfo + Send + Sync> {
    let (cache, note) = match fetch_store_batch(ids, url_override).await {
        Ok(map) => (map, None),
        Err(e) => (HashMap::new(), Some(e)),
    };
    let cache = Arc::new(cache);
    let note = Arc::new(note);
    Arc::new(move |id: i64| {
        if let Some(p) = cache.get(&id) {
            return p.clone();
        }
        let mut p = PriceInfo::new(id);
        p.error = match note.as_ref() {
            Some(e) => format!("国区批量资料获取失败：{e}"),
            None => "中国区商店无公开报价或已下架".to_string(),
        };
        p
    })
}
