<script lang="ts">
  import { Button, toastManager } from '@immich/ui';
  import { api, type AutopilotSuggestion } from '#lib/api.ts';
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

  const percent = (fraction: number) => `${Math.round(fraction * 100)}%`;
  const windows = $derived(suggestion.windows === 1 ? 'the window' : `the ${suggestion.windows} windows`);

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
    <p>
      The week resets {clockTime(suggestion.weekly_reset)} with {percent(suggestion.left)} left{#if suggestion.estimate !== null},
        and {windows} before then could use about {percent(suggestion.estimate)}{/if}. Run autopilot on
      <a class="underline" href="/work/{suggestion.graph_id}?view=autopilot">{suggestion.graph_name}</a> until {clockTime(suggestion.ends_at)}?
    </p>
    <div class="flex gap-2">
      <Button size="tiny" shape="round" loading={busy} onclick={start} data-testid="autopilot-suggestion-start">
        Run until {clockTime(suggestion.ends_at)}
      </Button>
      <Button size="tiny" shape="round" color="secondary" variant="ghost" disabled={busy} onclick={dismiss}>Not now</Button>
    </div>
  </div>
{/if}
