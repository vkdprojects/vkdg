# vkdg-routing

Routing strategies and connection eligibility filtering. Does not execute HTTP, access credentials, or modify connection state.

## Public API

- `Router`: resolves a request to a `RouteResult` by applying strategy and eligibility filters
- `RouteConfig`: route configuration: candidate connections, weights, strategy, plugin hooks
- `RouteResult`: resolution result: chosen `ConnectionId` and excluded candidates with reason
- `Strategy` trait: interface for custom strategies (`select` receives eligible candidates and returns the chosen one)
- `RoundRobinStrategy`: selects by atomic round-robin counter
- `FallbackChainStrategy`: tries the first eligible entry in the ordered list
- `SubscriptionFirstStrategy` (`subscription_first`): spends subscription connections before API keys; inside the winning tier a session stays on its eligible pin and a new session takes the connection with the fewest pinned sessions (see below)
- `EligibilityFilter`: filters connections by `CapabilitySet` and `ExcludedCandidate`s
- `StrategyKind`, `PluginHooks`, `RouteId`, `ConnectionWeight`: configuration types
- `Tier`, `RoutingHints::{tier, session_pin, session_load}`: the inputs `subscription_first` reads; the gateway fills them from the connection catalog and the session registry

## Invariants

- `Router::resolve` never returns a connection excluded by `EligibilityFilter`
- Excluded connections always appear in `RouteResult::excluded` with an auditable reason
- `RoundRobinStrategy` uses `AtomicUsize` without a lock: safe for concurrent use
- `FallbackChainStrategy` is strict order: no tiers, no session pin (`RouteResult::session_affinity` is false); `subscription_first` also sets it false because it weighs the pin itself

## `subscription_first`

- Tier of a connection (`Tier::derive`): tag `subscription` / `api` wins; otherwise a login account on a provider with an OAuth login is a subscription and everything else is `api`. A target the hints do not classify counts as `api`.
- The lowest tier with an eligible target decides, so the order of `targets` is irrelevant and a connection registered later joins its tier by itself. A pin outside that tier (an API-pinned session when a subscription recovers) is not honoured.
- Within the tier: pin if eligible, else fewest pinned sessions, then fewest in flight, equal targets take turns. With one eligible target every session shares it.

## Focal test

```bash
cargo test -p vkdg-routing
```

## Used by

`vkdg-http` (pipeline runner), `bin/vkdg`, `tests/conformance`.
