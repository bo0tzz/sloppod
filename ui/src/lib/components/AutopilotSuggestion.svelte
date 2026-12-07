<script lang="ts">
  import { Badge, Button, Icon, toastManager } from '@immich/ui';
  import { mdiChevronRight } from '@mdi/js';
  import { api, type AutopilotSuggestion, type AutopilotSuggestionCaps } from '#lib/api.ts';
  import { clockTime } from '#lib/format.ts';
  import { quotas } from '#lib/quotas.svelte.ts';
  import { readStored, writeStored } from '#lib/storage.ts';

  /** A run suggested before an account's weekly reset (ADR 32), by its quota meter, with a one-click start. */
  let { suggestion }: { suggestion: AutopilotSuggestion } = $props();

  // Put off until that week's reset: the accounts and resets dismissed, as `<account>@<reset>`.
  const DISMISSED = 'sloppod.autopilot-suggestions-dismissed';
  const key = $derived(`${suggestion.account}@${suggestion.weekly_reset}`);
  let dismissed = $state<string[]>(stored());

  function stored(): string[] {
    try {
      const list: unknown = JSON.parse(readStored(DISMISSED) ?? '[]');
      return Array.isArray(list) ? list.filter((d) => typeof d === 'string') : [];
    } catch {
      return [];
    }
  }
  let busy = $state(false);

  /** A share of the week, with a decimal below 10% so a small estimate doesn't read as none. */
  const percent = (fraction: number) => `${(fraction * 100).toFixed(fraction < 0.1 ? 1 : 0)}%`;
  const orNone = (value: number | null, show: (value: number) => string) => (value === null ? '—' : show(value));

  const caps: { cap: AutopilotSuggestionCaps['binding']; label: string; help: string }[] = [
    { cap: 'windows', label: 'Windows', help: 'Slots × per session × hours, in each window up to what the other use leaves of it' },
    { cap: 'week', label: 'Week less other use', help: 'What’s left of the week, less the other use until the end' },
    { cap: 'work', label: 'Work', help: 'Ready items × need per item; none without finished sessions to go by' },
  ];
  const figures = $derived([
    { label: 'Resets', testid: 'autopilot-suggestion-resets', value: clockTime(suggestion.weekly_reset), help: undefined },
    { label: 'Run until', testid: 'autopilot-suggestion-ends', value: clockTime(suggestion.ends_at), help: 'The last five-hour boundary before the reset' },
    { label: 'Windows', testid: 'autopilot-suggestion-windows', value: String(suggestion.windows), help: 'Five-hour windows the run goes into' },
    {
      label: 'Estimate',
      testid: 'autopilot-suggestion-estimate',
      value: orNone(suggestion.estimate, (e) => `~${percent(e)}`),
      help: suggestion.estimate === null ? 'Too little measured on this account to estimate' : 'Of the week, the least of its caps',
    },
  ]);
  const inputs = $derived([
    { label: 'Slots', value: String(suggestion.slots), help: 'Sessions the graph’s autopilot runs at once' },
    { label: 'Ready items', value: String(suggestion.ready), help: 'Open items marked unattended with no open parts' },
    { label: 'Per session', value: orNone(suggestion.rate_per_session, (r) => `${percent(r)}/h`), help: 'Of the week, a session holding a slot' },
    { label: 'Other use', value: orNone(suggestion.other_use_per_hour, (r) => `${percent(r)}/h`), help: 'Of the week, the account’s use outside the run' },
    { label: 'Need per item', value: orNone(suggestion.need, percent), help: 'Of the week, a session seeing an item through' },
  ]);

  function dismiss() {
    // Those whose reset has passed don't matter any more.
    dismissed = [...dismissed.filter((d) => Date.parse(d.split('@')[1]) > Date.now()), key];
    writeStored(DISMISSED, JSON.stringify(dismissed));
  }

  async function start() {
    busy = true;
    try {
      await api.startAutopilotRun(suggestion.graph_id, { ends_at: suggestion.ends_at });
      toastManager.success(`Autopilot runs on ${suggestion.graph_name} until ${clockTime(suggestion.ends_at)}`);
      await quotas.readSuggestions();
    } catch (e) {
      toastManager.danger({ title: "Couldn't start the run", description: e instanceof Error ? e.message : String(e) });
    } finally {
      busy = false;
    }
  }
</script>

{#if !dismissed.includes(key)}
  <div class="bg-light-100 flex flex-col gap-1.5 rounded-lg p-2" data-testid="autopilot-suggestion">
    <div class="font-medium">Autopilot run</div>
    <dl class="grid grid-cols-[auto_1fr] items-baseline gap-x-3 gap-y-0.5">
      <dt class="text-muted">Graph</dt>
      <dd class="min-w-0 text-end" data-testid="autopilot-suggestion-graph">
        <a class="block truncate underline" href="/work/{suggestion.graph_id}?view=autopilot">{suggestion.graph_name}</a>
      </dd>
      <dt class="text-muted">Week left</dt>
      <dd class="flex items-center gap-2" data-testid="autopilot-suggestion-left">
        <div class="bg-light-200 h-1 grow overflow-hidden rounded-full">
          <div class="bg-primary h-full rounded-full" style:width="{Math.min(100, suggestion.left * 100)}%"></div>
        </div>
        <span>{percent(suggestion.left)}</span>
      </dd>
      {#each figures as { label, testid, value, help } (testid)}
        <dt class="text-muted" title={help}>{label}</dt>
        <dd class="text-end" data-testid={testid}>{value}</dd>
      {/each}
    </dl>
    {#if suggestion.caps}
      {@const shown = suggestion.caps}
      <details class="group" data-testid="autopilot-suggestion-why">
        <summary class="text-muted flex cursor-pointer list-none items-center gap-1 [&::-webkit-details-marker]:hidden">
          <Icon icon={mdiChevronRight} size="1rem" class="transition-transform group-open:rotate-90" aria-hidden />
          Why
        </summary>
        <dl class="mt-1 grid grid-cols-[auto_1fr] items-baseline gap-x-3 gap-y-0.5 ps-5">
          {#each caps as { cap, label, help } (cap)}
            {@const binding = shown.binding === cap}
            <dt class="text-muted" title={help}>{label}</dt>
            <dd
              class="text-end {binding ? 'font-medium' : ''}"
              data-testid="autopilot-suggestion-cap"
              data-cap={cap}
              data-binding={binding}
            >
              {#if binding}<Badge size="tiny" shape="round" color="primary" class="me-1">Binds</Badge>{/if}{orNone(shown[cap], percent)}
            </dd>
          {/each}
          {#each inputs as { label, value, help } (label)}
            <dt class="text-muted" title={help}>{label}</dt>
            <dd class="text-end" data-testid="autopilot-suggestion-input" data-input={label}>{value}</dd>
          {/each}
        </dl>
      </details>
    {/if}
    <div class="flex gap-2">
      <Button size="tiny" shape="round" loading={busy} onclick={start} data-testid="autopilot-suggestion-start">
        Run until {clockTime(suggestion.ends_at)}
      </Button>
      <Button size="tiny" shape="round" color="secondary" variant="ghost" disabled={busy} onclick={dismiss}>Not now</Button>
    </div>
  </div>
{/if}
