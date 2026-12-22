//! SteamCMD-style metadata enrichment (Option 1), inspired by steam-collection-skill.
//!
//! Metadata is cached under `<home>/steamcmd-metadata.json` (a map of appid to
//! [`SteamCmdMeta`]) and popular tag names under `<home>/steam-tags-map.json`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use chrono::{SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tokio::sync::Semaphore;

use crate::shared::write_json_atomic;

const DEFAULT_TAGS_URL: &str = "https://store.steampowered.com/tagdata/populartags/english";
const DEFAULT_STEAMCMD_BASE: &str = "https://api.steamcmd.net";
const MISSING_RETRY_TTL_HOURS: i64 = 24;
const MAX_CONCURRENCY: usize = 6;
const MAX_RETRIES: usize = 3;
const MAX_STORE_TAGS: usize = 14;
const SAVE_EVERY: usize = 25;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SteamCmdMeta {
    pub appid: i64,
    pub name: String,
    pub app_type: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub developers: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub publishers: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub genres: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub store_tags: Vec<String>,
    pub checked_at: String,
    pub missing: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct EnrichReport {
    pub fetched: usize,
    pub cached: usize,
    pub metadata: BTreeMap<i64, SteamCmdMeta>,
}

fn utc_now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn tag_map_path(home: &Path) -> PathBuf {
    home.join("steam-tags-map.json")
}

fn metadata_path(home: &Path) -> PathBuf {
    home.join("steamcmd-metadata.json")
}

fn client() -> Option<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .user_agent("steam-library-organizer/3.0")
        .build()
        .ok()
}

/// Up to three attempts with a short exponential backoff (200ms, 400ms).
async fn fetch_json(http: &reqwest::Client, url: &str) -> Result<Value, String> {
    let mut last_error = "unknown error".to_string();
    for attempt in 0..MAX_RETRIES {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_millis(200u64 * (1u64 << (attempt - 1)))).await;
        }
        match http.get(url).send().await {
            Ok(response) if response.status().is_success() => match response.json::<Value>().await {
                Ok(value) => return Ok(value),
                Err(e) => last_error = e.to_string(),
            },
            Ok(response) => last_error = format!("HTTP {}", response.status()),
            Err(e) => last_error = e.to_string(),
        }
    }
    Err(last_error)
}

/// Loads the cached tag-ID map, or fetches the popular-tags endpoint and
/// caches it. Network failures simply yield an empty map.
pub async fn load_tag_map(home: &Path, tags_url_override: Option<&str>) -> HashMap<String, String> {
    let path = tag_map_path(home);
    if let Ok(bytes) = fs::read(&path) {
        if let Ok(map) = serde_json::from_slice::<HashMap<String, String>>(&bytes) {
            if !map.is_empty() {
                return map;
            }
        }
    }

    let url = tags_url_override
        .filter(|u| !u.trim().is_empty())
        .unwrap_or(DEFAULT_TAGS_URL);
    let Some(http) = client() else {
        return HashMap::new();
    };
    let Ok(value) = fetch_json(&http, url).await else {
        return HashMap::new();
    };

    let mut map = HashMap::new();
    if let Some(tags) = value.get("tags").and_then(Value::as_array) {
        for tag in tags {
            let id = tag
                .get("tagid")
                .or_else(|| tag.get("id"))
                .map(|v| match v {
                    Value::Number(n) => n.to_string(),
                    Value::String(s) => s.trim().to_string(),
                    _ => String::new(),
                })
                .unwrap_or_default();
            let name = tag
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            if !id.is_empty() && !name.is_empty() {
                map.insert(id, name);
            }
        }
    }
    // Also accept a plain { "id": "name" } payload.
    if map.is_empty() {
        if let Some(obj) = value.as_object() {
            for (id, name) in obj {
                if let Some(name) = name.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    map.insert(id.clone(), name.to_string());
                }
            }
        }
    }
    if !map.is_empty() {
        let _ = write_json_atomic(&path, &map);
    }
    map
}

