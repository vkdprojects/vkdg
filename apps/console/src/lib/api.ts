// Typed client for the VKDG admin API.
// In the embedded SPA, origin = same Rust server (port 9090).
// In dev (bun dev), configure VITE_ADMIN_URL in .env.development.

const BASE = import.meta.env.VITE_ADMIN_URL ?? '';

/**
 * A failed admin call. `message` is the server's own text (or `HTTP <status>`),
 * so existing handlers keep working; `code` and `details` let a screen react to
 * a specific refusal, such as a stale revision, in the user's language.
 */
export class ApiError extends Error {
  readonly status: number;
  readonly code: string | null;
  readonly details: unknown;

  constructor(message: string, status: number, code: string | null = null, details: unknown = null) {
    super(message);
    this.name = 'ApiError';
    this.status = status;
    this.code = code;
    this.details = details;
  }
}

async function req<T>(method: string, path: string, body?: unknown): Promise<T> {
  const r = await fetch(`${BASE}${path}`, {
    method,
    headers: body ? { 'Content-Type': 'application/json' } : {},
    body: body ? JSON.stringify(body) : undefined,
    credentials: 'include',
  });
  if (!r.ok) {
    const err: unknown = await r.json().catch(() => null);
    const fields: Record<string, unknown> = err && typeof err === 'object' ? (err as Record<string, unknown>) : {};
    throw new ApiError(
      typeof fields.message === 'string' ? fields.message : `HTTP ${r.status}`,
      r.status,
      typeof fields.code === 'string' ? fields.code : null,
      fields.details ?? null,
    );
  }
  // DELETE endpoints answer 204 with no body.
  if (r.status === 204) return undefined as T;
  return r.json() as T;
}

// ── Types ──────────────────────────────────────────────────────────────────
export interface SystemInfo {
  version: string;
  status: string;
  config_revision: number;
  uptime_secs: number;
  connection_count: number;
  active_requests: number;
}

export interface SessionUser {
  user_id: string;
  role: 'viewer' | 'operator' | 'admin';
}

export type ConnectionStatus = 'healthy' | 'degraded' | 'circuit_open' | 'cooldown' | 'unknown';

export interface ConnectionSummary {
  id: string;
  provider: string;
  /** `unknown` when the data plane is not running. */
  status: ConnectionStatus;
  model_count: number;
  /** Model patterns this connection serves, e.g. `claude-*`. */
  models: string[];
  /** Share of traffic relative to other connections matching the same model. */
  weight: number;
  active_requests: number;
  max_concurrent: number;
  /** RFC 3339; set while cooling down or while the circuit is open. */
  cooldown_until?: string;
  /** The provider account backing this connection; omitted for API-key/OAuth2. */
  account_id?: string;
  /**
   * Which tier routing treats this connection as: `subscription` (a login on
   * an OAuth provider, or tagged `subscription`) or `api` (an API key, or
   * tagged `api`). `subscription_first` routes use API connections last.
   */
  tier?: 'subscription' | 'api';
  /** Set only while cooling down. */
  failure_count?: number;
  /** The connection's spend limits, shortest period first, and where each stands; empty without limits. */
  spend_limits?: SpendLimitState[];
  /** The running `total` counter, when the connection has one (it also survives its `total` limit being removed). */
  spend_total?: SpendTotal;
}

/** PATCH body: an absent field is left as it is. `models` must be non-empty; the numbers at least 1. */
export interface ConnectionPatch {
  models?: string[];
  max_concurrent?: number;
  weight?: number;
}

export interface ConnectionTestResult {
  latency_ms: number;
  ok: boolean;
  error?: string;
}

export type KeyScope = 'data_inference' | 'data_image';

export interface ClientKey {
  id: string;
  name: string;
  tenant_id: string;
  /** Safe-to-show start of the key, e.g. `vkdg_1a2b3c4d`. */
  prefix: string;
  scopes: KeyScope[];
  created_at: string;
  last_used_at?: string | null;
  revoked_at?: string | null;
  expires_at?: string | null;
  allowed_models: string[];
  allowed_ips: string[];
  monthly_token_limit?: number | null;
  requests_per_minute?: number | null;
  /** Requests from this key are kept out of the request history. */
  no_log: boolean;
  /** Tokens and requests this calendar month (UTC). */
  usage_this_month?: { input_tokens: number; output_tokens: number; requests: number } | null;
  status: 'active' | 'disabled' | 'expired' | 'revoked';
}

/** Optional create-time limits; absent = unrestricted. */
export interface KeyLimits {
  /** RFC 3339 instant. */
  expires_at?: string;
  allowed_models?: string[];
  /** Addresses or CIDR ranges. */
  allowed_ips?: string[];
  monthly_token_limit?: number;
  requests_per_minute?: number;
  no_log?: boolean;
}

/**
 * PATCH body: an absent field is left as it is; `null` clears
 * `expires_at`, `monthly_token_limit` or `requests_per_minute`.
 */
export interface KeyPatch {
  name?: string;
  scopes?: KeyScope[];
  expires_at?: string | null;
  allowed_models?: string[];
  allowed_ips?: string[];
  monthly_token_limit?: number | null;
  requests_per_minute?: number | null;
  no_log?: boolean;
}

/** Returned once by createKey and regenerateKey; `key` is never shown again. */
export interface CreatedKey extends ClientKey {
  key: string;
}

export type UsageWindowKind = 'five_hour' | 'weekly' | 'weekly_sonnet' | 'weekly_opus';

