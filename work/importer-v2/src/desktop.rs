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
use tao::window::{Icon, WindowBuilder};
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
<style>html,body{{height:100%;margin:0;background:#0a0b0d;color:#f5f6f7;font:15px -apple-system,BlinkMacSystemFont,"Segoe UI",sans-serif}}
main{{max-width:720px;margin:0 auto;padding:48px 24px}}h1{{font-size:22px}}code{{display:block;white-space:pre-wrap;background:#121316;border:1px solid #242629;border-radius:8px;padding:14px;margin:16px 0;line-height:1.6}}
p{{color:#b6bac1;line-height:1.7}}</style></head><body><main>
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

/// Decode the largest uncompressed 32-bit BGRA entry from the embedded `LOGO_ICO`
/// into a top-down RGBA `tao::window::Icon`.
pub fn load_window_icon() -> Option<Icon> {
    let ico = crate::shared::LOGO_ICO;
    if ico.len() < 6 || ico[0] != 0 || ico[1] != 0 || ico[2] != 1 || ico[3] != 0 {
        return None;
    }
    let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
    if ico.len() < 6 + count * 16 {
        return None;
    }

    let mut best: Option<(u32, &[u8])> = None;
    for index in 0..count {
        let entry = &ico[6 + index * 16..6 + (index + 1) * 16];
        let byte_len = u32::from_le_bytes([entry[8], entry[9], entry[10], entry[11]]) as usize;
        let img_off = u32::from_le_bytes([entry[12], entry[13], entry[14], entry[15]]) as usize;
        let Some(img_end) = img_off.checked_add(byte_len) else {
            continue;
        };
        if img_end > ico.len() {
            continue;
        }
        let data = &ico[img_off..img_end];
        if data.starts_with(b"\x89PNG") || data.len() < 40 {
            continue;
        }
        let bi_size = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
        let bi_width = i32::from_le_bytes([data[4], data[5], data[6], data[7]]);
        let bi_height = i32::from_le_bytes([data[8], data[9], data[10], data[11]]);
        let bi_planes = u16::from_le_bytes([data[12], data[13]]);
        let bi_bit_count = u16::from_le_bytes([data[14], data[15]]);
        let bi_compression = u32::from_le_bytes([data[16], data[17], data[18], data[19]]);
        if bi_size != 40
            || bi_width <= 0
            || bi_height != bi_width.saturating_mul(2)
            || bi_planes != 1
            || bi_bit_count != 32
            || bi_compression != 0
        {
            continue;
        }
        let side = bi_width as u32;
        let pixel_bytes = (side as usize).checked_mul(side as usize)?.checked_mul(4)?;
        if data.len() < 40 + pixel_bytes {
            continue;
        }
        if best.is_none_or(|(best_side, _)| side > best_side) {
            best = Some((side, &data[40..40 + pixel_bytes]));
        }
    }

    let (side, bgra) = best?;
    let dim = side as usize;
    let row_bytes = dim * 4;
    let mut rgba = vec![0u8; row_bytes * dim];
    for y in 0..dim {
        let src_row = &bgra[(dim - 1 - y) * row_bytes..(dim - y) * row_bytes];
        let dst_row = &mut rgba[y * row_bytes..(y + 1) * row_bytes];
        for x in 0..dim {
            let off = x * 4;
            dst_row[off] = src_row[off + 2];
            dst_row[off + 1] = src_row[off + 1];
            dst_row[off + 2] = src_row[off];
            dst_row[off + 3] = src_row[off + 3];
        }
    }
    Icon::from_rgba(rgba, side, side).ok()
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

    let icon = load_window_icon();
    let window_builder = WindowBuilder::new()
        .with_title("Steam 收藏整理")
        .with_inner_size(LogicalSize::new(1440.0, 900.0))
        .with_min_inner_size(LogicalSize::new(980.0, 640.0));
    #[cfg(target_os = "windows")]
    let window_builder = {
        use tao::platform::windows::WindowBuilderExtWindows;
        window_builder
            .with_window_icon(icon.clone())
            .with_taskbar_icon(icon)
    };
    #[cfg(not(target_os = "windows"))]
    let window_builder = window_builder.with_window_icon(icon);
    let window = window_builder
        .build(&event_loop)
        .map_err(|error| error.to_string())?;

    #[cfg(target_os = "windows")]
    let start_url = "http://app.localhost/ui";
    #[cfg(not(target_os = "windows"))]
    let start_url = "app://localhost/ui";

    let webview = WebViewBuilder::new()
        .with_url(start_url)
        .with_background_color((10, 11, 13, 255))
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