/// Reads the metadata cache. Both the bare appid map written by this module
/// and an `EnrichReport`-style `{ "metadata": ... }` wrapper are accepted.
fn load_metadata_cache(path: &Path) -> BTreeMap<i64, SteamCmdMeta> {
    let Ok(bytes) = fs::read(path) else {
        return BTreeMap::new();
    };
    if let Ok(map) = serde_json::from_slice::<BTreeMap<i64, SteamCmdMeta>>(&bytes) {
        return map;
    }
    let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
        return BTreeMap::new();
    };
    let entries = value
        .get("metadata")
        .and_then(Value::as_object)
        .map(|obj| obj.iter().collect::<Vec<_>>())
        .unwrap_or_else(|| value.as_object().map(|obj| obj.iter().collect()).unwrap_or_default());
    let mut out = BTreeMap::new();
    for (key, entry) in entries {
        if let Ok(appid) = key.parse::<i64>() {
            if let Ok(meta) = serde_json::from_value::<SteamCmdMeta>(entry.clone()) {
                out.insert(appid, meta);
            }
        }
    }
    out
}

fn pick<'a>(obj: &'a Map<String, Value>, names: &[&str]) -> Option<&'a Value> {
    for name in names {
        if let Some(value) = obj.get(*name) {
            return Some(value);
        }
    }
    obj.iter()
        .find(|(key, _)| names.iter().any(|n| key.eq_ignore_ascii_case(n)))
        .map(|(_, value)| value)
}

/// developer/publisher/genre may arrive as a string, an array of strings, or
/// Steam's array of { id, description } objects.
fn names_from(value: Option<&Value>) -> Vec<String> {
    let mut out = Vec::new();
    let mut push = |name: &str| {
        let name = name.trim();
        if !name.is_empty() && !out.iter().any(|n| n == name) {
            out.push(name.to_string());
        }
    };
    match value {
        Some(Value::String(s)) => push(s),
        Some(Value::Array(items)) => {
            for item in items {
                match item {
                    Value::String(s) => push(s),
                    Value::Object(obj) => {
                        if let Some(name) = pick(obj, &["name", "description"]).and_then(Value::as_str) {
                            push(name);
                        }
                    }
                    _ => {}
                }
            }
        }
        Some(Value::Object(obj)) => {
            for entry in obj.values() {
                if let Some(name) = entry.as_str() {
                    push(name);
                }
            }
        }
        _ => {}
    }
    out
}

