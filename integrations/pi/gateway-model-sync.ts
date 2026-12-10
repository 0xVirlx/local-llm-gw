// @ts-nocheck
// gateway-model-sync — keep Pi's custom providers in sync with an OpenAI-compatible
// gateway (e.g. local-llm-gw) instead of hand-editing ~/.pi/agent/models.json.
//
// On every Pi start the extension:
//  1. Reads ~/.pi/agent/models.json and collects every provider that declares a
//     baseUrl + apiKey (those gateways are the source of truth).
//  2. Additionally syncs a default gateway from the environment when no provider
//     points at it:
//        LOCAL_LLM_GW_URL      (default: http://localhost:8318)
//        LOCAL_LLM_GW_API_KEY  (optional bearer key; empty = only if models.json
//                                already carries the credentials)
//  3. For each target it does GET {baseUrl}/models and re-registers the provider
//     with the live model list, deriving Pi metadata from the gateway payload.
//
// - The factory is async and Pi awaits it (loader: `await factory(api)`), so the
//   list is registered before the session / --list-models starts.
// - If a gateway is unreachable (3 s timeout) the static list from models.json is
//   kept as fallback. A provider is never left without models.
// - local-llm-gw publishes metadata in FLAT form (reasoning, reasoning_efforts,
//   thinking.levels, capabilities.vision/reasoning, context_window,
//   max_completion_tokens): from there `reasoning`, `thinkingLevelMap` and the
//   output cap are derived automatically. The gateway is
//   the source of truth for thinking; OVERRIDES/models.json only curate what the
//   gateway does not publish.
// - Debug: PI_GW_SYNC_DEBUG=1 writes a log to /tmp/pi-gw-sync.log
//
// Note: the declared contextWindow must cover Pi's system prompt (~13K) + safety
// margin (~4K) + the answer, otherwise Pi clamps max_tokens down to ~1 and every
// reply comes out truncated. The defaults below (131072) cover it comfortably.

import fs from "node:fs";
import os from "node:os";
import path from "node:path";

const AGENT_DIR =
  process.env.PI_CODING_AGENT_DIR || path.join(os.homedir(), ".pi", "agent");
const MODELS_JSON = path.join(AGENT_DIR, "models.json");
const DEBUG = !!process.env.PI_GW_SYNC_DEBUG;
const LOG_FILE = "/tmp/pi-gw-sync.log";
const FETCH_TIMEOUT_MS = 3000;

// Default gateway used when models.json does not already declare one.
const GW_URL = process.env.LOCAL_LLM_GW_URL ?? "http://localhost:8318";
const GW_KEY = process.env.LOCAL_LLM_GW_API_KEY ?? "";
const GW_PROVIDER = "local-llm";

// Floor for gateways that do not publish context metadata (some mirrors only
// carry id/status). Models that do publish context_length/context_window win.
const DEFAULTS = { contextWindow: 131072, maxTokens: 16384 };

// Per-model exceptions, keyed by model id as it appears in /v1/models.
// `reasoning: true` declares thinking support even when the gateway does not
// publish it. `compat` is passed through to the Pi model verbatim.
const OVERRIDES: Record<
  string,
  {
    contextWindow?: number;
    maxTokens?: number;
    reasoning?: boolean;
    thinkingLevelMap?: Record<string, string | null>;
    compat?: Record<string, unknown>;
  }
> = {
  // Example — a llama.cpp model served with `llama-server --jinja` does NOT
  // understand the OpenAI `reasoning_effort` field; its thinking is toggled
  // through chat_template_kwargs instead. Tell Pi to use the qwen chat-template
  // switch for it:
  //
  // "mybackend/some-qwen-model": { compat: { thinkingFormat: "qwen-chat-template" } },
  //
  // Other available knobs per model: contextWindow, maxTokens, reasoning,
  // thinkingLevelMap (see buildThinkingLevelMap below for its semantics).
};

// Thinking levels Pi knows besides "off"
// (pi-ai/dist/providers/model-schema.js: THINKING_LEVELS).
const PI_LEVELS = ["minimal", "low", "medium", "high", "xhigh", "max"];

// Gateway reasoning_efforts -> Pi thinkingLevelMap.
// Semantics of getSupportedThinkingLevels (pi-ai/dist/models.js) and of the
// send path (pi-ai/dist/api/openai-completions.js):
//  - a level mapped to null  -> it is HIDDEN from Pi's selector
//  - xhigh and max           -> only shown when mapped to a string
//  - with the "off" level    -> Pi sends no reasoningEffort and thinkingLevelMap.off
//                               is sent when it is a string. Mapping off: "none" is
//                               what makes "off" truly disable thinking on engines
//                               that honor reasoning_effort (0 reasoning tokens).
//                               If the efforts list has no "none", leave `off`
//                               undefined: the level stays visible and "off" sends
//                               nothing (neutral) instead of being hidden.
function buildThinkingLevelMap(efforts: any): Record<string, string | null> | undefined {
  if (!Array.isArray(efforts) || efforts.length === 0) return undefined;
  const has = (v: string) => efforts.indexOf(v) !== -1;
  const map: Record<string, string | null> = {};
  if (has("none") || has("off")) map.off = "none";
  for (const lvl of PI_LEVELS) map[lvl] = has(lvl) ? lvl : null;
  return map;
}

