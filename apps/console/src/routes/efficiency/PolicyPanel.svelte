<script lang="ts">
  import { Button, TextField } from '@codeatlasdev/ui';
  import { untrack } from 'svelte';
  import { toast } from 'svelte-sonner';
  import { api, ApiError } from '$lib/api.js';
  import type { EfficiencyView } from '$lib/api.js';
  import { Badge, ConfirmDeleteDialog, Select, SurfaceCard } from '$lib/components/index.js';
  import {
    MAX_PATTERNS,
    compressionMode,
    draftChanged,
    draftIssues,
    draftToConfig,
    enabledFeatures,
    parsePatternList,
    settingsFromConflict,
    toDraft,
  } from '$lib/efficiency.js';
  import type { EfficiencyDraft, FeatureId, FieldIssue } from '$lib/efficiency.js';
  import { formatNumber } from '$lib/format.js';
  import { m } from '$lib/paraglide/messages.js';
  import PatternList from './PatternList.svelte';

  interface Props {
    view: EfficiencyView;
    /** Called with the live settings after a change is accepted, or refused because they moved. */
    onchange: (view: EfficiencyView) => void;
  }

  let { view, onchange }: Props = $props();

  let draft = $state<EfficiencyDraft>(untrack(() => toDraft(view.config)));
  let busy = $state(false);
  let message = $state('');
  let confirmReset = $state(false);

  // Whenever the live policy changes (a save, a reload, a conflict) the form shows it.
  $effect(() => {
    draft = toDraft(view.config);
  });

  const issues = $derived(draftIssues(draft));
  const issueAt = $derived(new Map(issues.map((i) => [i.path, i])));
  const changed = $derived(draftChanged(view.config, draft));
  const locked = $derived(!view.editable || busy);
  const noneOn = $derived(enabledFeatures(view.config).length === 0);

  const patternCount = $derived(parsePatternList(draft.response_cache.unset_temperature_models).length);
  const patternErrors = $derived(
    issues.filter((i) => i.path === 'response_cache.unset_temperature_models').flatMap((i) => issueText(i) ?? []),
  );
  // The list only matters to what replays an answer: the response cache and deduplication.
  const patternsInactive = $derived(patternCount > 0 && !draft.response_cache.enabled && !draft.dedup.enabled);
  const dedupeError = $derived(issueText(issueAt.get('compression.dedupe_results')));
  const dedupeInactive = $derived(draft.compression.dedupe_results && !draft.compression.enabled);

  const features: { id: FeatureId; title: () => string; hint: () => string; fields: string[] }[] = [
    {
      id: 'response_cache',
      title: m.eff_cache_title,
      hint: m.eff_cache_hint,
      fields: [
        'response_cache.ttl_secs',
        'response_cache.max_entries',
        'response_cache.max_body_bytes',
        'response_cache.max_bytes',
      ],
    },
    {
      id: 'dedup',
      title: m.eff_dedup_title,
      hint: m.eff_dedup_hint,
      fields: ['dedup.wait_timeout_ms', 'dedup.max_in_flight', 'dedup.max_response_bytes'],
    },
    {
      id: 'prefix_warmup',
      title: m.eff_warmup_title,
      hint: m.eff_warmup_hint,
      fields: ['prefix_warmup.min_tokens', 'prefix_warmup.max_wait_ms', 'prefix_warmup.max_in_flight'],
    },
    {
      id: 'compression',
      title: m.eff_compression_title,
      hint: m.eff_compression_hint,
      fields: [
        'compression.min_chars',
        'compression.max_state_entries',
        'compression.max_state_bytes',
        'compression.state_ttl_secs',
      ],
    },
    {
      id: 'compaction',
      title: m.eff_compaction_title,
      hint: m.eff_compaction_hint,
      fields: ['compaction.trigger_tokens', 'compaction.target_tokens', 'compaction.keep_recent_turns'],
    },
  ];

  const summaryFields = [
    'compaction.summary.max_tokens',
    'compaction.summary.timeout_ms',
    'compaction.summary.max_input_bytes',
    'compaction.summary.max_concurrent',
  ];

  const labels: Record<string, () => string> = {
    'response_cache.ttl_secs': m.eff_f_cache_ttl,
    'response_cache.max_entries': m.eff_f_cache_entries,
    'response_cache.max_body_bytes': m.eff_f_cache_body,
    'response_cache.max_bytes': m.eff_f_cache_bytes,
    'dedup.wait_timeout_ms': m.eff_f_dedup_wait,
    'dedup.max_in_flight': m.eff_f_dedup_inflight,
    'dedup.max_response_bytes': m.eff_f_dedup_response,
    'prefix_warmup.min_tokens': m.eff_f_warmup_tokens,
    'prefix_warmup.max_wait_ms': m.eff_f_warmup_wait,
    'prefix_warmup.max_in_flight': m.eff_f_warmup_tracked,
    'compression.min_chars': m.eff_f_comp_chars,
    'compression.max_state_entries': m.eff_f_comp_entries,
    'compression.max_state_bytes': m.eff_f_comp_bytes,
    'compression.state_ttl_secs': m.eff_f_comp_ttl,
    'compression.dedupe_min_chars': m.eff_f_dedupe_chars,
    'compaction.trigger_tokens': m.eff_f_compaction_trigger,
    'compaction.target_tokens': m.eff_f_compaction_target,
    'compaction.keep_recent_turns': m.eff_f_compaction_keep,
    'compaction.summary.max_tokens': m.eff_f_summary_tokens,
    'compaction.summary.timeout_ms': m.eff_f_summary_timeout,
    'compaction.summary.max_input_bytes': m.eff_f_summary_input,
    'compaction.summary.max_concurrent': m.eff_f_summary_concurrent,
  };

  const strategies = [
    { value: 'truncate', label: m.eff_strategy_truncate() },
    { value: 'summarize', label: m.eff_strategy_summarize() },
  ];

  function issueText(issue: FieldIssue | undefined): string | undefined {
    switch (issue?.kind) {
      case 'integer':
        return m.eff_err_integer();
      case 'range': {
        const min = formatNumber(issue.min ?? 0);
        return issue.max === undefined
          ? m.eff_err_min({ min })
          : m.eff_err_range({ min, max: formatNumber(issue.max) });
      }
      case 'order':
        return issue.path.startsWith('compaction') ? m.eff_err_target() : m.eff_err_body();
      case 'model':
        return m.eff_err_model();
      case 'too_many':
        return m.eff_err_patterns_count({ max: formatNumber(issue.max ?? MAX_PATTERNS) });
      case 'too_long':
        return m.eff_err_pattern_long({ max: formatNumber(issue.max ?? 0) });
      case 'wildcard':
        return m.eff_err_pattern_wild();
      case 'conflict':
        return m.eff_err_dedupe_compaction();
      default:
        return undefined;
    }
  }

  /** The state badge of a card: what the draft would do, so measuring without compressing is not shown as plain Off. */
  function stateOf(id: FeatureId): { status: string; label: string } {
    if (id === 'compression' && compressionMode(draft.compression) === 'measuring') {
      return { status: 'pending', label: m.eff_measuring() };
    }
    return draft[id].enabled
      ? { status: 'healthy', label: m.eff_on() }
      : { status: 'cancelled', label: m.eff_off() };
  }

  /** Shows why a change did not go through, in the user's language where the cause is known. */
  function explain(e: unknown) {
    if (e instanceof ApiError) {
      if (e.code === 'revision_conflict') {
        const live = settingsFromConflict(e.details);
        if (live) onchange({ ...live, editable: true });
        message = m.eff_conflict();
        return;
      }
      if (e.code === 'efficiency_unavailable') {
        message = m.eff_unavailable();
        return;
      }
      if (e.status === 422) {
        message = m.eff_refused({ message: e.message });
        return;
      }
    }
    message = m.eff_save_failed({ message: (e as Error).message });
  }

  async function apply() {
    if (locked || issues.length > 0) return;
    busy = true;
    message = '';
    try {
      const next = await api.saveEfficiencyConfig(view.revision, draftToConfig(view.config, draft));
      onchange(next);
      toast.success(m.eff_applied({ n: next.revision }));
    } catch (e) {
      explain(e);
    } finally {
      busy = false;
    }
  }

  async function useFileSettings() {
    busy = true;
    message = '';
    try {
      const next = await api.clearEfficiencyOverride(view.revision);
      onchange(next);
      toast.success(m.eff_reset_done({ n: next.revision }));
    } catch (e) {
      explain(e);
    } finally {
      confirmReset = false;
      busy = false;
    }
  }

  function discard() {
    draft = toDraft(view.config);
    message = '';
  }
