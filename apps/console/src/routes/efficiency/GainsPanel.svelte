<script lang="ts">
  import type { EfficiencyConfig, EfficiencyCost, EfficiencyStats, Percentiles } from '$lib/api.js';
  import { EmptyState, Stat } from '$lib/components/index.js';
  import { msLabel as ms, shareLabel as share } from '$lib/efficiency-labels.js';
  import { compressionShare } from '$lib/efficiency.js';
  import { formatBytes, formatDate, formatNumber, formatPercent, formatUsd } from '$lib/format.js';
  import { m } from '$lib/paraglide/messages.js';
  import BodiesCard from './BodiesCard.svelte';
  import CacheWriteCard from './CacheWriteCard.svelte';
  import EstimateCard from './EstimateCard.svelte';
  import GroupTable from './GroupTable.svelte';
  import ResultCard from './ResultCard.svelte';
  import ShadowCard from './ShadowCard.svelte';
  import WarmupCard from './WarmupCard.svelte';

  interface Props {
    stats: EfficiencyStats;
    /** The live policy, to say which features are off now. */
    config: EfficiencyConfig;
    windowSize: number;
    busy: boolean;
    onwindow: (size: number) => void;
  }

  let { stats, config, windowSize, busy, onwindow }: Props = $props();

  const WINDOWS = [500, 2_000, 10_000];
  const t = $derived(stats.totals);

  const pair = (p: Percentiles) =>
    p.samples === 0 ? m.common_none() : m.eff_percentiles({ p50: ms(p.p50), p95: ms(p.p95) });

  /** Cost of the priced requests, flagged when some had no list price. `null` when there is nothing to say. */
  function costLine(c: EfficiencyCost): string | null {
    if (c.estimated_microdollars === null) return c.unpriced > 0 ? m.eff_provider_cost_unknown() : null;
    const known = m.eff_provider_cost({ amount: formatUsd(c.estimated_microdollars) });
    return c.unpriced > 0 ? `${known} ${m.local_usage_cost_partial({ n: formatNumber(c.unpriced) })}` : known;
  }

  const latencyRows = $derived([
    { label: m.eff_latency_upstream(), p: stats.latency_by_delivery.upstream, none: m.common_none() },
    { label: m.eff_latency_cache(), p: stats.latency_by_delivery.response_cache, none: m.common_none() },
    { label: m.eff_latency_dedup(), p: stats.latency_by_delivery.deduplicated, none: m.common_none() },
    { label: m.eff_ttft(), p: t.ttft_ms, none: m.eff_ttft_none() },
    { label: m.eff_ttfb(), p: t.ttfb_ms, none: m.common_none() },
  ]);
  const savedShare = $derived(compressionShare(t.compression));
  const since = $derived(stats.window.since_ms === null ? m.common_none() : formatDate(stats.window.since_ms));
  const summarizing = $derived(config.compaction.enabled && config.compaction.strategy === 'summarize');
  // Shadow mode measures only while compression is off; with it on, the measurement is not taken.
  const measuring = $derived(config.compression.shadow === true && !config.compression.enabled);
</script>

