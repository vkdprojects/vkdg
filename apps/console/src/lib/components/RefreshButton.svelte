<script lang="ts">
  import { Button } from '@codeatlasdev/ui';
  import { RefreshCwIcon } from 'lucide-svelte';
  import { m } from '$lib/paraglide/messages.js';

  interface Props {
    busy: boolean;
    onRefresh: () => void;
  }

  let { busy, onRefresh }: Props = $props();
</script>

<Button variant="outlined" tone="neutral" size="sm" onclick={onRefresh} disabled={busy} disabledReason={m.common_loading()} aria-label={m.common_refresh()}>
{#snippet leading()}
  <RefreshCwIcon size={14} aria-hidden="true" />
{/snippet}
{m.common_refresh()}
</Button>