export interface UsageWindow {
  kind: UsageWindowKind;
  /** 0-100 as reported by the upstream; may exceed 100 on overshoot. */
  used_percent: number;
  /** Unix seconds; null when the upstream gave no reset time. */
  resets_at: number | null;
}

export interface Account {
  id: string;
  provider: string;
  label: string;
  expires_at: string | null;
  has_refresh_token: boolean;
  status: 'active' | 'needs_login';
  revoked_reason?: string;
  /**
   * Credit reporting for providers that sell credits (Kiro's Q Developer
   * plans). `reported` when the upstream answered, `unavailable` when it did
   * not; absent for providers that bill some other way. A missing figure is
   * omitted, never a fabricated 0.
   */
  credits_source?: 'reported' | 'unavailable';
  credits_used?: number;
  credits_limit?: number;
  /** Unix seconds when the credit period resets. */
  credits_period_end?: number;
  credits_plan?: string;
  /** RFC3339 time the credit figures were last read from the upstream. */
  credits_checked_at?: string;
  /** Opaque fingerprint of the upstream user, when reported. */
  credits_user_ref?: string;
  /**
   * Rate-limit windows for providers that meter by window (Claude Code, Codex).
   * Only windows the upstream reported are present — a plan with no general
   * weekly limit has no `weekly` entry. Absent when none were reported.
   */
  usage_windows?: UsageWindow[];
  /** `api_key` for an account registered from an API key; absent for logins. */
  auth_method?: 'api_key';
  /**
   * What this gateway counted for an API-key account from the responses it
   * served. Not provider billing and not a balance: an inference key cannot
   * read the provider's credit or spend limits. Absent for other accounts.
   */
  local_usage?: LocalUsage;
  /**
   * The connection that serves this API-key account: the one its spend limits
   * apply to. Absent for other accounts and for a key with no connection.
   */
  connection_id?: string;
  /** That connection's spend limits and where each stands; present, possibly empty, with `connection_id`. */
  spend_limits?: SpendLimitState[];
  /** The running `total` counter of that connection, when it has one. */
  spend_total?: SpendTotal;
}

/** What a spend limit counts over: rolling windows (not calendar periods), or everything since the counter began. */
export type SpendPeriod = 'hour' | 'day' | 'week' | 'month' | 'total';

/**
 * One spend limit of a connection and where it stands. Spend is what this gateway
 * counted from finished responses at list price (a model with no price counts as
 * 0), not provider billing.
 */
export interface SpendLimitState {
  per: SpendPeriod;
  limit_usd: number;
  /** Spent inside the window, or since the counter began for `total`. */
  spent_usd: number;
  /** What is left before the limit; 0 once it is reached. */
  remaining_usd: number;
  /** The limit is reached: the connection takes no requests. */
  capped: boolean;
  /** While a windowed limit is reached: seconds until it frees. `null` while under it, and always for `total`, which never frees by itself. */
  resets_in_secs: number | null;
  /** `total` only: when its counter began counting (UTC milliseconds). */
  since_ms?: number;
}

/** The running `total` counter of a connection. */
export interface SpendTotal {
  spent_usd: number;
  /** When counting began: the first `total` limit, or the last reset (UTC milliseconds). */
  since_ms: number;
  /** When it was last reset by hand (UTC milliseconds); absent if never. */
  reset_at_ms?: number;
}

/** One entry of a spend limits body: at most one per period, `usd` above 0 and at most 10,000,000. */
export interface SpendLimitInput {
  usd: number;
  per: SpendPeriod;
}

/** Requests by how they ended. */
export interface LocalUsageRequests {
  completed: number;
  failed: number;
  cancelled: number;
}

/** Tokens the responses reported. `input` includes the cached tokens. */
export interface LocalUsageTokens {
  input: number;
  output: number;
  cache_read: number;
  cache_write: number;
}

export interface LocalUsageCost {
  currency: 'USD';
  /**
   * List-price estimate over the priced requests only. `null` (never 0) when
   * none was priced: the cost of the rest is unknown.
   */
  estimated_microdollars: number | null;
  priced_requests: number;
  /** Reported tokens for a model with no list price: their cost is unknown. */
  unpriced_requests: number;
  /** The models behind `unpriced_requests`, most requests first (at most 5). */
  unpriced_models: string[];
}

export interface LocalUsagePeriod {
  requests: LocalUsageRequests;
  tokens: LocalUsageTokens;
  cost: LocalUsageCost;
}

export interface LocalUsage {
  /** Counted from this gateway's own responses, not read from the provider. */
  source: 'gateway_requests';
  /** UTC ms the earliest counted request began; `null` while none was counted. */
  since_ms: number | null;
  /** UTC ms of the start of the calendar month `month` covers. */
  month_start_ms: number;
  all_time: LocalUsagePeriod;
  month: LocalUsagePeriod;
}

export type OAuthFlow = 'authorization_code_pkce' | 'device_code' | 'import_token';
export type ProviderCategory = 'llm_api' | 'oauth_ide' | 'compatible';

export interface OAuthProvider {
  id: string;
  display_name: string;
  icon_char: string;
  icon_color: string;
  category: ProviderCategory;
  site_url: string | null;
  description: string | null;
}

export interface LoginField {
  id: string;
  label: string;
  required: boolean;
  secret: boolean;
  default: string | null;
  placeholder: string | null;
}

export interface LoginMethod {
  id: string;
  label: string;
  flow: OAuthFlow;
  fields: LoginField[];
  hint: string | null;
  icon_char: string | null;
}

