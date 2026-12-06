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

<Button variant="outlined" tone="neutral" size="sm" onclick={onRefresh} disabled={busy} aria-label={m.common_refresh()}>
  <RefreshCwIcon size={14} aria-hidden="true" />
  {m.common_refresh()}
</Button>
