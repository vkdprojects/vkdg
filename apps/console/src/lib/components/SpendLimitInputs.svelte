<script lang="ts">
  import { TextField } from '@codeatlasdev/ui';
  import type { SpendLimitState, SpendPeriod, SpendTotal } from '$lib/api.js';
  import { m } from '$lib/paraglide/messages.js';
  import { formatDate, formatRelativeTime, formatUsd } from '$lib/format.js';
  import { periodHints, periodNames, problemText } from '$lib/spend-labels.js';
  import { PERIODS, byPeriod, capShare, capState, draftProblems, resetsIn, toMicrodollars } from '$lib/spend-limits.js';
  import type { Draft } from '$lib/spend-limits.js';
  import Badge from './Badge.svelte';
  import Meter from './Meter.svelte';

  /**
   * One row per spend period: a switch and an amount in dollars, with, for a limit
   * the gateway already holds, how much of it is spent. Used on the account card
   * (live, saved by the editor around it) and when an API key is added (a draft
   * only). The rules a row is checked against are the gateway's.
   */
  interface Props {
    draft: Draft;
    /** The limits as the gateway holds them: progress is shown under their rows. */
    states?: SpendLimitState[];
    /** The running total counter, shown on the total row while it has no limit. */
    total?: SpendTotal;
    /** A Save was tried: show the problem of every row, not only of typed ones. */
    attempted?: boolean;
    disabled?: boolean;
    /** Makes the input ids unique when several forms are on one page. */
    idPrefix: string;
  }

  let { draft = $bindable(), states = [], total, attempted = false, disabled = false, idPrefix }: Props = $props();

  const saved = $derived(byPeriod(states));
  const problems = $derived(draftProblems(draft));

  const usd = (value: number) => formatUsd(toMicrodollars(value));

  /** A problem shows once the amount is typed, or after a Save was tried. */
  function shownProblem(period: SpendPeriod): string | undefined {
    const problem = problems[period];
    if (!problem) return undefined;
    return attempted || draft[period].usd.trim() !== '' ? problemText[problem]() : undefined;
  }

  /** When a closed limit frees, or that it does not by itself (a total). */
  function freesText(state: SpendLimitState): string {
    const reset = resetsIn(state.resets_in_secs);
    return reset ? m.spend_frees({ when: formatRelativeTime(reset.value, reset.unit) }) : m.spend_never_frees();
  }
</script>

<ul class="rows">
  {#each PERIODS as period (period)}
    {@const state = saved[period]}
    {@const level = state ? capState(state) : 'ok'}
    <li class="row" data-on={draft[period].on} data-state={level}>
      <div class="row-head">
        <label class="switch">
          <input type="checkbox" bind:checked={draft[period].on} {disabled} />
          <span>{periodNames[period]()}</span>
        </label>
        <span class="hint">{periodHints[period]()}</span>
      </div>

      {#if draft[period].on}
        <TextField
          id={`${idPrefix}-${period}`}
          label={m.spend_amount_label()}
          bind:value={draft[period].usd}
          placeholder={m.spend_amount_placeholder()}
          {disabled}
          error={shownProblem(period)}
        />
      {/if}

      {#if state}
        <div class="progress">
          <Meter
            bare
            value={level === 'capped' ? 1 : capShare(state)}
            limit={1}
            tone={level === 'capped' ? 'danger' : 'accent'}
            ariaLabel={m.spend_meter_label({
              period: periodNames[period](),
              spent: usd(state.spent_usd),
              limit: usd(state.limit_usd),
            })}
          />
          <div class="progress-text">
            <span class="mono">{m.spend_progress({ spent: usd(state.spent_usd), limit: usd(state.limit_usd) })}</span>
            <span class="muted">{m.spend_remaining({ remaining: usd(state.remaining_usd) })}</span>
            {#if level === 'capped'}<Badge status="error" label={m.spend_capped()} />{/if}
          </div>
          {#if level === 'capped'}<span class="frees">{freesText(state)}</span>{/if}
          {#if period === 'total' && state.since_ms != null}
            <span class="muted">{m.spend_since({ date: formatDate(state.since_ms) })}</span>
          {/if}
        </div>
      {:else if period === 'total' && total}
        <p class="muted">{m.spend_total_counting({ spent: usd(total.spent_usd), date: formatDate(total.since_ms) })}</p>
      {/if}
    </li>
  {/each}
</ul>

<style>
  .rows { list-style: none; margin: 0; padding: 0; display: flex; flex-direction: column; gap: var(--space-3); }
  .row {
    display: flex; flex-direction: column; gap: var(--space-2); min-width: 0;
    padding: var(--space-3);
    border: var(--border-w) solid var(--border); border-radius: var(--radius);
    background: var(--bg-surface);
  }
  .row[data-on='true'] { border-color: var(--border-strong); }
  .row[data-state='capped'] { border-color: color-mix(in oklch, var(--danger) 45%, transparent); }
  .row-head { display: flex; flex-wrap: wrap; align-items: baseline; gap: var(--space-1) var(--space-3); }
  .switch {
    display: inline-flex; align-items: center; gap: var(--space-2);
    color: var(--text-1); font-size: var(--text-sm); font-weight: var(--weight-semibold); cursor: pointer;
  }
  .hint { color: var(--text-3); font-size: var(--text-xs); }
  .progress { display: flex; flex-direction: column; gap: var(--space-1); min-width: 0; }
  .progress-text { display: flex; flex-wrap: wrap; align-items: center; gap: var(--space-1) var(--space-3); color: var(--text-1); font-size: var(--text-xs); }
  .muted { margin: 0; color: var(--text-3); font-size: var(--text-xs); }
  .frees { color: var(--danger); font-size: var(--text-xs); }
</style>
