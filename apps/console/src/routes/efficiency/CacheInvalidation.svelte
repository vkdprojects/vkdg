<script lang="ts">
  import { Button } from '@codeatlasdev/ui';
  import { toast } from 'svelte-sonner';
  import { api } from '$lib/api.js';
  import { ConfirmDeleteDialog, Select } from '$lib/components/index.js';
  import { formatNumber } from '$lib/format.js';
  import { m } from '$lib/paraglide/messages.js';

  interface Props {
    tenants: string[];
    /** The response cache is on in the live policy. */
    cacheOn: boolean;
    /** The gateway lets this console act on its cache. */
    editable: boolean;
  }

  let { tenants, cacheOn, editable }: Props = $props();

  let tenant = $state('default');
  let confirming = $state(false);
  let busy = $state(false);
  let error = $state('');

  const usable = $derived(editable && cacheOn);
  const options = $derived(tenants.map((t) => ({ value: t, label: t })));

  async function invalidate() {
    busy = true;
    error = '';
    try {
      const done = await api.invalidateResponseCache(tenant);
      toast.success(m.eff_invalidate_done({ n: formatNumber(done.removed), tenant: done.tenant_id }));
    } catch (e) {
      error = m.eff_invalidate_failed({ message: (e as Error).message });
    } finally {
      busy = false;
      confirming = false;
    }
  }
</script>

<section class="panel" aria-labelledby="invalidate-heading">
  <div class="panel-head">
    <h2 id="invalidate-heading">{m.eff_invalidate_title()}</h2>
  </div>
  <div class="panel-body body">
    <p class="note">{m.eff_invalidate_desc()}</p>
    <div class="row">
      <Select id="eff-tenant" label={m.eff_invalidate_tenant()} {options} bind:value={tenant} disabled={!usable || busy} />
      <Button variant="outlined" tone="neutral" disabled={!usable || busy} onclick={() => (confirming = true)}>
        {m.eff_invalidate_action()}
      </Button>
    </div>
    {#if !cacheOn}<p class="note">{m.eff_invalidate_off()}</p>{/if}
    {#if error}<p class="error-msg" role="alert">{error}</p>{/if}
  </div>
</section>

<ConfirmDeleteDialog
  bind:open={confirming}
  title={m.eff_invalidate_confirm_title({ tenant })}
  description={m.eff_invalidate_confirm_desc()}
  confirmLabel={m.eff_invalidate_action()}
  {busy}
  onConfirm={invalidate}
/>

<style>
  .body { display: grid; gap: var(--space-3); }
  .note { margin: 0; font-size: var(--text-sm); color: var(--text-3); }
  .row { display: flex; align-items: flex-end; gap: var(--space-3); flex-wrap: wrap; }
</style>
