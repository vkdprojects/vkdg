<script lang="ts">
  import { Button, Spinner } from '@codeatlasdev/ui';
  import { onMount } from 'svelte';
  import { api } from '$lib/api.js';
  import type { SystemInfo, ConnectionSummary, RequestSummary, Account, EfficiencyStats, EfficiencyView } from '$lib/api.js';
  import { Badge, StatusDot, EmptyState, AccountCredits, Stat } from '$lib/components/index.js';
  import { enabledFeatures } from '$lib/efficiency.js';
  import { formatNumber, formatPercent, formatTime } from '$lib/format.js';
  import { connectionStatusLabel, formatCountdown, formatDuration, requestStatusLabel, secondsUntil } from '$lib/status.js';
  import { needsLogin } from '$lib/reauth.js';
  import { m } from '$lib/paraglide/messages.js';
  import { PlusIcon, ArrowRight, Network, Gauge, GitCommitHorizontal, AlertTriangle } from 'lucide-svelte';

  let system = $state<SystemInfo | null>(null);
  let connections = $state<ConnectionSummary[]>([]);
  let accounts = $state<Account[]>([]);
  let requests = $state<RequestSummary[]>([]);
  let loading = $state(true);
  let error = $state('');
  const healthy = $derived(connections.filter((c) => c.status === 'healthy').length);
  const active = $derived(connections.reduce((n, c) => n + c.active_requests, 0));
  const capacity = $derived(connections.reduce((n, c) => n + c.max_concurrent, 0));
  const accountsById = $derived(new Map(accounts.map((a) => [a.id, a])));
  const reauthAccounts = $derived(needsLogin(accounts));

  // Efficiency is optional: a gateway without it, or a failed read, leaves the overview as it was.
  let efficiency = $state<{ view: EfficiencyView; stats: EfficiencyStats } | null>(null);
  const efficiencyTiles = $derived.by(() => {
    if (!efficiency) return [];
    const t = efficiency.stats.totals;
    const share = (v: number | null) => (v === null ? m.common_none() : formatPercent(v));
    return [
      { label: m.eff_cache_hit_rate(), value: share(t.cache.hit_rate) },
      { label: m.eff_dedup_rate(), value: share(t.dedup.follower_rate) },
      { label: m.eff_provider_share(), value: share(t.provider.cached_input_share) },
      {
        label: m.eff_col_saved(),
        value: t.compression.requests > 0 ? formatNumber(t.compression.estimated_tokens_saved) : m.common_none(),
      },
    ];
  });

  onMount(async () => {
    try {
      const [sys, conns, accts, recent] = await Promise.all([api.system(), api.listConnections(), api.listAccounts(), api.listRequests(6)]);
      system = sys; connections = conns.items; accounts = accts.items; requests = recent.items;
    } catch (e) { error = (e as Error).message; }
    finally { loading = false; }
  });

  onMount(async () => {
    try {
      const [view, stats] = await Promise.all([api.efficiencyConfig(), api.efficiencyStats(500, 1)]);
      efficiency = { view, stats };
    } catch { /* the overview does not depend on it */ }
  });
</script>