export type LoginStart =
  | {
      flow: 'device_code';
      login_id: string;
      user_code: string;
      verification_uri: string;
      verification_uri_complete: string | null;
      interval_secs: number;
      expires_in_secs: number;
    }
  | { flow: 'authorization_code_pkce'; login_id: string; authorize_url: string };

/** What happened to the connection that serves a freshly connected account. */
export interface ConnectionOutcome {
  /** Connection created (or already existing) for the account. */
  connection_id?: string;
  /** Why it could not be created; the account itself was saved. */
  connection_error?: string;
}

export type LoginPoll =
  | { status: 'pending' | 'slow_down' }
  | { status: 'failed'; message: string }
  | ({ status: 'done'; account: Account } & ConnectionOutcome);

/**
 * Strategy names a route reports. `subscription_first` balances subscription
 * accounts per session and uses API keys last.
 */
export type RouteStrategy =
  | 'round_robin'
  | 'lowest_latency'
  | 'power_of_two_choices'
  | 'fallback_chain'
  | 'subscription_first';

export interface RouteSummary {
  id: string;
  match_models: string[];
  /** A `RouteStrategy`, or another name a newer gateway reports. */
  strategy: RouteStrategy | (string & {});
  targets: string[];
}

export interface RoutePreview {
  model: string;
  eligible_connections: string[];
  excluded_connections: { id: string; reason: string }[];
}

export interface RequestDecision {
  route_id: string | null;
  attempt_count: number;
  candidates_excluded: { id: string; reason: string }[];
}

export interface RequestSummary {
  request_id: string;
  model: string;
  api_type: string;
  /** `pending` while the body streams, then `completed`, `cancelled` or `failed`. */
  status: string;
  connection_id: string | null;
  started_at_ms: number;
  duration_ms: number | null;
  decision?: RequestDecision | null;
  /** Reported by the response; absent while streaming or when not reported. */
  input_tokens?: number | null;
  output_tokens?: number | null;
  /** Microdollars at the provider's list price; absent when it lists none. */
  cost_microdollars?: number | null;
  /** Model stop reason; absent until stream ends. */
  stop_reason?: string | null;
  /** Error message when status is "failed". */
  error_message?: string | null;
  /** Whether thinking/extended reasoning was requested. */
  thinking_requested?: boolean | null;
  /** Number of messages in the conversation. */
  message_count?: number | null;
  /** Pipeline phase timestamps: [[phase_name, unix_ms], ...]. Absent on older records. */
  state_transitions?: [string, number][] | null;
  /** Prompt-cache tokens read from / written to the provider cache. */
  cache_read_tokens?: number | null;
  cache_write_tokens?: number | null;
  /** Kiro context window usage (0–100+%). Only present for Kiro-backed requests. */
  context_usage_pct?: number | null;
  /**
   * What the gateway did besides forwarding the request (where the response came from, cache and dedup
   * outcomes, compression, summarisation) and what it recorded to audit it: the input estimate, the
   * cache write diagnostic and the price. Absent when nothing was recorded, and on rows from an older gateway.
   */
  optimization?: OptimizationReport | null;
  /** Short hash of the conversation (never the client's own session id). */
  session_ref?: string | null;
  /** The model name exactly as the client sent it. */
  model_requested?: string | null;
  /** Milliseconds to the first response-body bytes. Measured; absent when no body was sent. */
  ttfb_ms?: number | null;
  /** Milliseconds to the first streamed content. Measured; absent for responses that were not streamed. */
  ttft_ms?: number | null;
}

export type RequestStatusFilter = 'all' | 'completed' | 'cancelled' | 'failed';

// ── Efficiency ─────────────────────────────────────────────────────────────

/** Where a response came from. A replay carries no provider usage of its own. */
export type DeliverySource = 'upstream' | 'response_cache' | 'deduplicated';
export type CacheOutcome = 'hit' | 'miss' | 'bypass' | 'stored';
export type DedupOutcome = 'leader' | 'follower' | 'timed_out' | 'leader_cancelled' | 'bypass';
/** What the prefix warm-up gate did: a `leader` sent the prefix first, a `follower` waited for its response to start. */
export type WarmupOutcome = 'leader' | 'follower' | 'timed_out' | 'leader_failed';

/** One class of tool result: `log`, `test_output`, `source_code`, `json`, `diff`, `error`, `text` or `other`. No content. */
export interface ClassBytes {
  class: string;
  results: number;
  bytes_before: number;
  bytes_after: number;
}

/**
 * Bytes are counted by the gateway; tokens are the compressor's estimate, not the provider's count.
 * `applied: false` is a shadow measurement: the figures are what compression would have removed,
 * and the request was sent unchanged.
 */
export interface CompressionOutcome {
  strategy: string;
  input_bytes_before: number;
  input_bytes_after: number;
  estimated_tokens_before: number;
  estimated_tokens_after: number;
  messages_before: number;
  messages_after: number;
  lossless: boolean;
  elapsed_us: number;
  /** Absent on a row from a gateway that predates shadow mode: those were all applied. */
  applied?: boolean;
  /** New tool results replaced by a pointer to a byte-identical earlier one. */
  duplicate_results?: number;
  duplicate_bytes?: number;
  by_class?: ClassBytes[];
}

/** A summarisation call the gateway made: extra spend, never part of the request's own usage. */
export interface SummaryOutcome {
  model: string;
  connection_id: string | null;
  /** `completed`, `failed`, `cached` (reused, no new call) or `skipped`. */
  status: string;
  input_tokens: number | null;
  output_tokens: number | null;
  cache_read_tokens: number | null;
  cache_write_tokens: number | null;
  cost_microdollars: number | null;
  latency_ms: number;
  error_code: string | null;
}

