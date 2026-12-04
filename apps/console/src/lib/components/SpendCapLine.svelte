<script lang="ts">
  import type { SpendCap as Cap } from '$lib/api.js';
  import { m } from '$lib/paraglide/messages.js';
  import { formatRelativeTime, formatUsd } from '$lib/format.js';
  import { capShare, capState, resetsIn, toMicrodollars } from '$lib/spend-cap.js';
  import Badge from './Badge.svelte';
  import Meter from './Meter.svelte';

  /**
   * A connection's spend cap as one compact line: the spend counted against the
   * limit, a meter, and when a capped connection takes requests again. The
   * figures are the gateway's own list-price count (a model with no price counts
   * as zero), which the tooltip says; none of it is provider billing.
   */
  interface Props {
    cap: Cap;
    /** `panel` is the strip under an account card; `compact` sits inside a row or table cell. */
    variant?: 'panel' | 'compact';
  }

  let { cap, variant = 'compact' }: Props = $props();

  const level = $derived(capState(cap));
  const spent = $derived(formatUsd(toMicrodollars(cap.spent_usd)));
  const limit = $derived(formatUsd(toMicrodollars(cap.limit_usd)));
  const reset = $derived(level === 'capped' ? resetsIn(cap.resets_in_secs) : null);
  const when = $derived(reset ? formatRelativeTime(reset.value, reset.unit) : null);
</script>

<div class="cap" data-variant={variant} data-state={level} title={m.spend_note()}>
  <div class="cap-line">
    {#if variant === 'panel'}<span class="cap-title">{m.spend_title()}</span>{/if}
    <span class="cap-text mono">{m.spend_line({ spent, limit, n: cap.window_hours })}</span>
    {#if level === 'capped'}<Badge status="error" label={m.spend_state_capped()} />{/if}
  </div>
  <Meter
    bare
    value={level === 'capped' ? 1 : capShare(cap)}
    limit={1}
    tone={level === 'capped' ? 'danger' : 'accent'}
    ariaLabel={m.spend_meter_label({ spent, limit })}
  />
  {#if when}<span class="cap-reset">{m.spend_resets({ when })}</span>{/if}
</div>

<style>
  .cap { display: flex; flex-direction: column; gap: var(--space-1); min-width: 0; }
  .cap[data-variant='panel'] { padding: var(--space-3) var(--space-4); background: var(--bg-inset); border-bottom: 1px solid var(--border); }
  .cap-line { display: flex; align-items: center; flex-wrap: wrap; gap: var(--space-1) var(--space-2); min-width: 0; font-size: var(--text-xs); }
  .cap-title { color: var(--text-1); font-size: var(--text-sm); font-weight: var(--weight-semibold); }
  .cap-text { color: var(--text-2); overflow-wrap: anywhere; }
  .cap[data-state='near'] .cap-text { color: var(--warning); }
  .cap[data-state='capped'] .cap-text { color: var(--danger); }
  .cap-reset { color: var(--text-3); font-size: var(--text-2xs); }
</style>
