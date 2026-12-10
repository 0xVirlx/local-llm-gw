use crate::config::{BackendConfig, Config};
use futures_util::future::join_all;
use reqwest::Client;
use serde::Serialize;
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tracing::{info, warn};

#[derive(Debug, Clone, Serialize)]
pub struct BackendHealth {
    pub name: String,
    pub base_url: String,
    pub enabled: bool,
    pub up: bool,
    pub model_count: usize,
    pub latency_ms: Option<u64>,
    pub last_ok_unix: Option<u64>,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct DiscoveredModel {
    pub public_id: String,
    pub upstream_id: String,
    pub backend_name: String,
    pub raw: Value,
}

#[derive(Debug, Clone, Default)]
pub struct CatalogSnapshot {
    pub models: Vec<DiscoveredModel>,
    pub by_public_id: HashMap<String, usize>,
    pub by_upstream_id: HashMap<String, Vec<usize>>,
    pub backends: Vec<BackendHealth>,
    pub updated_unix: u64,
}

impl CatalogSnapshot {
    pub fn resolve_model(&self, requested: &str) -> Option<&DiscoveredModel> {
        if let Some(&idx) = self.by_public_id.get(requested) {
            return self.models.get(idx);
        }
        if let Some(indices) = self.by_upstream_id.get(requested)
            && indices.len() == 1
        {
            return self.models.get(indices[0]);
        }
        None
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

async fn discover_backend(
    client: &Client,
    backend: &BackendConfig,
    prev: Option<&BackendHealth>,
) -> (BackendHealth, Vec<DiscoveredModel>) {
    if !backend.enabled {
        return (
            BackendHealth {
                name: backend.name.clone(),
                base_url: backend.normalized_base_url(),
                enabled: false,
                up: false,
                model_count: 0,
                latency_ms: None,
                last_ok_unix: prev.and_then(|p| p.last_ok_unix),
                last_error: Some("disabled".to_string()),
            },
            Vec::new(),
        );
    }

    let url = format!("{}/models", backend.normalized_base_url());
    let start = Instant::now();
    let mut req = client
        .get(&url)
        .timeout(Duration::from_secs(backend.discovery_timeout_secs));
    if let Some(key) = backend.resolved_api_key() {
        req = req.bearer_auth(key);
    }
    for (k, v) in &backend.extra_headers {
        req = req.header(k, v);
    }

    match req.send().await {
        Ok(resp) => {
            let status = resp.status();
            let latency_ms = start.elapsed().as_millis() as u64;
            if !status.is_success() {
                let err = format!("HTTP {status} from {url}");
                warn!(backend = %backend.name, %err, "discovery failed");
                return (
                    BackendHealth {
                        name: backend.name.clone(),
                        base_url: backend.normalized_base_url(),
                        enabled: true,
                        up: false,
                        model_count: 0,
                        latency_ms: Some(latency_ms),
                        last_ok_unix: prev.and_then(|p| p.last_ok_unix),
                        last_error: Some(err),
                    },
                    Vec::new(),
                );
            }
            match resp.json::<Value>().await {
                Ok(body) => {
                    let models = parse_models_payload(backend, &body);
                    let count = models.len();
                    (
                        BackendHealth {
                            name: backend.name.clone(),
                            base_url: backend.normalized_base_url(),
                            enabled: true,
                            up: true,
                            model_count: count,
                            latency_ms: Some(latency_ms),
                            last_ok_unix: Some(unix_now()),
                            last_error: None,
                        },
                        models,
                    )
                }
                Err(e) => {
                    let err = format!("invalid JSON from {url}: {e}");
                    warn!(backend = %backend.name, %err, "discovery parse failed");
                    (
                        BackendHealth {
                            name: backend.name.clone(),
                            base_url: backend.normalized_base_url(),
                            enabled: true,
                            up: false,
                            model_count: 0,
                            latency_ms: Some(latency_ms),
                            last_ok_unix: prev.and_then(|p| p.last_ok_unix),
                            last_error: Some(err),
                        },
                        Vec::new(),
                    )
                }
            }
        }
        Err(e) => {
            let err = format!("request to {url} failed: {e}");
            warn!(backend = %backend.name, %err, "discovery unreachable");
            (
                BackendHealth {
                    name: backend.name.clone(),
                    base_url: backend.normalized_base_url(),
                    enabled: true,
                    up: false,
                    model_count: 0,
                    latency_ms: Some(start.elapsed().as_millis() as u64),
                    last_ok_unix: prev.and_then(|p| p.last_ok_unix),
                    last_error: Some(err),
                },
                Vec::new(),
            )
        }
    }
}

pub fn parse_models_payload(backend: &BackendConfig, body: &Value) -> Vec<DiscoveredModel> {
    let arr = body
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| body.as_array());

    let Some(items) = arr else {
        return Vec::new();
    };

    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let Some(upstream_id) = obj.get("id").and_then(Value::as_str) else {
            continue;
        };
        let upstream_id = upstream_id.trim();
        if upstream_id.is_empty() {
            continue;
        }

        let public_id = if upstream_id.starts_with(&format!("{}/", backend.name)) {
            upstream_id.to_string()
        } else {
            format!("{}/{}", backend.name, upstream_id)
        };

        let mut normalized: Map<String, Value> = obj.clone();
        normalized.insert("id".to_string(), Value::String(public_id.clone()));
        normalized
            .entry("object".to_string())
            .or_insert_with(|| Value::String("model".to_string()));
        normalized.insert("owned_by".to_string(), Value::String(backend.name.clone()));

        // Mirror architecture.input_modalities to top-level input_modalities if absent
        if !normalized.contains_key("input_modalities")
            && let Some(mods) = normalized
                .get("architecture")
                .and_then(|a| a.get("input_modalities"))
                .cloned()
        {
            normalized.insert("input_modalities".to_string(), mods);
        }

        // Apply optional manual metadata overrides if configured
        if let Some(ov) = backend
            .model_overrides
            .get(upstream_id)
            .or_else(|| backend.model_overrides.get(&public_id))
        {
            if let Some(name) = &ov.display_name {
                normalized.insert("display_name".to_string(), Value::String(name.clone()));
            }
            if let Some(ctx) = ov.context_length {
                normalized.insert("context_length".to_string(), Value::from(ctx));
                normalized.insert("context_window".to_string(), Value::from(ctx));
            }
            if let Some(max_tok) = ov.max_completion_tokens {
                normalized.insert("max_completion_tokens".to_string(), Value::from(max_tok));
            }
            if let Some(mods) = &ov.input_modalities {
                normalized.insert(
                    "input_modalities".to_string(),
                    Value::Array(mods.iter().cloned().map(Value::String).collect()),
                );
            }
            if let Some(r) = ov.reasoning {
                normalized.insert("reasoning".to_string(), Value::Bool(r));
            }
            if let Some(efforts) = &ov.reasoning_efforts {
                let arr: Vec<Value> = efforts.iter().cloned().map(Value::String).collect();
                normalized.insert("reasoning_efforts".to_string(), Value::Array(arr.clone()));
                normalized.insert("thinking".to_string(), serde_json::json!({ "levels": arr }));
                normalized
                    .entry("reasoning".to_string())
                    .or_insert(Value::Bool(!efforts.is_empty()));
            }
            // Mirror the effective reasoning flag into `capabilities.reasoning`
            // so consumers that read the capabilities object (Pi, Hermes) see it
            // too. Upstream capabilities (vision, function_calling, ...) are
            // preserved; a non-object `capabilities` is replaced.
            if (ov.reasoning.is_some() || ov.reasoning_efforts.is_some())
                && let Some(r) = normalized.get("reasoning").and_then(Value::as_bool)
            {
                let caps = normalized
                    .entry("capabilities".to_string())
                    .or_insert_with(|| Value::Object(Map::new()));
                if !caps.is_object() {
                    *caps = Value::Object(Map::new());
                }
                if let Some(caps_obj) = caps.as_object_mut() {
                    caps_obj.insert("reasoning".to_string(), Value::Bool(r));
                }
            }
        }

        out.push(DiscoveredModel {
            public_id,
            upstream_id: upstream_id.to_string(),
            backend_name: backend.name.clone(),
            raw: Value::Object(normalized),
        });
    }

