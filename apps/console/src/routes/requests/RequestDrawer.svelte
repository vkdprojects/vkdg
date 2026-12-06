<script lang="ts">
  import { Spinner } from '@codeatlasdev/ui';
  import type { RequestSummary } from '$lib/api.js';
  import { Badge } from '$lib/components/index.js';
  import {
    cacheOutcomeLabel,
    cacheReasonLabel,
    dedupOutcomeLabel,
    deliveryLabel,
    estimateMethodLabel,
    gapLabel,
    priceNoteLabel,
    priceRateLabel,
    priceVerdictLabel,
    summaryStatusLabel,
    warmupOutcomeLabel,
  } from '$lib/efficiency-labels.js';
  import { provenance } from '$lib/efficiency.js';
  import { formatBytes, formatDateTime, formatNumber, formatUsdRate } from '$lib/format.js';
  import { requestAudit } from '$lib/request-audit.js';
  import { formatDuration, requestStatusLabel } from '$lib/status.js';
  import { m } from '$lib/paraglide/messages.js';
  import { Dialog } from 'bits-ui';
  import { XIcon } from 'lucide-svelte';
  import { fmtChange, fmtCost, fmtEstimateError, fmtTokenCount, fmtTokens } from './request-format.js';
  import RequestTimeline from './RequestTimeline.svelte';
  import StopBadge from './StopBadge.svelte';

  interface Props {
    open: boolean;
    loading: boolean;
    error: string;
    detail: RequestSummary | null;
  }

  let { open = $bindable(), loading, error, detail }: Props = $props();

  const prov = $derived(detail ? provenance(detail) : null);
  const audit = $derived(detail ? requestAudit(detail) : null);
  /** A count the gateway may not have reported: unknown stays distinct from zero. */
  const reported = (n: number | null) => (n == null ? m.request_metric_unavailable() : formatNumber(n));
</script>

