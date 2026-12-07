<script lang="ts">
  import { Badge, Heading, Text } from '@immich/ui';
  import { onMount } from 'svelte';
  import { api, type AutopilotRun, type WorkGraph } from '#lib/api.ts';
  import { holdsSlot, runState } from '#lib/autopilot.ts';
  import { clockTime } from '#lib/format.ts';
  import AutopilotPace from './AutopilotPace.svelte';

  /**
   * The autopilot runs going (ADR 32), a few lines each on the home page: how far and how fast, not their sessions or
   * items, which the graph's autopilot view lists.
   */
  type Going = { graph: WorkGraph; run: AutopilotRun; target: string | null; slots: number };
  let going = $state<Going[]>([]);
  let accounts = $state<Map<string, string>>(new Map());

  /** As often as the graph's autopilot view looks: the runtime starts, parks and ends its sessions. */
  const REFRESH_MS = 15_000;

  async function load() {
    try {
      const [graphs, credentials] = await Promise.all([api.listWorkGraphs(), api.listCredentials()]);
      accounts = new Map(credentials.map((c) => [c.id, c.name]));
      const runs = await Promise.all(
        graphs.map(async (graph) => {
          const autopilot = await api.getAutopilot(graph.id).catch(() => null);
          if (!autopilot?.run) return null;
          const run = autopilot.run;
          const target = run.target ? ((await api.getWorkItem(run.target).catch(() => null))?.title ?? 'a deleted item') : null;
          return { graph, run, target, slots: autopilot.settings.slots };
        }),
      );
      going = runs.filter((r): r is Going => r !== null);
    } catch {
      // The next refresh tries again.
    }
  }

  onMount(() => {
    void load();
    const timer = setInterval(() => void load(), REFRESH_MS);
    return () => clearInterval(timer);
  });

  const current = (run: AutopilotRun) => run.sessions.filter((s) => s.current && !s.deleted).length;
</script>

{#if going.length > 0}
  <section class="flex flex-col gap-3" data-testid="autopilot-overview">
    <Heading tag="h2" size="tiny">Autopilot</Heading>
    {#each going as { graph, run, target, slots } (run.id)}
      {@const sessions = current(run)}
      {@const onYou = (run.waiting_on ?? []).filter((w) => w.on === 'owner').length}
      {@const state = runState(run)}
      <a
        href="/work/{graph.id}?view=autopilot"
        class="flex flex-col gap-1 rounded-lg border border-primary/40 bg-primary/5 px-3 py-2 hover:bg-primary/10"
        data-testid="autopilot-overview-run"
        data-graph={graph.name}
      >
        <span class="flex flex-wrap items-center gap-2">
          <span class="text-sm font-semibold">{graph.name}</span>
          <Badge size="tiny" shape="round" color={state.color} data-testid="autopilot-overview-state" data-state={state.state}>{state.label}</Badge>
        </span>
        <Text size="small">
          {#if target}
            Aimed at {target}, on {accounts.get(run.account) ?? 'a deleted account'} since {clockTime(run.started_at)},
          {:else}
            On {accounts.get(run.account) ?? 'a deleted account'} until {clockTime(run.ends_at)},
          {/if}
          with {sessions === 1 ? '1 session' : `${sessions} sessions`}.
        </Text>
        {#if run.pace}
          <div data-testid="autopilot-overview-pace"><AutopilotPace pace={run.pace} taken={run.sessions.filter(holdsSlot).length} {slots} compact /></div>
        {/if}
        {#if onYou > 0}
          <Text size="small" data-testid="autopilot-overview-waiting">
            Nothing it may start is ready: {onYou === 1 ? '1 item waits' : `${onYou} items wait`} on you to mark or finish {onYou === 1 ? 'it' : 'them'}.
          </Text>
        {/if}
      </a>
    {/each}
  </section>
{/if}
