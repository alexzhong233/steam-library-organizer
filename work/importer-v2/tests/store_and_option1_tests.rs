//! Port of the Go removal / store-batch / account / transport / GUI tests, plus
//! Option 1 (SteamCMD metadata + AI suggestions) coverage. Everything here is
//! simulation-only: local mock servers, temporary homes and a fake evaluator.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use chrono::DateTime;
use serde_json::{json, Value};
use steam_collection_importer::accounts::account_from_login_users;
use steam_collection_importer::ai::{
    build_system_prompt, checkpoint_path, clear_checkpoint, load_checkpoint, normalize_ai_base,
    parse_ai_suggestions, save_checkpoint, AiCheckpoint, AiSuggestion,
};
use steam_collection_importer::engine::Engine;
use steam_collection_importer::export::load_configured_manifest;
use steam_collection_importer::gui;
use steam_collection_importer::history::list_history;
use steam_collection_importer::model::{App, Game, Manifest, Snapshot};
use steam_collection_importer::platform::tool_directory;
use steam_collection_importer::prices::{now_rfc3339, PriceInfo};
use steam_collection_importer::removal::{
    check_removal, remove_selected, removal_reason, NativeLicense, RemovalJournal,
};
use steam_collection_importer::shared::{build_gui_html, normalize_cdp_port};
use steam_collection_importer::steamcmd::{self, SteamCmdMeta};
use steam_collection_importer::store_batch::{
    fetch_store_batch, price_from_store_item, store_batch_payload, store_fetcher_for, StoreItem,
    StorePurchaseOption, STORE_BATCH_SIZE,
};
use steam_collection_importer::transport::{connect, CdpClient, Evaluator};
use steam_collection_importer::ui_settings::{
    load_ui_settings, merge_ui_settings, ui_settings_path, UiSettingsPatch,
};
use tempfile::tempdir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener as TokioTcpListener;
use tokio::task::JoinHandle;
use tower::ServiceExt;
use tungstenite::{accept, Message};

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

fn free_price(appid: i64) -> PriceInfo {
    PriceInfo {
        appid,
        available: true,
        free: true,
        app_type: "game".to_string(),
        ..Default::default()
    }
}

fn apps(ids: &[i64]) -> Vec<App> {
    ids.iter()
        .map(|&appid| App {
            appid,
            name: format!("Free Game {appid}"),
            ..Default::default()
        })
        .collect()
}

#[derive(Default)]
struct MockState {
    snapshot: Snapshot,
    removed: Vec<i64>,
    fail_appid: Option<i64>,
}

struct MockEval {
    state: Mutex<MockState>,
}

impl MockEval {
    fn new(owned: Vec<App>) -> Self {
        Self {
            state: Mutex::new(MockState {
                snapshot: Snapshot {
                    schema: 1,
                    account: "123".to_string(),
                    apps: owned,
                    ..Default::default()
                },
                ..Default::default()
            }),
        }
    }

    fn removed(&self) -> Vec<i64> {
        self.state.lock().unwrap().removed.clone()
    }
}

impl Evaluator for MockEval {
    fn eval(&self, arg: Value) -> Result<Value, String> {
        let op = arg.get("op").and_then(Value::as_str).unwrap_or("");
        match op {
            "snapshot" => Ok(serde_json::to_value(
                self.state.lock().unwrap().snapshot.clone(),
            )
            .unwrap()),
            "removal-check" => {
                let ids: Vec<i64> = arg
                    .get("appids")
                    .and_then(Value::as_array)
                    .unwrap()
                    .iter()
                    .map(|v| v.as_i64().unwrap())
                    .collect();
                let items: Vec<NativeLicense> = ids
                    .into_iter()
                    .map(|appid| NativeLicense {
                        appid,
                        free_removable: true,
                        subscribed: true,
                        ..Default::default()
                    })
                    .collect();
                Ok(json!({ "items": items }))
            }
            "remove-free-app" => {
                let appid = arg.get("appid").and_then(Value::as_i64).unwrap();
                let mut state = self.state.lock().unwrap();
                state.removed.push(appid);
                if state.fail_appid == Some(appid) {
                    return Err("lost reply".to_string());
                }
                Ok(json!({ "appid": appid, "removed": true, "result": 1 }))
            }
            other => Err(format!("unexpected bridge op: {other}")),
        }
    }

    fn close(&self) {}
}

// ---------------------------------------------------------------------------
// 1. Removal & store batch
// ---------------------------------------------------------------------------

#[test]
fn removal_reason_protects_unsafe_cases() {
    let g = Game::default();
    let a = App {
        appid: 1,
        name: "Game".to_string(),
        ..Default::default()
    };
    let p = free_price(1);
    let n = NativeLicense {
        appid: 1,
        free_removable: true,
        subscribed: true,
        ..Default::default()
    };
    assert!(
        removal_reason(&g, &a, &p, &n).is_empty(),
        "baseline must be eligible"
    );

    let blocked = |label: &str, g: &Game, a: &App, p: &PriceInfo, n: &NativeLicense| {
        let reason = removal_reason(g, a, p, n);
        assert!(!reason.is_empty(), "{label} was allowed: {reason}");
    };

    let mut n_paid = n.clone();
    n_paid.free_removable = false;
    blocked("paid", &g, &a, &p, &n_paid);

    let mut a_played = a.clone();
    a_played.last_played = 1;
    blocked("played", &g, &a_played, &p, &n);

    let mut p_restricted = p.clone();
    p_restricted.available = false;
    blocked("restricted", &g, &a, &p_restricted, &n);

    let mut g_protected = g.clone();
    g_protected.protect = true;
    blocked("protected", &g_protected, &a, &p, &n);

    let mut n_master = n.clone();
    n_master.master_appid = 2;
    blocked("master", &g, &a, &p, &n_master);

    let mut a_demo = a.clone();
    a_demo.name = "大作 性能测试工具".to_string();
    blocked("demo", &g, &a_demo, &p, &n);

    blocked("unknown native", &g, &a, &p, &NativeLicense::default());

    let mut p_discount = p.clone();
    p_discount.original_cny = 50.0;
    blocked("temporary discount", &g, &a, &p_discount, &n);
}

