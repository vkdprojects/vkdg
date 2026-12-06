<script lang="ts">
  import { Button } from '@codeatlasdev/ui';
  import { untrack } from 'svelte';
  import { toast } from 'svelte-sonner';
  import { api } from '$lib/api.js';
  import type { SpendLimitState, SpendTotal } from '$lib/api.js';
  import { m } from '$lib/paraglide/messages.js';
  import { formatDate, formatUsd } from '$lib/format.js';
  import { draftFrom, emptyDraft, isDirty, limitsOf, toMicrodollars } from '$lib/spend-limits.js';
  import type { Draft } from '$lib/spend-limits.js';
  import ConfirmDeleteDialog from './ConfirmDeleteDialog.svelte';
  import SpendLimitInputs from './SpendLimitInputs.svelte';

  /**
   * The spend limits of an API-key account, as the gateway holds them, editable:
   * a row per period with a switch, an amount and live progress, Save and Discard,
   * Reset total counter and Remove all, each applied at once with no restart. The
   * figures are the gateway's own list-price count, not the provider's bill.
   */
  interface Props {
    /** The connection the limits apply to. */
    connectionId: string;
    /** Name of the account, for the confirmations. */
    label: string;
    /** The limits as the gateway holds them now. */
    limits: SpendLimitState[];
    /** The running total counter, when the connection has one. */
    total?: SpendTotal;
    /** The gateway changed; the owner reloads. */
    onchanged: () => void;
  }

  let { connectionId, label, limits, total, onchanged }: Props = $props();

  let draft = $state<Draft>(untrack(() => draftFrom(limits)));
  let attempted = $state(false);
  let busy = $state(false);
  let removeOpen = $state(false);
  let resetOpen = $state(false);

  // While the form holds no edits of its own it follows the gateway (a save from another
  // tab, a reload of the config file). A refresh of the spend figures never wipes what is
  // being typed.
  let applied = untrack(() => limits);
  $effect(() => {
    const next = limits;
    untrack(() => {
      if (!isDirty(draft, applied)) draft = draftFrom(next);
      applied = next;
    });
  });

  const dirty = $derived(isDirty(draft, limits));

  async function save() {
    const body = limitsOf(draft);
    if (body === null) {
      // A switched-on row the gateway would refuse: show why instead of sending it.
      attempted = true;
      return;
    }
    busy = true;
    try {
      await api.putSpendLimits(connectionId, body);
      attempted = false;
      toast.success(m.spend_saved());
      onchanged();
    } catch (e) {
      toast.error((e as Error).message);
    } finally {
      busy = false;
    }
  }

  function discard() {
    draft = draftFrom(limits);
    attempted = false;
  }

  async function removeAll() {
    busy = true;
    try {
      await api.deleteSpendLimits(connectionId);
      draft = emptyDraft();
      attempted = false;
      removeOpen = false;
      toast.success(m.spend_removed());
      onchanged();
    } catch (e) {
      toast.error((e as Error).message);
    } finally {
      busy = false;
    }
  }

  async function resetTotal() {
    busy = true;
    try {
      await api.resetSpendTotal(connectionId);
      resetOpen = false;
      toast.success(m.spend_reset_done());
      onchanged();
    } catch (e) {
      toast.error((e as Error).message);
    } finally {
      busy = false;
    }
  }
</script>

<section class="spend" aria-label={m.spend_title()}>
  <span class="spend-title">{m.spend_title()}</span>
  <p class="intro">{m.spend_intro()}</p>

  <SpendLimitInputs bind:draft states={limits} {total} {attempted} disabled={busy} idPrefix={`spend-${connectionId}`} />

  <div class="actions">
    <Button size="sm" disabled={!dirty || busy} onclick={save}>{m.spend_save()}</Button>
    <Button variant="outlined" tone="neutral" size="sm" disabled={!dirty || busy} onclick={discard}>{m.spend_discard()}</Button>
    {#if total}
      <Button variant="outlined" tone="neutral" size="sm" disabled={busy} onclick={() => (resetOpen = true)}>{m.spend_reset_total()}</Button>
    {/if}
    {#if limits.length > 0}
      <Button variant="outlined" tone="danger" size="sm" disabled={busy} onclick={() => (removeOpen = true)}>{m.spend_remove_all()}</Button>
    {/if}
  </div>

  <p class="note">{m.spend_note()}</p>
</section>

<ConfirmDeleteDialog
  bind:open={removeOpen}
  title={m.spend_remove_title()}
  description={m.spend_remove_body({ account: label })}
  confirmLabel={m.spend_remove_confirm()}
  {busy}
  onConfirm={removeAll}
/>
{#if total}
  <ConfirmDeleteDialog
    bind:open={resetOpen}
    title={m.spend_reset_title()}
    description={m.spend_reset_body({ spent: formatUsd(toMicrodollars(total.spent_usd)), date: formatDate(total.since_ms) })}
    confirmLabel={m.spend_reset_confirm()}
    {busy}
    onConfirm={resetTotal}
  />
{/if}

<style>
  .spend {
    padding: var(--space-3) var(--space-4); background: var(--bg-inset); border-bottom: 1px solid var(--border);
    display: flex; flex-direction: column; gap: var(--space-3); min-width: 0;
  }
  .spend-title { color: var(--text-1); font-size: var(--text-sm); font-weight: var(--weight-semibold); }
  .intro { margin: 0; color: var(--text-2); font-size: var(--text-xs); }
  .actions { display: flex; flex-wrap: wrap; gap: var(--space-2); }
  .note { margin: 0; color: var(--text-3); font-size: var(--text-2xs); }
</style>
