<script lang="ts">
  import type { AutopilotPace } from '#lib/api.ts';
  import { rateBy } from '#lib/autopilot.ts';
  import AutopilotSlots from './AutopilotSlots.svelte';

  /**
   * How a run going paces itself (ADR 32), as figures: its rate per session and what that's by, the account's other use,
   * what a session needs, and how many sessions it aims at against those holding slots and its slots.
   */
  let { pace, taken, slots = null }: { pace: AutopilotPace; taken: number; slots?: number | null } = $props();

  const percent = (n: number) => `${(n * 100).toFixed(1)}%`;
  const by = $derived(rateBy(pace));
  const figures = $derived([
    {
      key: 'rate',
      label: 'Per session',
      value: pace.rate === null ? 'not measured' : `${percent(pace.rate)}/h`,
      note: by?.label,
      help: by ? `Of the five-hour window an hour, a session holding a slot. ${by.help}` : 'Of the five-hour window an hour, once measured',
    },
    ...(pace.others != null
      ? [{ key: 'others', label: 'Other use', value: `${percent(pace.others)}/h`, note: undefined, help: "Of the window an hour, the account's use outside the run" }]
      : []),
    ...(pace.need != null
      ? [{ key: 'need', label: 'Need', value: percent(pace.need), note: undefined, help: 'Of the window, what a session takes to see its item through' }]
      : []),
    { key: 'target', label: 'Target', value: pace.target === null ? '—' : String(pace.target), note: undefined, help: 'Sessions the window has room for, capped by the slots' },
    { key: 'taken', label: 'Holding slots', value: String(taken), note: undefined, help: 'Its sessions up now' },
    ...(slots !== null ? [{ key: 'slots', label: 'Slots', value: String(slots), note: undefined, help: 'Sessions at once, from the settings' }] : []),
  ]);
</script>

<dl class="grid grid-cols-2 gap-x-4 gap-y-1 text-sm sm:grid-cols-3" data-testid="autopilot-pace">
  {#each figures as { key, label, value, note, help } (key)}
    <div class="flex flex-col" title={help}>
      <dt class="text-muted text-xs">{label}</dt>
      <dd data-testid="autopilot-pace-{key}">{value}{#if note}{" "}<span class="text-muted text-xs">{note}</span>{/if}</dd>
    </div>
  {/each}
  {#if slots !== null}
    <AutopilotSlots {taken} target={pace.target} {slots} />
  {/if}
</dl>