<section class="panel" aria-labelledby="gains-heading">
  <div class="panel-head">
    <h2 id="gains-heading">{m.eff_gains_title()}</h2>
    <div class="segmented" role="group" aria-label={m.eff_window()}>
      {#each WINDOWS as size (size)}
        <button type="button" aria-pressed={size === windowSize} disabled={busy} onclick={() => onwindow(size)}>
          {formatNumber(size)}
        </button>
      {/each}
    </div>
  </div>
  <div class="panel-body body">
    {#if stats.window.requests === 0}
      <EmptyState title={m.eff_gains_empty()} />
    {:else}
      <p class="note">
        {m.eff_gains_window({ n: formatNumber(stats.window.requests), date: since })}
        {#if stats.window.truncated}{m.eff_gains_truncated()}{/if}
      </p>

      <div class="grid-auto cards">
        <ResultCard title={m.eff_cache_title()} source={m.eff_src_gateway()} off={!config.response_cache.enabled}>
          <Stat label={m.eff_cache_hit_rate()} value={share(t.cache.hit_rate)} />
          <p class="line">
            {m.eff_cache_counts({
              hits: formatNumber(t.cache.hits),
              misses: formatNumber(t.cache.misses),
              stored: formatNumber(t.cache.stored),
              bypassed: formatNumber(t.cache.bypassed),
            })}
          </p>
          {#if stats.cache_bypass_reasons.length > 0}
            <p class="line">
              {m.eff_bypass_reasons()}:
              {#each stats.cache_bypass_reasons as reason (reason.label)}
                <span class="mono reason">{reason.label} ({formatNumber(reason.requests)})</span>
              {/each}
            </p>
          {/if}
        </ResultCard>

        <ResultCard title={m.eff_dedup_title()} source={m.eff_src_gateway()} off={!config.dedup.enabled}>
          <Stat label={m.eff_dedup_rate()} value={share(t.dedup.follower_rate)} />
          <p class="line">
            {m.eff_dedup_counts({
              followers: formatNumber(t.dedup.followers),
              leaders: formatNumber(t.dedup.leaders),
              timed_out: formatNumber(t.dedup.timed_out),
              cancelled: formatNumber(t.dedup.leader_cancelled),
            })}
          </p>
          {#if t.dedup.wait_ms.samples > 0}
            <p class="line">{m.eff_dedup_wait({ p50: ms(t.dedup.wait_ms.p50), p95: ms(t.dedup.wait_ms.p95) })}</p>
          {/if}
        </ResultCard>

        <ResultCard title={m.eff_provider_title()} source={m.eff_src_provider()}>
          <Stat label={m.eff_provider_share()} value={share(t.provider.cached_input_share)} />
          {#if t.provider.reported_requests > 0}
            <p class="line">
              {m.eff_provider_tokens({
                cached: formatNumber(t.provider.cache_read_tokens),
                input: formatNumber(t.provider.input_tokens),
              })}
            </p>
            {#if costLine(t.provider.cost)}<p class="line">{costLine(t.provider.cost)}</p>{/if}
          {:else}
            <p class="line">{m.eff_no_data()}</p>
          {/if}
          <p class="line subtle">{m.eff_provider_note()}</p>
        </ResultCard>

        <ResultCard
          title={m.eff_compression_title()}
          source={m.eff_src_estimate()}
          off={!config.compression.enabled && !config.compaction.enabled}
        >
          <Stat
            label={m.eff_col_saved()}
            value={t.compression.requests > 0 ? formatNumber(t.compression.estimated_tokens_saved) : m.common_none()}
          />
          {#if t.compression.requests > 0}
            <p class="line">
              {m.eff_comp_bytes({
                saved: formatBytes(t.compression.bytes_saved),
                before: formatBytes(t.compression.bytes_before),
              })}{savedShare === null ? '' : ` (${formatPercent(savedShare)})`}
            </p>
            <p class="line">
              {m.eff_comp_requests({
                n: formatNumber(t.compression.requests),
                lossless: formatNumber(t.compression.lossless_requests),
                lossy: formatNumber(t.compression.lossy_requests),
              })}
            </p>
            {#if t.compression.duplicate_results > 0}
              <p class="line">
                {m.eff_comp_duplicates({
                  n: formatNumber(t.compression.duplicate_results),
                  bytes: formatBytes(t.compression.duplicate_bytes),
                })}
              </p>
            {/if}
            {#if stats.compression_strategies.length > 0}
              <p class="line">
                {m.eff_comp_strategies()}:
                {#each stats.compression_strategies as s (s.strategy)}
                  <span class="mono reason">{s.strategy} ({formatNumber(s.requests)})</span>
                {/each}
              </p>
            {/if}
          {:else}
            <p class="line">{m.eff_no_data()}</p>
          {/if}
          <p class="line subtle">{m.eff_comp_note()}</p>
        </ResultCard>

        <ResultCard title={m.eff_summary_title()} source={m.eff_src_extra()} off={!summarizing}>
          <Stat label={m.eff_prov_summary_cost()} value={costLine(t.summary.cost) ?? m.common_none()} />
          {#if t.summary.requests > 0}
            <p class="line">{m.eff_summary_calls({ n: formatNumber(t.summary.calls) })}</p>
            <p class="line">
              {m.eff_summary_states({
                completed: formatNumber(t.summary.completed),
                failed: formatNumber(t.summary.failed),
                cached: formatNumber(t.summary.cached),
                skipped: formatNumber(t.summary.skipped),
              })}
            </p>
            <p class="line">
              {m.eff_summary_tokens({
                input: formatNumber(t.summary.input_tokens),
                output: formatNumber(t.summary.output_tokens),
                cached: formatNumber(t.summary.cache_read_tokens),
              })}
            </p>
          {:else}
            <p class="line">{m.eff_no_data()}</p>
          {/if}
          <p class="line subtle">{m.eff_summary_note()}</p>
        </ResultCard>

        <BodiesCard bodies={stats.request_bodies} />

        <ResultCard title={m.eff_latency_title()} source={m.eff_src_gateway()}>
          {#each latencyRows as row (row.label)}
            <p class="line row">
              <span>{row.label}</span>
              {#if row.p.samples > 0}
                <span class="mono">{pair(row.p)} <span class="subtle">· {m.eff_samples({ n: formatNumber(row.p.samples) })}</span></span>
              {:else}
                <span class="subtle">{row.none}</span>
              {/if}
            </p>
          {/each}
          <p class="line subtle">{m.eff_timing_note()}</p>
        </ResultCard>

        <WarmupCard warmup={stats.warmup} on={config.prefix_warmup?.enabled ?? false} />
        {#if stats.input_estimates}<EstimateCard estimates={stats.input_estimates} />{/if}
        {#if stats.cache_diagnostics}<CacheWriteCard diagnostics={stats.cache_diagnostics} />{/if}
        <ShadowCard shadow={stats.shadow_compression} on={measuring} />
      </div>

      <h3>{m.eff_by_model()}</h3>
      <GroupTable groups={stats.by_model} keyLabel={m.eff_col_model()} />
      <h3>{m.eff_by_session()}</h3>
      <GroupTable groups={stats.by_session} keyLabel={m.eff_col_session()} />
      {#if stats.by_session.unassigned_requests > 0}
        <p class="note">{m.eff_sessions_unassigned({ n: formatNumber(stats.by_session.unassigned_requests) })}</p>
      {/if}
      <p class="note">{m.eff_session_hint()}</p>
    {/if}
    <p class="note">{m.eff_gains_basis()}</p>
  </div>
</section>

<style>
  .body { display: grid; gap: var(--space-4); }
  .cards { --grid-min: var(--col-md); }
  h3 { margin: var(--space-2) 0 0; font-size: var(--text-sm); font-weight: var(--weight-semibold); color: var(--text-1); }
  .note { margin: 0; font-size: var(--text-xs); color: var(--text-3); }
</style>
