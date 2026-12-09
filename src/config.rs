use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct LokiConfig {
    pub url: String,
    #[serde(default = "default_loki_job")]
    pub job: String,
}

fn default_loki_job() -> String {
    "local-llm-gw".to_string()
}

#[derive(Debug, Clone, Deserialize, Serialize)]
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loki: Option<LokiConfig>,
    #[serde(default)]
    pub backends: Vec<BackendConfig>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct BackendConfig {
    pub name: String,
    pub base_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_true")]
    pub strip_prefix: bool,
    #[serde(default = "default_discovery_timeout")]
    pub discovery_timeout_secs: u64,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub extra_headers: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub model_overrides: HashMap<String, ModelOverride>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ModelOverride {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_length: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_completion_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_modalities: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_efforts: Option<Vec<String>>,
}

/// Backend metadata safe to hand to a browser: everything except the raw
/// `api_key`. Secrets are only ever referenced by name (`api_key_env`).
#[derive(Debug, Clone, Serialize)]
pub struct SanitizedBackendConfig {
    pub name: String,
    pub base_url: String,
    pub has_api_key: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    pub enabled: bool,
    pub strip_prefix: bool,
    pub discovery_timeout_secs: u64,
    pub extra_headers: HashMap<String, String>,
    pub model_overrides: HashMap<String, ModelOverride>,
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

/// Temp file name used for atomic writes / write probes in a directory.
fn tmp_name(prefix: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!(".{prefix}-{}-{nanos}.tmp", std::process::id())
}

/// Directory a config path lives in; `.` when the path has no directory part.
fn parent_dir(path: &Path) -> PathBuf {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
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

    /// Redacted view for the admin UI. Never carries the raw `api_key`.
    pub fn sanitized(&self) -> SanitizedBackendConfig {
        SanitizedBackendConfig {
            name: self.name.clone(),
            base_url: self.base_url.clone(),
            has_api_key: self
                .api_key
                .as_deref()
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false),
            api_key_env: self.api_key_env.clone(),
            enabled: self.enabled,
            strip_prefix: self.strip_prefix,
            discovery_timeout_secs: self.discovery_timeout_secs,
            extra_headers: self.extra_headers.clone(),
            model_overrides: self.model_overrides.clone(),
        }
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
        // An empty backend list is allowed: the admin UI may remove every
        // provider before new ones are added. Nothing can route until then.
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

    /// Write the config as TOML via a temp file + `rename`, so a concurrent
    /// reader never sees a half-written file and a failed write never clobbers
    /// the live config.
    pub fn save_atomic(&self, path: &Path) -> Result<(), String> {
        self.validate()?;
        let text =
            toml::to_string_pretty(self).map_err(|e| format!("failed to serialize config: {e}"))?;

        let dir = parent_dir(path);
        let tmp = dir.join(tmp_name(&format!(
            "{}-cfg",
            path.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("config")
        )));

        if let Err(e) = write_and_sync(&tmp, text.as_bytes()) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }

        // Keep the live file's mode on the replacement so a 0600 config
        // (possibly holding an upstream api_key) is not widened to 0644.
        inherit_mode(path, &tmp);

        if let Err(e) = std::fs::rename(&tmp, path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!(
                "failed to install new config at {}: {e} (read-only mount or no write permission?)",
                path.display()
            ));
        }
        Ok(())
    }

    /// Cheap writability probe used to warn the UI before a save is attempted.
    /// Opening with `write(true)` and no `truncate(true)` does not alter the
    /// contents of an existing file.
    pub fn is_writable(path: &Path) -> bool {
        if path.exists() {
            return std::fs::OpenOptions::new().write(true).open(path).is_ok();
        }
        let dir = parent_dir(path);
        if !dir.is_dir() {
            return false;
        }
        let probe = dir.join(tmp_name(&format!(
            "{}-probe",
            path.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("config")
        )));
        match std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&probe)
        {
            Ok(_) => {
                let _ = std::fs::remove_file(&probe);
                true
            }
            Err(_) => false,
        }
    }
}

fn write_and_sync(tmp: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(tmp)
        .map_err(|e| format!("failed to create temporary config {}: {e}", tmp.display()))?;
    f.write_all(bytes)
        .and_then(|_| f.sync_all())
        .map_err(|e| format!("failed to write temporary config {}: {e}", tmp.display()))
}

