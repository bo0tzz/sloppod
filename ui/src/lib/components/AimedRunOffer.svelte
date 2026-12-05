<script lang="ts">
  import { goto } from '$app/navigation';
  import { Button, Checkbox, Text, toastManager } from '@immich/ui';
  import { api, type Autopilot, type Credential, type WorkItem } from '#lib/api.ts';

  /**
   * Offered where a session is started for an item that waits on others (its blockers, or its parts), and on an active
   * item that still does: an autopilot run aimed at it (ADR 32), which works through what it needs until it's done.
   * `onStarted` hears the run start, before the page goes to the graph's autopilot.
   */
  let { item, disabled = false, onStarted }: { item: WorkItem; disabled?: boolean; onStarted?: () => void } = $props();

  let needs = $state<WorkItem[] | null>(null);
  let autopilot = $state<Autopilot | null>(null);
  let accounts = $state<Credential[]>([]);
  let busy = $state(false);
  let groom = $state(true);

  // Again whenever the item is, as its marks, blocks and state change what it needs; another item starts afresh.
  let shownFor = '';
  $effect(() => {
    const { id, graph_id: graph } = item;
    if (id !== shownFor) {
      shownFor = id;
      needs = null;
      autopilot = null;
    }
    void Promise.all([api.autopilotNeeds(graph, id), api.getAutopilot(graph), api.listCredentials()]).then(
      ([loaded, pilot, credentials]) => {
        if (item.id !== id) return;
        needs = loaded.items;
        autopilot = pilot;
        accounts = credentials;
      },
      () => {},
    );
  });

  const unmarked = $derived((needs ?? []).filter((i) => !i.unattended));
  /** What a grooming session would get ready: the unmarked items nobody's on. */
  const toGroom = $derived(unmarked.filter((i) => i.state === 'open'));
  const others = $derived((needs?.length ?? 1) - 1);
  const settingsHref = $derived(`/work/${encodeURIComponent(item.graph_id)}?view=autopilot`);
  const accountName = $derived(accounts.find((a) => a.id === autopilot?.settings.account)?.name ?? 'its account');

  async function start() {
    busy = true;
    try {
      const started = await api.startAutopilotRun(item.graph_id, { target: item.id, groom: groom && toGroom.length > 0 });
      if (started.groom_error) toastManager.warning({ title: "The run started, but its grooming session didn't", description: started.groom_error });
      // Closing what it shows in may unmount this, so where it goes is taken first.
      const to = settingsHref;
      onStarted?.();
      await goto(to);
    } catch (e) {
      toastManager.danger({ title: "Couldn't start the run", description: e instanceof Error ? e.message : String(e) });
      busy = false;
    }
  }
</script>

{#if needs && autopilot && others > 0}
  {@const windows = autopilot.windows}
  <div class="mt-4 flex w-full flex-col gap-2 rounded-lg border border-light-200 p-3 text-start" data-testid="aimed-run-offer">
    <Text size="small" data-testid="autopilot-needs">
      It waits on {others === 1 ? 'another item' : `${others} other items`}. Rather than one session, autopilot can work through
      all {needs.length}, as each is ready, until {item.title} is done.
      {#if unmarked.length > 0}
        Not marked unattended, so not started, and holding the run up until you mark or finish them:
        {unmarked.map((i) => i.title).join(', ')}.
      {/if}
    </Text>
    {#if autopilot.run}
      <Text size="small" color="muted">
        Autopilot is already running on this graph: <a class="underline" href={settingsHref}>stop it</a> to aim one at this item.
      </Text>
    {:else if !autopilot.settings.account}
      <Text size="small" color="muted">
        <a class="underline" href={settingsHref}>Choose the account autopilot runs on</a> first.
      </Text>
    {:else if windows && !windows.metrics_query}
      <Text size="small" color="muted">
        A run on this account paces itself by its windows, read from the metrics query API, and the deployment has none
        (telemetry.metricsQuery).
      </Text>
    {:else}
      {#if toGroom.length > 0}
        <label class="flex items-center gap-2 text-sm">
          <Checkbox bind:checked={groom} aria-label="Groom them" size="tiny" />
          Also start a session that grooms {toGroom.length === 1 ? 'it' : 'them'}: it asks you what only you can decide, and
          proposes marking each for you to approve.
        </label>
      {/if}
      <div class="flex flex-wrap items-center gap-2">
        <Button size="small" shape="round" color="secondary" disabled={busy || disabled} onclick={start}>Run autopilot until it's done</Button>
        <Text size="small" color="muted">
          On {accountName}, with <a class="underline" href={settingsHref}>its settings</a>, for at most a week.
        </Text>
      </div>
    {/if}
  </div>
{/if}
