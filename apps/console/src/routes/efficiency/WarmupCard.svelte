<script lang="ts">
  import type { EfficiencyWarmupStats } from '$lib/api.js';
  import { Stat } from '$lib/components/index.js';
  import { msLabel, shareLabel } from '$lib/efficiency-labels.js';
  import { formatNumber } from '$lib/format.js';
  import { m } from '$lib/paraglide/messages.js';
  import ResultCard from './ResultCard.svelte';

  interface Props {
    warmup: EfficiencyWarmupStats;
    /** Warm-up is switched on now; figures from while it was on stay visible when it is off. */
    on: boolean;
  }

  let { warmup, on }: Props = $props();

  const compared = $derived([
    { id: 'leaders', label: m.eff_warmup_row_leaders(), use: warmup.comparison.leaders },
    { id: 'followers', label: m.eff_warmup_row_followers(), use: warmup.comparison.followers },
    {
      id: 'not_gated_large',
      label: m.eff_warmup_row_large({ n: formatNumber(warmup.comparison.large_input_tokens) }),
      use: warmup.comparison.not_gated_large,
    },
  ]);
  const hasUsage = $derived(compared.some((row) => row.use.requests > 0));
  // A token average is a whole number to read; an unmeasured one is a dash, never a zero.
  const tokens = (v: number | null) => (v === null ? m.common_none() : formatNumber(Math.round(v)));
</script>

<ResultCard title={m.eff_warmup_title()} source={m.eff_src_gateway_provider()} off={!on} wide>
  {#if warmup.requests > 0}
    <Stat label={m.eff_warmup_waited()} value={formatNumber(warmup.followers)} />
    <p class="line">
      {m.eff_warmup_counts({
        leaders: formatNumber(warmup.leaders),
        followers: formatNumber(warmup.followers),
        timed_out: formatNumber(warmup.timed_out),
        failed: formatNumber(warmup.leader_failed),
      })}
    </p>
    {#if warmup.wait_ms.samples > 0}
      <p class="line">{m.eff_dedup_wait({ p50: msLabel(warmup.wait_ms.p50), p95: msLabel(warmup.wait_ms.p95) })}</p>
    {/if}
  {:else}
    <p class="line">{m.eff_warmup_none()}</p>
  {/if}

  {#if hasUsage}
    <h4>{m.eff_warmup_cmp_title()}</h4>
    <div class="table-wrap">
      <table>
        <thead>
          <tr>
            <th scope="col">{m.eff_warmup_col_group()}</th>
            <th scope="col">{m.eff_col_requests()}</th>
            <th scope="col">{m.eff_warmup_col_written()}</th>
            <th scope="col">{m.eff_warmup_col_read()}</th>
            <th scope="col">{m.eff_warmup_col_share()}</th>
          </tr>
        </thead>
        <tbody>
          {#each compared as row (row.id)}
            <tr>
              <td class="group">{row.label}</td>
              <td class="mono">{formatNumber(row.use.requests)}</td>
              <td class="mono">{tokens(row.use.avg_cache_write_tokens)}</td>
              <td class="mono">{tokens(row.use.avg_cache_read_tokens)}</td>
              <td class="mono">{shareLabel(row.use.written_share)}</td>
            </tr>
          {/each}
        </tbody>
      </table>
    </div>
  {/if}
  <p class="line subtle">{m.eff_warmup_note()}</p>
</ResultCard>

<style>
  th { background: var(--bg-inset); }
  .group { color: var(--text-1); font-weight: var(--weight-medium); }
</style>