#[test]
fn check_removal_bounds_order_and_expiry_start() {
    let dir = tempdir().unwrap();
    let mock = Arc::new(MockEval::new(apps(&[1, 2, 3])));
    let engine = Engine {
        eval: Some(mock.clone()),
        home: dir.path().to_string_lossy().into_owned(),
        account_reader: Some(Arc::new(|| Ok("123".to_string()))),
        ..Default::default()
    };
    let m = Manifest::default();
    let fetch = |id: i64| free_price(id);

    assert!(check_removal(&engine, &[], &m, &fetch).is_err());
    let too_many: Vec<i64> = (1..=51).collect();
    assert!(check_removal(&engine, &too_many, &m, &fetch).is_err());

    let last_fetch: Mutex<Option<String>> = Mutex::new(None);
    let timed_fetch = |id: i64| {
        thread::sleep(Duration::from_millis(2));
        let price = free_price(id);
        *last_fetch.lock().unwrap() = Some(now_rfc3339());
        price
    };
    // Unsorted, duplicated input: norm_ids sorts/dedups before the checks.
    let plan = check_removal(&engine, &[3, 1, 2, 2], &m, &timed_fetch).unwrap();
    assert_eq!(
        plan.items.iter().map(|i| i.appid).collect::<Vec<_>>(),
        vec![1, 2, 3]
    );
    assert!(plan.items.iter().all(|i| i.eligible));
    assert_eq!(plan.account, "123");

    let last = last_fetch.lock().unwrap().clone().unwrap();
    let created = DateTime::parse_from_rfc3339(&plan.created_at).unwrap();
    let finished = DateTime::parse_from_rfc3339(&last).unwrap();
    assert!(
        created >= finished,
        "expiry clock started before checks finished"
    );

    // 50 is the inclusive upper bound.
    let fifty: Vec<i64> = (1..=50).collect();
    assert!(check_removal(&engine, &fifty, &m, &fetch).is_ok());

    // A stale preview is rejected before any bridge call.
    let mut stale = plan;
    stale.created_at = "2020-01-01T00:00:00+00:00".to_string();
    let err = remove_selected(&engine, &stale, &m, &fetch).unwrap_err();
    assert!(err.contains("过期"), "unexpected error: {err}");
    assert!(mock.removed().is_empty());
}

#[derive(Clone, Copy)]
enum RemoveCase {
    StoreChanged,
    AccountChanged,
    PartialFailure,
    Success,
}

fn run_remove_case(kind: RemoveCase) {
    let dir = tempdir().unwrap();
    let mock = Arc::new(MockEval::new(apps(&[1, 2, 3])));
    let account = Arc::new(Mutex::new("123".to_string()));
    let reader = account.clone();
    let engine = Engine {
        eval: Some(mock.clone()),
        home: dir.path().to_string_lossy().into_owned(),
        account_reader: Some(Arc::new(move || Ok(reader.lock().unwrap().clone()))),
        ..Default::default()
    };
    let changed = AtomicBool::new(false);
    let fetch = |id: i64| {
        let mut price = free_price(id);
        if matches!(kind, RemoveCase::StoreChanged)
            && changed.load(Ordering::SeqCst)
            && id == 2
        {
            price.free = false;
        }
        price
    };
    let m = Manifest::default();
    let plan = check_removal(&engine, &[1, 2, 3], &m, &fetch).unwrap();
    assert!(plan.items.iter().all(|item| item.eligible));

    match kind {
        RemoveCase::StoreChanged => changed.store(true, Ordering::SeqCst),
        RemoveCase::AccountChanged => *account.lock().unwrap() = "456".to_string(),
        RemoveCase::PartialFailure => {
            mock.state.lock().unwrap().fail_appid = Some(2);
        }
        RemoveCase::Success => {}
    }

    let result = remove_selected(&engine, &plan, &m, &fetch);
    match kind {
        RemoveCase::Success => {
            let results = result.unwrap();
            assert_eq!(results.len(), 3);
            assert!(results.iter().all(|r| r.status == "removed"));
            assert_eq!(mock.removed(), vec![1, 2, 3]);
        }
        RemoveCase::StoreChanged | RemoveCase::AccountChanged => {
            assert!(result.is_err(), "changed state was ignored");
            assert!(mock.removed().is_empty(), "mutated after changed state");
        }
        RemoveCase::PartialFailure => {
            assert!(result.is_err(), "uncertain reply was ignored");
            assert_eq!(mock.removed(), vec![1, 2]);
            let files: Vec<PathBuf> = std::fs::read_dir(dir.path().join("removals"))
                .unwrap()
                .filter_map(|entry| entry.ok())
                .map(|entry| entry.path())
                .filter(|path| path.extension().and_then(|s| s.to_str()) == Some("json"))
                .collect();
            assert_eq!(files.len(), 1, "journal missing");
            let saved: RemovalJournal =
                serde_json::from_slice(&std::fs::read(&files[0]).unwrap()).unwrap();
            assert_eq!(saved.results.len(), 2);
            assert_eq!(saved.results[1].status, "failed_or_unknown");
        }
    }
    assert!(
        list_history(dir.path()).unwrap().is_empty(),
        "license removal must not create collection history"
    );
}

