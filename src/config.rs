use serde::Deserialize;
use std::collections::HashMap;
use std::path::Path;

#[derive(Debug, Clone, Deserialize)]
pub struct LokiConfig {
    pub url: String,
    #[serde(default = "default_loki_job")]
    pub job: String,
}

fn default_loki_job() -> String {
    "local-llm-gw".to_string()
}

#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    #[serde(default = "default_listen")]
    pub listen: String,
    #[serde(default = "default_discovery_interval")]
    pub discovery_interval_secs: u64,
    #[serde(default = "default_keepalive")]
    pub stream_keepalive_secs: u64,
    #[serde(default = "default_request_timeout")]
    pub request_timeout_secs: u64,
    #[serde(default = "default_true")]
    pub inject_stream_usage: bool,
    #[serde(default)]
    pub api_keys: Vec<String>,
    #[serde(default)]
    pub loki: Option<LokiConfig>,
    #[serde(default)]
    pub backends: Vec<BackendConfig>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct BackendConfig {
    pub name: String,
    pub base_url: String,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub api_key_env: Option<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_true")]
    pub strip_prefix: bool,
    #[serde(default = "default_discovery_timeout")]
    pub discovery_timeout_secs: u64,
    #[serde(default)]
    pub extra_headers: HashMap<String, String>,
    #[serde(default)]
    pub model_overrides: HashMap<String, ModelOverride>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ModelOverride {
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub context_length: Option<u64>,
    #[serde(default)]
    pub max_completion_tokens: Option<u64>,
    #[serde(default)]
    pub input_modalities: Option<Vec<String>>,
    #[serde(default)]
    pub reasoning: Option<bool>,
    #[serde(default)]
    pub reasoning_efforts: Option<Vec<String>>,
}

fn default_listen() -> String {
    "127.0.0.1:8318".to_string()
}
fn default_discovery_interval() -> u64 {
    30
}
fn default_keepalive() -> u64 {
    15
}
fn default_request_timeout() -> u64 {
    1800
}
fn default_discovery_timeout() -> u64 {
    5
}
fn default_true() -> bool {
    true
}

impl BackendConfig {
    pub fn resolved_api_key(&self) -> Option<String> {
        if let Some(env_name) = &self.api_key_env
            && let Ok(val) = std::env::var(env_name)
            && !val.trim().is_empty()
        {
            return Some(val.trim().to_string());
        }
        self.api_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
    }

    pub fn normalized_base_url(&self) -> String {
        self.base_url.trim_end_matches('/').to_string()
    }
}

impl Config {
    pub fn load_from_path(path: &Path) -> Result<Self, String> {
        let raw = std::fs::read_to_string(path)
            .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
        Self::parse_toml(&raw)
    }

    pub fn parse_toml(raw: &str) -> Result<Self, String> {
        let cfg: Config = toml::from_str(raw).map_err(|e| format!("invalid TOML config: {e}"))?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.backends.is_empty() {
            return Err("config must define at least one [[backends]] entry".to_string());
        }
        let mut seen = std::collections::HashSet::new();
        for b in &self.backends {
            if b.name.trim().is_empty() || b.name.contains('/') {
                return Err(format!(
                    "invalid backend name '{}': must be non-empty and not contain '/'",
                    b.name
                ));
            }
            if !seen.insert(b.name.clone()) {
                return Err(format!("duplicate backend name '{}'", b.name));
            }
            if !b.base_url.starts_with("http://") && !b.base_url.starts_with("https://") {
                return Err(format!(
                    "backend '{}' base_url must start with http:// or https://",
                    b.name
                ));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_config() {
        let raw = r#"
listen = "127.0.0.1:8318"
[[backends]]
name = "local-llama"
base_url = "http://127.0.0.1:8080/v1/"
api_key = "local-dev"
"#;
        let cfg = Config::parse_toml(raw).unwrap();
        assert_eq!(cfg.backends.len(), 1);
        assert_eq!(
            cfg.backends[0].normalized_base_url(),
            "http://127.0.0.1:8080/v1"
        );
        assert_eq!(
            cfg.backends[0].resolved_api_key().as_deref(),
            Some("local-dev")
        );
    }

    #[test]
    fn rejects_duplicate_backend_names() {
        let raw = r#"
[[backends]]
name = "local-llama"
base_url = "http://127.0.0.1:8080/v1"
[[backends]]
name = "local-llama"
base_url = "http://127.0.0.1:8081/v1"
"#;
        assert!(Config::parse_toml(raw).is_err());
    }
}
