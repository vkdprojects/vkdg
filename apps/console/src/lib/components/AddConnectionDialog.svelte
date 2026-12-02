<script lang="ts">
  import { toast } from 'svelte-sonner';
  import ConnectAccountModal from '../../routes/accounts/ConnectAccountModal.svelte';

  interface Props {
    open: boolean;
    initialProvider?: string;
  }
  let { open = $bindable(false), initialProvider = 'anthropic' }: Props = $props();
</script>

<ConnectAccountModal
  bind:open
  provider={initialProvider}
  onconnected={(_account, outcome) => {
    if (outcome.connection_error) toast.error(outcome.connection_error);
    else window.location.reload();
  }}
/>
