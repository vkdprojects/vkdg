<script lang="ts">
  import type { EfficiencyShadowStats } from '$lib/api.js';
  import { Badge, Stat } from '$lib/components/index.js';
  import { shareLabel, toolClassLabel } from '$lib/efficiency-labels.js';
  import { formatBytes, formatNumber } from '$lib/format.js';
  import { m } from '$lib/paraglide/messages.js';
  import ResultCard from './ResultCard.svelte';

  interface Props {
    shadow: EfficiencyShadowStats;
    /** Shadow measurement is running now: it is switched on and compression itself is off. */
    on: boolean;
  }

  let { shadow, on }: Props = $props();
</script>

<ResultCard title={m.eff_shadow_title()} source={m.eff_src_estimate_unapplied()} off={!on} wide>
  <div><Badge status="pending" label={m.eff_shadow_badge()} /></div>
  {#if shadow.requests === 0}
    <p class="line">{on ? m.eff_shadow_waiting() : m.eff_shadow_empty()}</p>
  {:else}
    <Stat label={m.eff_shadow_stat()} value={`≈ ${formatNumber(shadow.estimated_tokens_would_remove)}`} />
    <p class="line">
      {m.eff_shadow_share({
        share: shareLabel(shadow.estimated_removal_share),
        before: formatNumber(shadow.estimated_tokens_before),
      })}
    </p>
    <p class="line">{m.eff_shadow_requests({ n: formatNumber(shadow.requests) })}</p>
    <p class="line">
      {m.eff_shadow_bytes({
        removable: formatBytes(shadow.bytes_would_remove),
        before: formatBytes(shadow.bytes_before),
      })}
    </p>
    {#if shadow.duplicate_results > 0}
      <p class="line">
        {m.eff_shadow_duplicates({
          n: formatNumber(shadow.duplicate_results),
          bytes: formatBytes(shadow.duplicate_bytes),
        })}
      </p>
    {/if}

    {#if shadow.by_class.length > 0}
      <h4>{m.eff_shadow_by_class()}</h4>
      <div class="table-wrap">
        <table>
          <thead>
            <tr>
              <th scope="col">{m.eff_shadow_col_class()}</th>
              <th scope="col">{m.eff_shadow_col_results()}</th>
              <th scope="col">{m.eff_shadow_col_bytes()}</th>
              <th scope="col">{m.eff_shadow_col_remove()}</th>
              <th scope="col">{m.eff_shadow_col_mix()}</th>
              <th scope="col">{m.eff_shadow_col_removable()}</th>
            </tr>
          </thead>
          <tbody>
            {#each shadow.by_class as c (c.class)}
              <tr>
                <td class="group">{toolClassLabel(c.class)}</td>
                <td class="mono">{formatNumber(c.results)}</td>
                <td class="mono">{formatBytes(c.bytes_before)}</td>
                <td class="mono">{formatBytes(c.bytes_would_remove)}</td>
                <td class="mono">{shareLabel(c.share_of_bytes)}</td>
                <td class="mono">{shareLabel(c.removable_share)}</td>
              </tr>
            {/each}
          </tbody>
        </table>
      </div>
      {#if shadow.classes_omitted > 0}
        <p class="line subtle">{m.eff_groups_more({ n: formatNumber(shadow.classes_omitted) })}</p>
      {/if}
      <p class="line subtle">{m.eff_shadow_guide()}</p>
    {/if}
    {#if shadow.unclassified_requests > 0}
      <p class="line subtle">{m.eff_shadow_unclassified({ n: formatNumber(shadow.unclassified_requests) })}</p>
    {/if}
  {/if}
  <p class="line subtle">{m.eff_shadow_note()}</p>
</ResultCard>

<style>
  th { background: var(--bg-inset); }
  .group { color: var(--text-1); font-weight: var(--weight-medium); }
</style>
