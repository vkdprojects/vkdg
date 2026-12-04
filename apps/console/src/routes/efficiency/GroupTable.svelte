<script lang="ts">
  import type { EfficiencyGroups } from '$lib/api.js';
  import { formatNumber, formatPercent } from '$lib/format.js';
  import { formatDuration } from '$lib/status.js';
  import { m } from '$lib/paraglide/messages.js';

  interface Props {
    groups: EfficiencyGroups;
    /** Heading of the first column: what a row is. */
    keyLabel: string;
  }

  let { groups, keyLabel }: Props = $props();

  // An unmeasured figure is a dash, never a zero.
  const share = (v: number | null) => (v === null ? m.common_none() : formatPercent(v));
  const ms = (v: number | null) => (v === null ? m.common_none() : formatDuration(v));
</script>

{#if groups.items.length > 0}
  <div class="table-wrap">
    <table>
      <thead>
        <tr>
          <th scope="col">{keyLabel}</th>
          <th scope="col">{m.eff_col_requests()}</th>
          <th scope="col">{m.eff_col_hits()}</th>
          <th scope="col">{m.eff_col_cached()}</th>
          <th scope="col">{m.eff_col_p50()}</th>
          <th scope="col">{m.eff_col_p95()}</th>
          <th scope="col">{m.eff_col_ttft()}</th>
          <th scope="col">{m.eff_col_saved()}</th>
        </tr>
      </thead>
      <tbody>
        {#each groups.items as g (g.key)}
          <tr>
            <td class="mono key">{g.key}</td>
            <td class="mono">{formatNumber(g.requests)}</td>
            <td class="mono">{share(g.cache.hit_rate)}</td>
            <td class="mono">{share(g.provider.cached_input_share)}</td>
            <td class="mono">{ms(g.latency_ms.p50)}</td>
            <td class="mono">{ms(g.latency_ms.p95)}</td>
            <td class="mono">{ms(g.ttft_ms.p50)}</td>
            <td class="mono">{g.compression.requests > 0 ? formatNumber(g.compression.estimated_tokens_saved) : m.common_none()}</td>
          </tr>
        {/each}
      </tbody>
    </table>
  </div>
  {#if groups.omitted > 0}
    <p class="note">{m.eff_groups_more({ n: formatNumber(groups.omitted) })}</p>
  {/if}
{/if}

<style>
  th { background: var(--bg-inset); white-space: nowrap; }
  td { white-space: nowrap; }
  .key { color: var(--text-1); font-weight: var(--weight-medium); }
  .note { margin: var(--space-2) 0 0; font-size: var(--text-xs); color: var(--text-3); }
</style>
