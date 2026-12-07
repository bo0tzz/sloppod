<script lang="ts">
  import { Heading } from '@immich/ui';
  import { onMount } from 'svelte';
  import { api, type AutopilotRun, type WorkGraph } from '#lib/api.ts';
  import AutopilotRunCard from './AutopilotRunCard.svelte';

  /** The autopilot runs going (ADR 32), a row of figures each on the home page. */
  type Going = { graph: WorkGraph; run: AutopilotRun; slots: number };
  let going = $state<Going[]>([]);

  /** As often as the graph's autopilot view looks: the runtime starts, parks and ends its sessions. */
  const REFRESH_MS = 15_000;

  async function load() {
    try {
      const graphs = await api.listWorkGraphs();
      const runs = await Promise.all(
        graphs.map(async (graph) => {
          const autopilot = await api.getAutopilot(graph.id).catch(() => null);
          return autopilot?.run ? { graph, run: autopilot.run, slots: autopilot.settings.slots } : null;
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
</script>

{#if going.length > 0}
  <section class="flex flex-col gap-3" data-testid="autopilot-overview">
    <Heading tag="h2" size="tiny">Autopilot</Heading>
    {#each going as { graph, run, slots } (run.id)}
      <AutopilotRunCard {graph} {run} {slots} />
    {/each}
  </section>
{/if}