/**
 * How the gateway sized a request's input before sending it. An estimate: the provider's count is
 * what is billed, and nothing here changes provider usage, cost or quotas.
 */
export interface InputEstimate {
  /** The request as sent upstream, measured the way the compressor measures it: roughly bytes ÷ 4. */
  raw_tokens: number;
  /** The prediction made before the request ran: `raw_tokens` until enough earlier requests were measured, then calibrated. */
  tokens: number;
  /** `bytes_per_4` (the fallback) or `provider_calibrated`. Another value comes from a newer gateway. */
  method: string;
  /** Earlier measured requests the calibration held for this request's scope (key, connection, upstream model and size band) when it was predicted; 0 when it held none. */
  calibration_samples: number;
  /** Input the provider reported, cached tokens included. `null` while unmeasured: a failed or cancelled response, one without usage, or a reported 0, which the gateway counts as unmeasured. */
  reported_tokens: number | null;
  /** `reported_tokens / raw_tokens`: the measurement a calibration learns from. `null` when `reported_tokens` is, and when the raw estimate was 0. */
  ratio: number | null;
}

/**
 * Why a request wrote to the provider's prompt cache, set against the previous request of its
 * conversation. The reason is a heuristic from timing and request shape: the provider never says why
 * it missed its cache, and a long gap makes expiry possible, not certain.
 */
export interface CacheDiagnostic {
  /** Milliseconds from the start of the previous request to the start of this one; never negative. `null` with no earlier request. */
  previous_gap_ms: number | null;
  /** Whether the previous request ran on another connection; `null` when unknown. */
  connection_changed: boolean | null;
  /** Messages in this request minus those in the previous one; negative when the conversation shrank. */
  message_count_delta: number | null;
  /** Input tokens the provider reported for this request minus the previous one's. */
  input_tokens_delta: number | null;
  /**
   * `first_observation`, `account_changed`, `concurrent_request`, `compatible_with_expiry`,
   * `context_shrank`, `new_content`, `unexplained_prefix_or_parallel_change` or `untracked_session`.
   * Another value comes from a newer gateway.
   */
  reason: string;
  /** The write reached the gateway's large-write threshold (`EfficiencyCacheDiagnosticStats.large_write_tokens`). */
  large_write: boolean;
  /** Tokens written with the 5-minute lifetime, as the provider reported them. `null`: no such figure was reported. `0`: none were written. */
  cache_write_5m_tokens: number | null;
  /** Tokens written with the 1-hour lifetime, as the provider reported them. `null`: no such figure was reported. `0`: none were written. */
  cache_write_1h_tokens: number | null;
  /** Written tokens whose lifetime the provider did not say; 0 when the reported lifetimes cover the whole write. */
  cache_write_unspecified_tokens: number | null;
}

/**
 * The list price a request's cost was computed from, copied when the request settled: a later price
 * change never alters it. Rates are microdollars per million tokens, so `$3/M` is `3_000_000`.
 */
export interface PriceSnapshot {
  /** The pricing pattern that matched, not the model the client asked for. */
  pattern: string;
  input_per_mtok: number;
  output_per_mtok: number;
  cache_read_per_mtok: number;
  /** Cache writes with the 5-minute lifetime. */
  cache_write_5m_per_mtok: number;
  /** Cache writes with the 1-hour lifetime. */
  cache_write_1h_per_mtok: number;
  /** Fingerprint of the matched pattern, the five rates and the cost rule. Not a provider list version. */
  revision: string;
}

export interface OptimizationReport {
  delivery: DeliverySource;
  cache: CacheOutcome | null;
  cache_bypass_reason: string | null;
  dedup: DedupOutcome | null;
  dedup_wait_ms: number | null;
  compression: CompressionOutcome | null;
  summary: SummaryOutcome | null;
  /** Absent on a row from a gateway that predates prefix warm-up. */
  warmup?: WarmupOutcome | null;
  warmup_wait_ms?: number | null;
  /** The `Content-Encoding` the client sent. Set only when the body arrived encoded: absent or `null` means it was not compressed. */
  request_encoding?: string | null;
  request_wire_bytes?: number | null;
  request_decoded_bytes?: number | null;
  /** Absent on a row from a gateway that predates input estimates, and on a request that never reached an upstream attempt. */
  input_estimate?: InputEstimate | null;
  /** Set only for a request that wrote to the provider's cache. Absent on an older row. */
  provider_cache?: CacheDiagnostic | null;
  /** The price the cost was computed from. Absent for an unpriced, subscription or replayed request, and on a row from before prices were recorded. */
  price?: PriceSnapshot | null;
  /** The model name sent upstream, after a combo's own model replaced the combo id. Absent on an older row. */
  upstream_model?: string | null;
}

export interface ResponseCacheConfig {
  enabled: boolean;
  /** `null` keeps the cache in memory. */
  path: string | null;
  ttl_secs: number;
  max_entries: number;
  max_body_bytes: number;
  max_bytes: number;
  /**
   * Model patterns whose requests may be replayed when they carry no `temperature`.
   * The gateway leaves the key out while the list is empty.
   */
  unset_temperature_models?: string[];
}

export interface DedupConfig {
  enabled: boolean;
  wait_timeout_ms: number;
  max_in_flight: number;
  max_response_bytes: number;
}

