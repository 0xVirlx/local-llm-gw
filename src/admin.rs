use crate::config::{BackendConfig, Config, LokiConfig, ModelOverride};
use crate::discovery::refresh_catalog;
use crate::loki::LokiShipper;
use crate::proxy::{AppState, check_auth, json_error};
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;

/// Admin JSON API used by the operator UI. Merged into the main router in
/// [`crate::proxy::build_router`]; every route except `/admin/auth-status`
/// enforces `check_auth`.
pub fn admin_routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/admin/auth-status", get(auth_status))
        .route("/admin/state", get(admin_state))
        .route("/admin/backends", post(create_backend))
        .route(
            "/admin/backends/{name}",
            put(update_backend).delete(delete_backend),
        )
        .route("/admin/backends/{name}/probe", post(probe_backend))
        .route(
            "/admin/backends/{name}/overrides/{*model_id}",
            put(set_model_override).delete(delete_model_override),
        )
        .route("/admin/loki", put(set_loki))
        .route("/admin/grafana/dashboard.json", get(grafana_dashboard))
}

#[allow(clippy::result_large_err)]
async fn authed_config(state: &Arc<AppState>, headers: &HeaderMap) -> Result<Config, Response> {
    let cfg = state.config.read().await.clone();
    check_auth(&cfg, headers)?;
    Ok(cfg)
}

/// GET /admin/auth-status — the only unauthenticated admin route, so the UI
/// can decide whether to prompt for an API key before anything else.
async fn auth_status(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let cfg = state.config.read().await;
    Json(json!({ "auth_required": !cfg.api_keys.is_empty() }))
}

#[derive(Debug, Deserialize)]
struct StateQuery {
    window: Option<String>,
}

/// `?window=15m|1h|6h|24h`, default `1h`. Anything else falls back to 60
/// minutes; a bare number is read as minutes.
fn window_mins(window: Option<&str>) -> u64 {
    match window.map(str::trim) {
        Some("15m") => 15,
        Some("1h") | None => 60,
        Some("6h") => 360,
        Some("24h") => 1440,
        Some(other) => other.parse::<u64>().unwrap_or(60),
    }
}

/// One backend as the UI sees it: sanitized config fields flattened with its
/// optional health block. Never carries the raw `api_key`.
#[derive(serde::Serialize)]
struct BackendView<'a> {
    #[serde(flatten)]
    backend: crate::config::SanitizedBackendConfig,
    health: Option<&'a crate::discovery::BackendHealth>,
}