<div class="page dashboard">
  <div class="page-header">
    <div>
      <h1>{m.nav_overview()}</h1>
      <p>{m.overview_subtitle()}</p>
    </div>
    {#if !loading && connections.length === 0}
      <div class="page-actions">
        <Button size="sm" href="/connections">
{#snippet leading()}
  <PlusIcon size={14} />
{/snippet}
{m.connection_add()}
</Button>
      </div>
    {/if}
  </div>
  {#if loading}
    <div class="hero" aria-hidden="true">
      {#each [0, 1, 2, 3] as i (i)}<div class="tile skeleton"></div>{/each}
    </div>
    <div class="loading"><Spinner size="var(--icon-sm)" />{m.common_loading()}</div>
  {:else if error}
    <p class="error-msg" role="alert">{error}</p>
  {:else if system}
    {#if reauthAccounts.length > 0}
      <aside class="reauth-banner" role="alert">
        <span class="reauth-icon"><AlertTriangle size={16} /></span>
        <div>
          <strong>{m.overview_reauth_title()}</strong>
          <p>{m.overview_reauth_desc({ labels: reauthAccounts.map((a) => a.label).join(', ') })}</p>
        </div>
        <a class="reauth-link" href="/accounts">{m.overview_reauth_action()} <ArrowRight size={13} /></a>
      </aside>
    {/if}
    <section class="hero" aria-label={m.overview_vitals()}>
      <div class="tile lead">
        <Stat label={m.system_status()} value={system.status} tone={system.status === 'ok' || system.status === 'healthy' ? 'success' : 'default'}>
          {#snippet icon()}<StatusDot status={system?.status ?? 'unknown'} />{/snippet}
        </Stat>
      </div>
      <div class="tile">
        <Stat label={m.overview_connection_health()} value={`${healthy} / ${connections.length}`} tone={connections.length > 0 && healthy < connections.length ? 'warning' : 'default'}>
          {#snippet icon()}<Network size={16} />{/snippet}
        </Stat>
      </div>
      <div class="tile">
        <Stat label={m.gateway_concurrency()} value={`${active} / ${capacity || '—'}`}>
          {#snippet icon()}<Gauge size={16} />{/snippet}
        </Stat>
      </div>
      <div class="tile">
        <Stat label={m.system_config_revision()} value={system.config_revision}>
          {#snippet icon()}<GitCommitHorizontal size={16} />{/snippet}
        </Stat>
      </div>
    </section>

    <div class="panels">
      <section class="panel connections" aria-labelledby="health-heading">
        <div class="panel-head">
          <h2 id="health-heading">{m.overview_connection_health()}</h2>
          <a href="/connections">{m.overview_manage()} <ArrowRight size={13} /></a>
        </div>
        {#if connections.length === 0}
          <EmptyState title={m.connection_empty()} description={m.connection_empty_desc()} />
        {:else}
          <div class="table-wrap">
            <table>
              <thead>
                <tr>
                  <th>{m.connection_provider()}</th>
                  <th>{m.connection_id()}</th>
                  <th>{m.connection_status()}</th>
                  <th>{m.connection_models()}</th>
                  <th>{m.gateway_concurrency()}</th>
                  <th>{m.acct_credits_column()}</th>
                  <th>{m.overview_condition()}</th>
                </tr>
              </thead>
              <tbody>
                {#each connections as conn (conn.id)}
                  {@const acct = conn.account_id ? accountsById.get(conn.account_id) : undefined}
                  <tr>
                    <td class="provider">{conn.provider}</td>
                    <td class="mono">{conn.id}</td>
                    <td>
                      <div class="status"><Badge status={conn.status} label={connectionStatusLabel(conn.status)} /></div>
                    </td>
                    <td class="mono">{conn.model_count}</td>
                    <td class="mono">{conn.active_requests} / {conn.max_concurrent}</td>
                    <td>
                      {#if acct}
                        <AccountCredits account={acct} variant="compact" />
                      {:else}
                        <span class="no-account">{m.acct_credits_no_account()}</span>
                      {/if}
                    </td>
                    <td>
                      {#if conn.cooldown_until}
                        <span class="warning">{formatCountdown(secondsUntil(conn.cooldown_until))}</span>
                      {:else if conn.failure_count}
                        <span class="warning">{m.connection_failures({ n: conn.failure_count })}</span>
                      {:else}
                        —
                      {/if}
                    </td>
                  </tr>
                {/each}
              </tbody>
            </table>
          </div>
        {/if}
      </section>

      <section class="panel activity" aria-labelledby="activity-heading">
        <div class="panel-head">
          <h2 id="activity-heading">{m.request_recent()}</h2>
          <a href="/requests">{m.overview_view_all()} <ArrowRight size={13} /></a>
        </div>
        {#if requests.length === 0}
          <p class="empty">{m.request_empty()}</p>
        {:else}
          <ol>
            {#each requests as request (request.request_id)}
              <li>
                <div>
                  <a href="/requests" class="model">{request.model}</a>
                  <span class="mono">{formatTime(request.started_at_ms)}</span>
                </div>
                <div>
                  <Badge status={request.status} label={requestStatusLabel(request.status)} />
                  <span class="mono">{formatDuration(request.duration_ms)}</span>
                </div>
              </li>
            {/each}
          </ol>
        {/if}
      </section>
    </div>

    {#if efficiency}
      <section class="panel efficiency" aria-labelledby="efficiency-heading">
        <div class="panel-head">
          <h2 id="efficiency-heading">{m.nav_efficiency()}</h2>
          <a href="/efficiency">{m.overview_manage()} <ArrowRight size={13} /></a>
        </div>
        {#if enabledFeatures(efficiency.view.config).length === 0}
          <p class="empty">{m.eff_dash_all_off()}</p>
        {:else}
          <div class="hero eff-tiles">
            {#each efficiencyTiles as tile (tile.label)}
              <div class="tile"><Stat label={tile.label} value={tile.value} /></div>
            {/each}
          </div>
          <p class="eff-note">{m.eff_dash_window({ n: formatNumber(efficiency.stats.window.requests) })}</p>
        {/if}
      </section>
    {/if}
  {/if}
</div>

<style>
  .loading { display: flex; gap: var(--space-2); align-items: center; color: var(--text-3); margin-top: var(--space-4); }

  .hero { display: grid; grid-template-columns: repeat(auto-fit, minmax(min(100%, var(--col-sm)), 1fr)); gap: var(--space-4); margin-bottom: var(--space-5); }
  .tile {
    background: var(--bg-surface); border: var(--border-w) solid var(--border); border-radius: var(--radius-lg);
    box-shadow: var(--shadow-1); padding: var(--space-4) var(--space-5); min-width: 0; min-height: var(--space-8);
  }
  .tile.skeleton { min-height: var(--space-8); border-color: transparent; }
  .tile :global(.stat-value) { text-transform: capitalize; font-size: var(--text-2xl); overflow-wrap: anywhere; }
  /* the one bold moment: gradient wash on the lead tile */
  .tile.lead {
    border-color: color-mix(in oklch, var(--accent) 35%, var(--border));
    background:
      radial-gradient(120% 140% at 0% 0%, color-mix(in oklch, var(--accent) 16%, transparent), transparent 60%),
      var(--bg-surface);
    box-shadow: var(--shadow-1), var(--glow);
  }

  .panels { display: grid; grid-template-columns: minmax(0, 2fr) minmax(min(100%, var(--col-lg)), 1fr); align-items: start; gap: var(--space-4); }
  .panel { min-width: 0; margin: 0; }
  .panel-head a {
    display: inline-flex; align-items: center; gap: var(--space-1); min-height: var(--control-h-sm); padding: 0 var(--space-2);
    border-radius: var(--radius-sm); color: var(--accent); text-decoration: none; font-size: var(--text-xs); font-weight: var(--weight-medium);
    transition: background var(--dur-1) var(--ease-out), gap var(--dur-1) var(--ease-out);
  }
  .panel-head a:hover { background: var(--accent-subtle); gap: var(--space-2); }

  th, td { white-space: nowrap; }
  .provider { color: var(--text-1); font-weight: var(--weight-medium); }
  .status { display: flex; align-items: center; gap: var(--space-2); }
  .warning { color: var(--warning); }
  .no-account { color: var(--text-3); }

  ol { list-style: none; padding: 0; margin: 0; }
  li { padding: var(--space-3) var(--space-4); border-bottom: var(--border-w) solid var(--border); display: grid; gap: var(--space-2); transition: background var(--dur-1) var(--ease-out); }
  li:hover { background: var(--bg-hover); }
  li:last-child { border: 0; }
  li > div { display: flex; justify-content: space-between; align-items: center; gap: var(--space-2); min-width: 0; }
  .model { color: var(--text-1); text-decoration: none; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; font-weight: var(--weight-medium); }
  .model:hover { color: var(--accent); }
  .activity .mono { color: var(--text-3); font-size: var(--text-2xs); flex-shrink: 0; }
  .empty { padding: var(--space-5); margin: 0; }

  @media (max-width: 950px) { .panels { grid-template-columns: 1fr; } }
  @media (max-width: 560px) { .hero { gap: var(--space-3); } .tile { padding: var(--space-3) var(--space-4); } .page-header p { display: none; } }
  .efficiency { margin-top: var(--space-4); }
  .eff-tiles { padding: var(--space-4) var(--space-5) 0; margin-bottom: 0; }
  .eff-note { margin: 0; padding: var(--space-3) var(--space-5); font-size: var(--text-xs); color: var(--text-3); }

/* A dead sign-in is invisible in the connection list; this banner is the
   overview's loud signal so capacity loss cannot go unnoticed for days. */
.reauth-banner {
  display: flex;
  align-items: center;
  gap: var(--space-3);
  padding: var(--space-3) var(--space-4);
  border: 1px solid var(--warning);
  border-radius: var(--radius);
  background: var(--bg-surface);
  margin-bottom: var(--space-3);
}
.reauth-icon { color: var(--warning); display: flex; flex: none; }
.reauth-banner p { margin: 0; }
.reauth-link {
  margin-left: auto;
  display: inline-flex;
  align-items: center;
  gap: var(--space-1);
  color: var(--accent);
  font-size: var(--text-sm);
  white-space: nowrap;
}
</style>
