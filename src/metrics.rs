use crate::discovery::CatalogSnapshot;
use std::collections::HashMap;
use std::sync::Mutex;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TokenUsage {
    pub prompt: u64,
    pub completion: u64,
    pub cached: u64,
    pub reasoning: u64,
}

#[derive(Debug, Default)]
struct MetricBuckets {
    requests: HashMap<(String, String, u16, String), u64>,
    duration_sum: HashMap<(String, String), f64>,
    duration_count: HashMap<(String, String), u64>,
    ttft_sum: HashMap<(String, String), f64>,
    ttft_count: HashMap<(String, String), u64>,
    gen_duration_sum: HashMap<(String, String), f64>,
    tokens: HashMap<(String, String, &'static str), u64>,
}

#[derive(Debug, Default)]
pub struct Metrics {
    inner: Mutex<MetricBuckets>,
}

impl Metrics {
    #[allow(clippy::too_many_arguments)]
    pub fn record_request(
        &self,
        backend: &str,
        model: &str,
        status: u16,
        harness: &str,
        duration_secs: f64,
        ttft_secs: Option<f64>,
        usage: TokenUsage,
    ) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        *g.requests
            .entry((
                backend.to_string(),
                model.to_string(),
                status,
                harness.to_string(),
            ))
            .or_insert(0) += 1;

        let key = (backend.to_string(), model.to_string());
        *g.duration_sum.entry(key.clone()).or_insert(0.0) += duration_secs;
        *g.duration_count.entry(key.clone()).or_insert(0) += 1;

        if let Some(ttft) = ttft_secs {
            *g.ttft_sum.entry(key.clone()).or_insert(0.0) += ttft;
            *g.ttft_count.entry(key.clone()).or_insert(0) += 1;
            let gen_dur = (duration_secs - ttft).max(0.0);
            if usage.completion > 0 && gen_dur > 0.0 {
                *g.gen_duration_sum.entry(key.clone()).or_insert(0.0) += gen_dur;
            }
        }

        if usage.prompt > 0 {
            *g.tokens
                .entry((backend.to_string(), model.to_string(), "prompt"))
                .or_insert(0) += usage.prompt;
        }
        if usage.completion > 0 {
            *g.tokens
                .entry((backend.to_string(), model.to_string(), "completion"))
                .or_insert(0) += usage.completion;
        }
        if usage.cached > 0 {
            *g.tokens
                .entry((backend.to_string(), model.to_string(), "cached"))
                .or_insert(0) += usage.cached;
        }
        if usage.reasoning > 0 {
            *g.tokens
                .entry((backend.to_string(), model.to_string(), "reasoning"))
                .or_insert(0) += usage.reasoning;
        }
    }

    pub fn render_prometheus(&self, catalog: &CatalogSnapshot) -> String {
        let mut out = String::with_capacity(4096);

        out.push_str("# HELP local_gw_backend_up Whether a backend passed its last discovery probe (1=up, 0=down).\n");
        out.push_str("# TYPE local_gw_backend_up gauge\n");
        for b in &catalog.backends {
            out.push_str(&format!(
                "local_gw_backend_up{{backend=\"{}\"}} {}\n",
                esc(&b.name),
                if b.up { 1 } else { 0 }
            ));
        }

        out.push_str("# HELP local_gw_discovered_models Number of models currently discovered per backend.\n");
        out.push_str("# TYPE local_gw_discovered_models gauge\n");
        for b in &catalog.backends {
            out.push_str(&format!(
                "local_gw_discovered_models{{backend=\"{}\"}} {}\n",
                esc(&b.name),
                b.model_count
            ));
        }

        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());

        out.push_str("# HELP local_gw_requests_total Total proxied inference requests.\n");
        out.push_str("# TYPE local_gw_requests_total counter\n");
        for ((backend, model, status, harness), count) in &g.requests {
            out.push_str(&format!(
                "local_gw_requests_total{{backend=\"{}\",model=\"{}\",status=\"{}\",harness=\"{}\"}} {}\n",
                esc(backend),
                esc(model),
                status,
                esc(harness),
                count
            ));
        }

        out.push_str(
            "# HELP local_gw_tokens_total Total tokens processed per backend, model, and kind.\n",
        );
        out.push_str("# TYPE local_gw_tokens_total counter\n");
        for ((backend, model, kind), count) in &g.tokens {
            out.push_str(&format!(
                "local_gw_tokens_total{{backend=\"{}\",model=\"{}\",kind=\"{}\"}} {}\n",
                esc(backend),
                esc(model),
                kind,
                count
            ));
        }

        out.push_str("# HELP local_gw_request_duration_seconds Total request duration seconds.\n");
        out.push_str("# TYPE local_gw_request_duration_seconds summary\n");
        for ((backend, model), sum) in &g.duration_sum {
            let count = g
                .duration_count
                .get(&(backend.clone(), model.clone()))
                .copied()
                .unwrap_or(0);
            out.push_str(&format!(
                "local_gw_request_duration_seconds_sum{{backend=\"{}\",model=\"{}\"}} {:.6}\n",
                esc(backend),
                esc(model),
                sum
            ));
            out.push_str(&format!(
                "local_gw_request_duration_seconds_count{{backend=\"{}\",model=\"{}\"}} {}\n",
                esc(backend),
                esc(model),
                count
            ));
        }

        out.push_str("# HELP local_gw_ttft_seconds Time to first byte/chunk from upstream.\n");
        out.push_str("# TYPE local_gw_ttft_seconds summary\n");
        for ((backend, model), sum) in &g.ttft_sum {
            let count = g
                .ttft_count
                .get(&(backend.clone(), model.clone()))
                .copied()
                .unwrap_or(0);
            out.push_str(&format!(
                "local_gw_ttft_seconds_sum{{backend=\"{}\",model=\"{}\"}} {:.6}\n",
                esc(backend),
                esc(model),
                sum
            ));
            out.push_str(&format!(
                "local_gw_ttft_seconds_count{{backend=\"{}\",model=\"{}\"}} {}\n",
                esc(backend),
                esc(model),
                count
            ));
        }

        out.push_str("# HELP local_gw_generation_duration_seconds_total Cumulative token generation duration (excluding TTFT).\n");
        out.push_str("# TYPE local_gw_generation_duration_seconds_total counter\n");
        for ((backend, model), sum) in &g.gen_duration_sum {
            out.push_str(&format!(
                "local_gw_generation_duration_seconds_total{{backend=\"{}\",model=\"{}\"}} {:.6}\n",
                esc(backend),
                esc(model),
                sum
            ));
        }

        out
    }
}

fn esc(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}