// Read model metadata in both shapes that circulate:
//  - local-llm-gw: FLAT (reasoning, reasoning_efforts, thinking.levels,
//    capabilities.vision/reasoning, context_window, input_modalities, display_name)
//  - hosted gateways: nested under `metadata` (capabilities, context_window, pricing)
function readMeta(entry: any) {
  const md = entry.metadata || {};
  const caps = entry.capabilities || md.capabilities || {};
  const efforts =
    entry.reasoning_efforts ??
    (entry.thinking && entry.thinking.levels) ??
    md.reasoning_efforts ??
    (md.thinking && md.thinking.levels);
  const mods = Array.isArray(entry.input_modalities)
    ? entry.input_modalities
    : entry.architecture && entry.architecture.input_modalities;
  const vision =
    caps.vision === true || (Array.isArray(mods) && mods.indexOf("image") !== -1);
  const reasoning =
    entry.reasoning === true ||
    caps.reasoning === true ||
    (Array.isArray(entry.supported_parameters) &&
      entry.supported_parameters.indexOf("reasoning") !== -1);
  return {
    md,
    vision,
    reasoning,
    efforts,
    name: md.display_name || entry.display_name || entry.id,
    contextWindow:
      entry.context_window ?? md.context_window ?? entry.context_length ?? undefined,
    maxCompletionTokens:
      entry.max_completion_tokens ?? md.max_completion_tokens ??
      entry.max_output_tokens ?? md.max_output_tokens ?? undefined,
    pricing: md.pricing ?? entry.pricing,
  };
}

function log(msg: string) {
  if (!DEBUG) return;
  try {
    fs.appendFileSync(LOG_FILE, `[${new Date().toISOString()}] ${msg}\n`);
  } catch {}
}

async function fetchModels(baseUrl: string, key: string): Promise<any[]> {
  const url = baseUrl.replace(/\/+$/, "") + "/models";
  const res = await fetch(url, {
    headers: key ? { Authorization: `Bearer ${key}` } : {},
    signal: AbortSignal.timeout(FETCH_TIMEOUT_MS),
  });
  if (!res.ok) throw new Error(`HTTP ${res.status}`);
  const body: any = await res.json();
  return Array.isArray(body?.data) ? body.data : [];
}

// Output cap derived from the window size for models without an explicit
// max_completion_tokens: 1/8 of the window, clamped to [4096, 32768]
// (128K -> 16384; 256K and 1M -> 32768).
function deriveMaxTokens(cw: number): number {
  return Math.min(32768, Math.max(4096, Math.floor(cw / 8)));
}

function mapModel(entry: any, old?: any) {
  const m = readMeta(entry);
  const ov = OVERRIDES[entry.id] || {};
  const cw = m.contextWindow ?? ov.contextWindow ?? DEFAULTS.contextWindow;
  // The gateway wins: a published max_completion_tokens (or the value derived
  // from the window) REPLACES a stale maxTokens curated in models.json (e.g. an
  // obsolete 8192) instead of being inherited forever.
  const maxTokens = m.maxCompletionTokens ?? ov.maxTokens ?? deriveMaxTokens(cw);
  const model: any = {
    id: entry.id,
    name: m.name,
    contextWindow: cw,
    maxTokens,
    // Pi only accepts "text" | "image"; image is added when the upstream
    // advertises it via capabilities.vision or input_modalities.
    input: m.vision ? ["text", "image"] : ["text"],
  };
  // reasoning: whatever the gateway publishes (flat reasoning, capabilities.reasoning
  // or supported_parameters), else the local curation (OVERRIDES or a curated
  // models.json). Without model.reasoning, Pi only offers thinking "off".
  if (m.reasoning || ov.reasoning === true || old?.reasoning === true) model.reasoning = true;
  const tlm = ov.thinkingLevelMap ?? buildThinkingLevelMap(m.efforts) ?? old?.thinkingLevelMap;
  if (tlm) model.thinkingLevelMap = tlm;
  const compat = ov.compat ?? old?.compat;
  if (compat) model.compat = compat;
  // cost is ALWAYS defined: pi reads model.cost.tiers inside calculateCost without
  // guarding, and a model registered without cost crashes with
  // "Cannot read properties of undefined (reading 'tiers')". No pricing => free.
  const p = m.pricing;
  model.cost = {
    input: p?.input_per_mtok ?? 0,
    output: p?.output_per_mtok ?? 0,
    cacheRead: p?.cached_input_per_mtok ?? 0,
    cacheWrite: 0,
  };
  return model;
}