#[test]
fn remove_selected_rechecks_and_stops_on_changed_state_or_partial_failure() {
    for kind in [
        RemoveCase::StoreChanged,
        RemoveCase::AccountChanged,
        RemoveCase::PartialFailure,
        RemoveCase::Success,
    ] {
        run_remove_case(kind);
    }
}

#[test]
fn price_from_store_item_cases() {
    let cases: Vec<(&str, StoreItem, bool, f64, &str)> = vec![
        (
            "免费游戏无主报价",
            StoreItem {
                appid: 570,
                success: 1,
                is_free: true,
                app_type: Some(0),
                ..Default::default()
            },
            true,
            0.0,
            "game",
        ),
        (
            "付费游戏有主报价",
            StoreItem {
                appid: 10,
                success: 1,
                app_type: Some(0),
                best_purchase_option: Some(StorePurchaseOption {
                    final_price_in_cents: "3500".to_string(),
                    original_price_in_cents: "3500".to_string(),
                    ..Default::default()
                }),
                ..Default::default()
            },
            false,
            35.0,
            "game",
        ),
        (
            "免费但含可选付费包",
            StoreItem {
                appid: 730,
                success: 1,
                is_free: true,
                app_type: Some(0),
                best_purchase_option: Some(StorePurchaseOption {
                    final_price_in_cents: "10300".to_string(),
                    ..Default::default()
                }),
                ..Default::default()
            },
            true,
            103.0,
            "game",
        ),
        (
            "工具不是主体游戏",
            StoreItem {
                appid: 228980,
                success: 1,
                is_free: true,
                app_type: Some(6),
                ..Default::default()
            },
            true,
            0.0,
            "type_6",
        ),
        (
            "类型缺失按未知处理",
            StoreItem {
                appid: 123,
                success: 1,
                is_free: true,
                ..Default::default()
            },
            true,
            0.0,
            "unknown",
        ),
    ];
    for (name, item, free, final_cny, app_type) in cases {
        let got = price_from_store_item(&item);
        assert_eq!(got.error, "", "{name}: unexpected error");
        assert!(got.available, "{name}: should be available");
        assert_eq!(got.free, free, "{name}");
        assert_eq!(got.final_cny, final_cny, "{name}");
        assert_eq!(got.app_type, app_type, "{name}");
    }

    let missing = price_from_store_item(&StoreItem {
        appid: 456,
        success: 0,
        ..Default::default()
    });
    assert_eq!(missing.error, "中国区商店无公开报价或已下架");
    assert!(!missing.available);
}

/// Minimal HTTP/1.1 server on an ephemeral loopback port. The handler receives
/// the raw request target and returns (status code, JSON body).
struct HttpMock {
    base: String,
    calls: Arc<AtomicUsize>,
    _paths: Arc<Mutex<Vec<String>>>,
    task: JoinHandle<()>,
}

impl HttpMock {
    async fn new<F>(handler: F) -> Self
    where
        F: Fn(&str) -> (u16, String) + Send + Sync + 'static,
    {
        let listener = TokioTcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let calls = Arc::new(AtomicUsize::new(0));
        let paths = Arc::new(Mutex::new(Vec::new()));
        let (c, p) = (calls.clone(), paths.clone());
        let handler = Arc::new(handler);
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let h = handler.clone();
                let c = c.clone();
                let p = p.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    loop {
                        match stream.read(&mut chunk).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                buf.extend_from_slice(&chunk[..n]);
                                if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                                    break;
                                }
                            }
                        }
                    }
                    let head = String::from_utf8_lossy(&buf);
                    let target = head.split_whitespace().nth(1).unwrap_or("/").to_string();
                    c.fetch_add(1, Ordering::SeqCst);
                    p.lock().unwrap().push(target.clone());
                    let (status, body) = h(&target);
                    let reason = if status == 200 { "OK" } else { "Error" };
                    let response = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.flush().await;
                });
            }
        });
        Self {
            base: format!("http://127.0.0.1:{port}"),
            calls,
            _paths: paths,
            task,
        }
    }
}

