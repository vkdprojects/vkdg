// View logic for efficiency settings and measurements: the editable draft of a
// policy and its validation, a request's provenance, and a few derived shares.
// Pure (no DOM, no Paraglide) so it is testable alone.

import type {
  CacheOutcome,
  ClientKey,
  CompactionStrategy,
  CompressionOutcome,
  DedupOutcome,
  DeliverySource,
  EfficiencyCompressionStats,
  EfficiencyConfig,
  EfficiencySettings,
  RequestSummary,
  SummaryOutcome,
  WarmupOutcome,
} from './api.js';

// ── The editable draft ─────────────────────────────────────────────────────

export interface NumberSpec {
  /** Dotted path of the field in the policy, e.g. `response_cache.ttl_secs`. */
  path: string;
  min: number;
  max?: number;
}

/**
 * The integer fields of the policy and their bounds. They mirror
 * `EfficiencyConfig::validate` in vkdg-core so a mistake is caught while typing;
 * the gateway stays the authority and may still refuse what passes here.
 */
export const NUMBER_FIELDS: readonly NumberSpec[] = [
  { path: 'response_cache.ttl_secs', min: 1, max: 86_400 },
  { path: 'response_cache.max_entries', min: 1, max: 100_000 },
  { path: 'response_cache.max_body_bytes', min: 1, max: 1_073_741_824 },
  { path: 'response_cache.max_bytes', min: 1, max: 1_073_741_824 },
  { path: 'dedup.wait_timeout_ms', min: 1, max: 120_000 },
  { path: 'dedup.max_in_flight', min: 1, max: 100_000 },
  { path: 'dedup.max_response_bytes', min: 1, max: 33_554_432 },
  { path: 'compression.min_chars', min: 500 },
  { path: 'compression.max_state_entries', min: 1, max: 100_000 },
  { path: 'compression.max_state_bytes', min: 1, max: 1_073_741_824 },
  { path: 'compression.state_ttl_secs', min: 1, max: 86_400 },
  { path: 'compression.dedupe_min_chars', min: 500, max: 1_000_000 },
  { path: 'prefix_warmup.min_tokens', min: 1_000, max: 1_000_000 },
  { path: 'prefix_warmup.max_wait_ms', min: 100, max: 120_000 },
  { path: 'prefix_warmup.max_in_flight', min: 1, max: 100_000 },
  { path: 'compaction.trigger_tokens', min: 2, max: 4_294_967_295 },
  { path: 'compaction.target_tokens', min: 1, max: 4_294_967_294 },
  { path: 'compaction.keep_recent_turns', min: 1, max: 1_000 },
  { path: 'compaction.summary.max_tokens', min: 1, max: 16_384 },
  { path: 'compaction.summary.timeout_ms', min: 1, max: 120_000 },
  { path: 'compaction.summary.max_input_bytes', min: 1, max: 1_048_576 },
  { path: 'compaction.summary.max_concurrent', min: 1, max: 16 },
];

/** Most model patterns the replay list takes. */
export const MAX_PATTERNS = 32;
/** Longest pattern, in bytes (the gateway counts bytes, not characters). */
export const MAX_PATTERN_BYTES = 128;

/**
 * What the gateway leaves out of its JSON while a field holds its default, with
 * that default. The form shows the default for a field that is missing and does
 * not add one on save, so a form nobody touched sends the policy back as it came.
 */
const LEFT_OUT_AT_DEFAULT: readonly (readonly [path: string, value: unknown])[] = [
  ['response_cache.unset_temperature_models', []],
  ['compression.shadow', false],
  ['compression.dedupe_results', false],
  ['compression.dedupe_min_chars', 2_000],
  ['prefix_warmup', { enabled: false, min_tokens: 30_000, max_wait_ms: 20_000, max_in_flight: 256 }],
];

/** What the form holds: integers as typed, so an empty or half-typed field is not silently 0. */
export interface EfficiencyDraft {
  numbers: Record<string, string>;
  response_cache: {
    enabled: boolean;
    /** Empty = keep the cache in memory. */
    path: string;
    /** One model pattern per line, as typed. */
    unset_temperature_models: string;
  };
  dedup: { enabled: boolean };
  compression: { enabled: boolean; shadow: boolean; dedupe_results: boolean };
  compaction: { enabled: boolean; strategy: CompactionStrategy; model: string };
  prefix_warmup: { enabled: boolean };
}

export type IssueKind = 'integer' | 'range' | 'order' | 'model' | 'too_many' | 'too_long' | 'wildcard' | 'conflict';

export interface FieldIssue {
  path: string;
  kind: IssueKind;
  min?: number;
  max?: number;
}

