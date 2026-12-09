use crate::config::{BackendConfig, Config};
use crate::discovery::{CatalogSnapshot, refresh_catalog};
use crate::loki::{LokiShipper, UsageEvent};
use crate::metrics::{Metrics, RequestRecord, TokenUsage, generation_tokens_per_sec};
use axum::body::Body;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use bytes::Bytes;
use futures_util::StreamExt;
use reqwest::Client;
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{RwLock, mpsc};
use tracing::{error, info, warn};

pub struct AppState {
    pub config_path: PathBuf,
    pub config: RwLock<Config>,
    /// Serializes config writes so two saves cannot interleave.
    pub config_write_lock: tokio::sync::Mutex<()>,
    pub catalog: RwLock<CatalogSnapshot>,
    pub client: Client,
    pub metrics: Metrics,
    pub loki: RwLock<LokiShipper>,
    pub started_at: Instant,
}

pub fn build_router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/metrics", get(prometheus_metrics))
        .route("/admin/refresh", post(admin_refresh))
        .route("/admin/reload", post(admin_reload))
        .route("/v1/models", get(list_models))
        .route("/v1/models/{*id}", get(get_model))
        .route("/v1/chat/completions", post(proxy_chat_completions))
        .route("/v1/completions", post(proxy_completions))
        .route("/v1/embeddings", post(proxy_embeddings))
        .route("/v1/responses", post(proxy_responses))
        .route("/v1/messages", post(proxy_messages))
        .merge(crate::admin::admin_routes())
        .merge(crate::ui::ui_routes())
        .with_state(state)
}

