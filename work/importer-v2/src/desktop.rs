//! Desktop shell (feature `desktop`).
//!
//! One binary is both the core and the window: [`crate::gui::build_router`] is
//! handed directly to the system WebView through a custom `app` protocol, so
//! no local TCP port is opened and no child process is spawned.

use std::path::PathBuf;

use axum::body::Body;
use axum::extract::Request;
use axum::http::{header, Request as HttpRequest, Response as HttpResponse, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use http_body_util::BodyExt;
use tao::dpi::LogicalSize;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tao::window::WindowBuilder;
use tower::ServiceExt;
use wry::WebViewBuilder;

#[derive(Debug, Clone)]
enum DesktopEvent {
    Quit,
}

/// User data lives in the home directory: single-file distribution can put the
/// executable inside `/Applications` or another read-only directory.
pub fn desktop_data_dir() -> Result<PathBuf, String> {
    let home = dirs::home_dir().ok_or_else(|| "无法获取用户目录".to_string())?;
    let dir = home.join(".steam-collection-organizer");
    crate::shared::ensure_private_dir(&dir)?;
    Ok(dir)
}

fn escape_html(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '&' => out.push_str("&amp;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Startup failure page shown when the router cannot be prepared in time.
#[allow(dead_code)]
pub fn failure_page_html(message: &str) -> String {
    format!(
        r#"<!doctype html><html lang="zh-CN"><head><meta charset="utf-8"><title>启动失败</title>
<style>html,body{{height:100%;margin:0;background:#0f1720;color:#e9f0f5;font:15px -apple-system,BlinkMacSystemFont,"Segoe UI",sans-serif}}
main{{max-width:720px;margin:0 auto;padding:48px 24px}}h1{{font-size:22px}}code{{display:block;white-space:pre-wrap;background:#182635;border:1px solid #2c4050;border-radius:8px;padding:14px;margin:16px 0;line-height:1.6}}
p{{color:#9eb0bb;line-height:1.7}}</style></head><body><main>
<h1>Steam 收藏整理没能启动</h1><code>{}</code>
<p>先确认 Steam 正在运行并已登录，然后重新打开本程序。</p>
<p>需要看详细日志时，用同一个程序加 <code style="display:inline">-gui</code> 从命令行启动即可。</p>
</main></body></html>"#,
        escape_html(message)
    )
}

async fn serve(app: Router, mut request: Request) -> Response {
    if let Some(pq) = request
        .uri()
        .path_and_query()
        .map(|v| v.as_str().to_string())
    {
        if let Ok(uri) = pq.parse::<axum::http::Uri>() {
            *request.uri_mut() = uri;
        }
    }
    match app.oneshot(request).await {
        Ok(response) => response,
        Err(err) => match err {},
    }
}

async fn dispatch(app: Router, mut request: Request) -> Response {
    if request.uri().path() == "/ui" {
        let target = match request.uri().query() {
            Some(query) => format!("/?{query}"),
            None => "/".to_string(),
        };
        if let Ok(uri) = target.parse::<axum::http::Uri>() {
            *request.uri_mut() = uri;
        }
    }
    serve(app, request).await
}

/// The WebView requests `/` and `/ui`; redirect the former and rewrite the
/// latter back to `/` before handing the request to the core router. Relative
/// `fetch('/api/...')` calls stay same-origin either way.
pub fn shell_router(app: Router) -> Router {
    let core = app.clone();
    Router::new()
        .route(
            "/",
            get(|| async {
                (StatusCode::FOUND, [(header::LOCATION, "/ui")]).into_response()
            }),
        )
        .route(
            "/ui",
            get(move |request: Request| {
                let core = core.clone();
                async move { dispatch(core, request).await }
            }),
        )
        .fallback_service(app)
}

/// Run the native window. Blocks until the window is closed or `/api/quit`
/// asks the event loop to exit.
pub fn run() -> Result<(), String> {
    let home = desktop_data_dir()?;
    let (manifest, source) = crate::export::load_configured_manifest("")
        .map_err(|error| format!("读取分类配置失败：{error}"))?;
    let state = crate::gui::prepare_state(
        manifest,
        source,
        String::new(),
        crate::shared::DEFAULT_CDP_PORT,
        home,
    )?;

    let mut event_loop_builder = EventLoopBuilder::<DesktopEvent>::with_user_event();
    let event_loop = event_loop_builder.build();
    let proxy = event_loop.create_proxy();
    {
        let mut inner = state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.quit = Some(Box::new(move || {
            let _ = proxy.send_event(DesktopEvent::Quit);
        }));
    }

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    let handle = runtime.handle().clone();

    let background = state.clone();
    handle.spawn_blocking(move || {
        let mut inner = background
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if inner.eval.is_none() {
            let _ = inner.reconnect();
        }
    });

    let app = crate::gui::build_router(state, true);
    let shell = shell_router(app);

    let window = WindowBuilder::new()
        .with_title("Steam 收藏整理")
        .with_inner_size(LogicalSize::new(1440.0, 900.0))
        .with_min_inner_size(LogicalSize::new(980.0, 640.0))
        .build(&event_loop)
        .map_err(|error| error.to_string())?;

    #[cfg(target_os = "windows")]
    let start_url = "http://app.localhost/ui";
    #[cfg(not(target_os = "windows"))]
    let start_url = "app://localhost/ui";

    let webview = WebViewBuilder::new()
        .with_url(start_url)
        .with_background_color((15, 23, 32, 255))
        .with_asynchronous_custom_protocol(
            "app".to_string(),
            move |_webview_id, request, responder| {
                let shell = shell.clone();
                let handle = handle.clone();
                handle.spawn(async move {
                    let (parts, body) = request.into_parts();
                    let request = HttpRequest::from_parts(parts, Body::from(body));
                    let response = serve(shell, request).await;
                    let (parts, body) = response.into_parts();
                    let bytes = match body.collect().await {
                        Ok(collected) => collected.to_bytes().to_vec(),
                        Err(error) => error.to_string().into_bytes(),
                    };
                    let mut builder = HttpResponse::builder().status(parts.status);
                    for (name, value) in parts.headers.iter() {
                        builder = builder.header(name.clone(), value.clone());
                    }
                    let response = builder.body(bytes).unwrap_or_else(|_| {
                        HttpResponse::builder()
                            .status(StatusCode::INTERNAL_SERVER_ERROR)
                            .body(Vec::new())
                            .expect("empty response")
                    });
                    responder.respond(response);
                });
            },
        )
        .build(&window)
        .map_err(|error| error.to_string())?;

    // Keep both alive for the lifetime of the event loop.
    let _webview = webview;
    let _runtime = runtime;
    let _window = window;

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => *control_flow = ControlFlow::Exit,
            Event::UserEvent(DesktopEvent::Quit) => *control_flow = ControlFlow::Exit,
            _ => {}
        }
    })
}