function read(root: unknown, path: string): unknown {
  return path
    .split('.')
    .reduce<unknown>(
      (node, key) => (node && typeof node === 'object' ? (node as Record<string, unknown>)[key] : undefined),
      root,
    );
}

/** Sets the field, creating the sections on the way: a gateway leaves out a section whose fields are all default. */
function write(root: Record<string, unknown>, path: string, value: unknown): void {
  const keys = path.split('.');
  const last = keys.pop() as string;
  let node = root;
  for (const key of keys) {
    node[key] ??= {};
    node = node[key] as Record<string, unknown>;
  }
  node[last] = value;
}

function remove(root: Record<string, unknown>, path: string): void {
  const keys = path.split('.');
  const last = keys.pop() as string;
  const parent = keys.length === 0 ? root : read(root, keys.join('.'));
  if (parent && typeof parent === 'object') delete (parent as Record<string, unknown>)[last];
}

/** The gateway's default for a field it may leave out, or `undefined` for any other field. */
function defaultOf(path: string): unknown {
  for (const [at, value] of LEFT_OUT_AT_DEFAULT) {
    if (path === at) return value;
    if (path.startsWith(`${at}.`)) return read(value, path.slice(at.length + 1));
  }
  return undefined;
}

/** Structural equality of two JSON values, whatever the order of their keys. */
function sameJson(a: unknown, b: unknown): boolean {
  if (a === b) return true;
  if (!a || !b || typeof a !== 'object' || typeof b !== 'object' || Array.isArray(a) !== Array.isArray(b)) return false;
  const [x, y] = [a as Record<string, unknown>, b as Record<string, unknown>];
  const keys = Object.keys(x);
  return keys.length === Object.keys(y).length && keys.every((key) => sameJson(x[key], y[key]));
}

/** A non-negative whole number written in plain digits, or `null`. */
export function parseCount(text: string): number | null {
  const t = text.trim();
  return /^\d{1,15}$/.test(t) ? Number(t) : null;
}

/** The patterns typed one per line: each trimmed, blank lines dropped. Order is kept; nothing is capped or deduplicated here. */
export function parsePatternList(text: string): string[] {
  return text
    .split(/\r\n|\r|\n/)
    .map((line) => line.trim())
    .filter((line) => line !== '');
}

export function toDraft(config: EfficiencyConfig): EfficiencyDraft {
  return {
    numbers: Object.fromEntries(
      NUMBER_FIELDS.map((f) => [f.path, String(read(config, f.path) ?? defaultOf(f.path))]),
    ),
    response_cache: {
      enabled: config.response_cache.enabled,
      path: config.response_cache.path ?? '',
      unset_temperature_models: (config.response_cache.unset_temperature_models ?? []).join('\n'),
    },
    dedup: { enabled: config.dedup.enabled },
    compression: {
      enabled: config.compression.enabled,
      shadow: config.compression.shadow ?? false,
      dedupe_results: config.compression.dedupe_results ?? false,
    },
    compaction: {
      enabled: config.compaction.enabled,
      strategy: config.compaction.strategy,
      model: config.compaction.summary.model,
    },
    prefix_warmup: { enabled: config.prefix_warmup?.enabled ?? false },
  };
}

const encoder = new TextEncoder();

/** Everything wrong with the draft; empty when it can be sent. */
export function draftIssues(draft: EfficiencyDraft): FieldIssue[] {
  const issues: FieldIssue[] = [];
  const value: Record<string, number> = {};
  for (const spec of NUMBER_FIELDS) {
    const n = parseCount(draft.numbers[spec.path] ?? '');
    if (n === null) {
      issues.push({ path: spec.path, kind: 'integer' });
      continue;
    }
    value[spec.path] = n;
    if (n < spec.min || (spec.max !== undefined && n > spec.max)) {
      issues.push({ path: spec.path, kind: 'range', min: spec.min, max: spec.max });
    }
  }
  const body = value['response_cache.max_body_bytes'];
  const total = value['response_cache.max_bytes'];
  if (body !== undefined && total !== undefined && body > total) {
    issues.push({ path: 'response_cache.max_body_bytes', kind: 'order' });
  }
  const target = value['compaction.target_tokens'];
  const trigger = value['compaction.trigger_tokens'];
  if (target !== undefined && trigger !== undefined && target >= trigger) {
    issues.push({ path: 'compaction.target_tokens', kind: 'order' });
  }
  const { enabled, strategy, model } = draft.compaction;
  if (enabled && strategy === 'summarize' && (model.trim() === '' || /[*?]/.test(model))) {
    issues.push({ path: 'compaction.summary.model', kind: 'model' });
  }
  const list = 'response_cache.unset_temperature_models';
  const patterns = parsePatternList(draft.response_cache.unset_temperature_models);
  if (patterns.length > MAX_PATTERNS) issues.push({ path: list, kind: 'too_many', max: MAX_PATTERNS });
  if (patterns.some((p) => encoder.encode(p).length > MAX_PATTERN_BYTES)) {
    issues.push({ path: list, kind: 'too_long', max: MAX_PATTERN_BYTES });
  }
  if (patterns.includes('*')) issues.push({ path: list, kind: 'wildcard' });
  // The gateway refuses it only once compression is on, which is when a pointer could dangle.
  if (draft.compression.enabled && draft.compression.dedupe_results && draft.compaction.enabled) {
    issues.push({ path: 'compression.dedupe_results', kind: 'conflict' });
  }
  return issues;
}