#[allow(clippy::result_large_err)]
pub(crate) fn check_auth(cfg: &Config, headers: &HeaderMap) -> Result<(), Response> {
    if cfg.api_keys.is_empty() {
        return Ok(());
    }
    let token = headers
        .get(http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .or_else(|| headers.get("x-api-key").and_then(|v| v.to_str().ok()));

    match token {
        Some(t) if cfg.api_keys.iter().any(|k| k == t) => Ok(()),
        _ => Err(json_error(
            StatusCode::UNAUTHORIZED,
            "invalid_api_key",
            "missing or invalid API key",
        )),
    }
}

pub(crate) fn json_error(status: StatusCode, code: &str, msg: &str) -> Response {
    (
        status,
        Json(json!({
            "error": {
                "message": msg,
                "type": "gateway_error",
                "code": code
            }
        })),
    )
        .into_response()
}

fn header_or(headers: &HeaderMap, name: &str, default: &str) -> String {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(default)
        .to_string()
}

async fn healthz(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let cat = state.catalog.read().await.clone();
    let any_up = cat.backends.iter().any(|b| b.up);
    let status = if any_up {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (
        status,
        Json(json!({
            "status": if any_up { "ok" } else { "degraded" },
            "uptime_secs": state.started_at.elapsed().as_secs(),
            "discovered_models": cat.models.len(),
            "updated_unix": cat.updated_unix,
            "backends": cat.backends,
        })),
    )
}

async fn prometheus_metrics(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let cat = state.catalog.read().await.clone();
    let body = state.metrics.render_prometheus(&cat);
    (
        StatusCode::OK,
        [(
            http::header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        body,
    )
}

async fn admin_refresh(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let cfg = state.config.read().await.clone();
    if let Err(resp) = check_auth(&cfg, &headers) {
        return resp;
    }
    let prev = state.catalog.read().await.clone();
    let next = refresh_catalog(&state.client, &cfg, &prev).await;
    let count = next.models.len();
    let backends = next.backends.clone();
    *state.catalog.write().await = next;
    Json(json!({
        "refreshed": true,
        "discovered_models": count,
        "backends": backends,
    }))
    .into_response()
}

async fn admin_reload(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let cfg = state.config.read().await.clone();
    if let Err(resp) = check_auth(&cfg, &headers) {
        return resp;
    }
    match reload_config_safe(&state).await {
        Ok(models) => Json(json!({
            "reloaded": true,
            "discovered_models": models,
        }))
        .into_response(),
        Err(e) => json_error(StatusCode::BAD_REQUEST, "invalid_config", &e),
    }
}

pub async fn reload_config_safe(state: &Arc<AppState>) -> Result<usize, String> {
    let new_cfg = Config::load_from_path(&state.config_path)?;
    let prev = state.catalog.read().await.clone();
    let next = refresh_catalog(&state.client, &new_cfg, &prev).await;
    let count = next.models.len();
    let new_loki = LokiShipper::new(state.client.clone(), new_cfg.loki.clone());
    *state.config.write().await = new_cfg;
    *state.catalog.write().await = next;
    *state.loki.write().await = new_loki;
    info!(models = count, "config reloaded safely");
    Ok(count)
}

#[derive(Deserialize)]
struct ModelsQuery {
    refresh: Option<u8>,
}

async fn list_models(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<ModelsQuery>,
) -> Response {
    let cfg = state.config.read().await.clone();
    if let Err(resp) = check_auth(&cfg, &headers) {
        return resp;
    }
    if q.refresh == Some(1) {
        let prev = state.catalog.read().await.clone();
        let next = refresh_catalog(&state.client, &cfg, &prev).await;
        *state.catalog.write().await = next;
    }
    let cat = state.catalog.read().await;
    let data: Vec<Value> = cat.models.iter().map(|m| m.raw.clone()).collect();
    Json(json!({
        "object": "list",
        "data": data,
    }))
    .into_response()
}

async fn get_model(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let cfg = state.config.read().await.clone();
    if let Err(resp) = check_auth(&cfg, &headers) {
        return resp;
    }
    let cat = state.catalog.read().await;
    match cat.resolve_model(&id) {
        Some(m) => Json(m.raw.clone()).into_response(),
        None => json_error(
            StatusCode::NOT_FOUND,
            "model_not_found",
            &format!("model '{id}' not found in discovered catalog"),
        ),
    }
}

async fn proxy_chat_completions(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    proxy_json_endpoint(state, headers, "/chat/completions", body).await
}

async fn proxy_completions(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    proxy_json_endpoint(state, headers, "/completions", body).await
}

async fn proxy_embeddings(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    proxy_json_endpoint(state, headers, "/embeddings", body).await
}

async fn proxy_responses(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    proxy_json_endpoint(state, headers, "/responses", body).await
}

async fn proxy_messages(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    proxy_json_endpoint(state, headers, "/messages", body).await
}

fn resolve_route<'a>(
    cfg: &'a Config,
    cat: &CatalogSnapshot,
    requested_model: &str,
) -> Option<(&'a BackendConfig, String)> {
    if let Some((prefix, rest)) = requested_model.split_once('/')
        && let Some(backend) = cfg.backends.iter().find(|b| b.enabled && b.name == prefix)
    {
        let upstream = if backend.strip_prefix {
            rest.to_string()
        } else {
            requested_model.to_string()
        };
        return Some((backend, upstream));
    }

    if let Some(m) = cat.resolve_model(requested_model)
        && let Some(backend) = cfg
            .backends
            .iter()
            .find(|b| b.enabled && b.name == m.backend_name)
    {
        let upstream = if backend.strip_prefix {
            m.upstream_id.clone()
        } else {
            m.public_id.clone()
        };
        return Some((backend, upstream));
    }

    None
}

pub fn extract_usage_from_json(v: &Value) -> Option<TokenUsage> {
    let u = v.get("usage").or_else(|| v.pointer("/response/usage"))?;
    let obj = u.as_object()?;
    let prompt = obj
        .get("prompt_tokens")
        .or_else(|| obj.get("input_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let completion = obj
        .get("completion_tokens")
        .or_else(|| obj.get("output_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let cached = obj
        .get("prompt_tokens_details")
        .and_then(|d| d.get("cached_tokens"))
        .or_else(|| obj.get("cache_read_input_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let reasoning = obj
        .get("completion_tokens_details")
        .and_then(|d| d.get("reasoning_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if prompt == 0 && completion == 0 && cached == 0 && reasoning == 0 {
        return None;
    }
    Some(TokenUsage {
        prompt,
        completion,
        cached,
        reasoning,
    })
}

fn scan_sse_lines_for_usage(buf: &mut String, chunk: &[u8], out: &mut TokenUsage) {
    if let Ok(text) = std::str::from_utf8(chunk) {
        buf.push_str(text);
        while let Some(pos) = buf.find('\n') {
            let line = buf[..pos].trim();
            if let Some(data) = line.strip_prefix("data:") {
                let data = data.trim();
                if data.contains("\"usage\"")
                    && let Ok(v) = serde_json::from_str::<Value>(data)
                    && let Some(u) = extract_usage_from_json(&v)
                {
                    *out = u;
                }
            }
            buf.drain(..=pos);
        }
        // Guard against pathological lines without newline
        if buf.len() > 64 * 1024 {
            buf.clear();
        }
    }
}

async fn proxy_json_endpoint(
    state: Arc<AppState>,
    req_headers: HeaderMap,
    path_suffix: &str,
    raw_body: Bytes,
) -> Response {
    let cfg = state.config.read().await.clone();
    if let Err(resp) = check_auth(&cfg, &req_headers) {
        return resp;
    }

    let harness = header_or(&req_headers, "x-client-harness", "unknown");
    let machine_id = header_or(&req_headers, "x-machine-id", "unknown");

    let mut payload: Value = match serde_json::from_slice(&raw_body) {
        Ok(v) => v,
        Err(e) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                "invalid_json",
                &format!("invalid JSON body: {e}"),
            );
        }
    };

    let requested_model = match payload.get("model").and_then(Value::as_str) {
        Some(m) if !m.trim().is_empty() => m.trim().to_string(),
        _ => {
            return json_error(
                StatusCode::BAD_REQUEST,
                "missing_model",
                "request JSON must include a non-empty 'model' field",
            );
        }
    };

    let wants_stream = payload
        .get("stream")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let (backend, upstream_model) = {
        let cat = state.catalog.read().await;
        match resolve_route(&cfg, &cat, &requested_model) {
            Some((b, u)) => (b.clone(), u),
            None => {
                return json_error(
                    StatusCode::NOT_FOUND,
                    "model_not_found",
                    &format!("no enabled backend matches model '{requested_model}'"),
                );
            }
        }
    };

    if let Some(obj) = payload.as_object_mut() {
        obj.insert("model".to_string(), Value::String(upstream_model.clone()));
        if wants_stream
            && cfg.inject_stream_usage
            && path_suffix == "/chat/completions"
            && !obj.contains_key("stream_options")
        {
            obj.insert("stream_options".to_string(), json!({"include_usage": true}));
        }
    }

    let forward_body = match serde_json::to_vec(&payload) {
        Ok(b) => b,
        Err(e) => {
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "serialize_error",
                &format!("failed to serialize upstream payload: {e}"),
            );
        }
    };

    let url = format!("{}{}", backend.normalized_base_url(), path_suffix);
    let start = Instant::now();

    let mut req = state
        .client
        .post(&url)
        .timeout(Duration::from_secs(cfg.request_timeout_secs))
        .header(http::header::CONTENT_TYPE, "application/json")
        .body(forward_body);

    if let Some(key) = backend.resolved_api_key() {
        req = req.bearer_auth(key);
    }
    for (k, v) in &backend.extra_headers {
        req = req.header(k, v);
    }

    let upstream_resp = match req.send().await {
        Ok(r) => r,
        Err(e) => {
            let dur = start.elapsed().as_secs_f64();
            state.metrics.record_request_event(RequestRecord {
                backend: &backend.name,
                model: &requested_model,
                upstream_model: &upstream_model,
                path: path_suffix,
                status: 502,
                stream: wants_stream,
                duration_secs: dur,
                ttft_secs: None,
                usage: TokenUsage::default(),
                harness: &harness,
                machine_id: &machine_id,
            });
            state.loki.read().await.emit(UsageEvent {
                backend: backend.name.clone(),
                model: requested_model.clone(),
                upstream_model,
                path: path_suffix.to_string(),
                status: 502,
                stream: wants_stream,
                duration_ms: (dur * 1000.0) as u64,
                ttft_ms: None,
                prompt_tokens: 0,
                completion_tokens: 0,
                cached_tokens: 0,
                reasoning_tokens: 0,
                tokens_per_sec: None,
                harness,
                machine_id,
            });
            error!(backend = %backend.name, model = %requested_model, error = %e, "upstream request failed");
            return json_error(
                StatusCode::BAD_GATEWAY,
                "upstream_unreachable",
                &format!("backend '{}' failed: {e}", backend.name),
            );
        }
    };

    let status =
        StatusCode::from_u16(upstream_resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let content_type = upstream_resp
        .headers()
        .get(http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/json")
        .to_string();
    let is_sse = content_type
        .to_ascii_lowercase()
        .contains("text/event-stream");

    let mut resp_builder = Response::builder().status(status);
    if let Ok(hv) = HeaderValue::from_str(&content_type) {
        resp_builder = resp_builder.header(http::header::CONTENT_TYPE, hv);
    }
    if is_sse {
        resp_builder = resp_builder
            .header(http::header::CACHE_CONTROL, "no-cache")
            .header(HeaderName::from_static("x-accel-buffering"), "no");
    }

    let keepalive_secs = cfg.stream_keepalive_secs;
    let backend_name = backend.name.clone();
    let model_label = requested_model.clone();
    let path_owned = path_suffix.to_string();
    let state_clone = state.clone();

    let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(32);
    tokio::spawn(async move {
        let mut byte_stream = upstream_resp.bytes_stream();
        let mut ttft: Option<f64> = None;
        let mut usage = TokenUsage::default();
        let mut sse_buf = String::new();
        let mut non_stream_buf: Vec<u8> = Vec::new();
        let keepalive = if is_sse && keepalive_secs > 0 {
            Some(Duration::from_secs(keepalive_secs))
        } else {
            None
        };

        loop {
            let next_chunk = if let Some(ka) = keepalive {
                match tokio::time::timeout(ka, byte_stream.next()).await {
                    Ok(item) => item,
                    Err(_) => {
                        if tx
                            .send(Ok(Bytes::from_static(b": keep-alive\n\n")))
                            .await
                            .is_err()
                        {
                            break;
                        }
                        continue;
                    }
                }
            } else {
                byte_stream.next().await
            };

            match next_chunk {
                Some(Ok(chunk)) => {
                    if ttft.is_none() {
                        ttft = Some(start.elapsed().as_secs_f64());
                    }
                    if is_sse {
                        scan_sse_lines_for_usage(&mut sse_buf, &chunk, &mut usage);
                    } else if non_stream_buf.len() + chunk.len() <= 2 * 1024 * 1024 {
                        non_stream_buf.extend_from_slice(&chunk);
                    }
                    if tx.send(Ok(chunk)).await.is_err() {
                        break;
                    }
                }
                Some(Err(e)) => {
                    warn!(backend = %backend_name, model = %model_label, error = %e, "upstream stream error");
                    let _ = tx.send(Err(std::io::Error::other(e.to_string()))).await;
                    break;
                }
                None => break,
            }
        }

        if !is_sse
            && !non_stream_buf.is_empty()
            && let Ok(v) = serde_json::from_slice::<Value>(&non_stream_buf)
            && let Some(u) = extract_usage_from_json(&v)
        {
            usage = u;
        }

        let dur = start.elapsed().as_secs_f64();
        let gen_dur = ttft.map(|t| (dur - t).max(0.0)).unwrap_or(dur);
        let tps = generation_tokens_per_sec(usage.completion, gen_dur);

        state_clone.metrics.record_request_event(RequestRecord {
            backend: &backend_name,
            model: &model_label,
            upstream_model: &upstream_model,
            path: &path_owned,
            status: status.as_u16(),
            stream: is_sse,
            duration_secs: dur,
            ttft_secs: ttft,
            usage,
            harness: &harness,
            machine_id: &machine_id,
        });

        state_clone.loki.read().await.emit(UsageEvent {
            backend: backend_name,
            model: model_label,
            upstream_model,
            path: path_owned,
            status: status.as_u16(),
            stream: is_sse,
            duration_ms: (dur * 1000.0) as u64,
            ttft_ms: ttft.map(|t| (t * 1000.0) as u64),
            prompt_tokens: usage.prompt,
            completion_tokens: usage.completion,
            cached_tokens: usage.cached,
            reasoning_tokens: usage.reasoning,
            tokens_per_sec: tps,
            harness,
            machine_id,
        });
    });

    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    });

    resp_builder
        .body(Body::from_stream(stream))
        .unwrap_or_else(|e| {
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "response_build_error",
                &e.to_string(),
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discovery::DiscoveredModel;

    #[test]
    fn resolves_prefixed_and_unprefixed_models() {
        let cfg = Config::parse_toml(
            r#"
[[backends]]
name = "local-llama"
base_url = "http://127.0.0.1:8080/v1"
[[backends]]
name = "remote-api"
base_url = "https://api.example.com/v1"
"#,
        )
        .unwrap();

        let mut cat = CatalogSnapshot::default();
        cat.models.push(DiscoveredModel {
            public_id: "local-llama/llama-3.3-70b-instruct".to_string(),
            upstream_id: "llama-3.3-70b-instruct".to_string(),
            backend_name: "local-llama".to_string(),
            raw: json!({"id": "local-llama/llama-3.3-70b-instruct"}),
        });
        cat.by_public_id
            .insert("local-llama/llama-3.3-70b-instruct".to_string(), 0);
        cat.by_upstream_id
            .insert("llama-3.3-70b-instruct".to_string(), vec![0]);

        let (b, u) = resolve_route(&cfg, &cat, "local-llama/llama-3.3-70b-instruct").unwrap();
        assert_eq!(b.name, "local-llama");
        assert_eq!(u, "llama-3.3-70b-instruct");

        let (b2, u2) = resolve_route(&cfg, &cat, "llama-3.3-70b-instruct").unwrap();
        assert_eq!(b2.name, "local-llama");
        assert_eq!(u2, "llama-3.3-70b-instruct");

        let (b3, u3) = resolve_route(&cfg, &cat, "remote-api/qwen-2.5-coder").unwrap();
        assert_eq!(b3.name, "remote-api");
        assert_eq!(u3, "qwen-2.5-coder");
    }

    #[test]
    fn extracts_usage_from_openai_and_sse() {
        let mut buf = String::new();
        let mut usage = TokenUsage::default();
        let sse = b"data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\ndata: {\"choices\":[],\"usage\":{\"prompt_tokens\":120,\"completion_tokens\":45,\"prompt_tokens_details\":{\"cached_tokens\":80}}}\n\ndata: [DONE]\n\n";
        scan_sse_lines_for_usage(&mut buf, sse, &mut usage);
        assert_eq!(
            usage,
            TokenUsage {
                prompt: 120,
                completion: 45,
                cached: 80,
                reasoning: 0,
            }
        );
    }
}
