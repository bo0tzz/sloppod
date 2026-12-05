<script lang="ts">
  import { Alert, Button, Checkbox, Field, Heading, Input, Select, Text, toastManager } from '@immich/ui';
  import { onMount, untrack } from 'svelte';
  import { api, type Autopilot, type AutopilotPace, type AutopilotRun, type Credential, type Settings, type StartingGrant, type WorkItem } from '#lib/api.ts';
  import { clockTime } from '#lib/format.ts';
  import ModelField from './ModelField.svelte';
  import PhaseBadge from './PhaseBadge.svelte';

  /**
   * A graph's autopilot (ADR 32): its settings, a run to start or stop, and the runs before. `items` are the graph's, to
   * aim a run at. `onRun` hears the run going (or none) whenever it's looked at, for the page to show elsewhere.
   */
  let {
    graphId,
    items = [],
    onRun,
  }: { graphId: string; items?: WorkItem[]; onRun?: (run: AutopilotRun | null) => void } = $props();

  $effect(() => {
    const run = autopilot?.run ?? null;
    untrack(() => onRun?.(run));
  });

  let autopilot = $state<Autopilot | null>(null);
  let accounts = $state<Credential[]>([]);
  let models = $state<Settings['models']>([]);
  let error = $state<string | null>(null);
  let busy = $state(false);

  let account = $state('');
  let slots = $state('2');
  let model = $state('');
  let extra = $state('');
  /** Extra grants with parameters (a repository, a graph, a token), set through the API: kept as they are. */
  let structured = $state<StartingGrant[]>([]);
  let excluded = $state('');
  let endsAt = $state('');

  const list = (text: string) =>
    text
      .split(/[\s,]+/)
      .map((part) => part.trim())
      .filter(Boolean);

  function fill(loaded: Autopilot) {
    autopilot = loaded;
    const s = loaded.settings;
    account = s.account ?? '';
    slots = String(s.slots);
    model = s.model ?? '';
    const plain = (g: StartingGrant) => !g.params && !g.credential;
    extra = s.grants
      .filter(plain)
      .map((g) => g.capability)
      .join(', ');
    structured = s.grants.filter((g) => !plain(g));
    excluded = s.excluded_paths.join(', ');
    savedForm = formState();
  }

  /** The form as fill() left it, compared as typed rather than parsed, since a saved path may hold a space. */
  let savedForm = $state<string | null>(null);
  const formState = () => JSON.stringify([account, slots, model, extra, excluded]);

  async function load() {
    try {
      const [loaded, credentials, settings] = await Promise.all([api.getAutopilot(graphId), api.listCredentials(), api.getSettings()]);
      accounts = credentials.filter((c) => c.kind === 'claude' || c.kind === 'endpoint');
      models = settings.models;
      fill(loaded);
      error = null;
    } catch (e) {
      error = e instanceof Error ? e.message : String(e);
    }
  }

  $effect(() => {
    if (graphId) void load();
  });

  /** How often the run is looked at again while the page is open: the runtime starts, parks and ends its sessions. */
  const REFRESH_MS = 15_000;

  /** The run going and past runs as they are now, leaving the settings form as the user may be editing it. */
  async function refresh() {
    if (!autopilot || busy) return;
    try {
      const now = await api.getAutopilot(graphId);
      if (autopilot) autopilot = { ...autopilot, windows: now.windows, run: now.run, runs: now.runs };
    } catch {
      // The next refresh tries again.
    }
  }

  onMount(() => {
    const timer = setInterval(() => void refresh(), REFRESH_MS);
    return () => clearInterval(timer);
  });

  /** The end a new run defaults to: tomorrow morning at 07:00. */
  function morning(): string {
    const at = new Date();
    if (at.getHours() >= 7) at.setDate(at.getDate() + 1);
    at.setHours(7, 0, 0, 0);
    const pad = (n: number) => String(n).padStart(2, '0');
    return `${at.getFullYear()}-${pad(at.getMonth() + 1)}-${pad(at.getDate())}T07:00`;
  }
  $effect(() => {
    if (!endsAt) endsAt = morning();
  });

  /** On an account with windows, the end is one of their boundaries: by default the last before tomorrow morning. */
  // Kept by how many windows, since the boundaries move on with the clock while no window is running.
  let windowsPicked = $state<number | null>(null);
  $effect(() => {
    const bounds = autopilot?.windows?.boundaries ?? [];
    if (bounds.length === 0 || (windowsPicked !== null && windowsPicked <= bounds.length)) return;
    const by = new Date(morning()).getTime();
    windowsPicked = Math.max(1, bounds.findLastIndex((b) => Date.parse(b) <= by) + 1);
  });

  /** A boundary as offered: when, how many windows, and whether it spends the next week's. */
  function boundaryLabel(at: string, index: number, weeklyReset: string | null): string {
    const windows = index + 1 === 1 ? '1 window' : `${index + 1} windows`;
    const after = weeklyReset && Date.parse(at) > Date.parse(weeklyReset) ? `, past the weekly reset at ${clockTime(weeklyReset)}` : '';
    return `${clockTime(at)} (${windows}${after})`;
  }

  /** How a run going paces itself, in a line. */
  function paceLine(pace: AutopilotPace): string {
    const rate = pace.rate === null ? 'no rate measured yet' : `${(pace.rate * 100).toFixed(1)}% of the window an hour per session`;
    const room = pace.target === null ? '' : `, room for ${pace.target}`;
    const last = pace.last_window ? ', in its last window' : '';
    const waiting = pace.waiting ? `. Starting nothing now: ${pace.waiting}.` : '.';
    return `Pacing: ${rate}${room}${last}${waiting}`;
  }

  async function act(what: string, change: () => Promise<unknown>) {
    busy = true;
    try {
      await change();
      fill(await api.getAutopilot(graphId));
    } catch (e) {
      toastManager.danger({ title: what, description: e instanceof Error ? e.message : String(e) });
    } finally {
      busy = false;
    }
  }

  /** Whether the settings form differs from what's saved, which is what a run starts with. */
  const unsaved = $derived(savedForm !== null && formState() !== savedForm);

  function save(event: SubmitEvent) {
    event.preventDefault();
    void act("Couldn't save the settings", () =>
      api.saveAutopilotSettings(graphId, {
        account: account || null,
        slots: Number(slots),
        model: model.trim() || null,
        grants: [...structured, ...list(extra).map((capability) => ({ capability }))],
        excluded_paths: list(excluded),
      }),
    );
  }

  /** The item a new run is aimed at, which it goes until is done; none for a run until a time. */
  let aim = $state('');
  /** What a run aimed at `aim` would work through, once loaded: again whenever the graph's items are, as marks, blocks and
   * states change what it needs. */
  let loadedNeeds = $state<{ target: string; items: WorkItem[] } | null>(null);
  const needs = $derived(loadedNeeds && loadedNeeds.target === aim ? loadedNeeds.items : null);
  const aimable = $derived(items.filter((i) => i.state !== 'done' && i.state !== 'dropped'));
  $effect(() => {
    const target = aim;
    void items;
    if (!target) return;
    api
      .autopilotNeeds(graphId, target)
      .then((loaded) => {
        if (aim === target) loadedNeeds = { target, items: loaded.items };
      })
      .catch(() => {});
  });
  const unmarked = $derived((needs ?? []).filter((i) => !i.unattended));
  /** What a grooming session would get ready: the unmarked items nobody's on. */
  const toGroom = $derived(unmarked.filter((i) => i.state === 'open'));
  let groom = $state(true);

  function start(event: SubmitEvent) {
    event.preventDefault();
    const until = aim
      ? { target: aim, groom: groom && toGroom.length > 0 }
      : { ends_at: autopilot?.windows ? autopilot.windows.boundaries[(windowsPicked ?? 1) - 1] : new Date(endsAt).toISOString() };
    void act("Couldn't start the run", async () => {
      const started = await api.startAutopilotRun(graphId, until);
      aim = '';
      if (started.groom_error) toastManager.warning({ title: "The run started, but its grooming session didn't", description: started.groom_error });
    });
  }

  const stop = (run: AutopilotRun, sessions: 'finish' | 'wrap_up' | 'park') =>
    act("Couldn't stop the run", () => api.stopAutopilotRun(run.id, sessions));

  const accountName = (id: string) => accounts.find((a) => a.id === id)?.name ?? 'a deleted account';
  const itemTitle = (id: string | null) => items.find((i) => i.id === id)?.title ?? 'a deleted item';
  function ended(run: AutopilotRun): string {
    if (run.stop_reason === 'done') return `done, ${itemTitle(run.target)} with it`;
    if (run.stop_reason === 'dropped') return `stopped as ${itemTitle(run.target)} was dropped, its sessions wrapped up and parked`;
    if (run.stop_reason === 'ended') return 'ended at its time';
    if (run.released) return 'stopped, its sessions let go';
    return run.stop_requested_at ? 'stopped, its sessions wrapped up and parked' : 'stopped, its sessions parked';
  }
  /** Whether it starts nothing more and has told its sessions to wrap up: 20 minutes before its end, or stopped so. */
  const draining = (run: AutopilotRun) => !!run.stop_requested_at || new Date(run.ends_at).getTime() - Date.now() <= 20 * 60_000;