</script>

{#snippet number(path: string)}
  <TextField
    id={`eff-${path}`}
    label={labels[path]()}
    type="number"
    bind:value={draft.numbers[path]}
    error={issueText(issueAt.get(path))}
    disabled={locked}
  />
{/snippet}

{#snippet flag(key: 'shadow' | 'dedupe_results', label: string)}
  <label class="check-row">
    <input type="checkbox" bind:checked={draft.compression[key]} disabled={locked} />
    <span>{label}</span>
  </label>
{/snippet}

<section class="panel" aria-labelledby="policy-heading">
  <div class="panel-head">
    <div>
      <h2 id="policy-heading">{m.eff_policy_title()}</h2>
      <p class="meta">
        {view.source === 'admin' ? m.eff_source_admin() : m.eff_source_file()} · {m.eff_revision({ n: formatNumber(view.revision) })}
      </p>
    </div>
    {#if changed}<Badge status="pending" label={m.eff_unsaved()} />{/if}
  </div>

  <div class="panel-body body">
    {#if !view.editable}<p class="notice" role="note">{m.eff_readonly()}</p>{/if}
    {#if noneOn}<p class="note">{m.eff_all_off()}</p>{/if}

    <div class="grid-auto features">
      {#each features as f (f.id)}
        {@const badge = stateOf(f.id)}
        <SurfaceCard>
          <header>
            <h3>{f.title()}</h3>
            <Badge status={badge.status} label={badge.label} />
          </header>
          <p class="note">{f.hint()}</p>
          <label class="check-row">
            <input type="checkbox" bind:checked={draft[f.id].enabled} disabled={locked} />
            <span>{m.eff_enabled()}</span>
          </label>
          {#if f.id === 'response_cache'}
            <TextField id="eff-cache-path" label={m.eff_f_cache_path()} bind:value={draft.response_cache.path} disabled={locked} />
          {/if}
          {#if f.id === 'compaction'}
            <Select
              id="eff-strategy"
              label={m.eff_strategy()}
              options={strategies}
              value={draft.compaction.strategy}
              onchange={(v) => (draft.compaction.strategy = v === 'summarize' ? 'summarize' : 'truncate')}
              disabled={locked}
            />
          {/if}
          {#if f.id === 'compression'}
            {@render flag('shadow', m.eff_shadow_label())}
            <p class="note">{draft.compression.enabled && draft.compression.shadow ? m.eff_shadow_ignored() : m.eff_shadow_hint()}</p>
            {@render flag('dedupe_results', m.eff_dedupe_label())}
            <p class="note">{m.eff_dedupe_hint()}</p>
            {#if dedupeError}
              <p class="error-msg" role="alert">{dedupeError}</p>
            {:else if dedupeInactive}
              <p class="note">{m.eff_dedupe_inactive()}</p>
            {/if}
            {@render number('compression.dedupe_min_chars')}
          {/if}
          <div class="fields">
            {#each f.fields as path (path)}{@render number(path)}{/each}
          </div>
          {#if f.id === 'response_cache'}
            <PatternList
              id="eff-unset-temperature-models"
              label={m.eff_f_unset_models()}
              hint={m.eff_unset_hint()}
              bind:value={draft.response_cache.unset_temperature_models}
              count={patternCount}
              max={MAX_PATTERNS}
              errors={patternErrors}
              inactive={patternsInactive ? m.eff_unset_inactive() : undefined}
              disabled={locked}
            />
          {/if}
          {#if f.id === 'compaction'}
            <TextField
              id="eff-summary-model"
              label={m.eff_f_summary_model()}
              bind:value={draft.compaction.model}
              error={issueText(issueAt.get('compaction.summary.model'))}
              disabled={locked}
            />
            <div class="fields">
              {#each summaryFields as path (path)}{@render number(path)}{/each}
            </div>
          {/if}
        </SurfaceCard>
      {/each}
    </div>

    <div class="actions-row">
      <Button disabled={locked || !changed || issues.length > 0} onclick={apply}>{m.eff_apply()}</Button>
      <Button variant="outlined" tone="neutral" disabled={locked || !changed} onclick={discard}>{m.eff_discard()}</Button>
      {#if view.editable && view.source === 'admin'}
        <Button variant="ghost" tone="neutral" disabled={busy} onclick={() => (confirmReset = true)}>{m.eff_use_file()}</Button>
      {/if}
      {#if changed && issues.length > 0}<span class="note">{m.eff_fix_fields()}</span>{/if}
    </div>
    {#if message}<p class="error-msg" role="alert">{message}</p>{/if}
  </div>
</section>

<ConfirmDeleteDialog
  bind:open={confirmReset}
  title={m.eff_use_file_title()}
  description={m.eff_use_file_desc()}
  confirmLabel={m.eff_use_file()}
  {busy}
  onConfirm={useFileSettings}
/>

<style>
  .body { display: grid; gap: var(--space-4); }
  .features { --grid-min: var(--col-lg); align-items: start; }
  header { display: flex; align-items: center; justify-content: space-between; gap: var(--space-2); }
  h3 { margin: 0; font-size: var(--text-sm); font-weight: var(--weight-semibold); color: var(--text-1); }
  .meta { margin: var(--space-1) 0 0; font-size: var(--text-xs); color: var(--text-3); }
  .note { margin: 0; font-size: var(--text-xs); color: var(--text-3); }
  .notice {
    margin: 0; padding: var(--space-3) var(--space-4); font-size: var(--text-sm); color: var(--text-1);
    background: var(--bg-inset); border: var(--border-w) solid var(--border); border-radius: var(--radius);
  }
  .fields { display: grid; gap: var(--space-3); grid-template-columns: repeat(auto-fit, minmax(min(100%, var(--col-sm)), 1fr)); }
  .check-row {
    flex-direction: row; align-items: center; gap: var(--space-2); min-height: var(--control-h);
    font-size: var(--text-base); font-weight: var(--weight-regular); color: var(--text-1); cursor: pointer;
  }
  .check-row input { width: var(--icon); height: var(--icon); flex-shrink: 0; }
</style>
