<script lang="ts">
  import type { EfficiencyRequestBodyStats } from '$lib/api.js';
  import { Stat } from '$lib/components/index.js';
  import { shareLabel } from '$lib/efficiency-labels.js';
  import { formatBytes, formatNumber } from '$lib/format.js';
  import { m } from '$lib/paraglide/messages.js';
  import ResultCard from './ResultCard.svelte';

  interface Props {
    bodies: EfficiencyRequestBodyStats;
  }

  let { bodies }: Props = $props();
</script>

<ResultCard title={m.eff_bodies_title()} source={m.eff_src_gateway()}>
  <Stat label={m.eff_bodies_stat()} value={shareLabel(bodies.encoded_share)} />
  {#if bodies.encoded === 0}
    <p class="line">{m.eff_bodies_none({ n: formatNumber(bodies.requests) })}</p>
  {:else}
    <p class="line">
      {m.eff_bodies_count({ encoded: formatNumber(bodies.encoded), requests: formatNumber(bodies.requests) })}
    </p>
    <p class="line">
      {m.eff_bodies_encodings()}:
      {#each bodies.by_encoding as e (e.label)}
        <span class="mono reason">{e.label} ({formatNumber(e.requests)})</span>
      {/each}
    </p>
    {#if bodies.measured > 0}
      <p class="line">
        {m.eff_bodies_bytes({
          wire: formatBytes(bodies.wire_bytes),
          decoded: formatBytes(bodies.decoded_bytes),
          ratio: shareLabel(bodies.wire_ratio),
        })}
      </p>
    {/if}
    {#if bodies.measured < bodies.encoded}
      <p class="line subtle">{m.eff_bodies_unmeasured({ n: formatNumber(bodies.encoded - bodies.measured) })}</p>
    {/if}
  {/if}
  <p class="line subtle">{m.eff_bodies_note()}</p>
  <p class="line subtle">{m.eff_bodies_older()}</p>
</ResultCard>