export interface CompressionConfig {
  enabled: boolean;
  min_chars: number;
  max_state_entries: number;
  max_state_bytes: number;
  state_ttl_secs: number;
  /** Measure what compression would remove and send every request unchanged. Ignored while `enabled`. Left out while `false`. */
  shadow?: boolean;
  /** Replace a result identical to an earlier one with a pointer. Needs `enabled`; refused together with compaction. Left out while `false`. */
  dedupe_results?: boolean;
  /** Left out at its default, 2000. */
  dedupe_min_chars?: number;
}

/** Holds requests that share a long prompt prefix until the first one's response starts. */
export interface PrefixWarmupConfig {
  enabled: boolean;
  /** Prompts estimated below this many tokens are never held. */
  min_tokens: number;
  /** The longest a request waits for the first one, in milliseconds. */
  max_wait_ms: number;
  /** Distinct prefixes tracked at once. */
  max_in_flight: number;
}

export type CompactionStrategy = 'truncate' | 'summarize';

export interface SummaryConfig {
  model: string;
  max_tokens: number;
  timeout_ms: number;
  max_input_bytes: number;
  max_concurrent: number;
}

export interface CompactionConfig {
  enabled: boolean;
  trigger_tokens: number;
  target_tokens: number;
  keep_recent_turns: number;
  strategy: CompactionStrategy;
  summary: SummaryConfig;
}

export interface EfficiencyConfig {
  response_cache: ResponseCacheConfig;
  dedup: DedupConfig;
  compression: CompressionConfig;
  compaction: CompactionConfig;
  /** The gateway leaves the section out while every field holds its default. */
  prefix_warmup?: PrefixWarmupConfig;
}

/** `file`: the config file's policy. `admin`: an override saved from the console. */
export type EfficiencySource = 'file' | 'admin';

export interface EfficiencySettings {
  /** Counts accepted changes; a change names the revision it was edited from. */
  revision: number;
  source: EfficiencySource;
  config: EfficiencyConfig;
}

export interface EfficiencyView extends EfficiencySettings {
  /** `false` when the gateway has no control to change the policy: the view is the config file, read-only. */
  editable: boolean;
}

/** Percentiles over the rows that measured the value; `samples: 0` means unmeasured and every percentile is `null`. */
export interface Percentiles {
  samples: number;
  p50: number | null;
  p95: number | null;
  p99: number | null;
}

export interface DeliveryCounts {
  upstream: number;
  response_cache: number;
  deduplicated: number;
}

export interface EfficiencyCacheStats {
  hits: number;
  misses: number;
  stored: number;
  bypassed: number;
  /** hits / (hits + misses + stored); `null` when nothing was looked up. */
  hit_rate: number | null;
}

export interface EfficiencyDedupStats {
  leaders: number;
  followers: number;
  timed_out: number;
  leader_cancelled: number;
  bypassed: number;
  follower_rate: number | null;
  wait_ms: Percentiles;
}

export interface EfficiencyCost {
  currency: 'USD';
  /** Sum over the priced ones only; `null` (never 0) when none was priced. */
  estimated_microdollars: number | null;
  priced: number;
  /** Reported tokens for a model with no list price: unknown, not free. */
  unpriced: number;
}

/** What the provider reported, over the requests an upstream call served. */
export interface EfficiencyProviderStats {
  reported_requests: number;
  input_tokens: number;
  output_tokens: number;
  cache_read_tokens: number;
  cache_write_tokens: number;
  /** cache_read_tokens / input_tokens; `null` when nothing was reported. */
  cached_input_share: number | null;
  cost: EfficiencyCost;
}

/** The gateway's own measurement of compression that was applied: bytes are counted, tokens are an estimate. */
export interface EfficiencyCompressionStats {
  requests: number;
  lossless_requests: number;
  lossy_requests: number;
  bytes_before: number;
  bytes_after: number;
  bytes_saved: number;
  estimated_tokens_before: number;
  estimated_tokens_after: number;
  estimated_tokens_saved: number;
  messages_removed: number;
  elapsed_us_total: number;
  /** New tool results replaced by a pointer to a byte-identical earlier one. */
  duplicate_results: number;
  duplicate_bytes: number;
}

/** Summarisation calls: extra spend, kept apart from the requests' own usage. */
export interface EfficiencySummaryStats {
  requests: number;
  completed: number;
  failed: number;
  cached: number;
  skipped: number;
  other: number;
  /** Summaries that reached the model; only these carry tokens, cost and latency. */
  calls: number;
  input_tokens: number;
  output_tokens: number;
  cache_read_tokens: number;
  cache_write_tokens: number;
  cost: EfficiencyCost;
  latency_ms: Percentiles;
}

/** Everything measured for one set of rows: the whole window, one model or one session. */
export interface EfficiencyRollup {
  requests: number;
  delivery: DeliveryCounts;
  cache: EfficiencyCacheStats;
  dedup: EfficiencyDedupStats;
  provider: EfficiencyProviderStats;
  compression: EfficiencyCompressionStats;
  summary: EfficiencySummaryStats;
  latency_ms: Percentiles;
  ttfb_ms: Percentiles;
  ttft_ms: Percentiles;
}

export interface EfficiencyGroup extends EfficiencyRollup {
  /** The model name, or a session reference. */
  key: string;
}

export interface EfficiencyGroups {
  total: number;
  omitted: number;
  unassigned_requests: number;
  items: EfficiencyGroup[];
}

/** What the provider reported, averaged over one group of upstream requests; `null` while the group is empty. */
export interface EfficiencyCacheUse {
  requests: number;
  avg_input_tokens: number | null;
  avg_cache_write_tokens: number | null;
  avg_cache_read_tokens: number | null;
  /** cache_write_tokens / input_tokens over the group: the share of its input the provider wrote to its cache. */
  written_share: number | null;
}

