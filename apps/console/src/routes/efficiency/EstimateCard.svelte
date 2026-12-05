<script lang="ts">
  import type { EfficiencyInputEstimateStats } from '$lib/api.js';
  import { Stat } from '$lib/components/index.js';
  import { estimateMethodLabel, shareLabel, signedShareLabel } from '$lib/efficiency-labels.js';
  import { formatDecimal, formatNumber } from '$lib/format.js';
  import { m } from '$lib/paraglide/messages.js';
  import ResultCard from './ResultCard.svelte';

  interface Props {
    estimates: EfficiencyInputEstimateStats;
  }

  let { estimates }: Props = $props();

  // Both columns of a method are measured on the same paired requests: `raw` is the bytes ÷ 4 count and
  // `predicted` what the gateway expected. For the fallback they are one number.
  const methods = $derived([
    { id: 'provider_calibrated', stats: estimates.calibrated },
    { id: 'bytes_per_4', stats: estimates.fallback },
  ]);
  const ratio = $derived(estimates.reported_to_raw);
  // An unmeasured ratio is a dash, never a zero.
  const times = (v: number | null) => (v === null ? m.common_none() : formatDecimal(v));
</script>

<ResultCard title={m.eff_est_card_title()} source={m.eff_src_estimate_checked()} wide>
  <Stat label={m.eff_est_card_stat()} value={shareLabel(estimates.calibrated.predicted.median_abs_error)} />
  {#if estimates.requests > 0}
    <p class="line">
      {m.eff_est_card_paired({ paired: formatNumber(estimates.paired), requests: formatNumber(estimates.requests) })}
    </p>
  {:else}
    <p class="line">{m.eff_no_data()}</p>
  {/if}
  {#if estimates.unmeasured > 0 || estimates.unknown > 0}
    <p class="line subtle">
      {m.eff_est_card_excluded({
        unmeasured: formatNumber(estimates.unmeasured),
        unknown: formatNumber(estimates.unknown),
      })}
    </p>
  {/if}

  {#if estimates.paired > 0}
    <h4>{m.eff_est_card_methods()}</h4>
    <div class="table-wrap">
      <table>
        <thead>
          <tr>
            <th scope="col">{m.eff_est_col_method()}</th>
            <th scope="col">{m.eff_est_col_paired()}</th>
            <th scope="col">{m.eff_est_col_raw()}</th>
            <th scope="col">{m.eff_est_col_predicted()}</th>
            <th scope="col">{m.eff_est_col_p95()}</th>
            <th scope="col">{m.eff_est_col_bias()}</th>
          </tr>
        </thead>
        <tbody>
          {#each methods as row (row.id)}
            <tr>
              <td class="group">{estimateMethodLabel(row.id)}</td>
              <td class="mono">
                {m.eff_est_paired_of({ paired: formatNumber(row.stats.paired), requests: formatNumber(row.stats.requests) })}
              </td>
              <td class="mono">{shareLabel(row.stats.raw.median_abs_error)}</td>
              <td class="mono">{shareLabel(row.stats.predicted.median_abs_error)}</td>
              <td class="mono">{shareLabel(row.stats.predicted.p95_abs_error)}</td>
              <td class="mono">{signedShareLabel(row.stats.predicted.median_signed_error)}</td>
            </tr>
          {/each}
        </tbody>
      </table>
    </div>
    {#if ratio.samples > 0}
      <p class="line">
        {m.eff_est_card_ratio({
          p50: times(ratio.p50),
          p05: times(ratio.p05),
          p95: times(ratio.p95),
          n: formatNumber(ratio.samples),
        })}
      </p>
    {/if}
  {/if}
  <p class="line subtle">{m.eff_est_card_calibration({ n: formatNumber(estimates.min_calibration_samples) })}</p>
  <p class="line subtle">{m.eff_est_card_note()}</p>
</ResultCard>

<style>
  th { background: var(--bg-inset); }
  .group { color: var(--text-1); font-weight: var(--weight-medium); }
</style>