fn tag_ids_from(value: Option<&Value>) -> Vec<String> {
    let mut out = Vec::new();
    match value {
        Some(Value::Number(n)) => out.push(n.to_string()),
        Some(Value::String(s)) => {
            for part in s.split(',') {
                let part = part.trim();
                if !part.is_empty() {
                    out.push(part.to_string());
                }
            }
        }
        Some(Value::Array(items)) => {
            for item in items {
                match item {
                    Value::Number(n) => out.push(n.to_string()),
                    Value::String(s) => {
                        let s = s.trim();
                        if !s.is_empty() {
                            out.push(s.to_string());
                        }
                    }
                    Value::Object(obj) => {
                        if let Some(id) = pick(obj, &["tagid", "id"]) {
                            match id {
                                Value::Number(n) => out.push(n.to_string()),
                                Value::String(s) => out.push(s.trim().to_string()),
                                _ => {}
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        Some(Value::Object(obj)) => out.extend(obj.keys().cloned()),
        _ => {}
    }
    out
}

fn parse_meta(appid: i64, value: &Value, tag_map: &HashMap<String, String>) -> SteamCmdMeta {
    // Some services wrap the payload in a `data` object.
    let root = if value.get("name").is_some() || value.get("appid").is_some() {
        value
    } else {
        value.get("data").filter(|v| v.is_object()).unwrap_or(value)
    };
    let name = pick(root.as_object().unwrap_or(&Map::new()), &["name", "app_name"])
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let app_type = pick(root.as_object().unwrap_or(&Map::new()), &["type", "app_type"])
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    let developers = names_from(pick(
        root.as_object().unwrap_or(&Map::new()),
        &["developers", "developer"],
    ));
    let publishers = names_from(pick(
        root.as_object().unwrap_or(&Map::new()),
        &["publishers", "publisher"],
    ));
    let genres = names_from(pick(
        root.as_object().unwrap_or(&Map::new()),
        &["genres", "genre"],
    ));
    let store_tags = {
        let ids = tag_ids_from(pick(
            root.as_object().unwrap_or(&Map::new()),
            &["store_tags", "tags", "categories"],
        ));
        let mut tags = Vec::new();
        for id in ids.into_iter().take(MAX_STORE_TAGS) {
            let label = tag_map.get(&id).cloned().unwrap_or(id);
            if !tags.contains(&label) {
                tags.push(label);
            }
        }
        tags
    };
    let empty_map = Map::new();
    let obj = root.as_object().unwrap_or(&empty_map);
    let missing = pick(obj, &["missing"])
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || pick(obj, &["success"]).and_then(Value::as_i64) == Some(0)
        || pick(obj, &["error"])
            .and_then(Value::as_str)
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false)
        || (name.is_empty()
            && app_type.is_empty()
            && developers.is_empty()
            && publishers.is_empty()
            && genres.is_empty()
            && store_tags.is_empty());

    SteamCmdMeta {
        appid,
        name,
        app_type,
        developers,
        publishers,
        genres,
        store_tags,
        checked_at: utc_now(),
        missing,
    }
}

fn missing_meta(appid: i64) -> SteamCmdMeta {
    SteamCmdMeta {
        appid,
        checked_at: utc_now(),
        missing: true,
        ..Default::default()
    }
}

fn is_stale_missing(meta: &SteamCmdMeta) -> bool {
    if !meta.missing {
        return false;
    }
    let Ok(checked) = chrono::DateTime::parse_from_rfc3339(&meta.checked_at) else {
        return true;
    };
    Utc::now().signed_duration_since(checked.with_timezone(&Utc))
        >= chrono::Duration::hours(MISSING_RETRY_TTL_HOURS)
}

/// Fetches metadata for the appids not already cached. At most six requests
/// are in flight; the cache is written every 25 fetched items and at the end.
pub async fn enrich_metadata(
    home: &Path,
    appids: &[i64],
    steamcmd_base_override: Option<&str>,
    tags_url_override: Option<&str>,
) -> EnrichReport {
    let path = metadata_path(home);
    let mut metadata = load_metadata_cache(&path);
    let tag_map = Arc::new(load_tag_map(home, tags_url_override).await);

    let mut report = EnrichReport {
        fetched: 0,
        cached: 0,
        metadata: BTreeMap::new(),
    };
    let mut seen = HashSet::new();
    let mut missing = Vec::new();
    for &appid in appids {
        if !seen.insert(appid) {
            continue;
        }
        match metadata.get(&appid) {
            Some(meta) if !is_stale_missing(meta) => {
                report.cached += 1;
                report.metadata.insert(appid, meta.clone());
            }
            _ => missing.push(appid),
        }
    }

    let base = match steamcmd_base_override {
        Some(base) if !base.trim().is_empty() => base.trim().trim_end_matches('/').to_string(),
        _ => std::env::var("STEAMCMD_META_BASE")
            .unwrap_or_else(|_| DEFAULT_STEAMCMD_BASE.to_string())
            .trim_end_matches('/')
            .to_string(),
    };

    let Some(http) = client() else {
        for appid in missing {
            let meta = missing_meta(appid);
            report.metadata.insert(appid, meta);
            report.fetched += 1;
        }
        return report;
    };

    let semaphore = Arc::new(Semaphore::new(MAX_CONCURRENCY));
    let mut tasks = tokio::task::JoinSet::new();
    for appid in missing {
        let http = http.clone();
        let semaphore = semaphore.clone();
        let tag_map = tag_map.clone();
        let url = format!("{base}/v1/info/{appid}");
        tasks.spawn(async move {
            let _permit = semaphore.acquire_owned().await.map_err(|e| e.to_string())?;
            match fetch_json(&http, &url).await {
                Ok(value) => Ok::<(SteamCmdMeta, bool), String>((parse_meta(appid, &value, &tag_map), true)),
                Err(_) => Ok((missing_meta(appid), false)),
            }
        });
    }

    while let Some(result) = tasks.join_next().await {
        let Ok(Ok((meta, persist))) = result else {
            continue;
        };
        report.fetched += 1;
        if persist {
            metadata.insert(meta.appid, meta.clone());
        }
        report.metadata.insert(meta.appid, meta);
        if persist && report.fetched.is_multiple_of(SAVE_EVERY) {
            let _ = write_json_atomic(&path, &metadata);
        }
    }
    let _ = write_json_atomic(&path, &metadata);
    report
}
