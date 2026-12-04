<script lang="ts">
  import type { Snippet } from 'svelte';
  import { Badge, SurfaceCard } from '$lib/components/index.js';
  import { m } from '$lib/paraglide/messages.js';

  interface Props {
    title: string;
    /** Where the figures come from: counted by the gateway, reported by the provider, or an estimate. */
    source: string;
    /** The feature is off now; any figures are from when it was on. */
    off?: boolean;
    children: Snippet;
  }

  let { title, source, off = false, children }: Props = $props();
</script>

<SurfaceCard>
  <header>
    <h3>{title}</h3>
    {#if off}<Badge status="cancelled" label={m.eff_off_now()} />{/if}
  </header>
  <p class="source">{source}</p>
  {@render children()}
</SurfaceCard>

<style>
  header { display: flex; align-items: center; justify-content: space-between; gap: var(--space-2); }
  h3 { margin: 0; font-size: var(--text-sm); font-weight: var(--weight-semibold); color: var(--text-1); }
  .source { margin: 0; font-size: var(--text-xs); color: var(--text-3); }
</style>
