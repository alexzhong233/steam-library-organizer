//! Local HTTP GUI, mirroring `gui.go`.
//!
//! State lives behind one `Arc<Mutex<GuiInner>>`. Browser builds bind
//! `127.0.0.1:0` and print the exact `GUI: http://127.0.0.1:{port}/` line; the
//! desktop shell hands the same router to an in-process WebView instead, so no
//! TCP port is ever opened there.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Extension, Request, State};
use axum::http::{header, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::collections_plan::{enrich_manifest, normalize_import, snapshot_manifest};
use crate::engine::Engine;
use crate::history::{delete_history, history_root, list_history};
use crate::model::{build_preview, Preview, Manifest, Snapshot};
use crate::prices::{load_prices, price_path, refresh_prices, PriceInfo};
use crate::removal::{RemovalPlan, RemovalResult};
use crate::transport::Evaluator;

/// Shared GUI state. Handlers lock it only around in-memory reads/writes; slow
/// Steam work runs on `spawn_blocking` so the async runtime stays responsive.
pub type AppState = Arc<Mutex<GuiInner>>;

/// In-memory state equivalent to Go's `guiState`.
pub struct GuiInner {
    pub startup_done: bool,
    pub startup_error: String,
    pub manifest: Manifest,
    pub config_source: String,
    pub plan_path: String,
    pub port: u16,
    pub home: PathBuf,
    pub root: String,
    pub eval: Option<Arc<dyn Evaluator>>,
    pub snapshot: Snapshot,
    pub preview: Option<Preview>,
    pub prices: HashMap<i64, PriceInfo>,
    pub ai_url: String,
    pub ai_key: String,
    pub draft: Option<Manifest>,
    pub draft_kind: String,
    pub draft_source: String,
    pub removal: Option<RemovalPlan>,
    /// Set by `run_gui` (shutdown signal) or the desktop shell (loop proxy).
    pub quit: Option<Box<dyn Fn() + Send>>,
}

impl GuiInner {
    pub fn new(manifest: Manifest, source: String, plan: String, port: u16, home: PathBuf) -> Self {
        let root = crate::platform::steam_root()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let prices = load_prices(price_path(&home));
        Self {
            startup_done: false,
            startup_error: String::new(),
            manifest,
            config_source: source,
            plan_path: plan,
            port,
            home,
            root,
            eval: None,
            snapshot: Snapshot::default(),
            preview: None,
            prices,
            ai_url: String::new(),
            ai_key: String::new(),
            draft: None,
            draft_kind: String::new(),
            draft_source: String::new(),
            removal: None,
            quit: None,
        }
    }

    fn make_engine(&self) -> Engine {
        Engine {
            eval: self.eval.clone(),
            root: self.root.clone(),
            home: self.home.to_string_lossy().into_owned(),
            overlays: self.manifest.overlays.clone(),
            ..Default::default()
        }
    }

    fn read_steam(&mut self, client: Arc<dyn Evaluator>) -> Result<(), String> {
        let mut engine = Engine {
            eval: Some(client.clone()),
            root: self.root.clone(),
            home: self.home.to_string_lossy().into_owned(),
            ..Default::default()
        };
        let snapshot = engine.snapshot()?;
        let mut manifest = snapshot_manifest(snapshot.clone());
        enrich_manifest(&mut manifest, &self.prices);
        self.eval = Some(client);
        self.snapshot = snapshot;
        self.manifest = manifest;
        self.config_source = "Steam 当前收藏".to_string();
        self.startup_error.clear();
        self.startup_done = true;
        self.preview = None;
        Ok(())
    }

    fn disconnect(&mut self) {
        if let Some(client) = self.eval.take() {
            client.close();
        }
        self.preview = None;
        self.removal = None;
    }

    pub(crate) fn reconnect(&mut self) -> Result<(), String> {
        self.disconnect();
        let result = (|| {
            let client = crate::transport::connect(self.port)?;
            let shared: Arc<dyn Evaluator> = Arc::new(client);
            match self.read_steam(shared.clone()) {
                Ok(()) => Ok(()),
                Err(error) => {
                    shared.close();
                    Err(error)
                }
            }
        })();
        self.startup_done = true;
        self.startup_error = result.as_ref().err().cloned().unwrap_or_default();
        result
    }
}

fn lock(state: &AppState) -> MutexGuard<'_, GuiInner> {
    state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn respond(value: Value) -> Response {
    Json(value).into_response()
}

fn failure(message: impl Into<String>) -> Response {
    let message: String = message.into();
    respond(json!({"ok": false, "error": message}))
}

fn decode<T: serde::de::DeserializeOwned>(body: &[u8]) -> Result<T, Response> {
    serde_json::from_slice(body).map_err(|e| failure(e.to_string()))
}

/// Prepare the shared state used by both the browser runner and `desktop::run`.
pub fn prepare_state(
    manifest: Manifest,
    source: String,
    plan: String,
    port: u16,
    home: PathBuf,
) -> Result<AppState, String> {
    crate::shared::ensure_private_dir(&home)?;
    let history = history_root(&home);
    crate::shared::ensure_private_dir(&history).map_err(|e| {
        format!("无法创建工具旁的历史目录，请将工具移到可写目录或用 -data-dir 指定目录：{e}")
    })?;
    let port = crate::shared::normalize_cdp_port(port);
    Ok(Arc::new(Mutex::new(GuiInner::new(
        manifest, source, plan, port, home,
    ))))
}

// ---------------------------------------------------------------------------
// Self test
// ---------------------------------------------------------------------------

/// Synthetic classification check; never touches a real Steam library.
pub fn run_self_test() -> Result<(), String> {
    let base = Manifest {
        schema: 2,
        game_count: 3,
        games: vec![
            crate::model::Game {
                appid: 1,
                name: "Synthetic One".to_string(),
                target: "One".to_string(),
                ..Default::default()
            },
            crate::model::Game {
                appid: 2,
                name: "Synthetic Two".to_string(),
                target: "Two".to_string(),
                ..Default::default()
            },
            crate::model::Game {
                appid: 3,
                name: "Synthetic Three".to_string(),
                target: "Three".to_string(),
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    crate::policy::validate_manifest(&base)?;
    if base.games.len() < 3 {
        return Err("自测需要至少三款游戏".to_string());
    }

    let mut test = base.clone();
    test.games = base.games[..3].to_vec();
    test.game_count = test.games.len();
    test.games[0].target = "低价值游戏".to_string();
    test.games[0].low_value = true;
    test.games[0].quality_indie = false;
    test.games[0].protect = false;
    test.games[0].free_candidate = false;
    test.games[0].keep_primary = false;
    test.games[0].dynamic_only_if_matched = true;
    test.games[1].target = "04｜精品小游戏".to_string();
    test.games[1].quality_indie = true;
    test.games[1].low_value = false;
    test.games[1].protect = false;
    test.games[1].free_candidate = false;
    test.games[1].keep_primary = false;
    test.games[1].dynamic_only_if_matched = true;
    test.games[2].target = "自测｜重要系列".to_string();
    test.games[2].keep_primary = true;
    test.games[2].low_value = false;
    test.games[2].quality_indie = false;
    test.games[2].free_candidate = false;
    test.games[2].protect = false;
    test.games[2].dynamic_only_if_matched = true;

    let mut snapshot = Snapshot {
        schema: 1,
        account: "self-test".to_string(),
        ..Default::default()
    };
    for game in &test.games {
        snapshot.apps.push(crate::model::App {
            appid: game.appid,
            name: game.name.clone(),
            ..Default::default()
        });
    }
    snapshot.collections.push(crate::model::Collection {
        id: "user-dynamic-test".to_string(),
        name: "用户自定义动态收藏".to_string(),
        dynamic: true,
        appids: vec![test.games[0].appid, test.games[1].appid],
        ..Default::default()
    });

    let preview = build_preview(&test, &snapshot, false);
    if preview.manifest_count != test.games.len() || preview.scope_count != test.games.len() {
        return Err("合成预览数量错误".to_string());
    }
    if !preview.blocked.is_empty() {
        return Err(format!("预览预检失败：{}", preview.blocked.join("；")));
    }
    if preview.effective_targets.get(&test.games[0].appid).map(String::as_str)
        != Some("低价值游戏")
        || preview.effective_targets.get(&test.games[1].appid).map(String::as_str)
            != Some("04｜精品小游戏")
        || preview.effective_targets.get(&test.games[2].appid).map(String::as_str)
            != Some("自测｜重要系列")
    {
        return Err("动态命中时静态主收藏保护规则失败".to_string());
    }
    for action in &preview.actions {
        if action.overlay {
            return Err("自测发现动态收藏写入动作".to_string());
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Router
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct ShellFlag(bool);

/// Build the full GUI router. `desktop_shell` adds the page marker and skips
/// the Host/Origin guard because the desktop WebView never opens a port.
pub fn build_router(state: AppState, desktop_shell: bool) -> Router {
    let router = Router::new()
        .route("/", get(root_page).post(root_page))
        .route("/review", get(review_page).post(review_page))
        .route("/logo.png", get(logo_png))
        .route("/favicon.ico", get(favicon_ico))
        .route("/api/history", get(api_history).post(api_history))
        .route(
            "/api/history/delete",
            get(api_history_delete).post(api_history_delete),
        )
        .route("/api/history/read", get(api_history_read).post(api_history_read))
        .route("/api/state", get(api_state).post(api_state))
        .route(
            "/api/import/normalize",
            get(api_import_normalize).post(api_import_normalize),
        )
        .route("/api/draft", get(api_draft).post(api_draft))
        .route(
            "/api/draft/accept",
            get(api_draft_accept).post(api_draft_accept),
        )
        .route(
            "/api/draft/reject",
            get(api_draft_reject).post(api_draft_reject),
        )
        .route(
            "/api/diagnostics",
            get(api_diagnostics).post(api_diagnostics),
        )
        .route(
            "/api/removal/preview",
            get(api_removal_preview).post(api_removal_preview),
        )
        .route(
            "/api/removal/apply",
            get(api_removal_apply).post(api_removal_apply),
        )
        .route("/api/quit", get(api_quit).post(api_quit))
        .route(
            "/api/restart-steam",
            get(api_restart_steam).post(api_restart_steam),
        )
        .route("/api/connect", get(api_connect).post(api_connect))
        .route("/api/config", get(api_config).post(api_config))
        .route("/api/preview", get(api_preview).post(api_preview))
        .route("/api/apply", get(api_apply).post(api_apply))
        .route("/api/export", get(api_export).post(api_export))
        .route("/api/save-json", get(api_save_json).post(api_save_json))
        .route(
            "/api/ui-settings",
            get(api_ui_settings).post(api_ui_settings),
        )
        .route(
            "/api/prices/refresh",
            get(api_prices_refresh).post(api_prices_refresh),
        )
        .route("/api/ai/models", get(api_ai_models).post(api_ai_models))
        .route("/api/ai/suggest", get(api_ai_suggest).post(api_ai_suggest))
        .route(
            "/api/metadata/enrich",
            get(api_metadata_enrich).post(api_metadata_enrich),
        )
        .route(
            "/api/ai/checkpoint",
            get(api_ai_checkpoint).post(api_ai_checkpoint),
        )
        .route(
            "/api/ai/checkpoint/save",
            get(api_ai_checkpoint_save).post(api_ai_checkpoint_save),
        )
        .route(
            "/api/ai/checkpoint/clear",
            get(api_ai_checkpoint_clear).post(api_ai_checkpoint_clear),
        )
        .layer(Extension(ShellFlag(desktop_shell)))
        .layer(DefaultBodyLimit::max(32 << 20))
        .with_state(state);
    if desktop_shell {
        router
    } else {
        router.layer(middleware::from_fn(gui_guard))
    }
}

async fn root_page(Extension(ShellFlag(desktop)): Extension<ShellFlag>) -> Html<String> {
    Html(crate::shared::build_gui_html(desktop))
}

async fn review_page() -> Html<String> {
    Html(crate::shared::REVIEW_HTML.to_string())
}

async fn logo_png() -> Response {
    (
        [
            (header::CONTENT_TYPE, "image/png"),
            (header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        crate::shared::LOGO_PNG,
    )
        .into_response()
}

async fn favicon_ico() -> Response {
    (
        [
            (header::CONTENT_TYPE, "image/x-icon"),
            (header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        crate::shared::LOGO_ICO,
    )
        .into_response()
}

// ---------------------------------------------------------------------------
// Guard
// ---------------------------------------------------------------------------

const READ_ONLY_API: [&str; 4] = [
    "/api/state",
    "/api/history",
    "/api/ui-settings",
    "/api/ai/checkpoint",
];

fn split_host_port(value: &str) -> Option<(&str, &str)> {
    if let Some(rest) = value.strip_prefix('[') {
        let (host, tail) = rest.split_once(']')?;
        let port = tail.strip_prefix(':')?;
        return Some((host, port));
    }
    let (host, port) = value.rsplit_once(':')?;
    if host.contains(':') {
        return None;
    }
    Some((host, port))
}

async fn gui_guard(request: Request, next: Next) -> Response {
    let host_header = request
        .headers()
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    let Some((host, _port)) = split_host_port(host_header) else {
        return (StatusCode::FORBIDDEN, "Invalid local host").into_response();
    };
    if host != "127.0.0.1" {
        return (StatusCode::FORBIDDEN, "Invalid local host").into_response();
    }
    if let Some(origin) = request
        .headers()
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty())
    {
        let expected = format!("http://{host_header}");
        if origin != expected.as_str() {
            return (StatusCode::FORBIDDEN, "Invalid origin").into_response();
        }
    }
    let path = request.uri().path();
    if path.starts_with("/api/") {
        let allowed = request.method() == Method::POST
            || (request.method() == Method::GET && READ_ONLY_API.contains(&path));
        if !allowed {
            return (StatusCode::METHOD_NOT_ALLOWED, "Method not allowed").into_response();
        }
    }
    next.run(request).await
}

// ---------------------------------------------------------------------------
// Read routes
// ---------------------------------------------------------------------------

async fn api_state(State(state): State<AppState>) -> Response {
    let g = lock(&state);
    let history_dir = history_root(&g.home).to_string_lossy().into_owned();
    respond(json!({
        "history_dir": history_dir,
        "startup_done": g.startup_done,
        "startup_error": &g.startup_error,
        "version": crate::shared::version(),
        "config_source": &g.config_source,
        "games": g.manifest.games.len(),
        "manifest": &g.manifest,
        "overlays": &g.manifest.overlays,
        "connected": g.eval.is_some(),
        "snapshot": &g.snapshot,
        "prices": &g.prices,
        "preview": &g.preview,
        "draft": &g.draft,
        "draft_kind": &g.draft_kind,
        "draft_source": &g.draft_source,
    }))
}

async fn api_history(State(state): State<AppState>) -> Response {
    let home = lock(&state).home.clone();
    match list_history(&home) {
        Ok(items) => respond(json!({"ok": true, "error": "", "items": items})),
        Err(error) => respond(json!({
            "ok": false,
            "error": error,
            "items": Vec::<crate::history::HistoryItem>::new(),
        })),
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct IdRequest {
    id: String,
}

async fn api_history_delete(State(state): State<AppState>, body: Bytes) -> Response {
    let query: IdRequest = match decode(&body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let home = lock(&state).home.clone();
    match delete_history(&home, &query.id) {
        Ok(()) => respond(json!({"ok": true, "error": ""})),
        Err(error) => respond(json!({"ok": false, "error": error})),
    }
}

async fn api_history_read(State(state): State<AppState>, body: Bytes) -> Response {
    let query: IdRequest = match decode(&body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let home = lock(&state).home.clone();
    let items = match list_history(&home) {
        Ok(items) => items,
        Err(error) => return respond(json!({"ok": false, "error": error})),
    };
    let Some(selected) = items.into_iter().find(|item| item.id == query.id) else {
        return respond(json!({"ok": false, "error": "历史记录不存在"}));
    };
    let bytes = match std::fs::read(&selected.path) {
        Ok(bytes) => bytes,
        Err(error) => return respond(json!({"ok": false, "error": error.to_string()})),
    };
    let data: Value = match serde_json::from_slice(&bytes) {
        Ok(value) => value,
        Err(error) => return respond(json!({"ok": false, "error": error.to_string()})),
    };
    respond(json!({"ok": true, "item": selected, "data": data}))
}

// ---------------------------------------------------------------------------
// Import / draft routes
// ---------------------------------------------------------------------------

async fn api_import_normalize(State(state): State<AppState>, body: Bytes) -> Response {
    let g = lock(&state);
    match normalize_import(&body, &g.snapshot) {
        Ok(manifest) => respond(json!({"ok": true, "error": "", "manifest": manifest})),
        Err(error) => respond(json!({
            "ok": false,
            "error": error,
            "manifest": Manifest::default(),
        })),
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct DraftRequest {
    manifest: Manifest,
    kind: String,
    source: String,
}

async fn api_draft(State(state): State<AppState>, body: Bytes) -> Response {
    let query: DraftRequest = match decode(&body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    if let Err(error) = crate::policy::validate_manifest(&query.manifest) {
        return failure(error);
    }
    {
        let mut g = lock(&state);
        g.draft = Some(query.manifest.clone());
        g.draft_kind = query.kind.clone();
        g.draft_source = query.source.clone();
    }
    respond(json!({
        "ok": true,
        "manifest": query.manifest,
        "kind": query.kind,
        "source": query.source,
    }))
}

async fn api_draft_accept(State(state): State<AppState>) -> Response {
    let mut g = lock(&state);
    let Some(draft) = g.draft.take() else {
        return failure("没有待审核草稿");
    };
    let kind = g.draft_kind.clone();
    g.manifest = draft;
    g.config_source = format!("已接受草稿 · {kind}");
    g.preview = None;
    g.draft_kind.clear();
    g.draft_source.clear();
    respond(json!({"ok": true}))
}

async fn api_draft_reject(State(state): State<AppState>) -> Response {
    let mut g = lock(&state);
    g.draft = None;
    g.draft_kind.clear();
    g.draft_source.clear();
    respond(json!({"ok": true}))
}

// ---------------------------------------------------------------------------
// Diagnostics / connection
// ---------------------------------------------------------------------------

async fn api_diagnostics(State(state): State<AppState>) -> Response {
    let state_for_task = state.clone();
    let joined = tokio::task::spawn_blocking(move || {
        let g = lock(&state_for_task);
        let steps = crate::diagnostics::diagnose_connection(g.port, &g.home);
        let ok = steps.iter().all(|step| step.ok);
        (ok, steps)
    })
    .await;
    match joined {
        Ok((ok, steps)) => respond(json!({"ok": ok, "steps": steps})),
        Err(error) => failure(error.to_string()),
    }
}

async fn api_restart_steam(State(state): State<AppState>) -> Response {
    let state_for_task = state.clone();
    let joined = tokio::task::spawn_blocking(
        move || -> (bool, String, usize) {
            let mut g = lock(&state_for_task);
            g.disconnect();
            match crate::diagnostics::restart_steam(&g.root, true, g.port) {
                Err(error) => {
                    g.startup_error = error.clone();
                    // Go returns only ok/error when the restart itself fails.
                    (true, error, 0)
                }
                Ok(()) => {
                    let error = g.reconnect().err().unwrap_or_default();
                    (false, error, g.snapshot.apps.len())
                }
            }
        },
    )
    .await;
    match joined {
        Ok((restart_failed, error, apps)) => {
            if restart_failed {
                respond(json!({"ok": false, "error": error}))
            } else {
                respond(json!({
                    "ok": error.is_empty(),
                    "error": error,
                    "apps": apps,
                }))
            }
        }
        Err(error) => failure(error.to_string()),
    }
}

async fn api_connect(State(state): State<AppState>) -> Response {
    let state_for_task = state.clone();
    let joined = tokio::task::spawn_blocking(move || {
        let mut g = lock(&state_for_task);
        let error = g.reconnect().err();
        (error, g.snapshot.apps.len())
    })
    .await;
    match joined {
        Ok((error, apps)) => respond(json!({
            "ok": error.is_none(),
            "error": error.unwrap_or_default(),
            "apps": apps,
        })),
        Err(error) => failure(error.to_string()),
    }
}

// ---------------------------------------------------------------------------
// Configuration / preview / apply / export
// ---------------------------------------------------------------------------

async fn api_config(State(state): State<AppState>, body: Bytes) -> Response {
    let incoming: Manifest = match decode(&body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    if let Err(error) = crate::policy::validate_manifest(&incoming) {
        return failure(error);
    }
    let mut g = lock(&state);
    g.manifest = incoming;
    g.config_source = "GUI 编辑配置".to_string();
    g.preview = None;
    respond(json!({"ok": true}))
}

async fn api_preview(State(state): State<AppState>) -> Response {
    let state_for_task = state.clone();
    let joined = tokio::task::spawn_blocking(move || {
        let mut g = lock(&state_for_task);
        if g.eval.is_none() {
            return Err("请先连接 Steam".to_string());
        }
        let mut engine = g.make_engine();
        let snapshot = engine.snapshot()?;
        g.snapshot = snapshot.clone();
        let preview = build_preview(&g.manifest, &snapshot, false);
        g.preview = Some(preview.clone());
        Ok::<Preview, String>(preview)
    })
    .await;
    match joined {
        Ok(Ok(preview)) => respond(json!({
            "ok": preview.blocked.is_empty(),
            "error": preview.blocked.join("；"),
            "preview": preview,
        })),
        Ok(Err(error)) => failure(error),
        Err(error) => failure(error.to_string()),
    }
}

async fn api_apply(State(state): State<AppState>, body: Bytes) -> Response {
    let confirm = serde_json::from_slice::<Value>(&body)
        .ok()
        .and_then(|value| {
            value
                .get("confirm")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_default();
    {
        let g = lock(&state);
        if g.eval.is_none() || g.preview.is_none() {
            return failure("请先连接并预览");
        }
    }
    if confirm != "APPLY" {
        return failure("需要输入 APPLY");
    }

    let state_for_task = state.clone();
    let joined = tokio::task::spawn_blocking(move || -> Result<(bool, String, String), String> {
        let mut g = lock(&state_for_task);
        if g.eval.is_none() || g.preview.is_none() {
            return Err("请先连接并预览".to_string());
        }
        let preview = g.preview.clone().unwrap();
        let manifest = g.manifest.clone();
        let mut engine = g.make_engine();
        let result = engine.apply(&manifest, false, |candidate| {
            candidate.snapshot_fingerprint == preview.snapshot_fingerprint
                && candidate.manifest_sha256 == preview.manifest_sha256
                && candidate.effective_targets == preview.effective_targets
        });
        match result {
            Ok(dir) => match engine.snapshot() {
                Ok(snapshot) => {
                    g.snapshot = snapshot;
                    g.preview = None;
                    Ok((true, String::new(), dir))
                }
                Err(error) => Ok((false, error, dir)),
            },
            Err(error) => Ok((false, error, String::new())),
        }
    })
    .await;
    match joined {
        Ok(Ok((ok, error, backup))) => respond(json!({
            "ok": ok,
            "error": error,
            "backup": backup,
        })),
        Ok(Err(message)) => failure(message),
        Err(error) => failure(error.to_string()),
    }
}

async fn api_export(State(state): State<AppState>) -> Response {
    let state_for_task = state.clone();
    let joined = tokio::task::spawn_blocking(move || -> Result<String, String> {
        let g = lock(&state_for_task);
        if g.eval.is_none() {
            return Err("请先连接 Steam".to_string());
        }
        let manifest = g.manifest.clone();
        let mut engine = g.make_engine();
        engine.export_library(&manifest)
    })
    .await;
    match joined {
        Ok(Ok(dir)) => respond(json!({"ok": true, "error": "", "dir": dir})),
        Ok(Err(error)) => respond(json!({"ok": false, "error": error, "dir": ""})),
        Err(error) => failure(error.to_string()),
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct SaveJsonRequest {
    name: String,
    data: Value,
}

async fn api_save_json(State(state): State<AppState>, body: Bytes) -> Response {
    let query: SaveJsonRequest = match decode(&body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    if query.data.is_null() {
        return failure("没有可保存的内容");
    }

    let mut name = Path::new(query.name.trim())
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    if name.is_empty() || name == "." || name == ".." || name == std::path::MAIN_SEPARATOR.to_string() {
        name = "export.json".to_string();
    }
    if !name.to_lowercase().ends_with(".json") {
        name.push_str(".json");
    }

    let home = lock(&state).home.clone();
    let dir = home.join("exports");
    if let Err(error) = crate::shared::ensure_private_dir(&dir) {
        return failure(error);
    }
    let stem = &name[..name.len() - 5];
    let mut path = dir.join(&name);
    let mut index = 2;
    while path.exists() {
        path = dir.join(format!("{stem}-{index}.json"));
        index += 1;
    }
    let bytes = match serde_json::to_vec(&query.data) {
        Ok(bytes) => bytes,
        Err(error) => return failure(error.to_string()),
    };
    match crate::shared::write_bytes_atomic(&path, &bytes) {
        Ok(()) => respond(json!({
            "ok": true,
            "path": path.to_string_lossy().into_owned(),
        })),
        Err(error) => failure(error),
    }
}

// ---------------------------------------------------------------------------
// UI settings / prices
// ---------------------------------------------------------------------------

async fn api_ui_settings(
    State(state): State<AppState>,
    method: Method,
    body: Bytes,
) -> Response {
    let home = lock(&state).home.clone();
    if method != Method::POST {
        let settings = crate::ui_settings::load_ui_settings(&home);
        return respond(json!(settings));
    }
    let patch: crate::ui_settings::UiSettingsPatch = match decode(&body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    match crate::ui_settings::merge_ui_settings(&home, patch) {
        Ok(settings) => respond(json!({"ok": true, "settings": settings})),
        Err(error) => failure(error),
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct AppIdsRequest {
    appids: Vec<i64>,
}

async fn api_prices_refresh(State(state): State<AppState>, body: Bytes) -> Response {
    let mut query: AppIdsRequest = match decode(&body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    if query.appids.is_empty() {
        return failure("请先选择一个收藏或筛选游戏");
    }
    query.appids.truncate(500);

    let (home, cached) = {
        let g = lock(&state);
        (g.home.clone(), g.prices.clone())
    };
    let path = price_path(&home);
    let refreshed = match tokio::time::timeout(
        Duration::from_secs(120),
        refresh_prices(&query.appids, &cached, &path, None),
    )
    .await
    {
        Ok(prices) => prices,
        Err(_) => return failure("价格刷新超时"),
    };
    {
        let mut g = lock(&state);
        let prices = refreshed.clone();
        g.prices = prices.clone();
        enrich_manifest(&mut g.manifest, &prices);
    }
    respond(json!({
        "ok": true,
        "count": query.appids.len(),
        "prices": refreshed,
    }))
}

// ---------------------------------------------------------------------------
// Removal
// ---------------------------------------------------------------------------

async fn api_removal_preview(State(state): State<AppState>, body: Bytes) -> Response {
    let query: AppIdsRequest = match decode(&body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let ids = query.appids;
    let fetcher = crate::store_batch::store_fetcher_for(&ids, None).await;
    let state_for_task = state.clone();
    let joined = tokio::task::spawn_blocking(move || -> Result<RemovalPlan, String> {
        let mut g = lock(&state_for_task);
        g.removal = None;
        if g.eval.is_none() {
            return Err("请先连接 Steam".to_string());
        }
        let engine = g.make_engine();
        let lookup = |id: i64| fetcher(id);
        let plan = crate::removal::check_removal(&engine, &ids, &g.manifest, &lookup)?;
        g.removal = Some(plan.clone());
        Ok(plan)
    })
    .await;
    match joined {
        Ok(Ok(plan)) => respond(json!({"ok": true, "error": "", "plan": plan})),
        Ok(Err(error)) => respond(json!({"ok": false, "error": error, "plan": null})),
        Err(error) => failure(error.to_string()),
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct RemovalApplyRequest {
    token: String,
    confirm: String,
}

async fn api_removal_apply(State(state): State<AppState>, body: Bytes) -> Response {
    let query: RemovalApplyRequest = match decode(&body) {
        Ok(value) => value,
        Err(response) => return response,
    };

    let (plan, ids, engine, manifest) = {
        let mut g = lock(&state);
        if g.eval.is_none() || g.removal.is_none() {
            return failure("请先检查选中游戏，再确认移除");
        }
        let matches = g
            .removal
            .as_ref()
            .map(|plan| query.token == plan.token && query.confirm == "REMOVE")
            .unwrap_or(false);
        if !matches {
            return failure("请先检查选中游戏，再确认移除");
        }
        let plan = g.removal.take().unwrap();
        let ids: Vec<i64> = plan
            .items
            .iter()
            .filter(|item| item.eligible)
            .map(|item| item.appid)
            .collect();
        let engine = g.make_engine();
        let manifest = g.manifest.clone();
        (plan, ids, engine, manifest)
    };

    let fetcher = crate::store_batch::store_fetcher_for(&ids, None).await;
    let joined = tokio::task::spawn_blocking(move || -> Result<Vec<RemovalResult>, String> {
        let lookup = |id: i64| fetcher(id);
        crate::removal::remove_selected(&engine, &plan, &manifest, &lookup)
    })
    .await;
    {
        let mut g = lock(&state);
        g.preview = None;
    }
    match joined {
        Ok(Ok(results)) => respond(json!({"ok": true, "error": "", "results": results})),
        Ok(Err(error)) => respond(json!({
            "ok": false,
            "error": error,
            "results": Vec::<RemovalResult>::new(),
        })),
        Err(error) => failure(error.to_string()),
    }
}

// ---------------------------------------------------------------------------
// Quit
// ---------------------------------------------------------------------------

async fn api_quit(State(state): State<AppState>) -> Response {
    let quit = {
        let mut g = lock(&state);
        g.quit.take()
    };
    if let Some(callback) = quit {
        callback();
    }
    respond(json!({"ok": true, "error": "工具已退出"}))
}

// ---------------------------------------------------------------------------
// AI
// ---------------------------------------------------------------------------

#[derive(Deserialize, Default)]
#[serde(default)]
struct AiModelsRequest {
    url: String,
    key: String,
}

async fn api_ai_models(State(state): State<AppState>, body: Bytes) -> Response {
    let query: AiModelsRequest = match decode(&body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let base = crate::ai::normalize_ai_base(&query.url);
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
    {
        Ok(client) => client,
        Err(error) => return failure(error.to_string()),
    };
    let mut request = client.get(format!("{base}/models"));
    if !query.key.is_empty() {
        request = request.header("Authorization", format!("Bearer {}", query.key));
    }
    let response = match request.send().await {
        Ok(response) => response,
        Err(error) => return failure(error.to_string()),
    };
    let status = response.status();
    let bytes = match response.bytes().await {
        Ok(bytes) => bytes,
        Err(error) => return failure(error.to_string()),
    };
    if !status.is_success() {
        let body_text = String::from_utf8_lossy(&bytes);
        return failure(format!("模型接口 HTTP {}: {body_text}", status.as_u16()));
    }
    let data: Value = match serde_json::from_slice(&bytes) {
        Ok(value) => value,
        Err(_) => return failure("模型接口返回不是 JSON"),
    };
    {
        let mut g = lock(&state);
        g.ai_url = query.url;
        g.ai_key = query.key;
    }
    respond(json!({"ok": true, "data": data}))
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct AiSuggestRequest {
    url: String,
    key: String,
    model: String,
    games: Vec<Value>,
    targets: Vec<String>,
    prompt: String,
    dynamic_names: Vec<String>,
    enrich_metadata: bool,
}

async fn api_ai_suggest(State(state): State<AppState>, body: Bytes) -> Response {
    let mut query: AiSuggestRequest = match decode(&body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    if query.prompt.trim().is_empty() {
        return failure("请先填写自己的 AI 提示词");
    }
    let home = lock(&state).home.clone();

    let mut enriched_count = 0usize;
    if query.enrich_metadata && !query.games.is_empty() {
        let appids: Vec<i64> = query
            .games
            .iter()
            .filter_map(|game| game.get("appid").and_then(Value::as_i64))
            .collect();
        let report = crate::steamcmd::enrich_metadata(&home, &appids, None, None).await;
        for game in &mut query.games {
            let Some(appid) = game.get("appid").and_then(Value::as_i64) else {
                continue;
            };
            let Some(meta) = report.metadata.get(&appid) else {
                continue;
            };
            enriched_count += 1;
            if let Some(object) = game.as_object_mut() {
                if let Ok(value) = serde_json::to_value(meta) {
                    object.insert("metadata".to_string(), value);
                }
            }
        }
    }

    let allowed: HashSet<i64> = query
        .games
        .iter()
        .filter_map(|game| game.get("appid").and_then(Value::as_i64))
        .collect();
    let dynamic: HashSet<String> = query.dynamic_names.iter().cloned().collect();

    let user_content = json!({
        "task": query.prompt,
        "targets": query.targets,
        "games": query.games,
    })
    .to_string();
    let system_prompt = crate::ai::build_system_prompt(enriched_count > 0);
    let payload = json!({
        "model": query.model,
        "temperature": 0.1,
        "messages": [
            {"role": "system", "content": system_prompt},
            {"role": "user", "content": user_content},
        ],
    });
    let encoded = match serde_json::to_vec(&payload) {
        Ok(bytes) => bytes,
        Err(error) => return failure(error.to_string()),
    };

    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(180))
        .build()
    {
        Ok(client) => client,
        Err(error) => return failure(error.to_string()),
    };
    let target = format!(
        "{}/chat/completions",
        crate::ai::normalize_ai_base(&query.url)
    );
    let mut request = client
        .post(target)
        .header("Content-Type", "application/json")
        .body(encoded);
    if !query.key.is_empty() {
        request = request.header("Authorization", format!("Bearer {}", query.key));
    }
    let response = match request.send().await {
        Ok(response) => response,
        Err(error) => return failure(error.to_string()),
    };
    let status = response.status();
    let bytes = match response.bytes().await {
        Ok(bytes) => bytes,
        Err(error) => return failure(error.to_string()),
    };
    if !status.is_success() {
        let body_text = String::from_utf8_lossy(&bytes);
        return failure(format!("AI 接口 HTTP {}: {body_text}", status.as_u16()));
    }
    let data: Value = match serde_json::from_slice(&bytes) {
        Ok(value) => value,
        Err(_) => return failure("AI 返回不是 JSON"),
    };

    let content = data
        .pointer("/choices/0/message/content")
        .and_then(Value::as_str)
        .unwrap_or("");
    let parsed = match crate::ai::parse_ai_suggestions(content, &allowed, &dynamic) {
        Ok(parsed) => parsed,
        Err(error) => {
            return respond(json!({
                "ok": false,
                "error": error,
                "response": data,
                "parsed": Vec::<crate::ai::AiSuggestion>::new(),
                "sanitized": 0,
                "skipped": 0,
                "enriched_count": enriched_count,
            }))
        }
    };
    respond(json!({
        "ok": true,
        "response": data,
        "parsed": parsed.suggestions,
        "sanitized": parsed.sanitized_count,
        "skipped": parsed.skipped_count,
        "enriched_count": enriched_count,
    }))
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct MetadataEnrichRequest {
    appids: Vec<i64>,
}

async fn api_metadata_enrich(State(state): State<AppState>, body: Bytes) -> Response {
    let query: MetadataEnrichRequest = match decode(&body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let home = lock(&state).home.clone();
    let report = crate::steamcmd::enrich_metadata(&home, &query.appids, None, None).await;
    {
        let mut g = lock(&state);
        for game in &mut g.manifest.games {
            let Some(meta) = report.metadata.get(&game.appid) else {
                continue;
            };
            if game.publishers.is_empty() && !meta.publishers.is_empty() {
                game.publishers = meta.publishers.clone();
            }
            if game.developers.is_empty() && !meta.developers.is_empty() {
                game.developers = meta.developers.clone();
            }
        }
    }
    respond(json!({
        "ok": true,
        "count": query.appids.len(),
        "fetched": report.fetched,
        "cached": report.cached,
        "metadata": report.metadata,
    }))
}

async fn api_ai_checkpoint(State(state): State<AppState>) -> Response {
    let home = lock(&state).home.clone();
    let checkpoint = crate::ai::load_checkpoint(&home);
    respond(json!({"ok": true, "checkpoint": checkpoint}))
}

async fn api_ai_checkpoint_save(State(state): State<AppState>, body: Bytes) -> Response {
    let checkpoint: crate::ai::AiCheckpoint = match decode(&body) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let home = lock(&state).home.clone();
    match crate::ai::save_checkpoint(&home, &checkpoint) {
        Ok(()) => respond(json!({"ok": true, "checkpoint": checkpoint})),
        Err(error) => failure(error),
    }
}

async fn api_ai_checkpoint_clear(State(state): State<AppState>) -> Response {
    let home = lock(&state).home.clone();
    match crate::ai::clear_checkpoint(&home) {
        Ok(()) => respond(json!({"ok": true})),
        Err(error) => failure(error),
    }
}

// ---------------------------------------------------------------------------
// Browser runner
// ---------------------------------------------------------------------------

/// Bind an ephemeral loopback port, serve the GUI, and auto-connect Steam in
/// the background. Returns when the user quits (or the server stops).
pub async fn run_gui(
    manifest: Manifest,
    source: String,
    plan: String,
    port: u16,
    report: String,
    open_browser: bool,
) -> Result<(), String> {
    let report = if report.trim().is_empty() {
        let executable = std::env::current_exe().map_err(|e| e.to_string())?;
        crate::platform::tool_directory(&executable)
    } else {
        PathBuf::from(report)
    };
    let report = std::path::absolute(&report).map_err(|e| e.to_string())?;

    let state = prepare_state(manifest, source, plan, port, report)?;
    let app = build_router(state.clone(), false);

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .map_err(|e| e.to_string())?;
    let address = listener.local_addr().map_err(|e| e.to_string())?;
    let url = format!("http://127.0.0.1:{}/", address.port());
    println!("GUI: {url}");
    if !open_browser {
        println!("界面地址（未自动打开浏览器）：{url}");
    } else if crate::platform::open_gui(&url).is_err() {
        println!("请在浏览器打开 {url}");
    }

    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let slot = Arc::new(Mutex::new(Some(shutdown_tx)));
    {
        let mut g = lock(&state);
        let slot = slot.clone();
        g.quit = Some(Box::new(move || {
            if let Ok(mut guard) = slot.lock() {
                if let Some(sender) = guard.take() {
                    let _ = sender.send(());
                }
            }
        }));
    }

    let background = state.clone();
    tokio::task::spawn_blocking(move || {
        let mut g = lock(&background);
        if g.eval.is_none() {
            let _ = g.reconnect();
        }
    });

    axum::serve(listener, app)
        .with_graceful_shutdown(async {
            let _ = shutdown_rx.await;
        })
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}