/** Prefix warm-up: what the gate did, and what the provider reported for held requests beside ungated large ones. */
export interface EfficiencyWarmupStats {
  /** Requests that carry a warm-up outcome: the sum of the four counts. */
  requests: number;
  leaders: number;
  followers: number;
  timed_out: number;
  leader_failed: number;
  /** Over every request that recorded a wait; a wait that timed out is included. */
  wait_ms: Percentiles;
  comparison: {
    /** Reported input above which a request the gate did not hold counts as large. */
    large_input_tokens: number;
    leaders: EfficiencyCacheUse;
    followers: EfficiencyCacheUse;
    /** More than `large_input_tokens` of input and no warm-up outcome: the gate was off or never looked at them. */
    not_gated_large: EfficiencyCacheUse;
  };
}

/** One class of tool result across the shadow-measured requests. Estimates; nothing was applied. */
export interface EfficiencyShadowClass {
  class: string;
  results: number;
  bytes_before: number;
  bytes_would_remove: number;
  /** Share of the bytes of every class measured: what the tool results are made of. */
  share_of_bytes: number | null;
  /** bytes_would_remove / bytes_before: how much of this class could go. */
  removable_share: number | null;
}

/** What compression would have removed from requests sent unchanged. Estimates that were NOT applied. */
export interface EfficiencyShadowStats {
  requests: number;
  estimated_tokens_before: number;
  estimated_tokens_would_remove: number;
  /** estimated_tokens_would_remove / estimated_tokens_before; `null` when nothing was measured. */
  estimated_removal_share: number | null;
  bytes_before: number;
  bytes_would_remove: number;
  duplicate_results: number;
  duplicate_bytes: number;
  /** Most bytes first, bounded by the group limit. */
  by_class: EfficiencyShadowClass[];
  /** Classes not listed because of the limit. */
  classes_omitted: number;
  /** Measured requests that carried no per-class breakdown. */
  unclassified_requests: number;
}

/** Request bodies the clients sent encoded, counted by the gateway. */
export interface EfficiencyRequestBodyStats {
  requests: number;
  encoded: number;
  encoded_share: number | null;
  by_encoding: { label: string; requests: number }[];
  /** Encoded requests that carried both byte counts; the sizes and the ratio cover these only. */
  measured: number;
  wire_bytes: number;
  decoded_bytes: number;
  /** wire_bytes / decoded_bytes. Not capped: above 1, encoding made the bodies larger. `null` when nothing was measured. */
  wire_ratio: number | null;
}

/**
 * How far an estimate was from the provider's count over the paired requests of one method. Errors are
 * fractions of the provider's count (0.12 is 12%). `null` while no request was paired, never 0.
 */
export interface EstimateErrorStats {
  /** Paired requests: both the estimate and the provider's count were recorded. */
  samples: number;
  /** Median of |estimate - reported| / reported. */
  median_abs_error: number | null;
  p95_abs_error: number | null;
  /** Median of (estimate - reported) / reported: negative means the estimate was too low. */
  median_signed_error: number | null;
  underestimated: number;
  overestimated: number;
}

/** One estimation method over the same paired requests: the raw bytes ÷ 4 count and the prediction. For the fallback they are the same number. */
export interface EstimateMethodStats {
  /** Requests whose prediction used this method. */
  requests: number;
  /** Of those, the requests the provider counted: the only ones the errors cover. */
  paired: number;
  raw: EstimateErrorStats;
  predicted: EstimateErrorStats;
}

/** Replayed responses are left out: they carry no estimate and no provider usage. */
export interface EfficiencyInputEstimateStats {
  /** Upstream-served requests that carry an estimate. */
  requests: number;
  /** Of those, the requests with the provider's count: the only ones any error covers. */
  paired: number;
  /** Of those, the requests with no provider count (failed, cancelled or no usage): left out, never counted as zero error. */
  unmeasured: number;
  /** Upstream-served requests with no estimate: recorded before estimates existed, or never sent upstream. Left out. */
  unknown: number;
  /** Earlier measured requests a scope (key, connection, upstream model and size band) needs before its prediction is calibrated. */
  min_calibration_samples: number;
  fallback: EstimateMethodStats;
  calibrated: EstimateMethodStats;
  /** The provider's count divided by the raw estimate, over the paired requests. */
  reported_to_raw: { samples: number; p05: number | null; p50: number | null; p95: number | null };
}

/** Cache tokens written, split by the lifetime the provider reported. */
export interface CacheWriteTotals {
  cache_write_tokens: number;
  cache_write_5m_tokens: number;
  cache_write_1h_tokens: number;
  /** Written with no reported lifetime. */
  cache_write_unspecified_tokens: number;
}

export interface CacheReasonStats extends CacheWriteTotals {
  /** A value outside the vocabulary of `CacheDiagnostic.reason` comes from a newer gateway. */
  reason: string;
  requests: number;
  large_writes: number;
  median_gap_ms: number | null;
}

/** Requests that wrote cache tokens. Replayed responses are left out. */
export interface EfficiencyCacheDiagnosticStats {
  /** Upstream-served requests that carry a diagnostic. */
  requests: number;
  /** Upstream-served requests that wrote cache tokens but carry no diagnostic (recorded before diagnostics existed). In none of the figures here. */
  unknown: number;
  /** Tokens written from which a write counts as large. */
  large_write_tokens: number;
  large_writes: number;
  writes: CacheWriteTotals & {
    /** Requests whose provider reported a 5-minute and 1-hour split. */
    requests_with_ttl_split: number;
    /** Requests with no split: the whole write sits in `cache_write_unspecified_tokens`. */
    requests_without_ttl_split: number;
  };
  /** Start-to-start gap to the previous request, over the requests that have one. */
  gap_ms: Percentiles;
  /** Most requests first. Never includes the unknown requests. */
  reasons: CacheReasonStats[];
}

