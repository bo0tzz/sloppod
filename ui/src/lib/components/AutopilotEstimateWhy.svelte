<script lang="ts">
  import { Badge, Icon } from '@immich/ui';
  import { mdiChevronRight } from '@mdi/js';
  import type { AutopilotSuggestionCaps } from '#lib/api.ts';
  import { weekShare } from '#lib/autopilot.ts';

  /**
   * What a run's estimate of the week is the least of (ADR 32), the binding cap marked, and what the caps go by, folded
   * under "Why": for a suggested run and for each end the start form offers. `testid` prefixes its test ids.
   */
  let {
    caps,
    slots,
    ready,
    rate_per_session,
    other_use_per_hour,
    need,
    testid,
  }: {
    caps: AutopilotSuggestionCaps;
    slots: number;
    ready: number;
    rate_per_session: number | null;
    other_use_per_hour: number | null;
    need: number | null;
    testid: string;
  } = $props();

  const orNone = (value: number | null, show: (value: number) => string) => (value === null ? '—' : show(value));

  const rows: { cap: AutopilotSuggestionCaps['binding']; label: string; help: string }[] = [
    { cap: 'windows', label: 'Windows', help: 'Slots × per session × hours, in each window up to what the other use leaves of it' },
    { cap: 'week', label: 'Week less other use', help: 'What’s left of the week, less the other use until the end' },
    { cap: 'work', label: 'Work', help: 'Ready items × need per item; none without finished sessions to go by' },
  ];
  const inputs = $derived([
    { label: 'Slots', value: String(slots), help: 'Sessions the graph’s autopilot runs at once' },
    { label: 'Ready items', value: String(ready), help: 'Open items marked unattended with no open parts' },
    { label: 'Per session', value: orNone(rate_per_session, (r) => `${weekShare(r)}/h`), help: 'Of the week, a session holding a slot' },
    { label: 'Other use', value: orNone(other_use_per_hour, (r) => `${weekShare(r)}/h`), help: 'Of the week, the account’s use outside the run' },
    { label: 'Need per item', value: orNone(need, weekShare), help: 'Of the week, a session seeing an item through' },
  ]);
</script>

<details class="group" data-testid="{testid}-why">
  <summary class="text-muted flex cursor-pointer list-none items-center gap-1 [&::-webkit-details-marker]:hidden">
    <Icon icon={mdiChevronRight} size="1rem" class="transition-transform group-open:rotate-90" aria-hidden />
    Why
  </summary>
  <dl class="mt-1 grid grid-cols-[auto_1fr] items-baseline gap-x-3 gap-y-0.5 ps-5">
    {#each rows as { cap, label, help } (cap)}
      {@const binding = caps.binding === cap}
      <dt class="text-muted" title={help}>{label}</dt>
      <dd class="text-end {binding ? 'font-medium' : ''}" data-testid="{testid}-cap" data-cap={cap} data-binding={binding}>
        {#if binding}<Badge size="tiny" shape="round" color="primary" class="me-1">Binds</Badge>{/if}{orNone(caps[cap], weekShare)}
      </dd>
    {/each}
    {#each inputs as { label, value, help } (label)}
      <dt class="text-muted" title={help}>{label}</dt>
      <dd class="text-end" data-testid="{testid}-input" data-input={label}>{value}</dd>
    {/each}
  </dl>
</details>
