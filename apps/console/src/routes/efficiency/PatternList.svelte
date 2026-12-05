<script lang="ts">
  import { formatNumber } from '$lib/format.js';
  import { m } from '$lib/paraglide/messages.js';

  interface Props {
    id: string;
    label: string;
    /** What the list does, in plain language. */
    hint: string;
    /** The patterns as typed, one per line. */
    value?: string;
    /** Patterns left after trimming and dropping blank lines. */
    count: number;
    max: number;
    /** Why the draft cannot be sent, one message per problem. */
    errors?: string[];
    /** Why the list has no effect right now, when it has none. */
    inactive?: string;
    disabled?: boolean;
  }

  let { id, label, hint, value = $bindable(''), count, max, errors = [], inactive, disabled = false }: Props = $props();

  const hintId = $derived(`${id}-hint`);
  const errorId = $derived(`${id}-error`);
</script>

<div class="field">
  <label for={id}>{label}</label>
  <textarea
    {id}
    class="mono"
    rows="4"
    bind:value
    {disabled}
    spellcheck="false"
    autocomplete="off"
    placeholder="claude-sonnet-5-*"
    aria-invalid={errors.length > 0 ? 'true' : undefined}
    aria-describedby={errors.length > 0 ? errorId : hintId}
  ></textarea>
  <p id={hintId} class="field-hint">{hint}</p>
  <p class="field-hint">{m.eff_unset_count({ n: formatNumber(count), max: formatNumber(max) })}</p>
  {#if inactive}<p class="field-hint">{inactive}</p>{/if}
  {#if errors.length > 0}
    <div id={errorId} class="errors" role="alert">
      {#each errors as error (error)}<p class="error-msg">{error}</p>{/each}
    </div>
  {/if}
</div>

<style>
  .field { min-width: 0; }
  textarea { resize: vertical; }
  .field-hint { margin: 0; }
  .error-msg { margin: 0; }
  .errors { display: grid; gap: var(--space-1); }
</style>
