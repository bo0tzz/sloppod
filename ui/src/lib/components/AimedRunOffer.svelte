<script lang="ts">
  import { goto } from '$app/navigation';
  import { Badge, Button, Checkbox, Icon, toastManager } from '@immich/ui';
  import { mdiInformationOutline } from '@mdi/js';
  import { api, type Autopilot, type Credential, type WorkItem } from '#lib/api.ts';
  import { stateColor } from '#lib/work.ts';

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
  <div class="mt-4 flex w-full flex-col gap-2 rounded-lg border border-light-200 p-3 text-start text-sm" data-testid="aimed-run-offer">
    <div class="flex flex-wrap items-center gap-1">
      <span class="font-medium">Autopilot run</span>
      <Icon
        icon={mdiInformationOutline}
        size="1rem"
        class="text-muted"
        title="Rather than one session, a run works through all it needs, as each is ready, until this item is done. Only items marked unattended are started."
      />
    </div>
    <dl class="flex flex-wrap gap-x-4 gap-y-1">
      <div class="flex gap-1">
        <dt class="text-muted">Waits on</dt>
        <dd data-testid="autopilot-needs-count">{others}</dd>
      </div>
      <div class="flex gap-1" title="Not started, and holding the run up until you mark or finish them">
        <dt class="text-muted">Not marked</dt>
        <dd data-testid="autopilot-needs-unmarked">{unmarked.length}</dd>
      </div>
    </dl>
    <ul class="flex flex-col" data-testid="autopilot-needs">
      {#each needs as need (need.id)}
        <li class="border-light-200 flex items-center gap-2 border-t py-1" data-testid="autopilot-need" data-item={need.id}>
          <a class="min-w-0 grow truncate underline" href="/work/{encodeURIComponent(item.graph_id)}?item={encodeURIComponent(need.id)}">{need.title}</a>
          {#if need.id === item.id}
            <Badge size="tiny" shape="round" color="secondary">target</Badge>
          {/if}
          <Badge size="tiny" shape="round" color={stateColor[need.state]} data-testid="autopilot-need-state">{need.state}</Badge>
          {#if need.unattended}
            <Badge size="tiny" shape="round" color="success" data-testid="autopilot-need-mark" data-unattended="true">unattended</Badge>
          {:else}
            <Badge
              size="tiny"
              shape="round"
              color="warning"
              title="Not started, and holding the run up until you mark or finish it"
              data-testid="autopilot-need-mark"
              data-unattended="false">not marked</Badge
            >
          {/if}
        </li>
      {/each}
    </ul>
    {#if autopilot.run}
      <div class="flex flex-wrap items-center gap-2" data-testid="aimed-run-blocked" data-why="running">
        <Badge size="small" shape="round" color="warning" title="One run at a time on a graph: stop it to aim one at this item">run going</Badge>
        <a class="underline" href={settingsHref}>Stop it</a>
      </div>
    {:else if !autopilot.settings.account}
      <div class="flex flex-wrap items-center gap-2" data-testid="aimed-run-blocked" data-why="account">
        <Badge size="small" shape="round" color="warning">no account</Badge>
        <a class="underline" href={settingsHref}>Choose one</a>
      </div>
    {:else if windows && !windows.metrics_query}
      <div class="flex flex-wrap items-center gap-2" data-testid="aimed-run-blocked" data-why="metrics">
        <Badge
          size="small"
          shape="round"
          color="warning"
          title="A run on this account paces itself by its windows, read from the metrics query API, and the deployment has none (telemetry.metricsQuery)"
          >no metrics query API</Badge
        >
      </div>
    {:else}
      {#if toGroom.length > 0}
        <label
          class="flex w-fit items-center gap-2"
          title="Also start a session that grooms the unmarked items nobody's on: it asks you what only you can decide, and proposes marking each for you to approve"
        >
          <Checkbox bind:checked={groom} aria-label="Groom them" size="tiny" />
          Groom them ({toGroom.length})
        </label>
      {/if}
      <div class="flex flex-wrap items-center gap-x-4 gap-y-2">
        <Button size="small" shape="round" color="secondary" disabled={busy || disabled} onclick={start}>Run autopilot until it's done</Button>
        <dl class="flex flex-wrap gap-x-4 gap-y-1">
          <div class="flex gap-1">
            <dt class="text-muted">Account</dt>
            <dd data-testid="aimed-run-account">{accountName}</dd>
          </div>
          <div class="flex gap-1" title="As far as a run can be set to go">
            <dt class="text-muted">At most</dt>
            <dd>1 week</dd>
          </div>
          <a class="underline" href={settingsHref}>Settings</a>
        </dl>
      </div>
    {/if}
  </div>
{/if}