impl Drop for HttpMock {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn input_json_payload(target: &str) -> Value {
    let url = url::Url::parse(&format!("http://127.0.0.1{target}")).unwrap();
    let raw = url
        .query_pairs()
        .find(|(key, _)| key == "input_json")
        .map(|(_, value)| value.into_owned())
        .unwrap_or_default();
    serde_json::from_str(&raw).unwrap_or(Value::Null)
}

#[tokio::test]
async fn fetch_store_batch_chunks_and_parses() {
    assert_eq!(STORE_BATCH_SIZE, 50);
    let sizes = Arc::new(Mutex::new(Vec::new()));
    let recorded = sizes.clone();
    let mock = HttpMock::new(move |target: &str| {
        let payload = input_json_payload(target);
        let ids = payload.get("ids").and_then(Value::as_array).unwrap();
        recorded.lock().unwrap().push(ids.len());
        assert_eq!(payload["context"]["country_code"].as_str(), Some("CN"));
        let items: Vec<Value> = ids
            .iter()
            .map(|entry| {
                json!({
                    "appid": entry["appid"],
                    "success": 1,
                    "is_free": true,
                    "type": 0,
                    "name": format!("App {}", entry["appid"]),
                })
            })
            .collect();
        (200, json!({ "response": { "store_items": items } }).to_string())
    })
    .await;

    let ids: Vec<i64> = (1..=75).collect();
    let got = fetch_store_batch(&ids, Some(&mock.base)).await.unwrap();
    assert_eq!(mock.calls.load(Ordering::SeqCst), 2);
    assert_eq!(*sizes.lock().unwrap(), vec![50, 25]);
    assert_eq!(got.len(), 75);
    let item = &got[&42];
    assert_eq!(item.appid, 42);
    assert!(item.free);
    assert_eq!(item.app_type, "game");
}

#[tokio::test]
async fn store_fetcher_for_reports_unverified_on_http_403() {
    let mock = HttpMock::new(|_target: &str| (403, "blocked".to_string())).await;
    let fetch = store_fetcher_for(&[10, 20], Some(&mock.base)).await;
    for id in [10, 20, 30] {
        let price = fetch(id);
        assert!(!price.error.is_empty(), "id {id} should be unverified");
        assert!(!price.available, "id {id} should not be available");
    }
    assert!(mock.calls.load(Ordering::SeqCst) >= 1);
}

#[test]
fn store_batch_payload_shape() {
    let payload = store_batch_payload(&[1, 2]);
    let ids = payload["ids"].as_array().unwrap();
    assert_eq!(ids.len(), 2);
    assert_eq!(ids[0]["appid"].as_i64(), Some(1));
    assert_eq!(ids[1]["appid"].as_i64(), Some(2));
    assert_eq!(payload["context"]["country_code"].as_str(), Some("CN"));
    assert_eq!(payload["context"]["language"].as_str(), Some("schinese"));
    assert_eq!(
        payload["data_request"]["include_all_purchase_options"].as_bool(),
        Some(true)
    );
    let raw = serde_json::to_string(&payload).unwrap();
    let encoded: String = url::form_urlencoded::byte_serialize(raw.as_bytes()).collect();
    assert!(url::Url::parse(&format!("https://example/?input_json={encoded}")).is_ok());
}

// ---------------------------------------------------------------------------
// 2. Accounts, platform & transport
// ---------------------------------------------------------------------------

#[test]
fn account_from_login_users_all_formats() {
    let cases = [
        (
            "mac-autologin",
            r#""users" { "76561197960278073" { "AutoLogin" "1" "timestamp" "1793265947" } }"#,
            "12345",
            false,
        ),
        (
            "recent",
            r#""Users" { "76561197960265729" { "MostRecent" "1" } "76561197960265730" { "AutoLogin" "1" } }"#,
            "1",
            false,
        ),
        (
            "auto-among-many",
            r#""users" { "76561197960265729" { "AutoLogin" "1" } "76561197960265730" { "timestamp" "9999999999" } }"#,
            "1",
            false,
        ),
        (
            "sole-user",
            r#""users" { "76561197960265729" { "PersonaName" "Name" } }"#,
            "1",
            false,
        ),
        (
            "ambiguous",
            r#""users" { "76561197960265729" {} "76561197960265730" {} }"#,
            "",
            true,
        ),
        (
            "two-auto",
            r#""users" { "76561197960265729" {"AutoLogin" "1"} "76561197960265730" {"AutoLogin" "1"} }"#,
            "",
            true,
        ),
        (
            "invalid-id",
            r#""users" { "123" {"AutoLogin" "1"} }"#,
            "",
            true,
        ),
        (
            "unclosed",
            r#""users" { "76561197960265729" {"AutoLogin" "1"}"#,
            "",
            true,
        ),
        (
            "duplicate",
            r#""users" { "76561197960265729" {"AutoLogin" "1" "autologin" "0"} }"#,
            "",
            true,
        ),
    ];
    for (name, data, want, fail) in cases {
        let got = account_from_login_users(data);
        if fail {
            assert!(got.is_err(), "{name}: expected an error, got {got:?}");
        } else {
            assert_eq!(got.unwrap(), want, "{name}");
        }
    }
}

#[test]
fn tool_directory_and_empty_startup_manifest() {
    for (exe, want) in [
        (
            "portable/SteamCollectionImporter.exe",
            Path::new("portable"),
        ),
        (
            "portable/SteamCollectionImporter.app/Contents/MacOS/SteamCollectionImporter",
            Path::new("portable"),
        ),
        ("portable/SteamCollectionImporter", Path::new("portable")),
    ] {
        assert_eq!(tool_directory(Path::new(exe)).as_path(), want, "{exe}");
    }
    let (manifest, source) = load_configured_manifest("").unwrap();
    assert!(manifest.games.is_empty(), "startup must not load a personal list");
    assert_eq!(source, "Steam 当前收藏");
}

/// Feeds back the request bytes already consumed to route the connection, so
/// tungstenite can still perform the websocket handshake on the same stream.
struct ReplayStream {
    pending: Vec<u8>,
    inner: TcpStream,
}

impl Read for ReplayStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if !self.pending.is_empty() {
            let n = buf.len().min(self.pending.len());
            buf[..n].copy_from_slice(&self.pending[..n]);
            self.pending.drain(..n);
            return Ok(n);
        }
        self.inner.read(buf)
    }
}

