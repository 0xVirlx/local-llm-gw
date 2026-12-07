use crate::config::LokiConfig;
use reqwest::Client;
use serde::Serialize;
use serde_json::json;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc;
use tracing::warn;

#[derive(Debug, Clone, Serialize)]
pub struct UsageEvent {
    pub backend: String,
    pub model: String,
    pub upstream_model: String,
    pub path: String,
    pub status: u16,
    pub stream: bool,
    pub duration_ms: u64,
    pub ttft_ms: Option<u64>,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub cached_tokens: u64,
    pub reasoning_tokens: u64,
    pub tokens_per_sec: Option<f64>,
    pub harness: String,
    pub machine_id: String,
}

#[derive(Clone)]
pub struct LokiShipper {
    tx: Option<mpsc::Sender<UsageEvent>>,
}

impl LokiShipper {
    pub fn new(client: Client, cfg: Option<LokiConfig>) -> Self {
        let Some(loki_cfg) = cfg.filter(|c| !c.url.trim().is_empty()) else {
            return Self { tx: None };
        };

        // Bounded channel so a slow/down Loki never causes unbounded memory growth
        let (tx, mut rx) = mpsc::channel::<UsageEvent>(512);
        tokio::spawn(async move {
            let url = loki_cfg.url.clone();
            let job = loki_cfg.job.clone();
            while let Some(ev) = rx.recv().await {
                let ts_ns = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_nanos().to_string())
                    .unwrap_or_else(|_| "0".to_string());

                let Ok(line) = serde_json::to_string(&ev) else {
                    continue;
                };

                let payload = json!({
                    "streams": [{
                        "stream": {
                            "job": job,
                            "backend": ev.backend,
                            "model": ev.model,
                            "harness": ev.harness,
                            "status": ev.status.to_string(),
                        },
                        "values": [[ts_ns, line]]
                    }]
                });

                let res = client
                    .post(&url)
                    .timeout(Duration::from_secs(5))
                    .json(&payload)
                    .send()
                    .await;

                match res {
                    Ok(r) if r.status().is_success() => {}
                    Ok(r) => warn!(status = %r.status(), "loki push returned non-2xx"),
                    Err(e) => warn!(error = %e, "loki push failed"),
                }
            }
        });

        Self { tx: Some(tx) }
    }

    pub fn emit(&self, ev: UsageEvent) {
        if let Some(tx) = &self.tx {
            let _ = tx.try_send(ev);
        }
    }
}