/// Copy the live config file's permissions onto the replacement so a 0600
/// config (possibly holding an upstream api_key) is not widened.
fn inherit_mode(src: &Path, dst: &Path) {
    if let Ok(meta) = std::fs::metadata(src) {
        let _ = std::fs::set_permissions(dst, meta.permissions());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_config_path(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!(
            "local-llm-gw-{tag}-{}-{nanos}.toml",
            std::process::id()
        ))
    }

    const SAMPLE: &str = r#"
listen = "127.0.0.1:8318"
[[backends]]
name = "local-llama"
base_url = "http://127.0.0.1:8080/v1/"
api_key = "local-dev"
api_key_env = "LOCAL_LLM_GW_KEY"
enabled = true
strip_prefix = true
discovery_timeout_secs = 5
[backends.extra_headers]
X-Custom-Header = "value"
[backends.model_overrides."llama-3.3-70b-instruct"]
display_name = "Llama 3.3 70B Instruct"
context_length = 131072
reasoning = false
"#;

    #[test]
    fn parses_valid_config() {
        let cfg = Config::parse_toml(SAMPLE).unwrap();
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

    #[test]
    fn allows_empty_backend_list() {
        let cfg = Config::parse_toml("listen = \"127.0.0.1:8318\"\n").unwrap();
        assert!(cfg.backends.is_empty());
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn save_atomic_round_trips_through_toml() {
        let path = temp_config_path("roundtrip");
        let mut cfg = Config::parse_toml(SAMPLE).unwrap();
        cfg.loki = Some(LokiConfig {
            url: "http://127.0.0.1:3100/loki/api/v1/push".to_string(),
            job: "local-llm-gw".to_string(),
        });
        cfg.save_atomic(&path).expect("save_atomic failed");

        let reloaded = Config::load_from_path(&path).expect("reload failed");
        assert_eq!(reloaded.listen, cfg.listen);
        assert_eq!(reloaded.backends.len(), 1);
        assert_eq!(reloaded.backends[0].name, "local-llama");
        assert_eq!(
            reloaded.backends[0].resolved_api_key().as_deref(),
            Some("local-dev")
        );
        assert_eq!(
            reloaded.backends[0].extra_headers.get("X-Custom-Header"),
            Some(&"value".to_string())
        );
        assert!(
            reloaded.backends[0]
                .model_overrides
                .contains_key("llama-3.3-70b-instruct")
        );
        assert_eq!(
            reloaded.loki.as_ref().unwrap().url,
            cfg.loki.as_ref().unwrap().url
        );

        // A second save replaces the file and leaves no temp files behind.
        cfg.backends.clear();
        cfg.save_atomic(&path).expect("second save failed");
        let reloaded2 = Config::load_from_path(&path).unwrap();
        assert!(reloaded2.backends.is_empty());

        let dir = parent_dir(&path);
        let leftovers = std::fs::read_dir(dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| {
                e.file_name().to_string_lossy().contains(&format!(
                    "{}-cfg",
                    path.file_name().unwrap().to_string_lossy()
                ))
            })
            .count();
        assert_eq!(leftovers, 0, "temp files left behind");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn save_atomic_refuses_invalid_config_without_touching_file() {
        let path = temp_config_path("invalid");
        let mut cfg = Config::parse_toml(SAMPLE).unwrap();
        cfg.backends.push(BackendConfig {
            name: "local-llama".to_string(),
            base_url: "http://127.0.0.1:8081/v1".to_string(),
            api_key: None,
            api_key_env: None,
            enabled: true,
            strip_prefix: true,
            discovery_timeout_secs: 5,
            extra_headers: HashMap::new(),
            model_overrides: HashMap::new(),
        });
        assert!(cfg.save_atomic(&path).is_err());
        assert!(!path.exists());
    }

    #[test]
    fn sanitized_redacts_api_key() {
        let cfg = Config::parse_toml(SAMPLE).unwrap();
        let s = cfg.backends[0].sanitized();
        assert!(s.has_api_key);
        assert_eq!(s.api_key_env.as_deref(), Some("LOCAL_LLM_GW_KEY"));
        assert_eq!(s.name, "local-llama");
        assert!(!format!("{s:?}").contains("local-dev"));

        let json = serde_json::to_string(&s).unwrap();
        assert!(!json.contains("local-dev"), "api key leaked into JSON");
        assert!(json.contains("\"has_api_key\":true"));
    }

    #[test]
    fn serialized_toml_stays_clean() {
        let mut cfg = Config::parse_toml(SAMPLE).unwrap();
        cfg.loki = None;
        cfg.backends[0].extra_headers.clear();
        let text = toml::to_string_pretty(&cfg).unwrap();

        assert!(text.contains("listen = \"127.0.0.1:8318\""));
        assert!(text.contains("api_key = \"local-dev\""));
        assert!(text.contains("api_key_env = \"LOCAL_LLM_GW_KEY\""));
        // Nothing is emitted for absent options or empty maps.
        assert!(!text.contains("loki"));
        assert!(!text.contains("extra_headers"));
        assert!(!text.contains("context_length = 0"));

        // The result must parse back and survive a validate round-trip.
        let reparsed = Config::parse_toml(&text).unwrap();
        assert_eq!(reparsed.backends.len(), 1);
        assert!(
            reparsed.backends[0]
                .model_overrides
                .contains_key("llama-3.3-70b-instruct")
        );
    }

    #[test]
    fn is_writable_detects_bad_directory() {
        let dir = std::env::temp_dir().join(format!("local-llm-gw-nope-{}", std::process::id()));
        assert!(!Config::is_writable(&dir.join("config.toml")));

        let path = temp_config_path("writable");
        assert!(Config::is_writable(&path));
        std::fs::write(&path, b"listen = \"127.0.0.1:8318\"\n").unwrap();
        assert!(Config::is_writable(&path));
        let _ = std::fs::remove_file(&path);
    }
}
