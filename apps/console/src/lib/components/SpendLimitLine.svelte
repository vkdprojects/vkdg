<script lang="ts">
  import type { SpendLimitState } from '$lib/api.js';
  import { m } from '$lib/paraglide/messages.js';
  import { formatRelativeTime, formatUsd } from '$lib/format.js';
  import { periodNames, periodShort } from '$lib/spend-labels.js';
  import { capShare, capState, resetsIn, tightest, toMicrodollars } from '$lib/spend-limits.js';
  import Badge from './Badge.svelte';
  import Meter from './Meter.svelte';

  /**
   * A connection's spend limits as one compact line: the limit it is closest to
   * (or the one that has closed it), a meter, and when it takes requests again.
   * The figures are the gateway's own list-price count (a model with no price
   * counts as zero), which the tooltip says; none of it is provider billing.
   */
  interface Props {
    limits: SpendLimitState[];
  }

  let { limits }: Props = $props();

  const lead = $derived(tightest(limits));
  const level = $derived(lead ? capState(lead) : 'ok');
  const spent = $derived(lead ? formatUsd(toMicrodollars(lead.spent_usd)) : '');
  const limit = $derived(lead ? formatUsd(toMicrodollars(lead.limit_usd)) : '');
  const reset = $derived(lead && level === 'capped' ? resetsIn(lead.resets_in_secs) : null);
  const when = $derived(reset ? formatRelativeTime(reset.value, reset.unit) : null);
  const others = $derived(Math.max(0, limits.length - 1));
</script>

{#if lead}
  <div class="cap" data-state={level} title={m.spend_note()}>
    <div class="cap-line">
      <span class="cap-text mono">{m.spend_compact({ spent, limit, period: periodShort[lead.per]() })}</span>
      {#if level === 'capped'}<Badge status="error" label={m.spend_capped()} />{/if}
      {#if others > 0}<span class="cap-more">{m.spend_more({ n: others })}</span>{/if}
    </div>
    <Meter
      bare
      value={level === 'capped' ? 1 : capShare(lead)}
      limit={1}
      tone={level === 'capped' ? 'danger' : 'accent'}
      ariaLabel={m.spend_meter_label({ period: periodNames[lead.per](), spent, limit })}
    />
    {#if level === 'capped'}
      <span class="cap-reset">{when ? m.spend_frees({ when }) : m.spend_never_frees_short()}</span>
    {/if}
  </div>
{/if}

<style>
  .cap { display: flex; flex-direction: column; gap: var(--space-1); min-width: 0; }
  .cap-line { display: flex; align-items: center; flex-wrap: wrap; gap: var(--space-1) var(--space-2); min-width: 0; font-size: var(--text-xs); }
  .cap-text { color: var(--text-2); overflow-wrap: anywhere; }
  .cap[data-state='near'] .cap-text { color: var(--warning); }
  .cap[data-state='capped'] .cap-text { color: var(--danger); }
  .cap-more { color: var(--text-3); }
  .cap-reset { color: var(--text-3); font-size: var(--text-2xs); }
</style>
