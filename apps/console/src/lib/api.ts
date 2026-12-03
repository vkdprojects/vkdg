// Typed client for the VKDG admin API.
// In the embedded SPA, origin = same Rust server (port 9090).
// In dev (bun dev), configure VITE_ADMIN_URL in .env.development.

const BASE = import.meta.env.VITE_ADMIN_URL ?? '';

async function req<T>(method: string, path: string, body?: unknown): Promise<T> {
  const r = await fetch(`${BASE}${path}`, {
    method,
    headers: body ? { 'Content-Type': 'application/json' } : {},
    body: body ? JSON.stringify(body) : undefined,
    credentials: 'include',
  });
  if (!r.ok) {
    const err: unknown = await r.json().catch(() => null);
    const message = err && typeof err === 'object' && 'message' in err && typeof err.message === 'string'
      ? err.message
      : `HTTP ${r.status}`;
    throw new Error(message);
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
}

export type RequestStatusFilter = 'all' | 'completed' | 'cancelled' | 'failed';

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
  importToken: (provider: string, method: string, params: Record<string, string>, accountId?: string) =>
    req<{ status: 'done'; account: Account } & ConnectionOutcome>('POST', `/admin/v1/oauth/${encodeURIComponent(provider)}/import`, { method, params, account_id: accountId }),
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
};
