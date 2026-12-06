<script lang="ts">
  import { Spinner } from '@codeatlasdev/ui';
  import { onMount } from 'svelte';
  import { api } from '$lib/api.js';
  import type { EfficiencyStats, EfficiencyView } from '$lib/api.js';
  import { RefreshButton } from '$lib/components/index.js';
  import { tenantsOf } from '$lib/efficiency.js';
  import { m } from '$lib/paraglide/messages.js';
  import CacheInvalidation from './CacheInvalidation.svelte';
  import GainsPanel from './GainsPanel.svelte';
  import PolicyPanel from './PolicyPanel.svelte';

  let view = $state<EfficiencyView | null>(null);
  let stats = $state<EfficiencyStats | null>(null);
  let tenants = $state<string[]>(['default']);
  let windowSize = $state(2_000);
  let loading = $state(true);
  let refreshing = $state(false);
  let error = $state('');

  async function load() {
    refreshing = true;
    error = '';
    try {
      const [config, measured, keys] = await Promise.all([
        api.efficiencyConfig(),
        api.efficiencyStats(windowSize),
        // The tenants only feed the invalidation picker: the page works without them.
        api.listKeys().catch(() => null),
      ]);
      view = config;
      stats = measured;
      tenants = tenantsOf(keys?.items ?? []);
    } catch (e) {
      error = m.eff_load_failed({ message: (e as Error).message });
    } finally {
      loading = false;
      refreshing = false;
    }
  }

  async function changeWindow(size: number) {
    windowSize = size;
    refreshing = true;
    error = '';
    try {
      stats = await api.efficiencyStats(size);
    } catch (e) {
      error = m.eff_load_failed({ message: (e as Error).message });
    } finally {
      refreshing = false;
    }
  }

  onMount(load);
</script>

<div class="page">
  <div class="page-header">
    <div>
      <h1>{m.nav_efficiency()}</h1>
      <p>{m.eff_subtitle()}</p>
    </div>
    <div class="page-actions">
      <RefreshButton busy={refreshing} onRefresh={load} />
    </div>
  </div>

  {#if loading}
    <div class="loading"><Spinner size="var(--icon-sm)" />{m.common_loading()}</div>
  {:else if !view || !stats}
    <p class="error-msg" role="alert">{error}</p>
  {:else}
    {#if error}<p class="error-msg" role="alert">{error}</p>{/if}
    <div class="stack">
      <PolicyPanel {view} onchange={(next) => (view = next)} />
      <GainsPanel {stats} config={view.config} {windowSize} busy={refreshing} onwindow={changeWindow} />
      <CacheInvalidation {tenants} cacheOn={view.config.response_cache.enabled} editable={view.editable} />
    </div>
  {/if}
</div>

<style>
  .loading { display: flex; gap: var(--space-2); align-items: center; color: var(--text-3); margin-top: var(--space-4); }
  .stack { display: grid; gap: var(--space-5); }
</style>