impl Write for ReplayStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.inner.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

struct CdpMock {
    port: u16,
    calls: Arc<AtomicUsize>,
    bad_protocol: Arc<AtomicUsize>,
    done: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl CdpMock {
    fn new<T>(targets: T) -> Self
    where
        T: Fn(u16) -> String + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let targets = Arc::new(targets);
        let calls = Arc::new(AtomicUsize::new(0));
        let bad = Arc::new(AtomicUsize::new(0));
        let done = Arc::new(AtomicBool::new(false));
        let (c, b, d) = (calls.clone(), bad.clone(), done.clone());
        let handle = thread::spawn(move || {
            for connection in listener.incoming() {
                if d.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(mut stream) = connection else {
                    continue;
                };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                let mut head = Vec::new();
                let mut one = [0u8; 1];
                loop {
                    match stream.read(&mut one) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            head.push(one[0]);
                            if head.ends_with(b"\r\n\r\n") {
                                break;
                            }
                        }
                    }
                }
                let request = String::from_utf8_lossy(&head);
                let target = request.split_whitespace().nth(1).unwrap_or("/").to_string();
                if target.starts_with("/json") {
                    let body = targets(port);
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes());
                    let _ = stream.flush();
                } else if target.starts_with("/ws") {
                    let replay = ReplayStream {
                        pending: head,
                        inner: stream,
                    };
                    let Ok(mut ws) = accept(replay) else {
                        continue;
                    };
                    loop {
                        match ws.read() {
                            Ok(Message::Text(text)) => {
                                let Ok(query) = serde_json::from_str::<Value>(text.as_str())
                                else {
                                    break;
                                };
                                if query.get("method").and_then(Value::as_str)
                                    != Some("Runtime.evaluate")
                                    || query.pointer("/params/awaitPromise").and_then(Value::as_bool)
                                        != Some(true)
                                {
                                    b.fetch_add(1, Ordering::SeqCst);
                                }
                                c.fetch_add(1, Ordering::SeqCst);
                                let id = query.get("id").cloned().unwrap_or(json!(0));
                                let reply = json!({
                                    "id": id,
                                    "result": { "result": { "value": { "ok": true, "value": { "n": id } } } },
                                });
                                if ws.send(Message::text(reply.to_string())).is_err() {
                                    break;
                                }
                            }
                            Ok(Message::Close(_)) | Err(_) => break,
                            _ => {}
                        }
                    }
                    let _ = ws.close(None);
                } else {
                    let _ = stream.write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                }
            }
        });
        Self {
            port,
            calls,
            bad_protocol: bad,
            done,
            handle: Some(handle),
        }
    }
}