// Auto-curation of the static file: when a gateway answers, converge the models
// list in models.json with the live one. Curated per-id fields from the file
// (contextWindow/cost) are kept for models that still exist (maxTokens is NOT
// kept anymore: the gateway or the derived value wins), and
// models whose backend prefix is absent from the live list are kept too (a dead
// backend must not wipe its fallback entries). Atomic write (tmp + rename).
// Returns true when it rewrote the file.
function syncToFile(cfg: any, providerName: string, live: any[]) {
  const prov = cfg.providers?.[providerName];
  if (!prov || !Array.isArray(prov.models)) return false;
  const prev: any[] = prov.models;
  const prevById = new Map(prev.map((m: any) => [m.id, m]));
  const livePrefixes = new Set(live.map((e: any) => String(e.id).split("/")[0]));
  const next = live.map((entry: any) => {
    const old = prevById.get(entry.id);
    const m = readMeta(entry);
    const ov = OVERRIDES[entry.id] || {};
    const p = m.pricing;
    const cw =
      m.contextWindow ?? old?.contextWindow ?? ov.contextWindow ?? DEFAULTS.contextWindow;
    // same precedence as mapModel: gateway/derived beats the file's old
    // maxTokens (an obsolete 8192 is no longer pinned forever).
    const maxTokens = m.maxCompletionTokens ?? ov.maxTokens ?? deriveMaxTokens(cw);
    const out: any = {
      id: entry.id,
      contextWindow: cw,
      maxTokens,
      input: m.vision ? ["text", "image"] : ["text"],
      cost: old?.cost ?? {
        input: p?.input_per_mtok ?? 0,
        output: p?.output_per_mtok ?? 0,
        cacheRead: p?.cached_input_per_mtok ?? 0,
        cacheWrite: 0,
      },
    };
    // what the gateway publishes wins; the file's curation is kept as fallback
    // for models whose backend did not answer
    if (m.reasoning || ov.reasoning === true || old?.reasoning === true) out.reasoning = true;
    const tlm = ov.thinkingLevelMap ?? buildThinkingLevelMap(m.efforts) ?? old?.thinkingLevelMap;
    if (tlm) out.thinkingLevelMap = tlm;
    const compat = ov.compat ?? old?.compat;
    if (compat) out.compat = compat;
    return out;
  });
  // static models whose backend is not represented in the live list
  for (const m of prev) {
    if (!live.some((e: any) => e.id === m.id) && !livePrefixes.has(String(m.id).split("/")[0])) {
      next.push(m);
    }
  }
  if (JSON.stringify(next) === JSON.stringify(prev)) return false;
  prov.models = next;
  const tmp = `${MODELS_JSON}.tmp.${process.pid}.${providerName}`;
  fs.writeFileSync(tmp, JSON.stringify(cfg, null, 2) + "\n");
  fs.renameSync(tmp, MODELS_JSON);
  return true;
}

export default async function (pi: any) {
  let cfg: any;
  try {
    cfg = JSON.parse(fs.readFileSync(MODELS_JSON, "utf8"));
  } catch (e: any) {
    log(`models.json unreadable: ${e.message}`);
    cfg = { providers: {} };
  }
  const providers: [string, any][] = Object.entries(cfg.providers || {});
  // Sync targets: every provider in models.json with baseUrl + apiKey...
  const targets: { name: string; baseUrl: string; key: string }[] =
    providers
      .filter(([, p]: [string, any]) => p?.baseUrl && p?.apiKey)
      .map(([name, p]: [string, any]) => ({
        name,
        baseUrl: String(p.baseUrl),
        key: p.apiKey,
      }));
  // ...plus the env-configured default gateway when nothing points at it yet.
  const norm = (u: string) => u.replace(/\/+$/, "");
  if (GW_KEY && !targets.some((t) => norm(t.baseUrl) === norm(GW_URL))) {
    targets.push({ name: GW_PROVIDER, baseUrl: GW_URL, key: GW_KEY });
  }
  await Promise.all(
    targets.map(async ({ name, baseUrl, key }) => {
      try {
        const models = await fetchModels(baseUrl, key);
        if (!models.length) {
          log(`${name}: 0 models from gateway, keeping static list`);
          return;
        }
        const declared = cfg.providers?.[name];
        const prevById = new Map(
          (Array.isArray(declared?.models) ? declared.models : []).map((m: any) => [m.id, m]),
        );
        const conf = {
          name: declared?.name || name,
          baseUrl,
          api: declared?.api || "openai-completions",
          models: models.map((entry: any) => mapModel(entry, prevById.get(entry.id))),
        };
        conf["apiKey"] = key;
        pi.registerProvider(name, conf);
        try {
          if (syncToFile(cfg, name, models))
            log(`${name}: models.json auto-curated (${models.length} live models)`);
        } catch (e2: any) {
          log(`${name}: failed auto-curating models.json: ${e2.message}`);
        }
        log(`${name}: ${models.length} models synced`);
      } catch (e: any) {
        log(`${name}: gateway unavailable (${e.message}), using static list`);
      }
    }),
  );
}
