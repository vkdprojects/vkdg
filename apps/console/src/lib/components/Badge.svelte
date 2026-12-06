<script lang="ts">
  import { Badge as Pill } from '@codeatlasdev/ui';

  interface Props {
    status: string;
    label?: string;
  }

  let { status, label }: Props = $props();

  const tones = {
    healthy: 'success',
    degraded: 'warning',
    circuit_open: 'danger',
    cooldown: 'custom',
    success: 'success',
    error: 'danger',
    pending: 'warning',
    completed: 'success',
    partial: 'warning',
    failed: 'danger',
  } as const;
  const tone = $derived(tones[status as keyof typeof tones] ?? 'neutral');
  const text = $derived(label ?? status.replace(/_/g, ' '));
</script>

<Pill {tone} color={tone === 'custom' ? 'var(--cooldown)' : undefined} size="sm" subtle dot>
  {text}
</Pill>
