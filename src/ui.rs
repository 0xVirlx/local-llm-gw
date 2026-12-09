//! Embedded production web UI: a single self-contained HTML document
//! (inline CSS + JS, zero external assets) served at `GET /` and `GET /ui`.
//! Merged into the main router in [`crate::proxy::build_router`].

use axum::Router;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use std::sync::Arc;

use crate::proxy::AppState;

/// The whole UI, baked into the binary at compile time.
pub const INDEX_HTML: &str = include_str!("ui/index.html");

/// UI routes. No extractors need state (the page is static; all data flows
/// through the `/admin/*` JSON API from the browser).
pub fn ui_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/", get(ui_index))
        .route("/ui", get(ui_index))
}

async fn ui_index() -> Response {
    (
        [
            (axum::http::header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (axum::http::header::CACHE_CONTROL, "no-cache"),
        ],
        INDEX_HTML,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::discovery::CatalogSnapshot;
    use crate::loki::LokiShipper;
    use crate::metrics::Metrics;
    use axum::body::{Body, to_bytes};
    use axum::http::{Request, StatusCode};
    use std::time::Instant;
    use tokio::sync::{Mutex, RwLock};
    use tower::ServiceExt;

    fn test_app() -> Router {
        let path =
            std::env::temp_dir().join(format!("local-llm-gw-ui-test-{}.toml", std::process::id()));
        std::fs::write(&path, "listen = \"127.0.0.1:8318\"\n").unwrap();
        let cfg = Config::load_from_path(&path).unwrap();
        let state = Arc::new(AppState {
            config_path: path,
            config: RwLock::new(cfg),
            config_write_lock: Mutex::new(()),
            catalog: RwLock::new(CatalogSnapshot::default()),
            client: reqwest::Client::new(),
            metrics: Metrics::default(),
            loki: RwLock::new(LokiShipper::new(reqwest::Client::new(), None)),
            started_at: Instant::now(),
        });
        ui_routes().with_state(state)
    }

    #[tokio::test]
    async fn serves_html_at_root_and_ui() {
        let app = test_app();
        for uri in ["/", "/ui"] {
            let req = Request::builder()
                .method("GET")
                .uri(uri)
                .body(Body::empty())
                .unwrap();
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "GET {uri}");
            assert_eq!(
                resp.headers().get("content-type").unwrap(),
                "text/html; charset=utf-8"
            );
            assert_eq!(resp.headers().get("cache-control").unwrap(), "no-cache");
            let bytes = to_bytes(resp.into_body(), 4 * 1024 * 1024).await.unwrap();
            let text = String::from_utf8_lossy(&bytes).to_string();
            assert!(text.contains("LOCAL_LLM_GW"), "GET {uri} missing brand");
            assert!(text.contains("<!doctype html>"), "GET {uri} not html");
        }
    }

    #[test]
    fn index_html_is_self_contained() {
        // No external assets may ever be referenced: the binary must work
        // fully airgapped.
        for needle in [
            "<script src=",
            "<link rel=\"stylesheet\"",
            "@import",
            "cdn.jsdelivr",
            "unpkg.com",
            "fonts.googleapis",
        ] {
            assert!(
                !INDEX_HTML.contains(needle),
                "index.html references external asset: {needle}"
            );
        }
        assert!(INDEX_HTML.contains("LOCAL_LLM_GW"));
        assert!(INDEX_HTML.contains("/admin/state"));
    }
}
