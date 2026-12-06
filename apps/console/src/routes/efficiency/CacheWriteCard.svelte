<script lang="ts">
  import type { EfficiencyCacheDiagnosticStats } from '$lib/api.js';
  import { Stat } from '$lib/components/index.js';
  import { cacheReasonLabel, gapLabel } from '$lib/efficiency-labels.js';
  import { formatNumber } from '$lib/format.js';
  import { m } from '$lib/paraglide/messages.js';
  import ResultCard from './ResultCard.svelte';

  interface Props {
    diagnostics: EfficiencyCacheDiagnosticStats;
  }

  let { diagnostics }: Props = $props();
</script>

<ResultCard title={m.eff_cw_title()} source={m.eff_src_provider_heuristic()} wide>
  <Stat
    label={m.eff_cw_stat()}
    value={diagnostics.requests > 0 ? formatNumber(diagnostics.large_writes) : m.common_none()}
  />
  {#if diagnostics.requests > 0}
    <p class="line">
      {m.eff_cw_large({
        large: formatNumber(diagnostics.large_writes),
        requests: formatNumber(diagnostics.requests),
        threshold: formatNumber(diagnostics.large_write_tokens),
      })}
    </p>
  {:else}
    <p class="line">{m.eff_no_data()}</p>
  {/if}
  {#if diagnostics.unknown > 0}
    <p class="line subtle">{m.eff_cw_unknown({ n: formatNumber(diagnostics.unknown) })}</p>
  {/if}

  {#if diagnostics.reasons.length > 0}
    <h4>{m.eff_cw_reasons()}</h4>
    <div class="table-wrap">
      <table>
        <thead>
          <tr>
            <th scope="col">{m.eff_cw_col_reason()}</th>
            <th scope="col">{m.eff_col_requests()}</th>
            <th scope="col">{m.eff_cw_col_large()}</th>
            <th scope="col">{m.eff_cw_col_tokens()}</th>
            <th scope="col">{m.eff_cw_col_gap()}</th>
          </tr>
        </thead>
        <tbody>
          {#each diagnostics.reasons as row (row.reason)}
            <tr>
              <td class="group">{cacheReasonLabel(row.reason)}</td>
              <td class="mono">{formatNumber(row.requests)}</td>
              <td class="mono">{formatNumber(row.large_writes)}</td>
              <td class="mono">{formatNumber(row.cache_write_tokens)}</td>
              <td class="mono">{gapLabel(row.median_gap_ms)}</td>
            </tr>
          {/each}
        </tbody>
      </table>
    </div>

    <h4>{m.eff_cw_ttl()}</h4>
    <p class="line">
      {m.eff_cw_ttl_tokens({
        m5: formatNumber(diagnostics.writes.cache_write_5m_tokens),
        h1: formatNumber(diagnostics.writes.cache_write_1h_tokens),
        unspecified: formatNumber(diagnostics.writes.cache_write_unspecified_tokens),
      })}
    </p>
    <p class="line subtle">
      {m.eff_cw_ttl_requests({
        split: formatNumber(diagnostics.writes.requests_with_ttl_split),
        unsplit: formatNumber(diagnostics.writes.requests_without_ttl_split),
      })}
    </p>
    {#if diagnostics.gap_ms.samples > 0}
      <p class="line">
        {m.eff_cw_gap({
          p50: gapLabel(diagnostics.gap_ms.p50),
          p95: gapLabel(diagnostics.gap_ms.p95),
          n: formatNumber(diagnostics.gap_ms.samples),
        })}
      </p>
    {/if}
  {/if}
  <p class="line subtle">{m.eff_cw_note()}</p>
</ResultCard>

<style>
  th { background: var(--bg-inset); }
  .group { color: var(--text-1); font-weight: var(--weight-medium); }
</style>