    out.sort_by(|a, b| a.public_id.cmp(&b.public_id));
    out
}

pub async fn refresh_catalog(
    client: &Client,
    cfg: &Config,
    prev: &CatalogSnapshot,
) -> CatalogSnapshot {
    let prev_by_name: HashMap<&str, &BackendHealth> =
        prev.backends.iter().map(|b| (b.name.as_str(), b)).collect();

    let futs = cfg
        .backends
        .iter()
        .map(|b| discover_backend(client, b, prev_by_name.get(b.name.as_str()).copied()));

    let results = join_all(futs).await;

    let mut models = Vec::new();
    let mut backends = Vec::with_capacity(results.len());
    for (health, mut discovered) in results {
        backends.push(health);
        models.append(&mut discovered);
    }

    let mut by_public_id = HashMap::with_capacity(models.len());
    let mut by_upstream_id: HashMap<String, Vec<usize>> = HashMap::new();
    for (idx, m) in models.iter().enumerate() {
        by_public_id.insert(m.public_id.clone(), idx);
        by_upstream_id
            .entry(m.upstream_id.clone())
            .or_default()
            .push(idx);
    }

    let total = models.len();
    let up_count = backends.iter().filter(|b| b.up).count();
    info!(
        backends_up = up_count,
        backends_total = backends.len(),
        models_discovered = total,
        "catalog refreshed"
    );

    CatalogSnapshot {
        models,
        by_public_id,
        by_upstream_id,
        backends,
        updated_unix: unix_now(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ModelOverride;

    #[test]
    fn parses_llama_swap_payload_and_preserves_metadata() {
        let backend = BackendConfig {
            name: "local-llama".to_string(),
            base_url: "http://127.0.0.1:8080/v1".to_string(),
            api_key: Some("local-dev".to_string()),
            api_key_env: None,
            enabled: true,
            strip_prefix: true,
            discovery_timeout_secs: 5,
            extra_headers: HashMap::new(),
            model_overrides: HashMap::from([(
                "llama-3.3-70b-instruct".to_string(),
                ModelOverride {
                    display_name: Some("Llama 3.3 70B Instruct".to_string()),
                    context_length: Some(65536),
                    max_completion_tokens: Some(8192),
                    input_modalities: Some(vec!["text".to_string()]),
                    reasoning: Some(false),
                    reasoning_efforts: None,
                },
            )]),
        };

        let payload = serde_json::json!({
            "object": "list",
            "data": [
                {
                    "id": "llama-3.3-70b-instruct",
                    "object": "model",
                    "owned_by": "llama-swap",
                    "context_length": 32768,
                    "status": {"value": "loaded"}
                }
            ]
        });

        let models = parse_models_payload(&backend, &payload);
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].public_id, "local-llama/llama-3.3-70b-instruct");
        assert_eq!(models[0].upstream_id, "llama-3.3-70b-instruct");
        assert_eq!(models[0].raw["owned_by"], "local-llama");
        assert_eq!(models[0].raw["context_length"], 65536);
        assert_eq!(models[0].raw["status"]["value"], "loaded");
    }

    fn backend_with_overrides(overrides: HashMap<String, ModelOverride>) -> BackendConfig {
        BackendConfig {
            name: "be".to_string(),
            base_url: "http://127.0.0.1:8080/v1".to_string(),
            api_key: Some("local-dev".to_string()),
            api_key_env: None,
            enabled: true,
            strip_prefix: true,
            discovery_timeout_secs: 5,
            extra_headers: HashMap::new(),
            model_overrides: overrides,
        }
    }

    #[test]
    fn reasoning_efforts_override_merges_into_existing_capabilities() {
        let backend = backend_with_overrides(HashMap::from([(
            "m1".to_string(),
            ModelOverride {
                display_name: None,
                context_length: None,
                max_completion_tokens: None,
                input_modalities: None,
                reasoning: None,
                reasoning_efforts: Some(vec![
                    "none".to_string(),
                    "low".to_string(),
                    "medium".to_string(),
                    "high".to_string(),
                    "xhigh".to_string(),
                ]),
            },
        )]));

        let payload = serde_json::json!({
            "data": [
                {
                    "id": "m1",
                    "object": "model",
                    "capabilities": { "vision": true }
                }
            ]
        });

        let models = parse_models_payload(&backend, &payload);
        assert_eq!(models.len(), 1);
        let raw = &models[0].raw;
        assert_eq!(raw["reasoning"], serde_json::json!(true));
        assert_eq!(
            raw["reasoning_efforts"],
            serde_json::json!(["none", "low", "medium", "high", "xhigh"])
        );
        assert_eq!(
            raw["thinking"]["levels"],
            serde_json::json!(["none", "low", "medium", "high", "xhigh"])
        );
        // upstream capabilities preserved, reasoning added
        assert_eq!(raw["capabilities"]["vision"], serde_json::json!(true));
        assert_eq!(raw["capabilities"]["reasoning"], serde_json::json!(true));
    }

    #[test]
    fn reasoning_override_creates_capabilities_when_absent() {
        let backend = backend_with_overrides(HashMap::from([(
            "m2".to_string(),
            ModelOverride {
                display_name: None,
                context_length: None,
                max_completion_tokens: None,
                input_modalities: None,
                reasoning: Some(true),
                reasoning_efforts: None,
            },
        )]));

        let payload = serde_json::json!({
            "data": [ { "id": "m2", "object": "model" } ]
        });

        let models = parse_models_payload(&backend, &payload);
        assert_eq!(models.len(), 1);
        let raw = &models[0].raw;
        assert_eq!(raw["reasoning"], serde_json::json!(true));
        assert_eq!(
            raw["capabilities"],
            serde_json::json!({ "reasoning": true })
        );
    }

    #[test]
    fn reasoning_false_override_reflects_into_capabilities() {
        let backend = backend_with_overrides(HashMap::from([(
            "m3".to_string(),
            ModelOverride {
                display_name: None,
                context_length: None,
                max_completion_tokens: None,
                input_modalities: None,
                reasoning: Some(false),
                reasoning_efforts: None,
            },
        )]));

        let payload = serde_json::json!({
            "data": [
                {
                    "id": "m3",
                    "object": "model",
                    "capabilities": { "function_calling": true }
                }
            ]
        });

        let models = parse_models_payload(&backend, &payload);
        assert_eq!(models.len(), 1);
        let raw = &models[0].raw;
        assert_eq!(raw["reasoning"], serde_json::json!(false));
        assert_eq!(
            raw["capabilities"]["function_calling"],
            serde_json::json!(true)
        );
        assert_eq!(raw["capabilities"]["reasoning"], serde_json::json!(false));
    }
}
