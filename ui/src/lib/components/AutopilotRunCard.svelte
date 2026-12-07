<script lang="ts">
  import { Badge } from '@immich/ui';
  import { api, type AutopilotRun } from '#lib/api.ts';
  import { holdsSlot, runState } from '#lib/autopilot.ts';
  import { clockTime } from '#lib/format.ts';
  import AutopilotSlots from './AutopilotSlots.svelte';
  import AutopilotWindow from './AutopilotWindow.svelte';

  /**
   * An autopilot run going (ADR 32) as a row of figures: its graph, when it ends (or what it's aimed at), its sessions
   * against its target and slots, the account's five-hour window, where it stands and how many items wait on you. Its
   * sessions and items are on the graph's autopilot view, which the graph's name links to.
   */
  let { graph, run, slots }: { graph: { id: string; name: string }; run: AutopilotRun; slots: number } = $props();

  /** Read once per item, not on each refresh of the run. */
  const targetId = $derived(run.target);
  let target = $state<string | null>(null);
  $effect(() => {
    const id = targetId;
    target = null;
    if (id) void api.getWorkItem(id).then((item) => (target = item.title)).catch(() => (target = 'a deleted item'));
  });

  const standing = $derived(runState(run));
  const onYou = $derived((run.waiting_on ?? []).filter((w) => w.on === 'owner').length);
  const autopilot = $derived(`/work/${graph.id}?view=autopilot`);
</script>

<div
  class="flex flex-wrap items-center gap-x-4 gap-y-1 rounded-lg border border-primary/40 bg-primary/5 px-3 py-2"
  data-testid="autopilot-overview-run"
  data-graph={graph.name}
>
  <a class="text-sm font-semibold hover:underline" href={autopilot} data-testid="autopilot-overview-graph">{graph.name}</a>
  <Badge size="tiny" shape="round" color={standing.color} data-testid="autopilot-overview-state" data-state={standing.state}>{standing.label}</Badge>
  <dl class="flex flex-wrap items-center gap-x-4 gap-y-1 text-xs">
    {#if run.target}
      <div class="flex items-baseline gap-1" title="It goes until this item is done">
        <dt class="text-muted">Target</dt>
        <dd>
          <a class="hover:underline" href="/work/{graph.id}?item={encodeURIComponent(run.target)}" data-testid="autopilot-overview-target">{target ?? '…'}</a>
        </dd>
      </div>
    {:else}
      <div class="flex items-baseline gap-1">
        <dt class="text-muted">Ends</dt>
        <dd data-testid="autopilot-overview-ends">{clockTime(run.ends_at)}</dd>
      </div>
    {/if}
    <div class="flex items-center gap-1">
      <dt class="text-muted">Sessions</dt>
      <dd><AutopilotSlots taken={run.sessions.filter(holdsSlot).length} target={run.pace?.target ?? null} {slots} compact /></dd>
    </div>
  </dl>
  <AutopilotWindow account={run.account} compact />
  {#if onYou > 0}
    <a
      class="border-warning text-warning-700 hover:bg-warning/10 rounded-full border px-2 py-0.5 text-xs"
      href="{autopilot}#autopilot-waiting"
      title="Items it waits on that only you can move: mark them unattended or finish them"
      data-testid="autopilot-overview-on-you">{onYou} on you</a
    >
  {/if}
</div>
