<script lang="ts">
  import type { Account, LocalUsagePeriod } from '$lib/api.js';
  import { m } from '$lib/paraglide/messages.js';
  import { formatCompact, formatDate, formatNumber, formatUsd } from '$lib/format.js';
  import { costState, headline, isEmpty } from '$lib/local-usage.js';

  /**
   * What this gateway counted for an API-key account: requests, tokens and a
   * list-price cost estimate, with where the numbers come from. A price that is
   * not known is shown as unknown, never as $0, and none of this is provider
   * billing or a balance. Rendered inside AccountCredits so the overview,
   * accounts and provider pages agree.
   */
  interface Props {
    account: Account;
    /** `compact` is the dense table cell; `panel` is the full card strip. */
    variant?: 'panel' | 'compact';
  }

  let { account, variant = 'panel' }: Props = $props();

  const usage = $derived(account.local_usage);
  const lead = $derived(usage ? headline(usage) : null);
  const sinceMs = $derived(usage?.since_ms ?? null);
  const sinceDate = $derived(sinceMs != null ? formatDate(sinceMs) : null);
  // When the provider reported its own credits, the card already shows them.
  const limitsUnread = $derived(account.credits_source !== 'reported');
  const periods = $derived(
    usage
      ? [
          { key: 'month', label: m.local_usage_this_month(), period: usage.month },
          {
            key: 'all_time',
            label: sinceDate ? m.local_usage_all_time_since({ date: sinceDate }) : m.local_usage_all_time(),
            period: usage.all_time,
          },
        ]
      : [],
  );

  function requestsText(p: LocalUsagePeriod): string {
    const { completed, failed, cancelled } = p.requests;
    return [
      m.local_usage_completed({ n: formatNumber(completed) }),
      m.local_usage_failed({ n: formatNumber(failed) }),
      ...(cancelled > 0 ? [m.local_usage_cancelled({ n: formatNumber(cancelled) })] : []),
    ].join(' · ');
  }

  function tokensText(p: LocalUsagePeriod): string {
    return [
      m.local_usage_tokens_in({ n: formatNumber(p.tokens.input) }),
      m.local_usage_tokens_out({ n: formatNumber(p.tokens.output) }),
    ].join(' · ');
  }

  function cachedText(p: LocalUsagePeriod): string | null {
    const { cache_read: read, cache_write: write } = p.tokens;
    return read + write > 0
      ? m.local_usage_tokens_cached({ read: formatNumber(read), write: formatNumber(write) })
      : null;
  }
</script>

{#snippet cost(p: LocalUsagePeriod)}
  {@const known = costState(p)}
  {#if known === 'none'}
    <span class="muted">—</span>
  {:else if known === 'unknown'}
    <span class="warn">{m.local_usage_cost_unknown()}</span>
  {:else}
    <span class="amount mono">{m.local_usage_cost_estimate({ amount: formatUsd(p.cost.estimated_microdollars ?? 0) })}</span>
    {#if known === 'partial'}
      <span class="warn">{m.local_usage_cost_partial({ n: formatNumber(p.cost.unpriced_requests) })}</span>
    {/if}
  {/if}
{/snippet}

{#if usage}
  {#if variant === 'compact'}
    <div class="local" data-variant="compact" title={m.local_usage_compact_title({ date: sinceDate ?? '—' })}>
      {#if lead}
        <span class="scope">{lead.scope === 'month' ? m.local_usage_this_month() : m.local_usage_all_time()}</span>
        <span class="tokens mono">
          {m.local_usage_tokens_in({ n: formatCompact(lead.period.tokens.input) })} · {m.local_usage_tokens_out({ n: formatCompact(lead.period.tokens.output) })}{#if lead.period.tokens.cache_read > 0} · {m.local_usage_tokens_cached_short({ n: formatCompact(lead.period.tokens.cache_read) })}{/if}
        </span>
        <span class="cost">{@render cost(lead.period)}</span>
      {:else}
        <span class="muted">{m.local_usage_none()}</span>
      {/if}
    </div>
  {:else}
    <section class="local" data-variant="panel" aria-label={m.local_usage_title()}>
      <div class="local-head">
        <span>{m.local_usage_title()}</span>
        <span class="source">{m.local_usage_source()}</span>
      </div>
      {#if lead}
        <div class="periods">
          {#each periods as p (p.key)}
            {@const cached = cachedText(p.period)}
            <div class="period">
              <h4>{p.label}</h4>
              {#if isEmpty(p.period)}
                <span class="muted">{m.local_usage_none_period()}</span>
              {:else}
                <dl>
                  <dt>{m.local_usage_requests()}</dt>
                  <dd>{requestsText(p.period)}</dd>
                  <dt>{m.local_usage_tokens()}</dt>
                  <dd>{tokensText(p.period)}{#if cached}<span class="sub">{cached}</span>{/if}</dd>
                  <dt>{m.local_usage_cost()}</dt>
                  <dd class="cost">{@render cost(p.period)}</dd>
                </dl>
                {#if p.period.cost.unpriced_models.length > 0}
                  <p class="warn">{m.local_usage_unpriced_models({ models: p.period.cost.unpriced_models.join(', ') })}</p>
                {/if}
              {/if}
            </div>
          {/each}
        </div>
      {:else}
        <p class="muted">{m.local_usage_none()}</p>
      {/if}
      {#if limitsUnread}<p class="note">{m.local_usage_provider_limits()}</p>{/if}
      <p class="note">{m.local_usage_basis()}</p>
    </section>
  {/if}
{/if}

<style>
  .local[data-variant='panel'] { padding: var(--space-3) var(--space-4); background: var(--bg-inset); border-bottom: 1px solid var(--border); display: flex; flex-direction: column; gap: var(--space-3); }
  .local[data-variant='compact'] { display: flex; flex-direction: column; gap: var(--space-0); min-width: 0; }
  .local-head { display: flex; align-items: center; justify-content: space-between; gap: var(--space-2); color: var(--text-1); font-size: var(--text-sm); font-weight: var(--weight-semibold); }
  .source { color: var(--text-3); font-size: var(--text-2xs); font-weight: var(--weight-medium); }
  .periods { display: grid; grid-template-columns: repeat(auto-fit, minmax(min(100%, var(--col-sm)), 1fr)); gap: var(--space-3) var(--space-4); }
  .period { min-width: 0; display: flex; flex-direction: column; gap: var(--space-1); }
  h4 { margin: 0; color: var(--text-2); font-size: var(--text-xs); font-weight: var(--weight-medium); }
  dl { display: grid; grid-template-columns: auto 1fr; gap: var(--space-1) var(--space-3); margin: 0; font-size: var(--text-xs); }
  dt { color: var(--text-3); }
  dd { margin: 0; color: var(--text-1); display: flex; flex-wrap: wrap; gap: var(--space-0) var(--space-2); min-width: 0; }
  .sub { color: var(--text-3); }
  .cost { display: inline-flex; flex-wrap: wrap; align-items: baseline; gap: var(--space-0) var(--space-2); }
  .amount { color: var(--text-1); font-weight: var(--weight-medium); }
  .warn { color: var(--warning); }
  .muted { color: var(--text-3); }
  .scope, .tokens { color: var(--text-3); font-size: var(--text-2xs); }
  p { margin: 0; font-size: var(--text-xs); }
  .note { color: var(--text-3); font-size: var(--text-2xs); }
</style>