export interface EfficiencyStats {
  /** Counted from this gateway's own request history, not from the provider. */
  source: 'gateway_requests';
  window: {
    requests: number;
    limit: number;
    /** Older finished rows exist beyond the window. */
    truncated: boolean;
    since_ms: number | null;
    until_ms: number | null;
  };
  totals: EfficiencyRollup;
  latency_by_delivery: Record<DeliverySource, Percentiles>;
  cache_bypass_reasons: { label: string; requests: number }[];
  compression_strategies: {
    strategy: string;
    requests: number;
    bytes_saved: number;
    estimated_tokens_saved: number;
  }[];
  by_model: EfficiencyGroups;
  by_session: EfficiencyGroups;
  warmup: EfficiencyWarmupStats;
  shadow_compression: EfficiencyShadowStats;
  request_bodies: EfficiencyRequestBodyStats;
  /** Absent on a gateway that predates input estimates. */
  input_estimates?: EfficiencyInputEstimateStats;
  /** Absent on a gateway that predates cache diagnostics. */
  cache_diagnostics?: EfficiencyCacheDiagnosticStats;
}

/** Strategies a combo can run. Snake-case strings; `scored`/`fusion` carry fields. */
export type ComboStrategy =
  | 'round_robin'
  | 'fallback_chain'
  | 'lowest_latency'
  | 'power_of_two_choices'
  | { fusion: { max_candidates: number | null } };

export interface ComboSummary {
  id: string;
  match_patterns: string[];
  strategy: ComboStrategy | Record<string, unknown>;
  targets: string[];
  /** Sent upstream when a request names the combo by id. */
  model: string | null;
  max_cost_microdollars: number | null;
  has_compression: boolean;
  has_cache: boolean;
  has_budget: boolean;
}

/** POST/PUT body. PUT keeps compression/cache, and the budget when omitted. */
export interface ComboInput {
  id?: string;
  match_patterns: string[];
  strategy: ComboStrategy;
  targets: string[];
  model: string;
  max_cost_microdollars?: number;
}

export interface PluginSummary {
  name: string;
  version: string;
  kind: string;
  description: string;
  tags: string[];
  models: string[];
  removable: boolean;
}

