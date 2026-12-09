use crate::discovery::CatalogSnapshot;
use serde::Serialize;
use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

/// Ring-buffer cap for the newest-first request list served to the UI.
pub const MAX_RECENT_REQUESTS: usize = 200;
/// Minute buckets retained, i.e. 24 hours of telemetry.
pub const MAX_MINUTE_BUCKETS: usize = 1440;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TokenUsage {
    pub prompt: u64,
    pub completion: u64,
    pub cached: u64,
    pub reasoning: u64,
}

/// One completed or failed proxied request, handed to
/// [`Metrics::record_request_event`]. Borrowed so the hot proxy path stays
/// allocation-free apart from what the ring buffers keep.
#[derive(Debug, Clone, Copy)]
pub struct RequestRecord<'a> {
    pub backend: &'a str,
    pub model: &'a str,
    pub upstream_model: &'a str,
    pub path: &'a str,
    pub status: u16,
    pub stream: bool,
    pub duration_secs: f64,
    pub ttft_secs: Option<f64>,
    pub usage: TokenUsage,
    pub harness: &'a str,
    pub machine_id: &'a str,
}

/// A single recent request, newest entries first in `TelemetrySnapshot`.
#[derive(Debug, Clone, Serialize)]
pub struct RecentRequest {
    pub timestamp_unix: u64,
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

/// Aggregates for one calendar minute; the time series is built from these.
#[derive(Debug, Clone, Default, Serialize)]
pub struct MinuteBucket {
    pub minute_unix: u64,
    pub requests: u64,
    pub errors: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub cached_tokens: u64,
    pub reasoning_tokens: u64,
    pub ttft_sum_ms: u64,
    pub ttft_count: u64,
    pub gen_duration_secs: f64,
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
    lifetime_requests: u64,
    lifetime_tokens: u64,
    recent: VecDeque<RecentRequest>,
    minutes: VecDeque<MinuteBucket>,
}

/// Per-point accumulator used while folding minute buckets into the series.
#[derive(Debug, Default, Clone, Copy)]
struct SeriesAcc {
    requests: u64,
    errors: u64,
    completion_tokens: u64,
    gen_duration_secs: f64,
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn round(v: f64, places: u32) -> f64 {
    let f = 10f64.powi(places as i32);
    (v * f).round() / f
}

/// Generation throughput: completion tokens over the seconds spent generating.
pub fn generation_tokens_per_sec(completion_tokens: u64, gen_duration_secs: f64) -> Option<f64> {
    if completion_tokens > 0 && gen_duration_secs > 0.001 {
        Some(round(completion_tokens as f64 / gen_duration_secs, 2))
    } else {
        None
    }
}

/// Evenly spaced chart points covering `window_secs`: always 30..=48 of them,
/// with the finest resolution the window allows. Returns (point count, step).
fn series_layout(window_secs: u64) -> (usize, u64) {
    const STEPS: [u64; 7] = [15, 30, 60, 120, 300, 600, 1800];
    let window_secs = window_secs.max(1);
    let mut step = *STEPS.last().unwrap_or(&1800);
    for &candidate in &STEPS {
        if window_secs.div_ceil(candidate) <= 48 {
            step = candidate;
            break;
        }
    }
    let mut points = window_secs.div_ceil(step) as usize;
    if points < 30 {
        step = (window_secs / 30).max(1);
        points = window_secs.div_ceil(step) as usize;
    }
    (points.clamp(30, 48), step)
}

/// Fetch (or roll) the bucket for a minute key, dropping anything older and
/// keeping at most `MAX_MINUTE_BUCKETS` entries.
fn minute_bucket(g: &mut MetricBuckets, minute: u64) -> &mut MinuteBucket {
    // Drop buckets older than the 24h retention window. Buckets are appended in
    // ascending order, so the stale ones always leave from the front.
    let cutoff = minute.saturating_sub((MAX_MINUTE_BUCKETS as u64) * 60);
    while g.minutes.front().is_some_and(|b| b.minute_unix < cutoff) {
        g.minutes.pop_front();
    }
    // A backwards clock step would append an out-of-order bucket; the cap below
    // keeps that bounded.
    if !g.minutes.back().is_some_and(|b| b.minute_unix == minute) {
        g.minutes.push_back(MinuteBucket {
            minute_unix: minute,
            ..Default::default()
        });
        while g.minutes.len() > MAX_MINUTE_BUCKETS {
            g.minutes.pop_front();
        }
    }
    g.minutes.back_mut().expect("minute bucket ensured above")
}

#[derive(Debug, Default)]
pub struct Metrics {
    inner: Mutex<MetricBuckets>,
}

impl Metrics {
    /// Record one finished request: Prometheus buckets, the recent ring
    /// buffer, and the per-minute series in a single lock acquisition.
    pub fn record_request_event(&self, rec: RequestRecord<'_>) {
        let RequestRecord {
            backend,
            model,
            upstream_model,
            path,
            status,
            stream,
            duration_secs,
            ttft_secs,
            usage,
            harness,
            machine_id,
        } = rec;
        let now = unix_now();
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

        // Generation span used for throughput: TTFT excluded when known, and
        // the whole duration for non-streaming responses (no first-byte mark).
        let gen_dur = ttft_secs
            .map(|t| (duration_secs - t).max(0.0))
            .unwrap_or(duration_secs);

        g.recent.push_back(RecentRequest {
            timestamp_unix: now,
            backend: backend.to_string(),
            model: model.to_string(),
            upstream_model: upstream_model.to_string(),
            path: path.to_string(),
            status,
            stream,
            duration_ms: (duration_secs * 1000.0) as u64,
            ttft_ms: ttft_secs.map(|t| (t * 1000.0) as u64),
            prompt_tokens: usage.prompt,
            completion_tokens: usage.completion,
            cached_tokens: usage.cached,
            reasoning_tokens: usage.reasoning,
            tokens_per_sec: generation_tokens_per_sec(usage.completion, gen_dur),
            harness: harness.to_string(),
            machine_id: machine_id.to_string(),
        });
        while g.recent.len() > MAX_RECENT_REQUESTS {
            g.recent.pop_front();
        }

        let bucket = minute_bucket(&mut g, (now / 60) * 60);
        bucket.requests += 1;
        if status >= 400 {
            bucket.errors += 1;
        }
        bucket.prompt_tokens += usage.prompt;
        bucket.completion_tokens += usage.completion;
        bucket.cached_tokens += usage.cached;
        bucket.reasoning_tokens += usage.reasoning;
        if let Some(t) = ttft_secs {
            bucket.ttft_sum_ms += (t * 1000.0) as u64;
            bucket.ttft_count += 1;
        }
        if usage.completion > 0 && gen_dur > 0.0 {
            bucket.gen_duration_secs += gen_dur;
        }

        g.lifetime_requests += 1;
        g.lifetime_tokens += usage.prompt + usage.completion;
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

    /// Everything the telemetry UI needs for one KPI window (15, 60, 360 or
    /// 1440 minutes). Quiet buckets are filled with `0.0` so charts always get
    /// a continuous timeline.
    pub fn snapshot(&self, window_mins: u64) -> TelemetrySnapshot {
        let window_mins = window_mins.clamp(1, MAX_MINUTE_BUCKETS as u64);
        let window_secs = window_mins * 60;
        let now = unix_now();
        let start = now.saturating_sub(window_secs);
        let (points, step) = series_layout(window_secs);

        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());

        let mut requests = 0u64;
        let mut errors = 0u64;
        let mut prompt_tokens = 0u64;
        let mut completion_tokens = 0u64;
        let mut cached_tokens = 0u64;
        let mut reasoning_tokens = 0u64;
        let mut ttft_sum_ms = 0u64;
        let mut ttft_count = 0u64;
        let mut gen_secs = 0f64;
        let mut acc = vec![SeriesAcc::default(); points];

        for b in g.minutes.iter() {
            if b.minute_unix < start {
                continue;
            }
            requests += b.requests;
            errors += b.errors;
            prompt_tokens += b.prompt_tokens;
            completion_tokens += b.completion_tokens;
            cached_tokens += b.cached_tokens;
            reasoning_tokens += b.reasoning_tokens;
            ttft_sum_ms += b.ttft_sum_ms;
            ttft_count += b.ttft_count;
            gen_secs += b.gen_duration_secs;

            let idx = ((b.minute_unix - start) / step).min(points as u64 - 1) as usize;
            acc[idx].requests += b.requests;
            acc[idx].errors += b.errors;
            acc[idx].completion_tokens += b.completion_tokens;
            acc[idx].gen_duration_secs += b.gen_duration_secs;
        }

        let series = acc
            .into_iter()
            .enumerate()
            .map(|(i, a)| SeriesPoint {
                timestamp_unix: start + (i as u64) * step,
                tok_per_sec: if a.gen_duration_secs > 0.0 {
                    round(a.completion_tokens as f64 / a.gen_duration_secs, 2)
                } else {
                    0.0
                },
                req_per_min: round(a.requests as f64 * 60.0 / step as f64, 2),
                requests: a.requests,
                errors: a.errors,
            })
            .collect();

        TelemetrySnapshot {
            window_mins,
            requests,
            requests_per_hour: round(requests as f64 * 3600.0 / window_secs as f64, 2),
            errors,
            error_rate: if requests > 0 {
                round(errors as f64 / requests as f64, 4)
            } else {
                0.0
            },
            avg_ttft_ms: if ttft_count > 0 {
                Some(round(ttft_sum_ms as f64 / ttft_count as f64, 1))
            } else {
                None
            },
            avg_tps: generation_tokens_per_sec(completion_tokens, gen_secs),
            cache_hit_ratio: if prompt_tokens > 0 {
                Some(round(cached_tokens as f64 / prompt_tokens as f64, 4))
            } else {
                None
            },
            prompt_tokens,
            completion_tokens,
            cached_tokens,
            reasoning_tokens,
            total_tokens: prompt_tokens + completion_tokens,
            lifetime_requests: g.lifetime_requests,
            lifetime_tokens: g.lifetime_tokens,
            series,
            recent_requests: g.recent.iter().rev().cloned().collect(),
        }
    }
}

/// One point of the request-rate / throughput timeline.
#[derive(Debug, Clone, Serialize)]
pub struct SeriesPoint {
    pub timestamp_unix: u64,
    pub tok_per_sec: f64,
    pub req_per_min: f64,
    pub requests: u64,
    pub errors: u64,
}

/// Aggregated telemetry for a KPI window.
#[derive(Debug, Clone, Serialize)]
pub struct TelemetrySnapshot {
    pub window_mins: u64,
    pub requests: u64,
    pub requests_per_hour: f64,
    pub errors: u64,
    /// Fraction of requests with `status >= 400`, 0.0..=1.0.
    pub error_rate: f64,
    pub avg_ttft_ms: Option<f64>,
    pub avg_tps: Option<f64>,
    /// Cached prompt tokens over prompt tokens, 0.0..=1.0.
    pub cache_hit_ratio: Option<f64>,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub cached_tokens: u64,
    pub reasoning_tokens: u64,
    pub total_tokens: u64,
    pub lifetime_requests: u64,
    pub lifetime_tokens: u64,
    pub series: Vec<SeriesPoint>,
    /// Newest first.
    pub recent_requests: Vec<RecentRequest>,
}

fn esc(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    #[allow(clippy::too_many_arguments)]
    fn record(
        m: &Metrics,
        backend: &str,
        model: &str,
        status: u16,
        harness: &str,
        machine: &str,
        duration_secs: f64,
        ttft_secs: Option<f64>,
        usage: TokenUsage,
    ) {
        let upstream_model = model.to_string();
        let path = "/chat/completions".to_string();
        m.record_request_event(RequestRecord {
            backend,
            model,
            upstream_model: &upstream_model,
            path: &path,
            status,
            stream: ttft_secs.is_some(),
            duration_secs,
            ttft_secs,
            usage,
            harness,
            machine_id: machine,
        });
    }

    fn sample_metrics() -> Metrics {
        let m = Metrics::default();
        record(
            &m,
            "local-llama",
            "llama-3.3-70b-instruct",
            200,
            "pi",
            "host-a",
            1.2,
            Some(0.2),
            TokenUsage {
                prompt: 100,
                completion: 50,
                cached: 40,
                reasoning: 10,
            },
        );
        record(
            &m,
            "local-llama",
            "llama-3.3-70b-instruct",
            200,
            "pi",
            "host-b",
            2.2,
            Some(0.4),
            TokenUsage {
                prompt: 200,
                completion: 100,
                cached: 100,
                reasoning: 20,
            },
        );
        record(
            &m,
            "local-llama",
            "qwen-2.5-coder",
            500,
            "codex",
            "host-a",
            0.5,
            None,
            TokenUsage::default(),
        );
        m
    }

    #[test]
    fn prometheus_output_is_unchanged() {
        let m = sample_metrics();
        let cfg = Config::parse_toml(
            r#"
[[backends]]
name = "local-llama"
base_url = "http://127.0.0.1:8080/v1"
"#,
        )
        .unwrap();
        let mut cat = CatalogSnapshot::default();
        cat.backends.push(crate::discovery::BackendHealth {
            name: "local-llama".to_string(),
            base_url: cfg.backends[0].base_url.clone(),
            enabled: true,
            up: true,
            model_count: 2,
            latency_ms: Some(3),
            last_ok_unix: Some(0),
            last_error: None,
        });

        let out = m.render_prometheus(&cat);
        assert!(out.contains("# TYPE local_gw_backend_up gauge\n"));
        assert!(out.contains("local_gw_backend_up{backend=\"local-llama\"} 1\n"));
        assert!(out.contains("local_gw_discovered_models{backend=\"local-llama\"} 2\n"));
        assert!(out.contains(
            "local_gw_requests_total{backend=\"local-llama\",model=\"llama-3.3-70b-instruct\",status=\"200\",harness=\"pi\"} 2\n"
        ));
        assert!(out.contains(
            "local_gw_requests_total{backend=\"local-llama\",model=\"qwen-2.5-coder\",status=\"500\",harness=\"codex\"} 1\n"
        ));
        assert!(out.contains(
            "local_gw_tokens_total{backend=\"local-llama\",model=\"llama-3.3-70b-instruct\",kind=\"prompt\"} 300\n"
        ));
        assert!(out.contains(
            "local_gw_tokens_total{backend=\"local-llama\",model=\"llama-3.3-70b-instruct\",kind=\"cached\"} 140\n"
        ));
        assert!(out.contains(
            "local_gw_request_duration_seconds_count{backend=\"local-llama\",model=\"llama-3.3-70b-instruct\"} 2\n"
        ));
        assert!(out.contains(
            "local_gw_ttft_seconds_sum{backend=\"local-llama\",model=\"llama-3.3-70b-instruct\"} 0.600000\n"
        ));
        assert!(out.contains(
            "local_gw_generation_duration_seconds_total{backend=\"local-llama\",model=\"llama-3.3-70b-instruct\"} 2.800000\n"
        ));
    }

    #[test]
    fn snapshot_reports_kpis_series_and_recent_requests() {
        let m = sample_metrics();
        let snap = m.snapshot(60);

        assert_eq!(snap.window_mins, 60);
        assert_eq!(snap.requests, 3);
        assert_eq!(snap.errors, 1);
        assert_eq!(snap.error_rate, 0.3333);
        assert_eq!(snap.requests_per_hour, 3.0);
        // (0.2 + 0.4) / 2 recorded TTFTs, in ms
        assert_eq!(snap.avg_ttft_ms, Some(300.0));
        // 150 completion tokens over 1.0s + 1.8s of generation time.
        assert_eq!(snap.avg_tps, Some(53.57));
        // 140 cached of 300 prompt tokens.
        assert_eq!(snap.cache_hit_ratio, Some(0.4667));
        assert_eq!(snap.prompt_tokens, 300);
        assert_eq!(snap.completion_tokens, 150);
        assert_eq!(snap.cached_tokens, 140);
        assert_eq!(snap.reasoning_tokens, 30);
        assert_eq!(snap.total_tokens, 450);
        assert_eq!(snap.lifetime_requests, 3);
        assert_eq!(snap.lifetime_tokens, 450);

        // Series is a continuous, evenly spaced timeline of 30..=48 points.
        assert!((30..=48).contains(&snap.series.len()));
        assert_eq!(
            snap.series.iter().map(|p| p.requests).sum::<u64>(),
            3,
            "series must account for every request"
        );
        assert_eq!(
            snap.series.iter().map(|p| p.errors).sum::<u64>(),
            1,
            "series must account for every error"
        );
        let steps: Vec<u64> = snap
            .series
            .windows(2)
            .map(|w| w[1].timestamp_unix - w[0].timestamp_unix)
            .collect();
        assert!(
            steps.windows(2).all(|p| p[0] == p[1]),
            "points must be evenly spaced"
        );
        assert_eq!(
            snap.series.iter().filter(|p| p.requests == 0).count(),
            snap.series.len() - 1
        );

        // Newest first.
        assert_eq!(snap.recent_requests.len(), 3);
        assert_eq!(snap.recent_requests[0].model, "qwen-2.5-coder");
        assert_eq!(snap.recent_requests[0].status, 500);
        assert_eq!(snap.recent_requests[0].machine_id, "host-a");
        assert_eq!(snap.recent_requests[2].ttft_ms, Some(200));
        // The failed request has no usage; the other two report throughput.
        assert_eq!(snap.recent_requests[0].tokens_per_sec, None);
        assert_eq!(snap.recent_requests[1].tokens_per_sec, Some(55.56));
        assert_eq!(snap.recent_requests[2].tokens_per_sec, Some(50.0));
    }

    #[test]
    fn snapshot_windows_scale_point_count() {
        let m = Metrics::default();
        for mins in [15u64, 60, 360, 1440] {
            let snap = m.snapshot(mins);
            assert_eq!(snap.window_mins, mins);
            assert!(
                (30..=48).contains(&snap.series.len()),
                "bad point count for {mins}m"
            );
            let last = snap.series.last().unwrap();
            assert!(last.timestamp_unix <= unix_now());
        }
        // Anything outside 1..=1440 is clamped, never panicked on.
        assert_eq!(m.snapshot(0).window_mins, 1);
        assert_eq!(m.snapshot(100_000).window_mins, 1440);
    }

    #[test]
    fn recent_requests_are_capped_at_200_newest_first() {
        let m = Metrics::default();
        for i in 0..250u32 {
            record(
                &m,
                "local-llama",
                "llama-3.3-70b-instruct",
                200,
                "pi",
                "host-a",
                0.1,
                None,
                TokenUsage::default(),
            );
            let _ = i;
        }
        let snap = m.snapshot(60);
        assert_eq!(snap.recent_requests.len(), MAX_RECENT_REQUESTS);
        assert_eq!(
            snap.recent_requests[0].timestamp_unix,
            snap.recent_requests.last().unwrap().timestamp_unix
        );
        assert_eq!(snap.requests, 250);
        let g = m.inner.lock().unwrap();
        assert_eq!(g.recent.len(), MAX_RECENT_REQUESTS);
        assert!(g.minutes.len() <= MAX_MINUTE_BUCKETS);
    }

    #[test]
    fn minute_buckets_retain_at_most_24_hours() {
        let m = Metrics::default();
        let mut g = m.inner.lock().unwrap();
        let base = (unix_now() / 60) * 60 - 1500 * 60;
        for i in 0..1500u64 {
            minute_bucket(&mut g, base + i * 60).requests += 1;
        }
        assert_eq!(g.minutes.len(), MAX_MINUTE_BUCKETS);
        let newest = base + 1499 * 60;
        assert_eq!(g.minutes.back().unwrap().minute_unix, newest);
        assert_eq!(
            g.minutes.front().unwrap().minute_unix,
            newest - (MAX_MINUTE_BUCKETS as u64 - 1) * 60
        );
        assert_eq!(
            g.minutes.iter().map(|b| b.requests).sum::<u64>(),
            MAX_MINUTE_BUCKETS as u64
        );
    }

    #[test]
    fn series_layout_keeps_30_to_48_points() {
        for window_secs in [60u64, 900, 3600, 21600, 86400] {
            let (points, step) = series_layout(window_secs);
            assert!((30..=48).contains(&points), "bad layout for {window_secs}s");
            assert!(step >= 1);
            assert!(u64::from(points as u32) * step >= window_secs);
        }
    }
}