/// GET /admin/state — everything the dashboard renders in one round trip.
async fn admin_state(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<StateQuery>,
) -> Response {
    let cfg = match authed_config(&state, &headers).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };

    let cat = state.catalog.read().await;
    let backends: Vec<BackendView<'_>> = cfg
        .backends
        .iter()
        .map(|b| BackendView {
            backend: b.sanitized(),
            health: cat.backends.iter().find(|h| h.name == b.name),
        })
        .collect();
    let models: Vec<Value> = cat
        .models
        .iter()
        .map(|m| {
            json!({
                "public_id": m.public_id,
                "upstream_id": m.upstream_id,
                "backend_name": m.backend_name,
                "raw": m.raw,
            })
        })
        .collect();

    Json(json!({
        "uptime_secs": state.started_at.elapsed().as_secs(),
        "listen": cfg.listen,
        "config_writable": Config::is_writable(&state.config_path),
        "auth_required": !cfg.api_keys.is_empty(),
        "discovery_interval_secs": cfg.discovery_interval_secs,
        "stream_keepalive_secs": cfg.stream_keepalive_secs,
        "request_timeout_secs": cfg.request_timeout_secs,
        "inject_stream_usage": cfg.inject_stream_usage,
        "loki": cfg.loki,
        "backends": backends,
        "models": models,
        "updated_unix": cat.updated_unix,
        "telemetry": state.metrics.snapshot(window_mins(q.window.as_deref())),
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
struct CreateBackendRequest {
    name: String,
    base_url: String,
    #[serde(default)]
    api_key: Option<String>,
    #[serde(default)]
    api_key_env: Option<String>,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    strip_prefix: Option<bool>,
    #[serde(default)]
    discovery_timeout_secs: Option<u64>,
    #[serde(default)]
    extra_headers: Option<HashMap<String, String>>,
    #[serde(default)]
    model_overrides: Option<HashMap<String, ModelOverride>>,
}

#[derive(Debug, Deserialize)]
struct UpdateBackendRequest {
    #[serde(default)]
    base_url: Option<String>,
    #[serde(default)]
    api_key: Option<String>,
    #[serde(default)]
    clear_api_key: Option<bool>,
    #[serde(default)]
    api_key_env: Option<String>,
    #[serde(default)]
    clear_api_key_env: Option<bool>,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    strip_prefix: Option<bool>,
    #[serde(default)]
    discovery_timeout_secs: Option<u64>,
    #[serde(default)]
    extra_headers: Option<HashMap<String, String>>,
    #[serde(default)]
    model_overrides: Option<HashMap<String, ModelOverride>>,
}

/// Validate + atomically persist `new_cfg`, then refresh the live config and
/// catalog. Returns the refreshed catalog snapshot, or the error response.
#[allow(clippy::result_large_err)]
async fn persist_and_refresh(
    state: &Arc<AppState>,
    new_cfg: &Config,
) -> Result<crate::discovery::CatalogSnapshot, Response> {
    if let Err(e) = new_cfg.validate() {
        return Err(json_error(
            axum::http::StatusCode::BAD_REQUEST,
            "invalid_config",
            &e,
        ));
    }
    if let Err(e) = new_cfg.save_atomic(&state.config_path) {
        if !Config::is_writable(&state.config_path) {
            return Err(json_error(
                axum::http::StatusCode::CONFLICT,
                "config_read_only",
                &format!(
                    "config file {} is read-only: {e}",
                    state.config_path.display()
                ),
            ));
        }
        return Err(json_error(
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "config_save_error",
            &e,
        ));
    }
    let prev = state.catalog.read().await.clone();
    let next = refresh_catalog(&state.client, new_cfg, &prev).await;
    *state.config.write().await = new_cfg.clone();
    *state.catalog.write().await = next.clone();
    Ok(next)
}

/// POST /admin/backends
async fn create_backend(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<CreateBackendRequest>,
) -> Response {
    if let Err(resp) = authed_config(&state, &headers).await {
        return resp;
    }
    let _guard = state.config_write_lock.lock().await;

    let mut new_cfg = state.config.read().await.clone();
    if new_cfg.backends.iter().any(|b| b.name == req.name.trim()) {
        return json_error(
            axum::http::StatusCode::BAD_REQUEST,
            "invalid_config",
            &format!("backend '{}' already exists", req.name.trim()),
        );
    }
    new_cfg.backends.push(BackendConfig {
        name: req.name.trim().to_string(),
        base_url: req.base_url.trim().to_string(),
        api_key: req.api_key.filter(|s| !s.trim().is_empty()),
        api_key_env: req.api_key_env.filter(|s| !s.trim().is_empty()),
        enabled: req.enabled.unwrap_or(true),
        strip_prefix: req.strip_prefix.unwrap_or(true),
        discovery_timeout_secs: req.discovery_timeout_secs.unwrap_or(5),
        extra_headers: req.extra_headers.unwrap_or_default(),
        model_overrides: req.model_overrides.unwrap_or_default(),
    });

    let catalog = match persist_and_refresh(&state, &new_cfg).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let backend = new_cfg.backends.last().expect("just pushed").sanitized();
    let health = catalog
        .backends
        .iter()
        .find(|h| h.name == backend.name)
        .cloned();
    (
        axum::http::StatusCode::CREATED,
        Json(json!({
            "backend": backend,
            "health": health,
            "discovered_models": catalog.models.len(),
        })),
    )
        .into_response()
}

/// PUT /admin/backends/{name}
async fn update_backend(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(name): Path<String>,
    Json(req): Json<UpdateBackendRequest>,
) -> Response {
    if let Err(resp) = authed_config(&state, &headers).await {
        return resp;
    }
    let _guard = state.config_write_lock.lock().await;

    let mut new_cfg = state.config.read().await.clone();
    let backend = match new_cfg.backends.iter_mut().find(|b| b.name == name) {
        Some(b) => b,
        None => {
            return json_error(
                axum::http::StatusCode::NOT_FOUND,
                "backend_not_found",
                &format!("backend '{name}' not found"),
            );
        }
    };

    if let Some(url) = req.base_url.filter(|s| !s.trim().is_empty()) {
        backend.base_url = url.trim().to_string();
    }
    // Keep the existing secret unless a non-empty value or an explicit
    // clear is supplied.
    if req.clear_api_key == Some(true) {
        backend.api_key = None;
    } else if let Some(key) = req.api_key.filter(|s| !s.trim().is_empty()) {
        backend.api_key = Some(key);
    }
    if req.clear_api_key_env == Some(true) {
        backend.api_key_env = None;
    } else if let Some(env) = req.api_key_env.filter(|s| !s.trim().is_empty()) {
        backend.api_key_env = Some(env);
    }
    if let Some(v) = req.enabled {
        backend.enabled = v;
    }
    if let Some(v) = req.strip_prefix {
        backend.strip_prefix = v;
    }
    if let Some(v) = req.discovery_timeout_secs {
        backend.discovery_timeout_secs = v;
    }
    if let Some(v) = req.extra_headers {
        backend.extra_headers = v;
    }
    if let Some(v) = req.model_overrides {
        backend.model_overrides = v;
    }

    let catalog = match persist_and_refresh(&state, &new_cfg).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let updated = new_cfg
        .backends
        .iter()
        .find(|b| b.name == name)
        .expect("existence checked above");
    let health = catalog.backends.iter().find(|h| h.name == name).cloned();
    Json(json!({
        "backend": updated.sanitized(),
        "health": health,
    }))
    .into_response()
}

/// DELETE /admin/backends/{name}
async fn delete_backend(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Response {
    if let Err(resp) = authed_config(&state, &headers).await {
        return resp;
    }
    let _guard = state.config_write_lock.lock().await;

    let mut new_cfg = state.config.read().await.clone();
    let before = new_cfg.backends.len();
    new_cfg.backends.retain(|b| b.name != name);
    if new_cfg.backends.len() == before {
        return json_error(
            axum::http::StatusCode::NOT_FOUND,
            "backend_not_found",
            &format!("backend '{name}' not found"),
        );
    }

    let catalog = match persist_and_refresh(&state, &new_cfg).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    Json(json!({
        "deleted": name,
        "discovered_models": catalog.models.len(),
    }))
    .into_response()
}

/// POST /admin/backends/{name}/probe — re-discover and report live health.
async fn probe_backend(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Response {
    let cfg = match authed_config(&state, &headers).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    if !cfg.backends.iter().any(|b| b.name == name) {
        return json_error(
            axum::http::StatusCode::NOT_FOUND,
            "backend_not_found",
            &format!("backend '{name}' not found"),
        );
    }

    let prev = state.catalog.read().await.clone();
    let next = refresh_catalog(&state.client, &cfg, &prev).await;
    let health = next.backends.iter().find(|h| h.name == name).cloned();
    let models: Vec<String> = next
        .models
        .iter()
        .filter(|m| m.backend_name == name)
        .map(|m| m.public_id.clone())
        .collect();
    *state.catalog.write().await = next;
    Json(json!({
        "backend": name,
        "health": health,
        "models": models,
    }))
    .into_response()
}

/// Normalize a wildcard model id: Axum may hand it over with a leading '/'.
fn normalize_model_id(model_id: &str) -> String {
    model_id.trim().trim_start_matches('/').to_string()
}

/// PUT /admin/backends/{name}/overrides/{*model_id}
async fn set_model_override(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path((name, model_id)): Path<(String, String)>,
    Json(ov): Json<ModelOverride>,
) -> Response {
    if let Err(resp) = authed_config(&state, &headers).await {
        return resp;
    }
    let model_id = normalize_model_id(&model_id);
    if model_id.is_empty() {
        return json_error(
            axum::http::StatusCode::BAD_REQUEST,
            "invalid_config",
            "model id must not be empty",
        );
    }
    let _guard = state.config_write_lock.lock().await;

    let mut new_cfg = state.config.read().await.clone();
    let backend = match new_cfg.backends.iter_mut().find(|b| b.name == name) {
        Some(b) => b,
        None => {
            return json_error(
                axum::http::StatusCode::NOT_FOUND,
                "backend_not_found",
                &format!("backend '{name}' not found"),
            );
        }
    };
    backend.model_overrides.insert(model_id.clone(), ov);

    match persist_and_refresh(&state, &new_cfg).await {
        Ok(_) => Json(json!({ "ok": true, "model_id": model_id })).into_response(),
        Err(resp) => resp,
    }
}

/// DELETE /admin/backends/{name}/overrides/{*model_id}
async fn delete_model_override(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Path((name, model_id)): Path<(String, String)>,
) -> Response {
    if let Err(resp) = authed_config(&state, &headers).await {
        return resp;
    }
    let model_id = normalize_model_id(&model_id);
    let _guard = state.config_write_lock.lock().await;

    let mut new_cfg = state.config.read().await.clone();
    let backend = match new_cfg.backends.iter_mut().find(|b| b.name == name) {
        Some(b) => b,
        None => {
            return json_error(
                axum::http::StatusCode::NOT_FOUND,
                "backend_not_found",
                &format!("backend '{name}' not found"),
            );
        }
    };
    if backend.model_overrides.remove(&model_id).is_none() {
        return json_error(
            axum::http::StatusCode::NOT_FOUND,
            "override_not_found",
            &format!("no override for model '{model_id}' on backend '{name}'"),
        );
    }

    match persist_and_refresh(&state, &new_cfg).await {
        Ok(_) => Json(json!({ "deleted": model_id })).into_response(),
        Err(resp) => resp,
    }
}

#[derive(Debug, Deserialize)]
struct LokiRequest {
    enabled: bool,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    job: Option<String>,
}

/// PUT /admin/loki — enable/disable Loki shipping and hot-swap the shipper.
async fn set_loki(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(req): Json<LokiRequest>,
) -> Response {
    if let Err(resp) = authed_config(&state, &headers).await {
        return resp;
    }
    let _guard = state.config_write_lock.lock().await;

    let mut new_cfg = state.config.read().await.clone();
    if req.enabled {
        let url = req.url.unwrap_or_default();
        let trimmed = url.trim();
        if !trimmed.starts_with("http://") && !trimmed.starts_with("https://") {
            return json_error(
                axum::http::StatusCode::BAD_REQUEST,
                "invalid_config",
                "loki url must be a non-empty http:// or https:// address",
            );
        }
        let job = req
            .job
            .map(|j| j.trim().to_string())
            .filter(|j| !j.is_empty())
            .unwrap_or_else(|| "local-llm-gw".to_string());
        new_cfg.loki = Some(LokiConfig {
            url: trimmed.to_string(),
            job,
        });
    } else {
        new_cfg.loki = None;
    }

    if let Err(e) = new_cfg.validate() {
        return json_error(axum::http::StatusCode::BAD_REQUEST, "invalid_config", &e);
    }
    if let Err(e) = new_cfg.save_atomic(&state.config_path) {
        return json_error(
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            "config_save_error",
            &e,
        );
    }
    *state.config.write().await = new_cfg.clone();
    *state.loki.write().await = LokiShipper::new(state.client.clone(), new_cfg.loki.clone());
    Json(json!({ "loki": new_cfg.loki })).into_response()
}

/// GET /admin/grafana/dashboard.json — importable Grafana dashboard over the
/// `local_gw_*` metrics this gateway exposes on /metrics.
async fn grafana_dashboard(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    if let Err(resp) = authed_config(&state, &headers).await {
        return resp;
    }
    let body = serde_json::to_string_pretty(&grafana_dashboard_json())
        .unwrap_or_else(|_| "{}".to_string());
    (
        axum::http::StatusCode::OK,
        [
            (axum::http::header::CONTENT_TYPE, "application/json"),
            (
                axum::http::header::CONTENT_DISPOSITION,
                "attachment; filename=\"local-llm-gw-grafana-dashboard.json\"",
            ),
        ],
        body,
    )
        .into_response()
}

fn grafana_panel(
    id: i32,
    title: &str,
    panel_type: &str,
    expr: &str,
    x: i32,
    y: i32,
    unit: &str,
) -> Value {
    json!({
        "id": id,
        "type": panel_type,
        "title": title,
        "datasource": { "type": "prometheus", "uid": "${DS_PROMETHEUS}" },
        "gridPos": { "h": 8, "w": 12, "x": x, "y": y },
        "targets": [ { "refId": "A", "expr": expr } ],
        "fieldConfig": {
            "defaults": { "unit": unit },
            "overrides": []
        },
        "options": {
            "reduceOptions": { "calcs": ["lastNotNull"], "fields": "", "values": false },
            "showLegend": true
        }
    })
}

fn grafana_dashboard_json() -> Value {
    json!({
        "uid": "local-llm-gw",
        "title": "local-llm-gw — Local LLM Gateway",
        "schemaVersion": 39,
        "version": 1,
        "refresh": "30s",
        "time": { "from": "now-1h", "to": "now" },
        "panels": [
            grafana_panel(1, "Backends Up", "stat", "sum(local_gw_backend_up)", 0, 0, "none"),
            grafana_panel(2, "Discovered Models", "stat", "sum(local_gw_discovered_models)", 12, 0, "none"),
            grafana_panel(3, "Request Rate (req/min)", "stat",
                "sum(rate(local_gw_requests_total[5m])) * 60", 0, 8, "reqmin"),
            grafana_panel(4, "Error Rate", "stat",
                "sum(rate(local_gw_requests_total{status=~\"4..|5..\"}[5m])) / clamp_min(sum(rate(local_gw_requests_total[5m])), 0.001)",
                12, 8, "percentunit"),
            grafana_panel(5, "Throughput tok/s by Model", "timeseries",
                "sum by (model) (rate(local_gw_tokens_total{kind=\"completion\"}[5m])) / clamp_min(sum by (model) (rate(local_gw_generation_duration_seconds_total[5m])), 0.001)",
                0, 16, "cps"),
            grafana_panel(6, "Average TTFT (ms) by Model", "timeseries",
                "1000 * sum by (model) (rate(local_gw_ttft_seconds_sum[5m])) / clamp_min(sum by (model) (rate(local_gw_ttft_seconds_count[5m])), 0.001)",
                12, 16, "ms"),
            grafana_panel(7, "Token Breakdown by Kind", "timeseries",
                "sum by (kind) (increase(local_gw_tokens_total[$__rate_interval]))", 0, 24, "short"),
            grafana_panel(8, "Requests by Client Harness", "timeseries",
                "sum by (harness) (increase(local_gw_requests_total[$__rate_interval]))", 12, 24, "short"),
        ],
        "templating": {
            "list": [
                {
                    "name": "DS_PROMETHEUS",
                    "label": "Prometheus",
                    "type": "datasource",
                    "query": "prometheus",
                    "current": {}
                }
            ]
        }
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::discovery::CatalogSnapshot;
    use crate::metrics::Metrics;
    use axum::body::{Body, to_bytes};
    use axum::http::{Method, Request, StatusCode};
    use std::path::PathBuf;
    use std::time::Instant;
    use tokio::sync::{Mutex, RwLock};
    use tower::ServiceExt;

    const BASE_TOML: &str = "listen = \"127.0.0.1:8318\"\n";

    fn temp_config_path(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!(
            "local-llm-gw-admin-{tag}-{}-{nanos}.toml",
            std::process::id()
        ))
    }

    fn test_state(toml: &str) -> (Arc<AppState>, PathBuf) {
        let path = temp_config_path("state");
        std::fs::write(&path, toml).unwrap();
        let cfg = Config::load_from_path(&path).unwrap();
        let state = Arc::new(AppState {
            config_path: path.clone(),
            config: RwLock::new(cfg),
            config_write_lock: Mutex::new(()),
            catalog: RwLock::new(CatalogSnapshot::default()),
            client: reqwest::Client::new(),
            metrics: Metrics::default(),
            loki: RwLock::new(LokiShipper::new(reqwest::Client::new(), None)),
            started_at: Instant::now(),
        });
        (state, path)
    }

    fn router(state: Arc<AppState>) -> Router {
        Router::new().merge(admin_routes()).with_state(state)
    }

    fn request(
        method: Method,
        uri: &str,
        auth: Option<&str>,
        body: Option<Value>,
    ) -> Request<Body> {
        let mut builder = Request::builder().method(method).uri(uri);
        if let Some(key) = auth {
            builder = builder.header("authorization", format!("Bearer {key}"));
        }
        let mut payload = Vec::new();
        if let Some(b) = body {
            builder = builder.header("content-type", "application/json");
            payload = serde_json::to_vec(&b).unwrap();
        }
        builder.body(Body::from(payload)).unwrap()
    }

    async fn send(app: Router, req: Request<Body>) -> (StatusCode, Value, String) {
        let resp = app.oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = to_bytes(resp.into_body(), 4 * 1024 * 1024).await.unwrap();
        let text = String::from_utf8_lossy(&bytes).to_string();
        let value = serde_json::from_str(&text).unwrap_or(Value::Null);
        (status, value, text)
    }

    #[tokio::test]
    async fn auth_status_is_open_and_state_requires_auth() {
        let toml = "api_keys = [\"test-admin-key\"]\n\
[[backends]]\n\
name = \"local-llama\"\n\
base_url = \"http://127.0.0.1:8080/v1\"\n";
        let (state, path) = test_state(toml);
        let app = router(state.clone());

        // Unauthenticated auth-status works and reports auth_required.
        let req = request(Method::GET, "/admin/auth-status", None, None);
        let (status, body, _) = send(app.clone(), req).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["auth_required"], Value::Bool(true));

        // State without credentials -> 401; wrong key -> 401.
        let req = request(Method::GET, "/admin/state", None, None);
        let (status, _, _) = send(app.clone(), req).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let req = request(Method::GET, "/admin/state", Some("nope"), None);
        let (status, _, _) = send(app.clone(), req).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        // Valid Bearer key -> 200 with the expected shape.
        let req = request(Method::GET, "/admin/state", Some("test-admin-key"), None);
        let (status, body, _) = send(app.clone(), req).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["auth_required"], Value::Bool(true));
        assert_eq!(body["listen"], Value::String("127.0.0.1:8318".into()));
        assert_eq!(body["config_writable"], Value::Bool(true));
        assert!(body["telemetry"]["requests"].is_number());
        assert!(body["backends"].is_array());
        assert_eq!(
            body["backends"][0]["name"],
            Value::String("local-llama".into())
        );
        assert_eq!(body["backends"][0]["health"], Value::Null);

        // x-api-key header is accepted too.
        let req = Request::builder()
            .method(Method::GET)
            .uri("/admin/state")
            .header("x-api-key", "test-admin-key")
            .body(Body::empty())
            .unwrap();
        let (status, _, _) = send(app, req).await;
        assert_eq!(status, StatusCode::OK);

        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn state_never_leaks_backend_api_key() {
        let toml = "[[backends]]\n\
name = \"local-llama\"\n\
base_url = \"http://127.0.0.1:8080/v1\"\n\
api_key = \"super-secret-local-key\"\n\
api_key_env = \"LOCAL_LLM_GW_KEY\"\n";
        let (state, path) = test_state(toml);

        let req = request(Method::GET, "/admin/state", None, None);
        let (status, body, text) = send(router(state), req).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            !text.contains("super-secret-local-key"),
            "api key leaked into response"
        );
        assert_eq!(body["backends"][0]["has_api_key"], Value::Bool(true));
        assert_eq!(
            body["backends"][0]["api_key_env"],
            Value::String("LOCAL_LLM_GW_KEY".into())
        );
        assert!(body["backends"][0].get("api_key").is_none());

        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn backend_lifecycle_persists_to_disk() {
        let (state, path) = test_state(BASE_TOML);
        let app = router(state.clone());

        // POST create
        let body_in = json!({
            "name": "local-llama",
            "base_url": "http://127.0.0.1:8080/v1",
            "api_key": "local-dev"
        });
        let req = request(Method::POST, "/admin/backends", None, Some(body_in));
        let (status, body, _) = send(app.clone(), req).await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(body["backend"]["name"], Value::String("local-llama".into()));
        assert_eq!(body["backend"]["has_api_key"], Value::Bool(true));
        assert!(body.get("health").is_some());
        assert!(body["discovered_models"].is_number());

        let on_disk = std::fs::read_to_string(&path).unwrap();
        assert!(on_disk.contains("local-llama"));
        assert!(on_disk.contains("local-dev"));

        // Duplicate create -> 400
        let dup = json!({ "name": "local-llama", "base_url": "http://127.0.0.1:8081/v1" });
        let req = request(Method::POST, "/admin/backends", None, Some(dup));
        let (status, _, _) = send(app.clone(), req).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        // PUT: disable, api_key preserved when not supplied
        let upd = json!({ "enabled": false });
        let req = request(Method::PUT, "/admin/backends/local-llama", None, Some(upd));
        let (status, body, _) = send(app.clone(), req).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["backend"]["enabled"], Value::Bool(false));
        assert_eq!(body["backend"]["has_api_key"], Value::Bool(true));
        let on_disk = std::fs::read_to_string(&path).unwrap();
        assert!(
            on_disk.contains("local-dev"),
            "api_key must survive an update"
        );
        assert!(on_disk.contains("enabled = false"));

        // PUT model override
        let ov = json!({ "display_name": "Llama 3.3 70B", "context_length": 65536 });
        let req = request(
            Method::PUT,
            "/admin/backends/local-llama/overrides/llama-3.3-70b-instruct",
            None,
            Some(ov),
        );
        let (status, _, _) = send(app.clone(), req).await;
        assert_eq!(status, StatusCode::OK);
        let on_disk = std::fs::read_to_string(&path).unwrap();
        assert!(on_disk.contains("llama-3.3-70b-instruct"));
        assert!(on_disk.contains("65536"));

        // PUT override for a missing backend -> 404
        let ov = json!({ "display_name": "x" });
        let req = request(
            Method::PUT,
            "/admin/backends/no-such/overrides/x",
            None,
            Some(ov),
        );
        let (status, _, _) = send(app.clone(), req).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // DELETE model override, then again -> 404 override_not_found
        let req = request(
            Method::DELETE,
            "/admin/backends/local-llama/overrides/llama-3.3-70b-instruct",
            None,
            None,
        );
        let (status, body, _) = send(app.clone(), req).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body["deleted"],
            Value::String("llama-3.3-70b-instruct".into())
        );
        let req = request(
            Method::DELETE,
            "/admin/backends/local-llama/overrides/llama-3.3-70b-instruct",
            None,
            None,
        );
        let (status, _, _) = send(app.clone(), req).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // DELETE backend, then again -> 404 backend_not_found
        let req = request(Method::DELETE, "/admin/backends/local-llama", None, None);
        let (status, body, _) = send(app.clone(), req).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["deleted"], Value::String("local-llama".into()));
        let req = request(Method::DELETE, "/admin/backends/local-llama", None, None);
        let (status, _, _) = send(app.clone(), req).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let on_disk = std::fs::read_to_string(&path).unwrap();
        assert!(
            !on_disk.contains("local-llama"),
            "backend must be removed from disk"
        );
        let live = state.config.read().await;
        assert!(live.backends.is_empty());

        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn loki_enable_disable_persists() {
        let (state, path) = test_state(BASE_TOML);
        let app = router(state.clone());

        // Enabled without a url -> 400
        let req = request(
            Method::PUT,
            "/admin/loki",
            None,
            Some(json!({ "enabled": true })),
        );
        let (status, _, _) = send(app.clone(), req).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        // Enable
        let body_in = json!({ "enabled": true, "url": "http://127.0.0.1:3100/loki/api/v1/push" });
        let req = request(Method::PUT, "/admin/loki", None, Some(body_in));
        let (status, body, _) = send(app.clone(), req).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["loki"]["job"], Value::String("local-llm-gw".into()));
        let on_disk = std::fs::read_to_string(&path).unwrap();
        assert!(on_disk.contains("[loki]"));
        assert!(state.config.read().await.loki.is_some());

        // Disable
        let req = request(
            Method::PUT,
            "/admin/loki",
            None,
            Some(json!({ "enabled": false })),
        );
        let (status, body, _) = send(app.clone(), req).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body["loki"].is_null());
        let on_disk = std::fs::read_to_string(&path).unwrap();
        assert!(!on_disk.contains("loki"));
        assert!(state.config.read().await.loki.is_none());

        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn grafana_dashboard_is_valid_and_complete() {
        let (state, path) = test_state(BASE_TOML);
        let req = request(Method::GET, "/admin/grafana/dashboard.json", None, None);
        let resp = router(state).oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get("content-type").unwrap(),
            "application/json"
        );
        assert_eq!(
            resp.headers()
                .get("content-disposition")
                .unwrap()
                .to_str()
                .unwrap(),
            "attachment; filename=\"local-llm-gw-grafana-dashboard.json\""
        );

        let bytes = to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
        let text = String::from_utf8_lossy(&bytes).to_string();
        let v: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["schemaVersion"], Value::from(39));
        assert_eq!(v["uid"], Value::String("local-llm-gw".into()));
        assert_eq!(
            v["title"],
            Value::String("local-llm-gw — Local LLM Gateway".into())
        );
        assert_eq!(
            v["templating"]["list"][0]["name"],
            Value::String("DS_PROMETHEUS".into())
        );
        for needle in [
            "local_gw_requests_total",
            "local_gw_tokens_total",
            "local_gw_ttft_seconds_sum",
            "local_gw_backend_up",
            "local_gw_discovered_models",
            "local_gw_generation_duration_seconds_total",
        ] {
            assert!(text.contains(needle), "dashboard missing {needle}");
        }
        assert_eq!(v["panels"].as_array().unwrap().len(), 8);

        let _ = std::fs::remove_file(path);
    }
}