/** The policy the draft describes, laid over `base` so no field the form does not edit is lost. Assumes `draftIssues` is empty. */
export function draftToConfig(base: EfficiencyConfig, draft: EfficiencyDraft): EfficiencyConfig {
  // JSON, not structuredClone: the form hands in a Svelte reactive proxy, which structuredClone refuses.
  const config: EfficiencyConfig = JSON.parse(JSON.stringify(base));
  const root = config as unknown as Record<string, unknown>;
  for (const spec of NUMBER_FIELDS) {
    const typed = parseCount(draft.numbers[spec.path] ?? '');
    write(root, spec.path, typed ?? read(base, spec.path) ?? defaultOf(spec.path));
  }
  config.response_cache.enabled = draft.response_cache.enabled;
  config.response_cache.path = draft.response_cache.path.trim() || null;
  config.response_cache.unset_temperature_models = parsePatternList(draft.response_cache.unset_temperature_models);
  config.dedup.enabled = draft.dedup.enabled;
  config.compression.enabled = draft.compression.enabled;
  config.compression.shadow = draft.compression.shadow;
  config.compression.dedupe_results = draft.compression.dedupe_results;
  write(root, 'prefix_warmup.enabled', draft.prefix_warmup.enabled);
  config.compaction.enabled = draft.compaction.enabled;
  config.compaction.strategy = draft.compaction.strategy;
  config.compaction.summary.model = draft.compaction.model.trim();
  for (const [path, standard] of LEFT_OUT_AT_DEFAULT) {
    if (read(base, path) === undefined && sameJson(read(root, path), standard)) remove(root, path);
  }
  return config;
}

/** True when the draft differs from the live policy it was made from. */
export function draftChanged(live: EfficiencyConfig, draft: EfficiencyDraft): boolean {
  // Blanks around a pattern and empty lines are not sent, so they are not a change.
  const canonical = (d: EfficiencyDraft) =>
    JSON.stringify({
      ...d,
      response_cache: {
        ...d.response_cache,
        unset_temperature_models: parsePatternList(d.response_cache.unset_temperature_models),
      },
    });
  return canonical(toDraft(live)) !== canonical(draft);
}

export type FeatureId = 'response_cache' | 'dedup' | 'prefix_warmup' | 'compression' | 'compaction';

/** The features the live policy has switched on, in display order. */
export function enabledFeatures(config: EfficiencyConfig): FeatureId[] {
  const flags: [FeatureId, boolean][] = [
    ['response_cache', config.response_cache.enabled],
    ['dedup', config.dedup.enabled],
    ['prefix_warmup', config.prefix_warmup?.enabled ?? false],
    ['compression', config.compression.enabled],
    ['compaction', config.compaction.enabled],
  ];
  return flags.filter(([, on]) => on).map(([id]) => id);
}

export type CompressionMode = 'off' | 'measuring' | 'on';

/** What the compression settings do: `measuring` records what it would remove and changes no request. */
export function compressionMode(c: { enabled: boolean; shadow: boolean }): CompressionMode {
  if (c.enabled) return 'on';
  return c.shadow ? 'measuring' : 'off';
}

// ── Request provenance ─────────────────────────────────────────────────────

export interface Provenance {
  delivery: DeliverySource;
  /**
   * The body repeated an earlier call's response: the request carries no
   * provider usage or cost of its own.
   */
  replayed: boolean;
  cache: { outcome: CacheOutcome; bypassReason: string | null } | null;
  dedup: { outcome: DedupOutcome; waitMs: number | null } | null;
  warmup: { outcome: WarmupOutcome; waitMs: number | null } | null;
  compression: {
    outcome: CompressionOutcome;
    /**
     * `false`: a shadow measurement. The request went out unchanged, and every
     * figure is what compression would have removed.
     */
    applied: boolean;
    bytesSaved: number;
    estimatedTokensSaved: number;
    duplicateResults: number;
    duplicateBytes: number;
  } | null;
  /** `spent`: the summary reached the model, so it cost something even when the request was a replay. */
  summary: { outcome: SummaryOutcome; spent: boolean } | null;
  /** Set only when the client sent its body encoded; the sizes are `null` when the gateway recorded none. */
  requestBody: { encoding: string; wireBytes: number | null; decodedBytes: number | null } | null;
  ttfbMs: number | null;
  ttftMs: number | null;
  sessionRef: string | null;
  /** The model name the client sent, only when it differs from the recorded one. */
  requestedModel: string | null;
  /** The model name sent upstream once a combo resolved, only when it differs from the recorded one. */
  upstreamModel: string | null;
}