</script>

{#snippet sessions(run: AutopilotRun)}
  {#if run.sessions.length === 0}
    <Text size="small" color="muted">No sessions.</Text>
  {:else}
    <ul class="flex flex-col gap-1" data-testid="autopilot-run-sessions">
      {#each run.sessions as session (session.session_id)}
        <li class="flex flex-wrap items-center gap-2 text-sm">
          <PhaseBadge phase={session.phase} />
          <a class="underline" href="/sessions/{session.session_id}">{session.title}</a>
          {#if session.item_title && session.item_title !== session.title}
            <Text size="small" color="muted">for {session.item_title}</Text>
          {/if}
          {#if session.woken}<Text size="small" color="muted">woken from an earlier run</Text>{/if}
          {#if session.wrapped_up_at}
            <Text size="small" color="muted" data-testid="autopilot-wrapped-up">wrapped up</Text>
          {:else if session.told_to_wrap_up_at && session.current}
            <Text size="small" color="muted">told to wrap up</Text>
          {/if}
          {#if run.stopped_at && session.current && !session.deleted}<Text size="small" color="muted">held</Text>{/if}
        </li>
      {/each}
    </ul>
  {/if}
{/snippet}

<section class="flex flex-col gap-3" data-testid="autopilot">
  <div class="flex flex-col gap-1">
    <Heading tag="h2" size="tiny">Autopilot</Heading>
    <Text size="small" color="muted">
      While you're away, a run starts sessions for ready items marked unattended, on the account you hand over, until the time you pick, or until an item you aim it at is done. Their
      pull requests are approved once their review passes, and merge when their checks do.
    </Text>
  </div>
  {#if error}
    <Alert color="danger" size="small">{error}</Alert>
  {:else if autopilot}
    {@const run = autopilot.run}
    {@const windows = autopilot.windows}
    {#if run}
      <div class="flex flex-col gap-2 rounded-lg border p-3" data-testid="autopilot-run">
        <Text size="small">
          {#if run.target}
            Aimed at <span data-testid="autopilot-target">{itemTitle(run.target)}</span>: running on {accountName(run.account)} since
            {clockTime(run.started_at)}, until it's done.
          {:else}
            Running on {accountName(run.account)} since {clockTime(run.started_at)}, until {clockTime(run.ends_at)}.
          {/if}
          {#if draining(run)}
            It starts nothing more, and its sessions are wrapping up.
          {/if}
        </Text>
        {#if run.groomer}
          <Text size="small" data-testid="autopilot-groomer">
            <a class="underline" href="/sessions/{run.groomer}">A session is grooming</a> what it needs that isn't marked: approve its proposals to mark them, and the run starts them.
          </Text>
        {/if}
        {#if run.pace}
          <Text size="small" color="muted" data-testid="autopilot-pace">{paceLine(run.pace)}</Text>
        {/if}
        {@render sessions(run)}
        <div class="flex flex-wrap gap-2">
          <Button size="small" shape="round" color="secondary" disabled={busy} onclick={() => stop(run, 'finish')}>
            Stop, let its sessions finish
          </Button>
          {#if !run.stop_requested_at}
            <Button size="small" shape="round" color="secondary" disabled={busy} onclick={() => stop(run, 'wrap_up')} data-testid="autopilot-wrap-up">
              Stop, wrap them up
            </Button>
          {/if}
          <Button size="small" shape="round" color="danger" disabled={busy} onclick={() => stop(run, 'park')}>Stop and park them now</Button>
        </div>
      </div>
    {:else}
      <form class="flex flex-col gap-3 rounded-lg border border-light-200 p-3" onsubmit={start} data-testid="autopilot-start">
        <Heading tag="h3" size="tiny">Start a run</Heading>
        <div class="grid items-start gap-3 sm:grid-cols-2">
          <div>
            <Field label="Aim at" description="An item to work towards: the run starts only what it needs, until it's done.">
              <Select
                options={[{ value: '', label: 'Nothing: every ready item' }, ...aimable.map((i) => ({ value: i.id, label: i.title }))]}
                value={aim}
                onChange={(value) => (aim = String(value))}
              />
            </Field>
          </div>
          {#if aim}
            <!-- An aimed run has no time of its own. -->
          {:else if windows}
            <div>
              <Field label="Until" description="The end of a five-hour window: a run fills the account's windows until then.">
                <Select
                  options={windows.boundaries.map((at, index) => ({
                    value: String(index + 1),
                    label: boundaryLabel(at, index, windows.weekly_reset),
                  }))}
                  value={String(windowsPicked ?? 1)}
                  onChange={(value) => (windowsPicked = Number(value))}
                  />
              </Field>
            </div>
          {:else}
            <div>
              <Field label="Until">
                <Input type="datetime-local" bind:value={endsAt} data-testid="autopilot-ends-at" />
              </Field>
            </div>
          {/if}
        </div>
        <div class="flex flex-wrap items-center gap-3">
          <Button
            type="submit"
            shape="round"
            disabled={busy ||
              unsaved ||
              !autopilot.settings.account ||
              (aim
                ? needs === null || (!!windows && !windows.metrics_query)
                : windows
                  ? !windows.metrics_query || windows.boundaries.length === 0
                  : !endsAt)}
          >
            Start a run
          </Button>
          {#if unsaved}
            <Text size="small" color="muted" data-testid="autopilot-unsaved">Save the settings below first: a run starts with them as saved.</Text>
          {:else if !autopilot.settings.account}
            <Text size="small" color="muted">Choose the account it runs on below, and save it, first.</Text>
          {:else if windows && !windows.metrics_query}
            <Text size="small" color="muted" data-testid="autopilot-no-metrics">
              A run on this account paces itself by its windows, read from the metrics query API, and the deployment has none
              (telemetry.metricsQuery).
            </Text>
          {/if}
        </div>
        {#if aim && needs}
          <div data-testid="autopilot-needs">
            <Text size="small" color="muted">
              It works through {needs.length === 1 ? 'this item' : `these ${needs.length} items`}, as each is ready, until
              {itemTitle(aim)} is done.
              {#if unmarked.length > 0}
                Not marked unattended, so not started, and holding the run up until you mark or finish them:
                {unmarked.map((i) => i.title).join(', ')}.
              {/if}
            </Text>
            {#if toGroom.length > 0}
              <label class="mt-1 flex items-center gap-2 text-sm">
                <Checkbox bind:checked={groom} aria-label="Groom them" size="tiny" />
                Also start a session that grooms {toGroom.length === 1 ? 'it' : 'them'}: it asks you what only you can decide,
                and proposes marking each for you to approve.
              </label>
            {/if}
          </div>
        {/if}
      </form>
    {/if}

    <form class="flex flex-col gap-3 rounded-lg border border-light-200 p-3" onsubmit={save} data-testid="autopilot-settings">
      <Heading tag="h3" size="tiny">Settings</Heading>
      <div class="grid items-start gap-3 sm:grid-cols-2">
        <div>
          <Field label="Account">
            <Select
              options={[{ value: '', label: 'None chosen' }, ...accounts.map((a) => ({ value: a.id, label: a.name }))]}
              value={account}
              onChange={(value) => (account = String(value))}
            />
          </Field>
        </div>
        <div>
          <Field label="Sessions at once"><Input bind:value={slots} inputmode="numeric" data-testid="autopilot-slots" /></Field>
        </div>
        <div>
          <ModelField label="Model" bind:value={model} {models} unset="Agent default" />
        </div>
        <div>
          <Field label="Also grant" description="Capabilities each session starts with beyond its item's, by name.">
            <Input bind:value={extra} placeholder="packages" />
            {#if structured.length > 0}
              <Text size="small" color="muted" data-testid="autopilot-structured-grants">
                And, as set through the API: {structured.map((g) => [g.capability, g.params?.repo ?? g.params?.graph].filter(Boolean).join(' ')).join(', ')}
              </Text>
            {/if}
          </Field>
        </div>
        <div>
          <Field label="Leave out" description="Paths a pull request may touch only with your approval.">
            <Input bind:value={excluded} placeholder="docs/adr/" data-testid="autopilot-excluded" />
          </Field>
        </div>
      </div>
      <div><Button type="submit" shape="round" size="small" disabled={busy}>Save settings</Button></div>
    </form>

    {#if autopilot.runs.length > 0}
      <div class="flex flex-col gap-2" data-testid="autopilot-past-runs">
        <Heading tag="h3" size="tiny">Past runs</Heading>
        {#each autopilot.runs as past (past.id)}
          <div class="flex flex-col gap-1 rounded-lg border p-3">
            <Text size="small">
              {clockTime(past.started_at)} to {clockTime(past.stopped_at ?? past.ends_at)} on {accountName(past.account)}: {ended(past)}.
            </Text>
            {@render sessions(past)}
          </div>
        {/each}
      </div>
    {/if}
  {/if}
</section>
