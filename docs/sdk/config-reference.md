# VKDG Configuration Reference

All configuration is provided as a YAML file. The gateway validates the full document at startup via `ConfigSnapshot::build()` before accepting any traffic. Invalid config prevents startup; invalid config on reload is rejected and the running snapshot is kept.

## Root structure

```yaml
listen: "0.0.0.0:8080"   # required
connections: [...]        # required; at least one
routes: [...]             # required; at least one
limits:                   # optional
observe:                  # optional
efficiency:               # optional; every policy off by default
```

| Field | Type | Required | Description |
|---|---|---|---|
| `listen` | string | yes | TCP bind address, e.g. `"0.0.0.0:8080"` or `"127.0.0.1:3000"` |
| `connections` | list | yes | Upstream provider connections |
| `routes` | list | yes | Model-to-connection routing rules |
| `limits` | object | no | Global request limits; defaults applied if absent |
| `observe` | object | no | Telemetry settings; defaults applied if absent |
| `efficiency` | object | no | Opt-in cache, dedup, compression and compaction; see [efficiency](#efficiency) |

---

## connections

Each entry defines one upstream provider connection.

```yaml
connections:
  - id: anthropic-prod
    provider: anthropic
    auth:
      type: api_key
      env_var: ANTHROPIC_API_KEY
    models:
      - "claude-*"
    max_concurrent: 50
    weight: 1
```

| Field | Type | Required | Default | Description |
|---|---|---|---|---|
| `id` | string | yes | none | Unique identifier; referenced by `routes[].targets` |
| `provider` | string | yes | none | Provider kind (see below) |
| `auth` | object | yes | none | Authentication method (see `auth`) |
| `models` | list of strings | yes | none | Model names or patterns this connection serves |
| `max_concurrent` | integer | no | `u32::MAX` | Maximum simultaneous in-flight requests |
| `weight` | integer | no | `1` | Relative weight for `weighted` strategy |
| `endpoint` | string | no | — | Which endpoint of the provider to use, when it has more than one. Only `kiro` today: `runtime` or `codewhisperer`. Refused for every other provider. |

### provider values

| Value | Description |
|---|---|
| `anthropic` | Anthropic Messages API (`https://api.anthropic.com`) |
| `openai` | OpenAI API (`https://api.openai.com`) |
| `google` | Google Generative Language API |
| `kiro` | Kiro / Amazon Q. Two endpoints, see `endpoint` above: `runtime.{region}.kiro.dev` (OAuth accounts) and `codewhisperer.us-east-1.amazonaws.com` (OAuth or `ksk_` API key) |
| `custom:<url>` | Any URL, e.g. `custom:https://my-proxy.internal` |

Any registered provider plugin id is also accepted — see [providers.md](../plugins/providers.md) for the full built-in list.

### models patterns

- Exact match: `"gpt-4o"` matches only that model name.
- Prefix match: `"claude-*"` matches any model name starting with `claude-`.
- Multiple patterns are OR-ed: a request matches the connection if any pattern matches.

---

## auth

Nested inside each connection entry.

### api_key

Reads the token from an environment variable at request time.

```yaml
auth:
  type: api_key
  env_var: ANTHROPIC_API_KEY
```

| Field | Type | Description |
|---|---|---|
| `type` | `"api_key"` | Selects this variant |
| `env_var` | string | Environment variable name that holds the API key |

The env var is resolved on every token fetch; rotating the variable value takes effect without restart.

### oauth2

Client-credentials OAuth2 flow. Token is fetched from `token_url` and cached until expiry.

```yaml
auth:
  type: oauth2
  token_url: https://auth.example.com/oauth2/token
  client_id: my-client
  client_secret_env: OAUTH_CLIENT_SECRET
  scopes:
    - completions.write
```

| Field | Type | Description |
|---|---|---|
| `type` | `"oauth2"` | Selects this variant |
| `token_url` | string | Full URL of the token endpoint |
| `client_id` | string | OAuth2 client identifier |
| `client_secret_env` | string | Environment variable holding the client secret |
| `scopes` | list of strings | Requested OAuth2 scopes |

### account

A saved provider account created in the console or by `vkdg login <provider>`. Accounts can hold an API key or OAuth credentials. Only OAuth accounts refresh expiring tokens; API-key accounts keep the key until it is replaced.

```yaml
connections:
  - id: kiro-main
    provider: kiro
    auth:
      type: account
      account: kiro-1a2b3c4d
    models: ["claude-sonnet-4"]
```

| Field | Type | Description |
|---|---|---|
| `type` | `"account"` | Selects this variant |
| `account` | string | Account id printed by `vkdg login` / `vkdg accounts list` |

`provider` must be a registered provider plugin, not `custom:<url>`. API-only providers such as `anthropic` support saved API-key accounts without an OAuth login. A blank `account` is rejected at config load. Accounts live in `$VKDG_ACCOUNTS_DB`, falling back to `~/.config/vkdg/accounts.db`. The file is created with mode `0600` inside a `0700` directory. Tokens never appear in logs, `Debug` output, `DecisionRecord`, or admin responses.

---

## routes

Each route maps a set of model name patterns to one or more connection targets.

```yaml
routes:
  - id: claude-route
    match_models:
      - "claude-*"
    strategy: fallback_chain
    targets:
      - anthropic-prod
      - anthropic-backup
```

| Field | Type | Required | Description |
|---|---|---|---|
| `id` | string | yes | Unique identifier; appears in decision records and logs |
| `match_models` | list of strings | yes | Patterns matched against the requested model name (same rules as `connections[].models`) |
| `strategy` | string | yes | Selection strategy (see `strategies`) |
| `targets` | list of strings | yes | Connection ids to include; must all exist in `connections` |

Routes are evaluated in declaration order; the first matching route wins.

---

## strategies

| Value | Description |
|---|---|
| `round_robin` | Cycles through eligible targets using an atomic counter |
| `weighted` | Selects targets proportionally to their `weight` field |
| `fallback_chain` | Tries targets in declaration order; moves to next on failure |
| `subscription_first` | Balances new sessions across eligible subscription accounts, keeps healthy session assignments, and uses API connections only when no subscription can serve the request |
| `lowest_latency` | Selects the target with the lowest observed p50 latency |
| `power_of_two_choices` | Samples two eligible targets at random, routes to the one with fewer requests in flight (latency is ignored) |
| `last_known_good` | Prefers the last target that returned a successful response |

A target is skipped if it is over its `max_concurrent` limit, its circuit is open, or it does not support the required capability set.

### Subscription-first routing

Use `strategy: subscription_first` to share subscription accounts before spending on API calls. Include every subscription and API connection in `targets`. A new session goes to the subscription with the fewest live session assignments, then the fewest in-flight requests. Ties rotate. An existing session stays on its eligible subscription; a session using the API returns to the subscription tier when one becomes available.

The gateway derives each target's tier from its authentication and provider. An explicit connection tag, `subscription` or `api`, overrides that classification. API-key imports belong to the API tier. Accounts added through the console join overlapping routes automatically; a subscription added to an ordered `fallback_chain` is inserted before its API fallback.

Separate sessions do not imply separate quotas. If only 1 subscription is eligible, sessions share it. Two keys from the same Anthropic workspace can share the same budget. Source IP assignments do not raise account or workspace limits.

An Anthropic workspace-budget rejection is an account-capacity failure, not an invalid prompt. Before response commitment, the gateway can try another eligible target and cool the exhausted connection until its reported reset. Other HTTP 400 errors remain client errors. Use the connection's reset action after raising an upstream budget if it should be tried before that reset.

### Conversation affinity

Most strategies pick a connection for the first request of a conversation only. Later requests stay on that eligible connection so the provider's per-account prompt cache keeps hitting. `fallback_chain` instead preserves target order on every request. `subscription_first` preserves affinity within the first eligible tier, never keeping an API pin ahead of an available subscription.

- A conversation is identified by the client's session id (`x-claude-code-session-id` or `x-session-id`) when present. Otherwise by a SHA-256 hash of the tenant, the client, the system prompt and the first user message. Requests with neither are routed per request.
- The pin lasts 3600 s after the last turn (fixed) and is set after streaming and non-streaming responses alike.
- A pin is ignored, and the strategy picks again, when its connection is in cooldown, at capacity, unhealthy, does not serve the model, or already returned a 429 for this request.

### API usage and cost in the console

API-account cards and connection health show usage recorded by this gateway separately from provider-reported credits. Token counts come from upstream responses. USD costs are list-price estimates; a model without a known price is shown as unpriced, not free. Historical data is limited to records still available when accounting is enabled.

Totals survive request-history pruning and gateway restarts. The console separates the current UTC month from usage since the earliest retained request included in the initial backfill. Requests using `no_log` keys, response-cache hits, fusion, and prompt-chain calls are excluded from these account totals. Estimates do not include batch discounts, fast-mode or data-residency premiums, tool charges, or the extra cost of 1-hour cache writes.

These figures are not the Anthropic workspace's balance, monthly budget, or total bill. Usage outside VKDG is not included. Anthropic's [Usage and Cost Analytics API](https://platform.claude.com/docs/en/manage-claude/usage-cost-analytics-api) requires an Admin credential; an ordinary inference key does not grant access to those organization reports.

---

## limits

Global request limits applied before routing. All fields are optional; absence means no limit.

```yaml
limits:
  max_concurrent_requests: 500
  max_body_bytes: 10485760      # 10 MiB
```

| Field | Type | Default | Description |
|---|---|---|---|
| `max_concurrent_requests` | integer | unlimited | Total concurrent requests gateway-wide; excess requests receive `429` |
| `max_body_bytes` | integer | `33554432` (32 MiB) | Maximum request body size in bytes; larger bodies receive `413`. Read at startup; a reload does not change it |

Per-request timeouts are not configurable here: this gateway forwards SSE
streams that can legitimately run for minutes, so no blanket request
deadline is applied. The upstream client bounds only the connect phase
(TCP + TLS + DNS) to fail fast on a dead or unreachable provider; once a
response starts streaming, it runs to completion.

---

## observe

Telemetry and logging configuration. All fields are optional.

```yaml
observe:
  otlp_endpoint: "http://otel-collector:4317"
  log_level: info
  log_format: json
```

| Field | Type | Default | Description |
|---|---|---|---|
| `otlp_endpoint` | string | none | gRPC OTLP endpoint for traces and metrics |
| `log_level` | string | `"info"` | One of `trace`, `debug`, `info`, `warn`, `error` |
| `log_format` | string | `"pretty"` | `"pretty"` (human-readable) or `"json"` (structured) |

---

## efficiency

Every policy is off by default and needs an explicit opt-in. A request with `X-VKDG-No-Store: 1`, or made with an API key set to not log, is never stored, shared, remembered or summarized by any of them. `X-VKDG-Cache: none` skips only the response cache and dedup for that request.

```yaml
efficiency:
  response_cache: { enabled: true, ttl_secs: 300 }
  dedup:          { enabled: true }
  compression:    { enabled: true }
  compaction:     { enabled: false }
```

| Block | What it does | What it never does |
|---|---|---|
| `response_cache` | Replays a stored answer for a byte-identical request. The key covers tenant, API key, resolved model, dialect and every request field except `cache_control`. Stores finished 2xx text answers only. | No semantic or "similar request" matching. No streaming, tools, images, thinking or multi-turn requests. Never shared across API keys or tenants. |
| `dedup` | Identical requests that arrive while one is in flight wait for it instead of calling upstream again. A leader that disconnects or fails with a retryable error hands the work to a follower. | A definitive upstream 4xx reaches the followers as that error, never as a success. Followers hold no connection slot. |
| `compression` | Shortens new tool results (logs, long text) that are 500 characters or more. Skips errors, JSON, code, diffs and images. Each cut states how many bytes it removed. Earlier results are replayed byte for byte so the provider's prompt cache keeps matching. | Never touches the system prompt, `cache_control` blocks or the newest user message. |
| `compaction` | Lossy. Once the request passes `trigger_tokens`, drops (`truncate`) or summarizes (`summarize`) the oldest turns down to `target_tokens`. Tool calls and their results are removed together. | Never splits a tool call from its result. A failed summary leaves the request unchanged. |

Summaries (`strategy: summarize`) call a real model through the normal routing and credentials, so they cost tokens. The summary is sent as untrusted user content, its spend is recorded separately, and it is skipped for no-store requests. `summary.model` must be an explicit model id that one of your connections serves.

Clients can pick a profile per request with `X-VKDG-Compression`: `none`, `auto`, `rtk`, `truncate` or `summarize`. `truncate` and `summarize` work only when an admin enabled `compaction` with that strategy; an unknown profile is rejected with 400 instead of being ignored.

Replies carry `x-vkdg-cache: hit|miss|none` and `x-vkdg-dedup` when a policy acted. The console Efficiency page shows what is in effect, the measured provider cache reads, local token estimates (labelled as estimates), summary spend and latency by delivery source.

Limits worth knowing: the cache lives in memory unless `response_cache.path` names a SQLite file (created private, 0600); changing a limit keeps stored entries; `POST /admin/v1/efficiency/cache/invalidate` clears one tenant. Routing runs before the cache lookup, so a replay is served even when every connection is busy or cooling, but not when no route matches the model.

## Complete example: Anthropic + OpenAI fallback

```yaml
listen: "0.0.0.0:8080"

connections:
  - id: anthropic-prod
    provider: anthropic
    auth:
      type: api_key
      env_var: ANTHROPIC_API_KEY
    models:
      - "claude-*"
    max_concurrent: 40
    weight: 1

  - id: openai-prod
    provider: openai
    auth:
      type: api_key
      env_var: OPENAI_API_KEY
    models:
      - "gpt-*"
      - "o1-*"
      - "o3-*"
    max_concurrent: 40
    weight: 1

  - id: openai-fallback
    provider: openai
    auth:
      type: api_key
      env_var: OPENAI_FALLBACK_API_KEY
    models:
      - "gpt-*"
    max_concurrent: 10
    weight: 1

routes:
  - id: claude-primary
    match_models:
      - "claude-*"
    strategy: round_robin
    targets:
      - anthropic-prod

  - id: openai-with-fallback
    match_models:
      - "gpt-*"
      - "o1-*"
      - "o3-*"
    strategy: fallback_chain
    targets:
      - openai-prod
      - openai-fallback

limits:
  max_concurrent_requests: 200
  max_body_bytes: 5242880     # 5 MiB

observe:
  otlp_endpoint: "http://localhost:4317"
  log_level: info
  log_format: json
```

---

## Hot-reload

The gateway watches the config file for changes using `vkdg_config::watch`. On change:

1. The new file is parsed and passed to `ConfigSnapshot::build()`.
2. If validation fails, the error is logged and the running snapshot is kept. No traffic is disrupted.
3. If validation succeeds, the new `Arc<ConfigSnapshot>` is published via a `tokio::sync::watch` channel.
4. In-flight requests finish against the old snapshot (receivers hold a strong `Arc` reference). New requests immediately use the new snapshot.

What triggers a reload:
- Any change to the config file on disk.

What does **not** trigger a reload:
- Environment variable changes (picked up at next token fetch without reload).
- Plugin binary changes (requires `uninstall` + `install_wasm`).

---

## Validation errors

`ConfigSnapshot::build()` validates cross-references and rejects:

| Error | Cause | Fix |
|---|---|---|
| `"duplicate connection id: <id>"` | Two connections share the same `id` | Give each connection a unique `id` |
| `"route '<id>' targets unknown connection '<cid>'"` | A route's `targets` entry has no matching connection `id` | Add the connection or fix the target name |
| `"route '<id>' has unknown strategy '<s>'"` | `strategy` value is not one of the accepted strings | Use one of the values listed in `strategies` above |
| `"provider parse error"` | `provider` is not a registered provider id (e.g. `anthropic`, `openai`, `kiro`) nor `custom:<url>` | Check spelling; custom endpoints need the `custom:` prefix |

Run `vkdg config check --file gateway.yaml` to validate without starting the server.
