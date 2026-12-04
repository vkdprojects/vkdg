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
  { path: 'compaction.trigger_tokens', min: 2, max: 4_294_967_295 },
  { path: 'compaction.target_tokens', min: 1, max: 4_294_967_294 },
  { path: 'compaction.keep_recent_turns', min: 1, max: 1_000 },
  { path: 'compaction.summary.max_tokens', min: 1, max: 16_384 },
  { path: 'compaction.summary.timeout_ms', min: 1, max: 120_000 },
  { path: 'compaction.summary.max_input_bytes', min: 1, max: 1_048_576 },
  { path: 'compaction.summary.max_concurrent', min: 1, max: 16 },
];

/** What the form holds: integers as typed, so an empty or half-typed field is not silently 0. */
export interface EfficiencyDraft {
  numbers: Record<string, string>;
  response_cache: { enabled: boolean; /** Empty = keep the cache in memory. */ path: string };
  dedup: { enabled: boolean };
  compression: { enabled: boolean };
  compaction: { enabled: boolean; strategy: CompactionStrategy; model: string };
}

export type IssueKind = 'integer' | 'range' | 'order' | 'model';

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

function write(root: Record<string, unknown>, path: string, value: unknown): void {
  const keys = path.split('.');
  const last = keys.pop() as string;
  let node = root;
  for (const key of keys) node = node[key] as Record<string, unknown>;
  node[last] = value;
}

/** A non-negative whole number written in plain digits, or `null`. */
export function parseCount(text: string): number | null {
  const t = text.trim();
  return /^\d{1,15}$/.test(t) ? Number(t) : null;
}

export function toDraft(config: EfficiencyConfig): EfficiencyDraft {
  return {
    numbers: Object.fromEntries(NUMBER_FIELDS.map((f) => [f.path, String(read(config, f.path))])),
    response_cache: { enabled: config.response_cache.enabled, path: config.response_cache.path ?? '' },
    dedup: { enabled: config.dedup.enabled },
    compression: { enabled: config.compression.enabled },
    compaction: {
      enabled: config.compaction.enabled,
      strategy: config.compaction.strategy,
      model: config.compaction.summary.model,
    },
  };
}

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
  return issues;
}

/** The policy the draft describes, laid over `base` so no field the form does not edit is lost. Assumes `draftIssues` is empty. */
export function draftToConfig(base: EfficiencyConfig, draft: EfficiencyDraft): EfficiencyConfig {
  // JSON, not structuredClone: the form hands in a Svelte reactive proxy, which structuredClone refuses.
  const config: EfficiencyConfig = JSON.parse(JSON.stringify(base));
  const root = config as unknown as Record<string, unknown>;
  for (const spec of NUMBER_FIELDS) {
    write(root, spec.path, parseCount(draft.numbers[spec.path] ?? '') ?? read(base, spec.path));
  }
  config.response_cache.enabled = draft.response_cache.enabled;
  config.response_cache.path = draft.response_cache.path.trim() || null;
  config.dedup.enabled = draft.dedup.enabled;
  config.compression.enabled = draft.compression.enabled;
  config.compaction.enabled = draft.compaction.enabled;
  config.compaction.strategy = draft.compaction.strategy;
  config.compaction.summary.model = draft.compaction.model.trim();
  return config;
}

/** True when the draft differs from the live policy it was made from. */
export function draftChanged(live: EfficiencyConfig, draft: EfficiencyDraft): boolean {
  return JSON.stringify(toDraft(live)) !== JSON.stringify(draft);
}

export type FeatureId = 'response_cache' | 'dedup' | 'compression' | 'compaction';

/** The features the live policy has switched on, in display order. */
export function enabledFeatures(config: EfficiencyConfig): FeatureId[] {
  const flags: [FeatureId, boolean][] = [
    ['response_cache', config.response_cache.enabled],
    ['dedup', config.dedup.enabled],
    ['compression', config.compression.enabled],
    ['compaction', config.compaction.enabled],
  ];
  return flags.filter(([, on]) => on).map(([id]) => id);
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
  compression: { outcome: CompressionOutcome; bytesSaved: number; estimatedTokensSaved: number } | null;
  /** `spent`: the summary reached the model, so it cost something even when the request was a replay. */
  summary: { outcome: SummaryOutcome; spent: boolean } | null;
  ttfbMs: number | null;
  ttftMs: number | null;
  sessionRef: string | null;
  /** The model name the client sent, only when it differs from the recorded one. */
  requestedModel: string | null;
}

/** What the gateway recorded about a request beyond forwarding it; `null` when it recorded nothing. */
export function provenance(r: RequestSummary): Provenance | null {
  const report = r.optimization ?? null;
  const ttfbMs = r.ttfb_ms ?? null;
  const ttftMs = r.ttft_ms ?? null;
  const sessionRef = r.session_ref ?? null;
  const requestedModel = r.model_requested && r.model_requested !== r.model ? r.model_requested : null;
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
    compression: c
      ? {
          outcome: c,
          bytesSaved: Math.max(0, c.input_bytes_before - c.input_bytes_after),
          estimatedTokensSaved: Math.max(0, c.estimated_tokens_before - c.estimated_tokens_after),
        }
      : null,
    summary: s ? { outcome: s, spent: s.status === 'completed' || s.status === 'failed' } : null,
    ttfbMs,
    ttftMs,
    sessionRef,
    requestedModel,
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