// ── Endpoints ──────────────────────────────────────────────────────────────
export const api = {
  system: () =>
    req<SystemInfo>('GET', '/admin/v1/system'),
  me: () =>
    req<SessionUser>('GET', '/admin/v1/session/me'),
  /** First run: the bootstrap token. Once a password is set: the password. */
  login: (credential: { token: string } | { password: string }) =>
    req<SessionUser>('POST', '/admin/v1/session', credential),
  setupStatus: () =>
    req<{ password_set: boolean }>('GET', '/admin/v1/setup'),
  setPassword: (password: string) =>
    req<void>('POST', '/admin/v1/setup', { password }),
  logout: () =>
    req<void>('DELETE', '/admin/v1/session'),
  listConnections: () =>
    req<{ items: ConnectionSummary[]; total: number }>('GET', '/admin/v1/connections'),
  testConnection: (id: string) =>
    req<ConnectionTestResult>('POST', `/admin/v1/connections/${encodeURIComponent(id)}/test`),
  patchConnection: (id: string, patch: ConnectionPatch) =>
    req<ConnectionSummary>('PATCH', `/admin/v1/connections/${encodeURIComponent(id)}`, patch),
  resetConnectionCooldown: (id: string) =>
    req<ConnectionSummary>('POST', `/admin/v1/connections/${encodeURIComponent(id)}/reset-cooldown`),
  /** Replaces every spend limit of a connection with this list; `[]` removes them. Applied at once. */
  putSpendLimits: (id: string, spendLimits: SpendLimitInput[]) =>
    req<ConnectionSummary>('PUT', `/admin/v1/connections/${encodeURIComponent(id)}/spend-limits`, { spend_limits: spendLimits }),
  /** Removes every spend limit of a connection; its `total` counter keeps counting. */
  deleteSpendLimits: (id: string) =>
    req<ConnectionSummary>('DELETE', `/admin/v1/connections/${encodeURIComponent(id)}/spend-limits`),
  /** Zeroes the `total` counter of a connection and starts counting from now. 409 `no_total_counter` when it has none. */
  resetSpendTotal: (id: string) =>
    req<ConnectionSummary>('POST', `/admin/v1/connections/${encodeURIComponent(id)}/spend-limits/reset-total`),
  /** Removes the connection and every route target naming it; the account behind it stays. */
  deleteConnection: (id: string) =>
    req<void>('DELETE', `/admin/v1/connections/${encodeURIComponent(id)}`),
  /** Asks the provider for its concrete model ids and replaces the connection's `models` with them. */
  syncConnectionModels: (id: string) =>
    req<{ models: string[]; count: number }>('POST', `/admin/v1/connections/${encodeURIComponent(id)}/models/sync`),
  listKeys: () =>
    req<{ items: ClientKey[]; total: number }>('GET', '/admin/v1/keys'),
  createKey: (name: string, scopes: KeyScope[], limits: KeyLimits = {}) =>
    req<CreatedKey>('POST', '/admin/v1/keys', { name, scopes, ...limits }),
  updateKey: (id: string, patch: KeyPatch) =>
    req<ClientKey>('PATCH', `/admin/v1/keys/${encodeURIComponent(id)}`, patch),
  regenerateKey: (id: string) =>
    req<CreatedKey>('POST', `/admin/v1/keys/${encodeURIComponent(id)}/regenerate`),
  disableKey: (id: string) =>
    req<void>('POST', `/admin/v1/keys/${encodeURIComponent(id)}/disable`),
  enableKey: (id: string) =>
    req<void>('POST', `/admin/v1/keys/${encodeURIComponent(id)}/enable`),
  revokeKey: (id: string) =>
    req<void>('DELETE', `/admin/v1/keys/${encodeURIComponent(id)}`),
  listAccounts: () =>
    req<{ items: Account[]; total: number }>('GET', '/admin/v1/accounts'),
  deleteAccount: (id: string) =>
    req<void>('DELETE', `/admin/v1/accounts/${encodeURIComponent(id)}`),
  /** Creates the routing connection for an account, or returns the one it already has. */
  enableAccount: (accountId: string) =>
    req<{ connection_id: string }>('POST', `/admin/v1/accounts/${encodeURIComponent(accountId)}/connection`),
  /** Providers on this gateway that support interactive login, plugins included. */
  oauthProviders: () =>
    req<{ items: OAuthProvider[] }>('GET', '/admin/v1/providers/oauth'),
  loginMethods: (provider: string) =>
    req<{ provider: string; items: LoginMethod[] }>('GET', `/admin/v1/providers/${encodeURIComponent(provider)}/login-methods`),
  /** `accountId` reconnects that account in place (same id) instead of adding one. */
  startLogin: (provider: string, method: string, params: Record<string, string> = {}, accountId?: string) =>
    req<LoginStart>('POST', `/admin/v1/oauth/${encodeURIComponent(provider)}/start`, { method, params, account_id: accountId }),
  pollLogin: (provider: string, login_id: string, code?: string) =>
    req<LoginPoll>('POST', `/admin/v1/oauth/${encodeURIComponent(provider)}/poll`, { login_id, code }),
  /** `spendLimits` apply to the connection created for a new API-key account; not for logins. */
  importToken: (provider: string, method: string, params: Record<string, string>, accountId?: string, spendLimits?: SpendLimitInput[]) =>
    req<{ status: 'done'; account: Account } & ConnectionOutcome>('POST', `/admin/v1/oauth/${encodeURIComponent(provider)}/import`, { method, params, account_id: accountId, spend_limits: spendLimits }),
  listRoutes: () =>
    req<{ items: RouteSummary[] }>('GET', '/admin/v1/routes'),
  previewRoute: (model: string) =>
    req<RoutePreview>('GET', `/admin/v1/routes/preview?model=${encodeURIComponent(model)}`),
  listRequests: (limit = 50, status: RequestStatusFilter = 'all') =>
    req<{ items: RequestSummary[]; has_more: boolean; cursor: string | null }>(
      'GET',
      `/admin/v1/requests?limit=${limit}${status === 'all' ? '' : `&status=${status}`}`,
    ),
  getRequest: (id: string) =>
    req<RequestSummary>('GET', `/admin/v1/requests/${encodeURIComponent(id)}`),
  listCombos: () =>
    req<{ items: ComboSummary[]; total: number }>('GET', '/admin/v1/combos'),
  createCombo: (c: ComboInput) => req<ComboSummary>('POST', '/admin/v1/combos', c),
  updateCombo: (id: string, c: ComboInput) =>
    req<ComboSummary>('PUT', `/admin/v1/combos/${encodeURIComponent(id)}`, c),
  deleteCombo: (id: string) =>
    req<void>('DELETE', `/admin/v1/combos/${encodeURIComponent(id)}`),
  listPlugins: () =>
    req<{ items: PluginSummary[]; total: number; directory: string }>('GET', '/admin/v1/plugins'),
  installPlugin: (manifest: string, wasmBase64?: string) =>
    req<{ name: string; version: string; directory: string }>('POST', '/admin/v1/plugins', {
      manifest,
      wasm_base64: wasmBase64,
    }),
  removePlugin: (name: string) =>
    req<void>('DELETE', `/admin/v1/plugins/${encodeURIComponent(name)}`),
  efficiencyConfig: () =>
    req<EfficiencyView>('GET', '/admin/v1/efficiency/config'),
  /** Replaces the policy. 409 `revision_conflict` carries the live settings in `details`. */
  saveEfficiencyConfig: (expectedRevision: number, config: EfficiencyConfig) =>
    req<EfficiencyView>('PUT', '/admin/v1/efficiency/config', {
      expected_revision: expectedRevision,
      config,
    }),
  /** Drops the console override so the config file's policy applies again. */
  clearEfficiencyOverride: (expectedRevision: number) =>
    req<EfficiencyView>('DELETE', `/admin/v1/efficiency/config?expected_revision=${expectedRevision}`),
  /** Drops one tenant's cached responses; no other tenant is touched. */
  invalidateResponseCache: (tenantId: string) =>
    req<{ tenant_id: string; removed: number }>('POST', '/admin/v1/efficiency/cache/invalidate', {
      tenant_id: tenantId,
    }),
  efficiencyStats: (limit = 2000, groupLimit = 10) =>
    req<EfficiencyStats>('GET', `/admin/v1/efficiency/stats?limit=${limit}&group_limit=${groupLimit}`),
};