<Dialog.Root bind:open>
  <Dialog.Portal>
    <Dialog.Overlay class="drawer-overlay" />
    <Dialog.Content class="drawer-content" aria-describedby={undefined}>
      <div class="drawer-header">
        <Dialog.Title class="drawer-title">{m.request_detail_title()}</Dialog.Title>
        <Dialog.Close class="drawer-close" aria-label={m.common_close()}>
          <XIcon size={18} aria-hidden="true" />
        </Dialog.Close>
      </div>

      <div class="drawer-body" aria-live="polite">
        {#if loading}
          <div class="loading"><Spinner size="var(--icon-sm)" /> {m.common_loading()}</div>
        {:else if error}
          <p class="error-msg" role="alert">{error}</p>
        {:else if detail}
          {@const d = detail}
          <dl class="info-grid">
            <dt>{m.request_id_label()}</dt><dd class="mono">{d.request_id}</dd>
            <dt>{m.request_model()}</dt><dd>{d.model}</dd>
            <dt>{m.request_api_type()}</dt><dd class="mono">{d.api_type}</dd>
            <dt>{m.request_status()}</dt><dd><Badge status={d.status} label={requestStatusLabel(d.status)} /></dd>
            <dt>{m.request_connection()}</dt><dd class="mono">{d.connection_id ?? m.common_none()}</dd>
            <dt>{m.request_started()}</dt><dd class="mono">{formatDateTime(d.started_at_ms)}</dd>
            <dt>{m.request_duration()}</dt><dd class="mono">{formatDuration(d.duration_ms)}</dd>
            <dt>{m.request_tokens()}</dt><dd class="mono">{fmtTokens(d)}</dd>
            <dt>{m.request_cost()}</dt><dd class="mono">{fmtCost(d.cost_microdollars)}</dd>
          </dl>

          {#if d.stop_reason || d.error_message || d.thinking_requested != null || d.message_count != null || d.cache_read_tokens != null || d.cache_write_tokens != null || d.context_usage_pct != null}
            <h3 class="drawer-subtitle">{m.request_metadata()}</h3>
            <dl class="info-grid">
              {#if d.stop_reason}
                <dt>{m.request_stop_reason()}</dt>
                <dd><StopBadge reason={d.stop_reason} /></dd>
              {/if}
              {#if d.error_message}
                <dt>{m.request_error_message()}</dt>
                <dd class="mono error-text">{d.error_message}</dd>
              {/if}
              {#if d.thinking_requested != null}
                <dt>{m.request_thinking()}</dt>
                <dd>{d.thinking_requested ? 'yes' : 'no'}</dd>
              {/if}
              {#if d.message_count != null}
                <dt>{m.request_message_count()}</dt>
                <dd>{d.message_count}</dd>
              {/if}
              {#if d.cache_read_tokens != null}
                <dt>{m.request_cache_read()}</dt>
                <dd class="mono">{#if d.cache_read_tokens > 0}<span class="cache-badge">{d.cache_read_tokens.toLocaleString()}</span>{:else}–{/if}</dd>
              {/if}
              {#if d.cache_write_tokens != null}
                <dt>{m.request_cache_write()}</dt>
                <dd class="mono">{d.cache_write_tokens.toLocaleString()}</dd>
              {/if}
              {#if d.context_usage_pct != null}
                {@const pct = d.context_usage_pct}
                <dt>Context usage</dt>
                <dd class="mono">
                  <span class="ctx-bar" title="{pct.toFixed(1)}% of context window">
                    <span class="ctx-bar__fill" style="width: {Math.min(pct, 100).toFixed(1)}%"></span>
                  </span>
                  {pct.toFixed(1)}%
                </dd>
              {/if}
            </dl>
          {/if}

          <h3 class="drawer-subtitle">{m.eff_prov_title()}</h3>
          {#if prov}
            <dl class="info-grid">
              <dt>{m.eff_prov_source()}</dt><dd>{deliveryLabel(prov.delivery)}</dd>
              {#if prov.cache}
                <dt>{m.eff_prov_cache()}</dt><dd>{cacheOutcomeLabel(prov.cache.outcome)}</dd>
                {#if prov.cache.bypassReason}
                  <dt>{m.eff_prov_bypass_reason()}</dt><dd class="mono">{prov.cache.bypassReason}</dd>
                {/if}
              {/if}
              {#if prov.dedup}
                <dt>{m.eff_prov_dedup()}</dt><dd>{dedupOutcomeLabel(prov.dedup.outcome)}</dd>
                {#if prov.dedup.waitMs != null}
                  <dt>{m.eff_prov_wait()}</dt><dd class="mono">{formatDuration(prov.dedup.waitMs)}</dd>
                {/if}
              {/if}
              {#if prov.warmup}
                <dt>{m.eff_prov_warmup()}</dt><dd>{warmupOutcomeLabel(prov.warmup.outcome)}</dd>
                {#if prov.warmup.waitMs != null && prov.warmup.outcome !== 'leader'}
                  <dt>{m.eff_prov_wait()}</dt><dd class="mono">{formatDuration(prov.warmup.waitMs)}</dd>
                {/if}
              {/if}
              {#if prov.compression}
                {@const c = prov.compression.outcome}
                {@const applied = prov.compression.applied}
                <dt>{applied ? m.eff_prov_compression() : m.eff_prov_shadow()}</dt>
                <dd class="stacked">
                  {#if !applied}<Badge status="pending" label={m.eff_shadow_badge()} />{/if}
                  <span>{applied ? `${c.strategy} · ${c.lossless ? m.eff_prov_lossless() : m.eff_prov_lossy()}` : c.strategy}</span>
                  {#if applied}
                    <span class="mono">{m.eff_prov_comp_bytes({ before: formatNumber(c.input_bytes_before), after: formatNumber(c.input_bytes_after) })}</span>
                    <span class="mono">{m.eff_prov_comp_tokens({ before: formatNumber(c.estimated_tokens_before), after: formatNumber(c.estimated_tokens_after) })}</span>
                    <span class="mono">{m.eff_prov_comp_messages({ before: formatNumber(c.messages_before), after: formatNumber(c.messages_after) })}</span>
                  {:else}
                    <span class="mono">{m.eff_prov_shadow_bytes({ before: formatNumber(c.input_bytes_before), after: formatNumber(c.input_bytes_after) })}</span>
                    <span class="mono">{m.eff_prov_shadow_tokens({ before: formatNumber(c.estimated_tokens_before), after: formatNumber(c.estimated_tokens_after) })}</span>
                  {/if}
                  {#if prov.compression.duplicateResults > 0}
                    <span class="mono">{m.eff_prov_duplicates({ n: formatNumber(prov.compression.duplicateResults), bytes: formatNumber(prov.compression.duplicateBytes) })}</span>
                  {/if}
                </dd>
              {/if}
              {#if prov.summary}
                {@const s = prov.summary.outcome}
                <dt>{m.eff_prov_summary()}</dt>
                <dd class="stacked">
                  <span>{summaryStatusLabel(s.status)}</span>
                  {#if prov.summary.spent}
                    <span class="mono">{m.eff_summary_tokens({ input: reported(s.input_tokens), output: reported(s.output_tokens), cached: reported(s.cache_read_tokens) })}</span>
                    <span class="mono">{m.eff_prov_summary_cost()}: {fmtCost(s.cost_microdollars)}</span>
                  {/if}
                </dd>
                <dt>{m.eff_prov_summary_model()}</dt><dd class="mono">{s.model}</dd>
                {#if prov.summary.spent}
                  <dt>{m.eff_prov_summary_latency()}</dt><dd class="mono">{formatDuration(s.latency_ms)}</dd>
                {/if}
              {/if}
              {#if prov.requestBody}
                {@const body = prov.requestBody}
                <dt>{m.eff_prov_body()}</dt>
                <dd class="stacked">
                  <span class="mono">{body.encoding}</span>
                  {#if body.wireBytes != null && body.decodedBytes != null}
                    <span class="mono">{m.eff_prov_body_sizes({ wire: formatBytes(body.wireBytes), decoded: formatBytes(body.decodedBytes) })}</span>
                  {/if}
                </dd>
              {/if}
              {#if prov.ttfbMs != null}
                <dt>{m.eff_ttfb()}</dt><dd class="mono">{formatDuration(prov.ttfbMs)}</dd>
              {/if}
              {#if prov.ttftMs != null}
                <dt>{m.eff_ttft()}</dt><dd class="mono">{formatDuration(prov.ttftMs)}</dd>
              {/if}
              {#if prov.sessionRef}
                <dt>{m.eff_prov_session()}</dt><dd class="mono">{prov.sessionRef}</dd>
              {/if}
              {#if prov.requestedModel}
                <dt>{m.eff_prov_requested()}</dt><dd class="mono">{prov.requestedModel}</dd>
              {/if}
              {#if prov.upstreamModel}
                <dt>{m.eff_prov_upstream_model()}</dt><dd class="mono">{prov.upstreamModel}</dd>
              {/if}
            </dl>
            {#if prov.replayed}<p class="hint">{m.eff_prov_replayed()}</p>{/if}
            {#if prov.ttfbMs != null || prov.ttftMs != null}<p class="hint">{m.eff_timing_note()}</p>{/if}
          {:else}
            <p class="hint">{m.eff_prov_none()}</p>
          {/if}

          {#if audit?.estimate}
            {@const e = audit.estimate}
            <h3 class="drawer-subtitle">{m.eff_est_title()}</h3>
            <dl class="info-grid">
              <dt>{m.eff_est_raw()}</dt><dd class="mono">{fmtTokenCount(e.rawTokens)}</dd>
              <dt>{m.eff_est_predicted()}</dt><dd class="mono">{fmtTokenCount(e.predictedTokens)}</dd>
              <dt>{m.eff_est_method()}</dt><dd>{estimateMethodLabel(e.method)}</dd>
              <dt>{m.eff_est_samples()}</dt><dd class="mono">{formatNumber(e.priorSamples)}</dd>
              <dt>{m.eff_est_reported()}</dt>
              <dd class="mono">{e.reportedTokens === null ? m.request_metric_unavailable() : fmtTokenCount(e.reportedTokens)}</dd>
              {#if e.predictedError}
                <dt>{m.eff_est_error()}</dt><dd class="mono">{fmtEstimateError(e.predictedError)}</dd>
              {/if}
              {#if e.rawError}
                <dt>{m.eff_est_error_raw()}</dt><dd class="mono">{fmtEstimateError(e.rawError)}</dd>
              {/if}
            </dl>
            <p class="hint">{m.eff_est_note()}</p>
          {/if}

          {#if audit?.cache}
            {@const c = audit.cache}
            <h3 class="drawer-subtitle">{m.eff_cd_title()}</h3>
            <dl class="info-grid">
              <dt>{m.eff_cd_reason()}</dt><dd>{cacheReasonLabel(c.reason)}</dd>
              <dt>{m.eff_cd_large()}</dt>
              <dd>{#if c.largeWrite}<Badge status="degraded" label={m.common_yes()} />{:else}{m.common_no()}{/if}</dd>
              <dt>{m.eff_cd_gap()}</dt><dd class="mono">{gapLabel(c.previousGapMs)}</dd>
              <dt>{m.eff_cd_connection()}</dt>
              <dd>
                {#if c.connectionChanged === null}
                  {m.common_none()}
                {:else if c.connectionChanged}
                  {m.eff_cd_connection_changed()}
                {:else}
                  {m.eff_cd_connection_same()}
                {/if}
              </dd>
              <dt>{m.eff_cd_messages()}</dt><dd class="mono">{fmtChange(c.messageCountDelta)}</dd>
              <dt>{m.eff_cd_input_delta()}</dt><dd class="mono">{fmtChange(c.inputTokensDelta)}</dd>
              <dt>{m.eff_cd_writes()}</dt>
              <dd class="stacked">
                <span class="mono">{m.eff_cd_write_5m({ n: reported(c.writes.fiveMinutes) })}</span>
                <span class="mono">{m.eff_cd_write_1h({ n: reported(c.writes.oneHour) })}</span>
                <span class="mono">{m.eff_cd_write_unspecified({ n: reported(c.writes.unspecified) })}</span>
              </dd>
            </dl>
            <p class="hint">{m.eff_cd_note()}</p>
            {#if c.writes.unspecified}<p class="hint">{m.eff_cd_unspecified_note()}</p>{/if}
          {/if}

          {#if audit?.price}
            {@const p = audit.price}
            <h3 class="drawer-subtitle">{m.eff_price_title()}</h3>
            <dl class="info-grid">
              {#if p.kind === 'snapshot'}
                <dt>{m.eff_price_pattern()}</dt><dd class="mono">{p.pattern}</dd>
                <dt>{m.eff_price_revision()}</dt><dd class="mono">{p.revision}</dd>
                {#each p.rates as rate (rate.id)}
                  <dt>{priceRateLabel(rate.id)}</dt>
                  <dd class="mono">{m.eff_price_per_mtok({ amount: formatUsdRate(rate.usdPerMtok) })}</dd>
                {/each}
              {:else}
                <dt>{m.eff_price_row()}</dt><dd>{priceVerdictLabel(p.kind)}</dd>
              {/if}
            </dl>
            <p class="hint">{priceNoteLabel(p.kind)}</p>
          {/if}

          {#if d.state_transitions && d.state_transitions.length > 0}
            <h3 class="drawer-subtitle">Pipeline timeline</h3>
            <RequestTimeline transitions={d.state_transitions} />
          {/if}

          <h3 class="drawer-subtitle">{m.request_decision()}</h3>
          {#if d.decision}
            <dl class="info-grid">
              <dt>{m.request_route()}</dt><dd class="mono">{d.decision.route_id ?? m.common_none()}</dd>
              <dt>{m.request_attempts()}</dt><dd>{d.decision.attempt_count}</dd>
            </dl>
            <h4 class="drawer-subtitle small">{m.request_excluded()}</h4>
            {#if d.decision.candidates_excluded.length === 0}
              <p class="hint">{m.request_excluded_none()}</p>
            {:else}
              <div class="table-wrap drawer-table">
                <table>
                  <thead>
                    <tr>
                      <th scope="col">{m.request_connection()}</th>
                      <th scope="col">{m.request_reason()}</th>
                    </tr>
                  </thead>
                  <tbody>
                    {#each d.decision.candidates_excluded as ex (ex.id)}
                      <tr><td class="mono">{ex.id}</td><td>{ex.reason}</td></tr>
                    {/each}
                  </tbody>
                </table>
              </div>
            {/if}
          {:else}
            <p class="hint">{m.request_no_decision()}</p>
          {/if}
        {/if}
      </div>
    </Dialog.Content>
  </Dialog.Portal>
</Dialog.Root>

<style>
  /* Rendered through a portal, so everything here is scoped to this component's own markup. */
  .loading {
    display: flex;
    align-items: center;
    gap: var(--space-2);
    color: var(--text-3);
    font-size: var(--text-sm);
    padding: var(--space-3) 0;
  }

  .drawer-subtitle {
    font-size: var(--text-sm);
    font-weight: var(--weight-semibold);
    color: var(--text-1);
    margin: var(--space-6) 0 var(--space-3);
  }

  .drawer-subtitle.small {
    font-size: var(--text-xs);
    color: var(--text-2);
    margin-top: var(--space-4);
  }

  .info-grid {
    display: grid;
    grid-template-columns: minmax(calc(var(--space-7) * 2), max-content) minmax(0, 1fr);
    gap: 0;
    font-size: var(--text-sm);
    margin: 0;
    background: var(--bg-inset);
    border: var(--border-w) solid var(--border);
    border-radius: var(--radius);
    overflow: hidden;
  }

  .info-grid dt,
  .info-grid dd {
    padding: var(--space-2) var(--space-3);
    border-bottom: var(--border-w) solid var(--border);
    display: flex;
    align-items: center;
    flex-wrap: wrap;
  }

  .info-grid dt:nth-last-of-type(1),
  .info-grid dd:nth-last-of-type(1) { border-bottom: 0; }

  dt {
    color: var(--text-3);
    font-weight: var(--weight-medium);
  }

  dd {
    margin: 0;
    color: var(--text-1);
    overflow-wrap: anywhere;
  }

  @media (max-width: 420px) {
    .info-grid { grid-template-columns: minmax(0, 1fr); }
    .info-grid dt { padding-bottom: 0; border-bottom: 0; font-size: var(--text-xs); }
    .info-grid dd { padding-top: var(--space-0); }
  }

  .hint {
    font-size: var(--text-sm);
    color: var(--text-3);
  }

  .drawer-table {
    border: var(--border-w) solid var(--border);
    border-radius: var(--radius);
  }

  .drawer-table table { min-width: 0; }

  .cache-badge {
    display: inline-block;
    font-size: var(--text-2xs);
    font-weight: var(--weight-medium);
    padding: var(--space-0) var(--space-2);
    border-radius: var(--radius-full);
    white-space: nowrap;
    background: var(--success-subtle);
    border: var(--border-w) solid color-mix(in oklch, var(--success) 28%, transparent);
    color: var(--success);
  }

  .ctx-bar {
    display: inline-block;
    vertical-align: middle;
    width: calc(var(--space-8) * 1.5);
    height: var(--meter-h);
    background: var(--border);
    border-radius: var(--radius-full);
    overflow: hidden;
    margin-right: var(--space-2);
  }

  .ctx-bar__fill {
    display: block;
    height: 100%;
    background: var(--accent);
    border-radius: var(--radius-full);
    transition: width var(--dur-3) var(--ease-out);
  }

  .error-text {
    color: var(--danger);
    font-size: var(--text-xs);
    word-break: break-all;
  }

  .stacked {
    flex-direction: column;
    align-items: flex-start;
    gap: var(--space-1);
  }
</style>