impl Drop for CdpMock {
    fn drop(&mut self) {
        self.done.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[test]
fn cdp_client_serial_eval_and_non_steam_target_rejection() {
    let good = CdpMock::new(|port| {
        format!(
            r#"[{{"title":"SharedJSContext","url":"https://steamloopback.host/routes/library","webSocketDebuggerUrl":"ws://127.0.0.1:{port}/ws"}}]"#
        )
    });
    let client: CdpClient = connect(good.port).unwrap();
    let shared = Arc::new(client);
    let mut workers = Vec::new();
    for _ in 0..3 {
        let c = shared.clone();
        workers.push(thread::spawn(move || {
            let out: Value = c.eval(json!({ "op": "snapshot" })).unwrap();
            out.get("n").and_then(Value::as_i64).unwrap_or(0)
        }));
    }
    let mut seen = Vec::new();
    for worker in workers {
        seen.push(worker.join().unwrap());
    }
    assert_eq!(good.calls.load(Ordering::SeqCst), 3);
    assert_eq!(good.bad_protocol.load(Ordering::SeqCst), 0);
    assert!(seen.iter().all(|&n| n > 0), "bad eval results: {seen:?}");
    shared.close();

    let wrong_page = CdpMock::new(|port| {
        format!(
            r#"[{{"title":"SharedJSContext","url":"https://example.com/routes/library","webSocketDebuggerUrl":"ws://127.0.0.1:{port}/ws"}}]"#
        )
    });
    assert!(connect(wrong_page.port).is_err(), "non-Steam target accepted");

    let wrong_ws = CdpMock::new(|port| {
        format!(
            r#"[{{"title":"SharedJSContext","url":"https://steamloopback.host/routes/library","webSocketDebuggerUrl":"ws://example.com:{port}/ws"}}]"#
        )
    });
    assert!(connect(wrong_ws.port).is_err(), "remote websocket accepted");
}

// ---------------------------------------------------------------------------
// 3. UI settings, GUI guard & web
// ---------------------------------------------------------------------------

#[test]
fn ui_settings_roundtrip_unknown_theme_and_broken_file() {
    let dir = tempdir().unwrap();
    let home = dir.path();
    assert_eq!(load_ui_settings(home).theme, "dark");

    let light = "light".to_string();
    let got = merge_ui_settings(
        home,
        UiSettingsPatch {
            theme: Some(light.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(got.theme, "light");

    let url = "https://api.example.com/v1".to_string();
    let got = merge_ui_settings(
        home,
        UiSettingsPatch {
            ai_url: Some(url.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(got.theme, "light", "partial update lost the theme");
    assert_eq!(got.ai_url, url);

    let key = "sk-test-123456".to_string();
    merge_ui_settings(
        home,
        UiSettingsPatch {
            api_key: Some(key.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    let got = merge_ui_settings(
        home,
        UiSettingsPatch {
            theme: Some(light),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(got.api_key, key, "changing theme lost the API key");

    let reloaded = load_ui_settings(home);
    assert_eq!(reloaded.theme, "light");
    assert_eq!(reloaded.ai_url, url);
    assert_eq!(reloaded.api_key, key);

    let weird = "rainbow".to_string();
    let got = merge_ui_settings(
        home,
        UiSettingsPatch {
            theme: Some(weird),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(got.theme, "dark", "unknown theme should fall back");

    std::fs::write(ui_settings_path(home), "{not json").unwrap();
    assert_eq!(load_ui_settings(home).theme, "dark", "broken file recovery");
}

#[test]
fn gui_html_keeps_interaction_hooks_and_cdp_port_fallback() {
    let page = build_gui_html(false);
    for hook in [
        "id=\"themeToggle\"",
        "id=\"aiPanel\"",
        "id=\"selectAll\"",
        "toggleAI()",
        "applyTargetTo(",
        "dataTransfer",
        "data-theme='light'",
        "id=\"aiScope\"",
        "id=\"aiEnrich\"",
        "id=\"applyDialog\"",
        "id=\"removalDialog\"",
    ] {
        assert!(page.contains(hook), "page is missing {hook}");
    }
    assert!(page.contains("src=\"/logo.png\""));
    assert!(page.contains("rel=\"icon\""));
    assert!(steam_collection_importer::shared::REVIEW_HTML.contains("review-ready"));
    assert!(steam_collection_importer::shared::REVIEW_HTML.contains("src=\"/logo.png\""));
    assert!(steam_collection_importer::shared::REVIEW_HTML.contains("rel=\"icon\""));
    assert_eq!(normalize_cdp_port(0), 8080);
    assert_eq!(normalize_cdp_port(9333), 9333);
}

#[test]
fn gui_self_test_is_synthetic_and_safe() {
    assert!(gui::run_self_test().is_ok());
}

#[tokio::test]
async fn gui_guard_method_whitelist() {
    let dir = tempdir().unwrap();
    let state = gui::prepare_state(
        Manifest::default(),
        "test-manifest".to_string(),
        String::new(),
        8080,
        dir.path().to_path_buf(),
    )
    .unwrap();
    let router = gui::build_router(state, false);

    let cases = [
        ("GET", "/api/state", StatusCode::OK),
        ("GET", "/api/history", StatusCode::OK),
        ("GET", "/api/ui-settings", StatusCode::OK),
        ("GET", "/api/ai/checkpoint", StatusCode::OK),
        ("POST", "/api/ui-settings", StatusCode::OK),
        ("POST", "/api/config", StatusCode::OK),
        ("GET", "/api/config", StatusCode::METHOD_NOT_ALLOWED),
        ("GET", "/api/apply", StatusCode::METHOD_NOT_ALLOWED),
    ];
    for (method, path, want) in cases {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header("host", "127.0.0.1:1234")
            .header("origin", "http://127.0.0.1:1234")
            .body(Body::from("{}"))
            .unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), want, "{method} {path}");
    }

    let evil = Request::builder()
        .method("POST")
        .uri("/api/apply")
        .header("host", "127.0.0.1:1234")
        .header("origin", "http://evil.local")
        .body(Body::from("{}"))
        .unwrap();
    let response = router.oneshot(evil).await.unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn logo_and_favicon_routes_serve_embedded_assets() {
    let dir = tempdir().unwrap();
    let state = gui::prepare_state(
        Manifest::default(),
        "test-manifest".to_string(),
        String::new(),
        8080,
        dir.path().to_path_buf(),
    )
    .unwrap();
    let router = gui::build_router(state, false);

    let png_req = Request::builder()
        .method("GET")
        .uri("/logo.png")
        .header("host", "127.0.0.1:8080")
        .body(Body::empty())
        .unwrap();
    let png_resp = router.clone().oneshot(png_req).await.unwrap();
    assert_eq!(png_resp.status(), StatusCode::OK);
    assert_eq!(
        png_resp
            .headers()
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("image/png")
    );
    let png_bytes = axum::body::to_bytes(png_resp.into_body(), usize::MAX)
        .await
        .unwrap();
    assert!(png_bytes.starts_with(b"\x89PNG\r\n\x1a\n"));

    let ico_req = Request::builder()
        .method("GET")
        .uri("/favicon.ico")
        .header("host", "127.0.0.1:8080")
        .body(Body::empty())
        .unwrap();
    let ico_resp = router.oneshot(ico_req).await.unwrap();
    assert_eq!(ico_resp.status(), StatusCode::OK);
    assert_eq!(
        ico_resp
            .headers()
            .get(axum::http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("image/x-icon")
    );
    let ico_bytes = axum::body::to_bytes(ico_resp.into_body(), usize::MAX)
        .await
        .unwrap();
    assert!(ico_bytes.starts_with(&[0x00, 0x00, 0x01, 0x00]));
}

// ---------------------------------------------------------------------------
// 4. Option 1: SteamCMD metadata & AI
// ---------------------------------------------------------------------------

#[tokio::test]
async fn steamcmd_load_tag_map_caches_to_home() {
    let dir = tempdir().unwrap();
    let home = dir.path();
    let calls = Arc::new(AtomicUsize::new(0));
    let recorded = calls.clone();
    let mock = HttpMock::new(move |target: &str| {
        recorded.fetch_add(1, Ordering::SeqCst);
        if target.starts_with("/tags") {
            (
                200,
                json!({ "tags": [
                    { "tagid": 1, "name": "Action" },
                    { "id": "2", "name": "RPG" },
                    { "tagid": 3, "name": "Strategy" },
                ] })
                .to_string(),
            )
        } else {
            (404, "not found".to_string())
        }
    })
    .await;
    let tags_url = format!("{}/tags", mock.base);

    let map = steamcmd::load_tag_map(home, Some(&tags_url)).await;
    assert_eq!(map.get("1").map(String::as_str), Some("Action"));
    assert_eq!(map.get("2").map(String::as_str), Some("RPG"));
    assert_eq!(map.get("3").map(String::as_str), Some("Strategy"));
    let cached: HashMap<String, String> =
        serde_json::from_str(&std::fs::read_to_string(home.join("steam-tags-map.json")).unwrap())
            .unwrap();
    assert_eq!(cached, map);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    let again = steamcmd::load_tag_map(home, Some("http://127.0.0.1:1/unused")).await;
    assert_eq!(again, map);
    assert_eq!(calls.load(Ordering::SeqCst), 1, "cache did not short-circuit");
}

#[tokio::test]
async fn steamcmd_enrich_metadata_fetches_uncached_then_uses_cache() {
    let dir = tempdir().unwrap();
    let home = dir.path();
    let info_paths = Arc::new(Mutex::new(Vec::new()));
    let paths = info_paths.clone();
    let mock = HttpMock::new(move |target: &str| {
        if target.starts_with("/tags") {
            return (
                200,
                json!({ "tags": [
                    { "tagid": 1, "name": "Action" },
                    { "tagid": 2, "name": "RPG" },
                    { "id": "3", "name": "Strategy" },
                ] })
                .to_string(),
            );
        }
        if let Some(appid) = target.strip_prefix("/v1/info/") {
            paths.lock().unwrap().push(appid.to_string());
            let body = match appid {
                "100" => json!({
                    "name": "Game A", "type": "game",
                    "developers": "Solo Dev",
                    "publishers": ["Pub One", "Pub Two"],
                    "genres": ["Action", "RPG"],
                    "store_tags": [1, 2],
                }),
                "200" => json!({ "success": 0, "error": "not found" }),
                "300" => json!({
                    "name": "Game C", "type": "game",
                    "developers": [{ "name": "Team X" }],
                    "publishers": [{ "description": "Pub Y" }],
                    "store_tags": ["2", "3"],
                }),
                _ => json!({}),
            };
            return (200, body.to_string());
        }
        (404, "not found".to_string())
    })
    .await;
    let base = mock.base.clone();
    let tags_url = format!("{base}/tags");

    let report = steamcmd::enrich_metadata(
        home,
        &[100, 200, 300, 100],
        Some(&base),
        Some(&tags_url),
    )
    .await;
    assert_eq!(report.fetched, 3, "duplicate appid should not be fetched twice");
    assert_eq!(report.cached, 0);

    let first = &report.metadata[&100];
    assert_eq!(first.name, "Game A");
    assert_eq!(first.app_type, "game");
    assert_eq!(first.developers, vec!["Solo Dev"]);
    assert_eq!(first.publishers, vec!["Pub One", "Pub Two"]);
    assert_eq!(first.store_tags, vec!["Action", "RPG"]);
    assert!(!first.missing);
    assert!(report.metadata[&200].missing, "missing item should be flagged");
    let third = &report.metadata[&300];
    assert_eq!(third.developers, vec!["Team X"]);
    assert_eq!(third.publishers, vec!["Pub Y"]);
    assert_eq!(third.store_tags, vec!["RPG", "Strategy"]);

    let mut requested = info_paths.lock().unwrap().clone();
    requested.sort();
    assert_eq!(requested, vec!["100", "200", "300"]);

    let saved: BTreeMap<i64, SteamCmdMeta> = serde_json::from_str(
        &std::fs::read_to_string(home.join("steamcmd-metadata.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(saved.len(), 3);

    let before = info_paths.lock().unwrap().len();
    let second = steamcmd::enrich_metadata(
        home,
        &[100, 200, 300],
        Some(&base),
        Some(&tags_url),
    )
    .await;
    assert_eq!(second.fetched, 0);
    assert_eq!(second.cached, 3);
    assert_eq!(info_paths.lock().unwrap().len(), before, "cache miss refetched");
}

#[test]
fn ai_normalize_base_and_system_prompt() {
    assert_eq!(
        normalize_ai_base("  https://api.example.com/v1/  "),
        "https://api.example.com/v1"
    );
    assert_eq!(
        normalize_ai_base("http://127.0.0.1:8787"),
        "http://127.0.0.1:8787/v1"
    );
    assert_eq!(
        normalize_ai_base("https://api.example.com/v1/chat/completions"),
        "https://api.example.com/v1/chat/completions"
    );

    let plain = build_system_prompt(false);
    assert!(plain.contains("\"suggestions\""));
    assert!(plain.contains("不要使用动态收藏名称"));
    assert!(plain.contains("不得删除许可证"));
    assert!(plain.contains("Action / Simulation / Indie"));
    assert!(!plain.contains("SteamCMD 元数据"));
    assert!(build_system_prompt(true).contains("SteamCMD 元数据"));
}

fn allowed_appids() -> HashSet<i64> {
    [1, 2, 3].into_iter().collect()
}

#[test]
fn ai_parse_suggestions_from_all_supported_formats() {
    let dynamic = HashSet::new();

    let object = parse_ai_suggestions(
        r#"{"suggestions":[{"appid":1,"target":"收藏A","reason":"原因"}]}"#,
        &allowed_appids(),
        &dynamic,
    )
    .unwrap();
    assert_eq!(object.suggestions.len(), 1);
    assert_eq!(object.suggestions[0].appid, 1);
    assert_eq!(object.suggestions[0].target, "收藏A");
    assert_eq!(object.suggestions[0].reason, "原因");
    assert_eq!(object.sanitized_count, 0);
    assert_eq!(object.skipped_count, 0);

    let array = parse_ai_suggestions(
        r#"[{"appid":2,"target":"收藏B","reason":"r"},{"appid":3,"target":"收藏C","reason":"r"}]"#,
        &allowed_appids(),
        &dynamic,
    )
    .unwrap();
    assert_eq!(array.suggestions.len(), 2);

    let fenced = "先分析：\n```json\n{\"suggestions\":[{\"appid\":1,\"target\":\"收藏A\",\"reason\":\"x\"}]}\n```\n以上。";
    let fenced = parse_ai_suggestions(fenced, &allowed_appids(), &dynamic).unwrap();
    assert_eq!(fenced.suggestions.len(), 1);
    assert_eq!(fenced.suggestions[0].target, "收藏A");

    let prose = r#"建议如下：{"suggestions":[{"appid":2,"target":"收藏B","reason":"y"}]} 请确认。"#;
    let prose = parse_ai_suggestions(prose, &allowed_appids(), &dynamic).unwrap();
    assert_eq!(prose.suggestions.len(), 1);
    assert_eq!(prose.suggestions[0].appid, 2);

    let pipe = parse_ai_suggestions(
        "appid=1 | target= 收藏A | reason= 因为 | 额外",
        &allowed_appids(),
        &dynamic,
    )
    .unwrap();
    assert_eq!(pipe.suggestions.len(), 1);
    assert_eq!(pipe.suggestions[0].appid, 1);
    assert_eq!(pipe.suggestions[0].target, "收藏A");
    assert!(pipe.suggestions[0].reason.contains("因为"));
    assert!(pipe.sanitized_count >= 1);

    let csv = parse_ai_suggestions(
        "appid=2,target=收藏B,reason=理由,补充",
        &allowed_appids(),
        &dynamic,
    )
    .unwrap();
    assert_eq!(csv.suggestions.len(), 1);
    assert_eq!(csv.suggestions[0].target, "收藏B");
    assert_eq!(csv.suggestions[0].reason, "理由, 补充");
    assert!(csv.sanitized_count >= 1);

    let csv_plain =
        parse_ai_suggestions("3,收藏C,因为,还有一点", &allowed_appids(), &dynamic).unwrap();
    assert_eq!(csv_plain.suggestions[0].appid, 3);
    assert_eq!(csv_plain.suggestions[0].target, "收藏C");

    let mut dynamic_names = HashSet::new();
    dynamic_names.insert("动态收藏".to_string());
    let filtered = parse_ai_suggestions(
        r#"{"suggestions":[
            {"appid":1,"target":"动态收藏","reason":"r"},
            {"appid":999,"target":"收藏A","reason":"r"},
            {"appid":2,"target":"收藏B","reason":"r"},
            {"appid":2,"target":"收藏C","reason":"r"}
        ]}"#,
        &allowed_appids(),
        &dynamic_names,
    )
    .unwrap();
    assert_eq!(filtered.suggestions.len(), 1);
    assert_eq!(filtered.suggestions[0].appid, 2);
    assert_eq!(filtered.suggestions[0].target, "收藏B");
    assert_eq!(filtered.skipped_count, 3, "dynamic/unknown/duplicate not skipped");

    assert!(parse_ai_suggestions(
        r#"{"suggestions":[{"appid":999,"target":"收藏A","reason":"r"}]}"#,
        &allowed_appids(),
        &dynamic,
    )
    .is_err());
}

#[test]
fn ai_checkpoint_roundtrip_and_clear() {
    let dir = tempdir().unwrap();
    let home = dir.path();
    assert!(load_checkpoint(home).is_none());

    let checkpoint = AiCheckpoint {
        id: "cp-1".to_string(),
        mode: "manual".to_string(),
        prompt: "把游戏归类".to_string(),
        model: "gpt-test".to_string(),
        total: 2,
        completed_appids: vec![1, 2],
        suggestions: vec![AiSuggestion {
            appid: 1,
            target: "收藏A".to_string(),
            reason: "原因".to_string(),
        }],
        updated_at: String::new(),
    };
    save_checkpoint(home, &checkpoint).unwrap();
    assert!(checkpoint_path(home).is_file());

    let loaded = load_checkpoint(home).unwrap();
    assert_eq!(loaded.id, checkpoint.id);
    assert_eq!(loaded.mode, checkpoint.mode);
    assert_eq!(loaded.prompt, checkpoint.prompt);
    assert_eq!(loaded.model, checkpoint.model);
    assert_eq!(loaded.total, checkpoint.total);
    assert_eq!(loaded.completed_appids, checkpoint.completed_appids);
    assert_eq!(loaded.suggestions, checkpoint.suggestions);
    assert!(!loaded.updated_at.is_empty());

    clear_checkpoint(home).unwrap();
    assert!(load_checkpoint(home).is_none());
    assert!(
        clear_checkpoint(home).is_ok(),
        "clearing twice should be a no-op"
    );
}
