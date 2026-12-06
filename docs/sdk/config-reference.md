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
| `spend_limits` | list of objects | no | none | Stops routing to this connection once its priced spend reaches any of these limits: one per period (`hour`, `day`, `week`, `month`, `total`), at most five. See [spend_limits](#spend_limits). |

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

### spend_limits

Caps on what one connection may cost. Off unless set. They exist for an API-key connection that an unattended agent loop can drain while nobody is watching.

```yaml
connections:
  - id: claude-api
    provider: anthropic
    auth:
      type: api_key
      env_var: ANTHROPIC_API_KEY
    models: ["claude-*"]
    spend_limits:
      - { usd: 5, per: hour }      # at most $5 in any rolling 60 minutes
      - { usd: 25, per: day }      # at most $25 in any rolling 24 hours
      - { usd: 300, per: total }   # at most $300 since this limit was created or its counter was last reset
```

| Field | Type | Required | Description |
|---|---|---|---|
| `usd` | number | yes | Dollars of priced spend at which the connection stops taking requests. Greater than 0, at most 10,000,000. |
| `per` | string | yes | What the amount counts over: `hour`, `day`, `week`, `month` or `total`. |

At most one entry per period and at most five entries; a list that breaks either rule, or an amount out of range, is refused with the period named.

| `per` | Counts |
|---|---|
| `hour` | The last 60 minutes. |
| `day` | The last 24 hours. |
| `week` | The last 7 days. |
| `month` | The last 30 days. |
| `total` | Everything since the limit was created or its counter was last reset. No window. |

`hour`, `day`, `week` and `month` are rolling windows, not calendar periods: "day" is the last 24 hours, not "since midnight", and "month" is 30 days, not the calendar month. Spend is kept in one-minute steps and counted until its minute has fully aged out, so a window never frees capacity early.

What a limit does:

- When the spend counted for a connection reaches ANY of its limits, routing skips the connection and falls through to the next target. A windowed limit frees by itself as old spend leaves its window. A `total` limit never does: raise it, reset its counter or remove it.
- When every target for a request is closed, the client gets HTTP 402 with `error.type` `spend_cap_exceeded_error` (`spend_cap_exceeded` for OpenAI clients). The message names the connection that frees first, which limit was reached (`day limit reached: ...`), what was spent against it, and how long until capacity returns; for a `total` limit it says the limit does not free by itself. Anthropic and OpenAI SDKs do not retry a 402, unlike 429 and 5xx. A connection test from the console ignores the limits.
- Removing or raising a `total` limit keeps its counter, which keeps counting; only a reset zeroes it and starts a new period. The counter belongs to the connection id, so deleting a connection and creating one with the same id keeps it. A `total` limit counts from the moment it is created: spend from before is not in it. The rolling windows, by contrast, see all spend still inside them, so a limit added now counts what was spent in its window already.

Setting them:

- In the console: the API-key account card has a Spend limits section with a row per period (switch, amount, progress, time until it frees), Save, Discard, Reset total counter and Remove all. Adding an API key has an optional Spend limits step. Changes apply at once, with no restart.
- Over the admin API (session required): `PUT /admin/v1/connections/{id}/spend-limits` with `{"spend_limits": [{"usd": 25, "per": "day"}]}` replaces the whole list; `DELETE` on the same path removes every limit; `POST /admin/v1/connections/{id}/spend-limits/reset-total` zeroes the `total` counter. Each answers with the connection as `GET /admin/v1/connections` shows it: `spend_limits[]` with `per`, `limit_usd`, `spent_usd`, `remaining_usd`, `capped`, `resets_in_secs` (`null` while under the limit, and for `total`) and `since_ms` on `total`, plus `spend_total` (`spent_usd`, `since_ms`, `reset_at_ms`) when the connection has a counter. API-key accounts in `GET /admin/v1/accounts` carry `connection_id`, `spend_limits` and `spend_total` for their connection. `POST /admin/v1/oauth/{provider}/import` (API-key accounts) and `POST /admin/v1/connections` take `spend_limits` too; `PUT /admin/v1/connections/{id}` replaces them when its body has `spend_limits` and keeps them when it has none; `PATCH` keeps them. A reset answers 409 for a connection that never had a `total` limit.
- In the config file, as above.

Where limits come from: the file seeds a connection like the rest of its entry, on the first start and when you save the file while the gateway runs. After that limits follow the last edit. Saving the file replaces a connection's saved limits only when that connection's `spend_limits` in the file changed since the file was last applied; a save that leaves them alone never undoes a console save, whatever else in the entry changed, and a file that never lists limits for a connection leaves the console's alone. Taking the list out of the file removes the limits. At start, saved limits stand and the file's are not applied (the log says so when they differ). A connection the file does not define is never touched by the file.

What the numbers are, and are not:

- Spend is the list-price cost the request history records for each finished response, plus the gateway's own summary calls made on that connection. A model with no list price counts as 0. Only the `anthropic` and `openai` providers declare prices, so subscription connections and compatible endpoints never reach a limit, and neither does an unpriced model of those two (Haiku 5.5 today).
- It is the gateway's own count at list price, not the provider's bill. Fast mode, batch discounts and 1-hour cache writes are not reflected.
- A request already in flight is never cut, and limits are checked when a request is routed, not while it runs. A burst can overshoot a limit by the cost of whatever was in flight when it was reached.
- Fusion and prompt-chain routes are not priced, so they add nothing to the count; a prompt-chain step that names a closed connection is refused.

What survives a restart:

- The `total` counter, exactly. It is saved in `gateway.db` (table `spend_totals`) right after each response that adds to it, off the request path, by one writer that always saves the newest value, so a slow write cannot overwrite a newer one. A failed save is logged and retried with the next spend. Only a crash between a response and its save can lose that last amount. A gateway that cannot read the saved counters at start does not start.
- The rolling windows are in memory and are refilled at start from the request history (the newest 10,000 finished rows by default): spend older than that history is not counted after a restart. Live traffic from API keys with logging off (`no_log`) is counted, but their spend from before a restart is not, because they leave no history.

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
| `max_body_bytes` | integer | `33554432` (32 MiB) | Maximum request body size in bytes; larger bodies receive `413`. A compressed body is checked on the wire and again after decoding. Read at startup; a reload does not change it |

Per-request timeouts are not configurable here: this gateway forwards SSE
streams that can legitimately run for minutes, so no blanket request
deadline is applied. The upstream client bounds only the connect phase
(TCP + TLS + DNS) to fail fast on a dead or unreachable provider; once a
response starts streaming, it runs to completion.

### Compressed request bodies

The data-plane `POST` endpoints decode `Content-Encoding: gzip` (also `x-gzip`), `deflate` and `zstd`, in any case. `deflate` means zlib framing, as RFC 9110 defines it; a bare deflate stream is refused. Concatenated gzip members and zstd frames count as one body. `identity`, or no header, leaves the body as sent. Any other coding (`br`, `compress`) and any list of codings (`gzip, zstd`) gets `415` with a message that names the supported list. A truncated or corrupt stream gets `400`.

`max_body_bytes` applies twice, to the bytes on the wire and to the bytes after decoding. Decoding stops at the first byte over the limit, so a few kilobytes of zeros that expand without bound end in `413` after holding at most one limit of memory. A zstd frame that declares a window over 8 MiB, the limit RFC 9659 sets, gets `400`. Bodies over 64 KiB, on the wire or decoded, decode on the blocking thread pool.

```bash
# curl sends the gzipped bytes as they are; the header tells the gateway how to read them
gzip -c request.json | curl -sS http://localhost:8080/v1/messages \
  -H 'content-type: application/json' -H 'content-encoding: gzip' \
  -H "x-api-key: $VKDG_KEY" --data-binary @-
```

This saves upload bandwidth and latency. It does not change what a provider bills: providers charge for tokens, so a compressed request costs what the same request costs uncompressed. SSE responses remain uncompressed.

Request history records `request_encoding`, `request_wire_bytes` and `request_decoded_bytes` for a request that arrived encoded. The gateway counts both sizes from the bytes it read and decoded; neither comes from a client header.

Limitation: a client with a valid key can still send a few kilobytes that decode to the full `max_body_bytes` (32 MiB by default), and each such request holds that memory while it is decoded. Lower `max_body_bytes` if that matters.

### Gzip from VKDG to Anthropic

VKDG compresses request bodies for Anthropic API and Claude Code connections targeting
`https://api.anthropic.com/v1/messages`. This works even when the client sends an uncompressed
request to VKDG. Custom compatible endpoints and other providers remain unchanged.

Bodies smaller than 1 KiB, already encoded bodies, and bodies that do not shrink stay
uncompressed. Larger bodies use fast gzip; bodies over 64 KiB compress on the blocking pool.
The original JSON, token usage, prompt-cache breakpoints and response stream are unchanged.

An explicit HTTP `415` rejection triggers one retry without compression on the same
account and source address. No compression fallback occurs on other errors or transport
failures. Set `VKDG_UPSTREAM_GZIP=0` on the gateway process and restart it to disable outbound
gzip. The switch is read at startup, not on configuration reload.

Debug logs with event `upstream_request_gzip` report original bytes, sent bytes, saved bytes
and compression time, without prompts or credentials. These are network savings, not token
or dollar savings. Request-history `request_*` encoding fields describe the client upload
only, not this independent outbound compression.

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

Additions that target agent loops (large prompts, many parallel requests):

| Setting | What it does | Cost and limits |
|---|---|---|
| `prefix_warmup` | When several requests on one account share a long prompt prefix (parallel agents forking one context), the first goes ahead and the others wait until its response starts, so they read the provider's prompt cache instead of each writing the whole prefix at 1.25x. `min_tokens` (default 30000) is the shared prefix size below which nothing is held; `max_wait_ms` (default 20000) bounds the wait. | Followers wait up to the first request's time to first byte. A follower keeps the connection it was routed to, so give `max_concurrent` room for the parallel forks. The console shows measured cache writes and reads for waiters; no saving is assumed. |
| `compression.shadow` | Measures what compression would remove and records it as "not applied". The request is sent unchanged. Ignored once `compression.enabled` is on. | Costs CPU only. Shows what your traffic is made of (by class) before you decide to enable anything. |
| `compression.dedupe_results` | Replaces a new tool result that is byte-identical to an earlier one (at least `dedupe_min_chars`, default 2000) with a pointer to the first occurrence. Needs `compression.enabled`; refused together with compaction. | Earlier results are never changed, so the provider's prompt cache keeps matching. |
| `response_cache.unset_temperature_models` | Model patterns whose requests may be replayed or deduplicated when they carry no `temperature`. Needed for models that reject the parameter (Claude 5.x). | Every caller with the same request receives one sampled answer. Never applies to an explicit non-zero temperature. Agent traffic with tools or several turns is still never replayed. |

Summaries (`strategy: summarize`) call a real model through the normal routing and credentials, so they cost tokens. The summary is sent as untrusted user content, its spend is recorded separately, and it is skipped for no-store requests. `summary.model` must be an explicit model id that one of your connections serves.

Clients can pick a profile per request with `X-VKDG-Compression`: `none`, `auto`, `rtk`, `truncate` or `summarize`. `truncate` and `summarize` work only when an admin enabled `compaction` with that strategy; an unknown profile is rejected with 400 instead of being ignored.

Replies carry `x-vkdg-cache: hit|miss|none` and `x-vkdg-dedup` when a policy acted. The console Efficiency page shows what is in effect, the measured provider cache reads, local token estimates (labelled as estimates), summary spend and latency by delivery source.

Limits worth knowing: the cache lives in memory unless `response_cache.path` names a SQLite file (created private, 0600); changing a limit keeps stored entries; `POST /admin/v1/efficiency/cache/invalidate` clears one tenant. Routing runs before the cache lookup, so a replay is served even when every connection is busy or cooling, but not when no route matches the model.

### Input estimates, cache writes and price provenance

Input estimates are not provider usage. New requests record the original byte-based
estimate and a calibrated prediction learned from earlier successful responses for the
same client key, connection and resolved model. Until enough samples exist, the gateway
uses the byte-based estimate. Predictions never replace reported usage, charges or
quota counts, and they do not enable compaction or change the selected model.

Cache diagnostics compare requests within a conversation and distinguish an account
change, a context shrink, a long gap compatible with cache expiry, and an unexplained
prefix change. A gap alone is not proof of expiry. Missing previous observations and
older history rows remain unknown. These are metadata measurements; prompts are not
stored.

When the provider reports the split, five-minute cache writes are priced at 1.25 times
the input rate and one-hour writes at twice the input rate. A write with no reported TTL
split keeps the existing five-minute estimate and is labelled unspecified, not measured
as a five-minute write. Each priced request records the matched price pattern, effective
rates and calculation revision used for it. Historical costs are not recalculated using
today's rates. Subscription and unpriced-model costs remain unknown.

### Unavailable models

A conversation model that no configured connection serves returns HTTP 404, without
calling a provider: `not_found_error` for Anthropic clients and `model_not_found` for
OpenAI clients. A known model whose connections are busy, cooling down or capped
keeps its capacity or spend error; it is not reported as a missing model. An empty
connection catalog also keeps its existing 502 configuration/capacity error. Combo
names are checked against their resolved models. A connection test from the console
can still probe a model directly.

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
