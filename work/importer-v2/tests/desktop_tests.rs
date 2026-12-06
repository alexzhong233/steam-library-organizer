#![cfg(feature = "desktop")]

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use axum::routing::{get, post};
use axum::Router;
use steam_collection_importer::desktop::{failure_page_html, load_window_icon, shell_router};
use steam_collection_importer::shared::build_gui_html;
use tower::ServiceExt;

#[tokio::test]
async fn shell_router_redirects_root_to_ui() {
    let inner = Router::new().route("/", get(|| async { "CORE_ROOT" }));
    let router = shell_router(inner);
    let resp = router
        .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FOUND);
    assert_eq!(
        resp.headers()
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok()),
        Some("/ui")
    );
}

#[tokio::test]
async fn shell_router_maps_ui_to_root() {
    let inner = Router::new().route("/", get(|| async { "CORE_ROOT" }));
    let router = shell_router(inner);
    let resp = router
        .oneshot(Request::builder().uri("/ui").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(std::str::from_utf8(&body).unwrap(), "CORE_ROOT");
}

#[tokio::test]
async fn shell_router_passes_through_api_and_review() {
    let inner = Router::new()
        .route("/review", post(|| async { "/review" }))
        .route("/api/state", post(|| async { "/api/state" }))
        .route("/api/history", post(|| async { "/api/history" }))
        .route("/api/save-json", post(|| async { "/api/save-json" }));
    for path in ["/api/state", "/review", "/api/history", "/api/save-json"] {
        let router = shell_router(inner.clone());
        let resp = router
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(path)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(std::str::from_utf8(&body).unwrap(), path);
    }
}

#[test]
fn gui_page_desktop_flag() {
    let browser_page = build_gui_html(false);
    assert!(!browser_page.contains("window.__desktopShell=true"));
    let desktop_page = build_gui_html(true);
    assert!(desktop_page.contains("window.__desktopShell=true"));
    assert!(desktop_page.contains("</body>"));
    assert!(desktop_page.contains("</html>"));
    assert_eq!(desktop_page.matches("<html").count(), 1);
}

#[test]
fn failure_page_escapes_html() {
    let html = failure_page_html("Steam 未运行 <坏>&");
    assert!(html.contains("Steam 未运行 &lt;坏&gt;&amp;"));
}

#[test]
fn window_icon_decodes_from_embedded_ico() {
    assert!(load_window_icon().is_some());
}
