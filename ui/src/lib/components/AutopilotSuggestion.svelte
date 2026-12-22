<script lang="ts">
  import { Button, toastManager } from '@immich/ui';
  import { api, type AutopilotSuggestion } from '#lib/api.ts';
  import { weekShare as percent } from '#lib/autopilot.ts';
  import { clockTime } from '#lib/format.ts';
  import { quotas } from '#lib/quotas.svelte.ts';
  import { readStored, writeStored } from '#lib/storage.ts';
  import AutopilotEstimateWhy from './AutopilotEstimateWhy.svelte';

  /** A run suggested before an account's weekly reset or a reset it holds expiring (ADR 32), by its quota meter, with a one-click start. */
  let { suggestion }: { suggestion: AutopilotSuggestion } = $props();

  // Put off until that week's reset, or that held reset's expiry: the accounts and times dismissed, as `<account>@<time>`.
  const DISMISSED = 'sloppod.autopilot-suggestions-dismissed';
  const expiry = $derived(suggestion.until === 'reset_expiry');
  const key = $derived(`${suggestion.account}@${expiry ? suggestion.ends_at : suggestion.weekly_reset}`);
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

  const orNone = (value: number | null, show: (value: number) => string) => (value === null ? '—' : show(value));

  const figures = $derived([
    { label: 'Resets', testid: 'autopilot-suggestion-resets', value: suggestion.weekly_reset ? clockTime(suggestion.weekly_reset) : '—', help: undefined },
    {
      label: 'Run until',
      testid: 'autopilot-suggestion-ends',
      value: clockTime(suggestion.ends_at),
      help: expiry
        ? `When ${suggestion.resets_expiring === 1 ? 'a reset the account holds expires' : `${suggestion.resets_expiring} resets the account holds expire`}: lost unless you use it by then. Autopilot never uses one.`
        : 'The last five-hour boundary before the reset',
    },
    { label: 'Windows', testid: 'autopilot-suggestion-windows', value: String(suggestion.windows), help: 'Five-hour windows the run goes into' },
    {
      label: 'Estimate',
      testid: 'autopilot-suggestion-estimate',
      value: orNone(suggestion.estimate, (e) => `~${percent(e)}`),
      help: suggestion.estimate === null ? 'Too little measured on this account to estimate' : 'Of the week, the least of its caps',
    },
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
    <div class="font-medium" data-testid="autopilot-suggestion-title">{expiry ? 'Autopilot run until your reset expires' : 'Autopilot run'}</div>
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
      <AutopilotEstimateWhy
        caps={suggestion.caps}
        slots={suggestion.slots}
        ready={suggestion.ready}
        rate_per_session={suggestion.rate_per_session}
        other_use_per_hour={suggestion.other_use_per_hour}
        need={suggestion.need}
        testid="autopilot-suggestion"
      />
    {/if}
    <div class="flex gap-2">
      <Button size="tiny" shape="round" loading={busy} onclick={start} data-testid="autopilot-suggestion-start">
        Run until {clockTime(suggestion.ends_at)}
      </Button>
      <Button size="tiny" shape="round" color="secondary" variant="ghost" disabled={busy} onclick={dismiss}>Not now</Button>
    </div>
  </div>
{/if}