/** What the gateway recorded about a request beyond forwarding it; `null` when it recorded nothing. */
export function provenance(r: RequestSummary): Provenance | null {
  const report = r.optimization ?? null;
  const ttfbMs = r.ttfb_ms ?? null;
  const ttftMs = r.ttft_ms ?? null;
  const sessionRef = r.session_ref ?? null;
  const requestedModel = r.model_requested && r.model_requested !== r.model ? r.model_requested : null;
  const upstreamModel = report?.upstream_model && report.upstream_model !== r.model ? report.upstream_model : null;
  if (!report && ttfbMs === null && ttftMs === null && sessionRef === null && requestedModel === null) {
    return null;
  }
  const delivery = report?.delivery ?? 'upstream';
  const c = report?.compression ?? null;
  const s = report?.summary ?? null;
  return {
    delivery,
    replayed: delivery !== 'upstream',
    cache: report?.cache ? { outcome: report.cache, bypassReason: report.cache_bypass_reason } : null,
    dedup: report?.dedup ? { outcome: report.dedup, waitMs: report.dedup_wait_ms } : null,
    warmup: report?.warmup ? { outcome: report.warmup, waitMs: report.warmup_wait_ms ?? null } : null,
    compression: c
      ? {
          outcome: c,
          // A row from a gateway that predates shadow mode has no flag, and was applied.
          applied: c.applied !== false,
          bytesSaved: Math.max(0, c.input_bytes_before - c.input_bytes_after),
          estimatedTokensSaved: Math.max(0, c.estimated_tokens_before - c.estimated_tokens_after),
          duplicateResults: c.duplicate_results ?? 0,
          duplicateBytes: c.duplicate_bytes ?? 0,
        }
      : null,
    summary: s ? { outcome: s, spent: s.status === 'completed' || s.status === 'failed' } : null,
    requestBody: report?.request_encoding
      ? {
          encoding: report.request_encoding,
          wireBytes: report.request_wire_bytes ?? null,
          decodedBytes: report.request_decoded_bytes ?? null,
        }
      : null,
    ttfbMs,
    ttftMs,
    sessionRef,
    requestedModel,
    upstreamModel,
  };
}

// ── Derived shares ─────────────────────────────────────────────────────────

/** Share of the input the compressor removed, by bytes; `null` when nothing was compressed. */
export function compressionShare(c: EfficiencyCompressionStats): number | null {
  return c.bytes_before > 0 ? Math.min(1, c.bytes_saved / c.bytes_before) : null;
}

/** The tenants the cache can be invalidated for: those of the keys, plus the anonymous `default`. */
export function tenantsOf(keys: Pick<ClientKey, 'tenant_id'>[]): string[] {
  return [...new Set(['default', ...keys.map((k) => k.tenant_id)])].sort();
}

/**
 * The live settings a refused change carries in its `details` (a 409
 * `revision_conflict`), or `null` when the answer does not have that shape.
 */
export function settingsFromConflict(details: unknown): EfficiencySettings | null {
  if (!details || typeof details !== 'object') return null;
  const d = details as Record<string, unknown>;
  const config = d.config;
  const policy =
    !!config &&
    typeof config === 'object' &&
    ['response_cache', 'dedup', 'compression', 'compaction'].every((key) => {
      const section = (config as Record<string, unknown>)[key];
      return !!section && typeof section === 'object';
    });
  const valid = typeof d.revision === 'number' && (d.source === 'file' || d.source === 'admin') && policy;
  return valid ? (details as EfficiencySettings) : null;
}

export type ByteUnit = 'B' | 'KiB' | 'MiB' | 'GiB';

/** A byte count in the largest binary unit that keeps it at or above 1, e.g. `36000` → 35.16 KiB. */
export function scaleBytes(bytes: number): { value: number; unit: ByteUnit } {
  const units: ByteUnit[] = ['B', 'KiB', 'MiB', 'GiB'];
  let value = Math.max(0, bytes);
  let step = 0;
  while (value >= 1024 && step < units.length - 1) {
    value /= 1024;
    step += 1;
  }
  return { value, unit: units[step] };
}
