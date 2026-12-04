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
    /** Spans the whole row of cards: for a card that holds a table. */
    wide?: boolean;
    children: Snippet;
  }

  let { title, source, off = false, wide = false, children }: Props = $props();
</script>

<SurfaceCard class={wide ? 'result wide' : 'result'}>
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

  /* The card's content is rendered by the page that uses it, so what every card shares is global, under a card. */
  :global(.result.wide) { grid-column: 1 / -1; }
  :global(.result .line) { margin: 0; font-size: var(--text-sm); color: var(--text-2); overflow-wrap: anywhere; }
  :global(.result .line.row) { display: flex; justify-content: space-between; align-items: baseline; gap: var(--space-3); flex-wrap: wrap; }
  :global(.result .subtle) { color: var(--text-3); font-size: var(--text-xs); }
  :global(.result .reason) { margin-right: var(--space-2); }
  :global(.result h4) { margin: var(--space-2) 0 0; font-size: var(--text-xs); font-weight: var(--weight-semibold); color: var(--text-2); }
</style>
