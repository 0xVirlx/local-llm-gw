# local-llm-gw

A fast, single-binary LLM gateway in Rust for local inference servers — built around live
[`llama-swap`](https://github.com/mostlygeek/llama-swap) autodiscovery instead of a static config file.

Point it at any number of OpenAI-compatible upstreams (llama-swap, llama.cpp server, Ollama, vLLM,
LM Studio, or a hosted API). It probes each one for `/v1/models`, namespaces the results as
`<backend>/<model>`, and proxies requests to the right place. Everything else — streaming, token
accounting, authentication, metrics — passes through untouched.

## Why another gateway

Local inference setups have two annoying properties: models come and go as `llama-swap` loads them,
and a cold load can sit silent for minutes before the first token.

- **No static model list to maintain.** The catalog refreshes in the background and on demand.
- **No blind cooldowns.** A backend that fails a probe is reported as down, but is never locked out.
  Every request is routed and attempted — there is no `503 auth_unavailable` state invented by the
  gateway.
- **No silent stalls.** Long SSE responses get periodic `: keep-alive` comments so clients and
  reverse proxies do not time out during a model cold start.
- **No data loss on reload.** A broken `config.toml` is rejected; the gateway keeps serving the last
  good config.

## Features

- **Live autodiscovery** — probes `GET <base_url>/models` at startup, every
  `discovery_interval_secs`, on `POST /admin/refresh`, and on `GET /v1/models?refresh=1`. Upstream
  metadata (`context_length`, `architecture`, `capabilities`, `status`, …) is preserved verbatim.
- **Namespaced models** — every discovered model is exposed as `<backend>/<id>`; the raw upstream id
  is forwarded when `strip_prefix = true`. `owned_by` from the upstream `/models` response is
  normalized to the backend name during discovery, so clients never see a mixed set of owner strings.
- **Unprefixed fallback routing** — a bare model id that is unique across all backends resolves
  without a prefix, which is what most AI tools expect.
- **Per-model overrides** — `[backends.model_overrides."<model-id>"]` can set `display_name`,
  `context_length`, `max_completion_tokens`, `input_modalities`, `reasoning`, and
  `reasoning_efforts`. Reasoning efforts are also surfaced as a `thinking.levels` hint.
- **Transparent SSE streaming** — zero buffering, upstream status and content type preserved,
  `Cache-Control: no-cache` and `X-Accel-Buffering: no` added for event streams, and
  `stream_options.include_usage` injected automatically so token usage can be measured.
- **Safe reload** — `--check` validates a config, `SIGHUP` or `POST /admin/reload` applies a new one.
  Invalid configs are rejected and the running config stays active.
- **Optional auth** — Bearer token or `x-api-key`, checked per request; empty `api_keys` means open.
- **Prometheus metrics** — per-request counters, token totals, latency and TTFT summaries.
- **Optional Loki push** — one asynchronous structured JSON log line per request, over a bounded
  channel, never blocking the request path.

## Endpoints

| Method | Path | Description |
| --- | --- | --- |
| `GET` | `/v1/models` | Discovered catalog merged across backends. `?refresh=1` re-probes first. |
| `GET` | `/v1/models/{*id}` | Single model by namespaced or unique bare id. |
| `POST` | `/v1/chat/completions` | Proxied; streams pass through, usage is auto-injected. |
| `POST` | `/v1/completions` | Proxied. |
| `POST` | `/v1/embeddings` | Proxied. |
| `POST` | `/v1/responses` | Proxied. |
| `POST` | `/v1/messages` | Anthropic-style messages, proxied. |
| `GET` | `/healthz` | `200` when at least one backend is up, `503` otherwise. Per-backend detail included. |
| `GET` | `/metrics` | Prometheus text exposition. |
| `POST` | `/admin/refresh` | Force an immediate discovery pass. |
| `POST` | `/admin/reload` | Re-read the config file; rejects invalid configs. |

`/healthz` and `/metrics` are always unauthenticated; every `/v1` and `/admin` route honours
`api_keys`.

Errors are JSON in the OpenAI shape:

```json
{ "error": { "message": "no enabled backend matches model 'foo'", "type": "gateway_error", "code": "model_not_found" } }
```

Codes: `invalid_api_key`, `invalid_json`, `missing_model`, `model_not_found`, `upstream_unreachable`,
`invalid_config`, `serialize_error`, `response_build_error`.

## Quick Start

### Docker Compose

```bash
git clone https://github.com/0xVirlx/local-llm-gw.git
cd local-llm-gw
cp config.example.toml config.toml   # then edit backends
docker compose up -d
curl -s http://127.0.0.1:8318/healthz
```

### Prebuilt image

```bash
docker run --rm -p 8318:8318 \
  -v "$PWD/config.toml:/etc/local-llm-gw/config.toml:ro" \
  ghcr.io/0xvirlx/local-llm-gw:latest
```

To use it with Compose, replace `build: .` with:

```yaml
services:
  local-llm-gw:
    image: ghcr.io/0xvirlx/local-llm-gw:latest
```

Inside a container the process has to bind all interfaces rather than loopback, so set
`listen = "0.0.0.0:8318"` in the mounted `config.toml`. The binary default stays `127.0.0.1:8318`,
which is only reachable from inside the container and would leave the published port and the
healthcheck failing.

### Building from source

Requires Rust 1.88 or newer (edition 2024, let-chains).

```bash
cargo build --release
./target/release/local-llm-gw --config config.toml --check   # validate, then exit
./target/release/local-llm-gw --config config.toml           # run
```

CLI flags: `-c, --config <path>` (default `config.toml`), `--check`, `-h/--help`, `-V/--version`.
Tracing verbosity is controlled by `RUST_LOG` (default `local_llm_gw=info`).

## Model routing

1. `local-llama/llama-3.3-70b-instruct` — the prefix names a backend; the request goes to that
   backend only. With `strip_prefix = true` (the default) the upstream sees
   `llama-3.3-70b-instruct`.
2. `llama-3.3-70b-instruct` — resolved through the discovered catalog, but only while exactly one
   backend serves that id. Ambiguous ids must be prefixed.
3. Unknown ids return `404 model_not_found`.

## Configuration

See [`config.example.toml`](config.example.toml) for a commented starting point.

### Top level

| Key | Default | Description |
| --- | --- | --- |
| `listen` | `127.0.0.1:8318` | Address to bind. |
| `discovery_interval_secs` | `30` | Background re-probe interval. Clamped to a minimum of 5. |
| `stream_keepalive_secs` | `15` | SSE keep-alive comment interval. `0` disables it. |
| `request_timeout_secs` | `1800` | Upstream request timeout. |
| `inject_stream_usage` | `true` | Add `stream_options.include_usage` to streaming chat completions. |
| `api_keys` | `[]` | Accepted client keys. Empty = no auth. |
| `[[backends]]` | required | At least one backend entry. |
| `[loki]` | unset | Optional Loki push target. |

### `[[backends]]`

| Key | Default | Description |
| --- | --- | --- |
| `name` | required | Unique, non-empty, no `/`. Used as the model prefix. |
| `base_url` | required | Must start with `http://` or `https://`. Trailing slash trimmed. |
| `api_key` | unset | Static upstream key. Prefer `api_key_env` for secrets. |
| `api_key_env` | unset | Environment variable read at request time; wins over `api_key`. |
| `enabled` | `true` | `false` skips probing and routing entirely. |
| `strip_prefix` | `true` | Forward the bare model id instead of `<backend>/<id>`. |
| `discovery_timeout_secs` | `5` | Timeout for the `/models` probe. |
| `extra_headers` | `{}` | Extra headers on every upstream request. |
| `model_overrides` | `{}` | Per-model metadata, keyed by upstream or namespaced id. |

### `[backends.model_overrides."<model-id>"]`

| Key | Description |
| --- | --- |
| `display_name` | Human-friendly name. |
| `context_length` | Sets both `context_length` and `context_window`. |
| `max_completion_tokens` | Advertised output cap. |
| `input_modalities` | e.g. `["text"]`, `["text", "image"]`. |
| `reasoning` | Whether the model thinks. |
| `reasoning_efforts` | Effort levels; also emitted as `thinking.levels`, and implies `reasoning` when unset. |

### `[loki]`

| Key | Default | Description |
| --- | --- | --- |
| `url` | required | Loki push endpoint, e.g. `http://127.0.0.1:3100/loki/api/v1/push`. Empty disables. |
| `job` | `local-llm-gw` | Value of the Loki `job` stream label. |

## Observability

### Prometheus (`GET /metrics`)

| Metric | Type | Labels |
| --- | --- | --- |
| `local_gw_backend_up` | gauge | `backend` — `1` if the last probe succeeded. |
| `local_gw_discovered_models` | gauge | `backend` |
| `local_gw_requests_total` | counter | `backend`, `model`, `status`, `harness` |
| `local_gw_tokens_total` | counter | `backend`, `model`, `kind` (`prompt`, `completion`, `cached`, `reasoning`) |
| `local_gw_request_duration_seconds` | summary | `backend`, `model` (`_sum`, `_count`) |
| `local_gw_ttft_seconds` | summary | `backend`, `model` (`_sum`, `_count`) |
| `local_gw_generation_duration_seconds_total` | counter | `backend`, `model` — generation time excluding TTFT; incremented only when TTFT was observed, completion tokens were reported, and generation time is above zero |

Token usage is read from `usage` (also `/response/usage`), accepting `prompt_tokens`/`input_tokens`,
`completion_tokens`/`output_tokens`, `prompt_tokens_details.cached_tokens` or
`cache_read_input_tokens`, and `completion_tokens_details.reasoning_tokens`. For streams, the final
SSE `data:` frame carrying `usage` is used.

### Loki push

One log line per request, JSON-encoded, pushed asynchronously over a bounded 512-slot channel:

| Field | Description |
| --- | --- |
| `backend` | Backend name. |
| `model` | Model id as requested by the client. |
| `upstream_model` | Model id actually sent upstream. |
| `path` | Upstream path suffix, e.g. `/chat/completions`. |
| `status` | Upstream HTTP status. |
| `stream` | Whether the response was an event stream. |
| `duration_ms` | Total request duration. |
| `ttft_ms` | Time to first byte, when observed. |
| `prompt_tokens`, `completion_tokens`, `cached_tokens`, `reasoning_tokens` | Token counts. |
| `tokens_per_sec` | Completion tokens divided by generation time. |
| `harness` | Client harness from `x-client-harness`. |
| `machine_id` | Client machine from `x-machine-id`. |

Stream labels: `job`, `backend`, `model`, `harness`, `status`.

### Client tracking headers

Optional, never required:

- `x-client-harness` — free-form client name; becomes the `harness` metric label.
- `x-machine-id` — free-form machine identifier; carried into the Loki event.

Both default to `unknown`.

## Development

```bash
cargo fmt --all
cargo clippy --all-targets -- -D warnings
cargo test --locked
cargo run -- --config config.example.toml --check
```

CI runs the same checks on every push to `main` and every pull request, and publishes
`ghcr.io/0xvirlx/local-llm-gw` on `main` (as `latest`), on `v*` tags, and on manual dispatch.

## License

MIT — see [LICENSE](LICENSE).
