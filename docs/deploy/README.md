# VKDG Deployment — Reverse Proxy Guide

VKDG is a single Rust binary. No Node.js, no separate BFF, no sidecar required.

## Why a reverse proxy?

- TLS termination with automatic certificate renewal
- Custom domain names (`api.yourdomain.com`, `console.yourdomain.com`)
- SSE/streaming must reach clients unmodified — each proxy requires specific config to avoid buffering
- Rate limiting and CORS at the edge

## Port map

| Port | Service | Routes |
|------|---------|--------|
| 8080 | AI gateway (data plane) | `POST /v1/messages`, `POST /v1/chat/completions` |
| 9090 | Admin API + embedded console | `GET /`, `/v1/admin/*`, `/login` |

Port 8080 is pure AI API — no HTML, no web UI. Port 9090 serves the management console as a static SPA embedded in the binary.

## The 4 buffering layers that kill SSE

Streaming AI responses use Server-Sent Events (SSE). Each layer in the stack can silently buffer and break them:

| Layer | Default behavior | Fix |
|-------|-----------------|-----|
| nginx | `proxy_buffering on` — accumulates full response | `proxy_buffering off` |
| Traefik | `flushInterval=100ms` — bursts every 100ms | `flushInterval=-1` (immediate) |
| gzip at proxy | Must accumulate input before compressing | `gzip off` on streaming locations |
| Cloudflare free/pro | Hard 100s idle timeout — no override | Use non-CF proxy for API endpoint |

## Choose your proxy

| Option | Best for | Complexity | HTTPS |
|--------|----------|------------|-------|
| **Caddy** | Most setups; recommended | Low | Automatic |
| **Traefik** | Docker-native, service discovery | Medium | Automatic (ACME) |
| **nginx** | Fine-grained control, existing infra | Medium | Certbot / manual |

**Recommended: [Caddy](./caddy.md).** Automatic HTTPS, one config file, handles SSE correctly by default.

## Docker network

All three guides assume a shared Docker network named `proxy` so the proxy container can reach the `vkdg` container by hostname:

```bash
docker network create proxy
```

## Per-account egress (several public IPs)

A host with more than one public address can send each provider account out through its own. The
gateway binds the account's sockets to a local source address; the network decides which public
address that becomes.

- `outbound_ip` is the address **inside the gateway's network namespace** (the container's own
  address), never the host's public one. Accounts without it use the default route, as before.
- Assign: `vkdg accounts set-outbound-ip <account-id> <ip>` (store edit: restart the gateway to
  apply) or `PUT /admin/v1/accounts/{id}/outbound-ip` with `{"outbound_ip": "<ip>"}` (applies at
  once; `DELETE` clears it). `GET /admin/v1/accounts` and `GET /admin/v1/connections` show it.
  Tokens are never touched, and the address survives token refresh and reconnect.
- An assigned account never falls back to the default route: an address the container does not
  own, or a value that is not an address, fails the request with the reason. Assigned accounts
  also ignore `HTTP_PROXY`, because a proxy would present its own address.

Docker recipe (addresses are examples): keep the default network as the primary route, add a second
bridge with a fixed container address, and translate each container address explicitly on the host.

```yaml
services:
  vkdg:
    networks:
      default:
        ipv4_address: 172.20.0.2     # primary: default route
        gw_priority: 100
      egress_secondary:
        ipv4_address: 172.30.0.2     # assign this one to the second account
        gw_priority: 0
networks:
  default:
    ipam: { config: [{ subnet: 172.20.0.0/16 }] }
  egress_secondary:
    driver: bridge
    driver_opts:
      # Without this Docker adds its own MASQUERADE for the network, which overrides the explicit
      # SNAT below. With it off, a missing SNAT rule fails the request instead of leaving from the
      # wrong address.
      com.docker.network.bridge.enable_ip_masquerade: "false"
    ipam: { config: [{ subnet: 172.30.0.0/29, gateway: 172.30.0.1 }] }
```

```bash
# One rule per container address (and install them before Docker starts, so no window exists
# where the default MASQUERADE applies):
iptables -t nat -A POSTROUTING -s 172.20.0.2/32 -o eth0 -j SNAT --to-source 203.0.113.10
iptables -t nat -A POSTROUTING -s 172.30.0.2/32 -o eth0 -j SNAT --to-source 203.0.113.11
```

Do not use host networking, and do not publish the admin or data ports on the second network.
Verify from inside the container: `curl --interface 172.30.0.2 https://api.ipify.org` must print
the second public address. IPv6 follows the same rule: an IPv4 source never reaches IPv6 and the
reverse.

## ⚠️ Cloudflare warning

Cloudflare Free and Pro plans enforce a **100-second hard idle timeout** on HTTP responses. This cannot be overridden via proxy config. If your streaming requests exceed ~100s idle time, use:

- Cloudflare Enterprise (configurable timeout), or
- DNS-only mode (orange cloud off) for your API subdomain, or
- A different CDN/proxy for the `api.*` subdomain

## Guides

- [Caddy](./caddy.md) — recommended, automatic HTTPS
- [Traefik](./traefik.md) — Docker-native, labels-driven
- [nginx](./nginx.md) — battle-tested, fine-grained control

## Common failure modes

| Symptom | Root cause | Fix |
|---------|-----------|-----|
| Stream arrives all at once at the end | `proxy_buffering on` | `proxy_buffering off` |
| Stream arrives in 100ms bursts | Traefik default `flushInterval=100ms` | `flushInterval=-1` |
| Connection drops at exactly 60s | `proxy_read_timeout` default | `proxy_read_timeout 3600s` |
| Connection drops at exactly 100s | Cloudflare free/pro hard cap | Use non-CF proxy for API |
| Connection drops at exactly 180s | Traefik default `idleConnTimeout` | `forwardingTimeouts.readTimeout=0` |
| gzip breaks SSE | gzip accumulates before emitting | `gzip off` on streaming locations |
| Double billing / duplicate tool calls | Client reconnects after proxy timeout | Fix timeouts + idempotency keys |
