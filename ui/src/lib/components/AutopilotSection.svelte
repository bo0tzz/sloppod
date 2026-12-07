<script lang="ts">
  import { Alert, Badge, Button, Field, Heading, Icon, Input, Select, Text, toastManager } from '@immich/ui';
  import { mdiChevronRight, mdiInformationOutline } from '@mdi/js';
  import { onMount, untrack } from 'svelte';
  import {
    api,
    type Autopilot,
    type AutopilotRun,
    type AutopilotRunSession,
    type Credential,
    type Settings,
    type StartingGrant,
    type WorkItem,
  } from '#lib/api.ts';
  import { holdsSlot, runState } from '#lib/autopilot.ts';
  import { absoluteTime, clockTime, hoursMinutes } from '#lib/format.ts';
  import { quotas } from '#lib/quotas.svelte.ts';
  import AutopilotPace from './AutopilotPace.svelte';
  import ModelField from './ModelField.svelte';
  import PhaseBadge from './PhaseBadge.svelte';

  /**
   * A graph's autopilot (ADR 32): its settings, a run to start or stop, and the runs before. `items` are the graph's, to
   * name what a run is aimed at. `onRun` hears the run going (or none) whenever it's looked at, for the page to show elsewhere.
   * Kept while hidden, it looks at the run again each time it's `shown`, as one may have started elsewhere meanwhile.
   */
  let {
    graphId,
    items = [],
    shown = true,
    onRun,
  }: { graphId: string; items?: WorkItem[]; shown?: boolean; onRun?: (run: AutopilotRun | null) => void } = $props();

  $effect(() => {
    if (shown) untrack(() => void refresh());
  });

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

  /** Paths may hold a space, so they split only at commas; capabilities split at spaces too. */
  const list = (text: string, separator = /[\s,]+/) =>
    text
      .split(separator)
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

  /** The clock the time left is counted by, moved on each refresh. */
  let now = $state(Date.now());

  onMount(() => {
    const unsubscribe = quotas.subscribe();
    const timer = setInterval(() => {
      now = Date.now();
      void refresh();
    }, REFRESH_MS);
    return () => {
      clearInterval(timer);
      unsubscribe();
    };
  });

  /** The five-hour window of the account a run is on, from its quota. */
  const fiveHour = (account: string) => quotas.list.find((q) => q.credential_id === account)?.windows.find((w) => w.window === 'five_hour') ?? null;

  /** A run's session's flags, as short badges. */
  function sessionFlags(run: AutopilotRun, s: AutopilotRunSession): { flag: string; label: string; help: string }[] {
    const flags = [];
    if (s.woken) flags.push({ flag: 'woken', label: 'woken', help: 'Held from an earlier run, and woken by this one' });
    if (s.wrapped_up_at) flags.push({ flag: 'wrapped_up', label: 'wrapped up', help: `Handed its item back at ${clockTime(s.wrapped_up_at)}` });
    else if (s.told_to_wrap_up_at && s.current) flags.push({ flag: 'told_to_wrap_up', label: 'wrap-up told', help: `Told to wrap up at ${clockTime(s.told_to_wrap_up_at)}` });
    if (run.stopped_at && s.current && !s.deleted) flags.push({ flag: 'held', label: 'held', help: 'Parked and held: only you or the next run wake it' });
    if (!s.current) flags.push({ flag: 'not_current', label: 'not current', help: 'No longer the run’s: let go, settled, woken by you or taken over by a later run' });
    return flags;
  }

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
        excluded_paths: list(excluded, /,/),
      }),
    );
  }

  function start(event: SubmitEvent) {
    event.preventDefault();
    const ends_at = autopilot?.windows ? autopilot.windows.boundaries[(windowsPicked ?? 1) - 1] : new Date(endsAt).toISOString();
    void act("Couldn't start the run", () => api.startAutopilotRun(graphId, { ends_at }));
  }

  const stop = (run: AutopilotRun, sessions: 'finish' | 'wrap_up' | 'park') =>
    act("Couldn't stop the run", () => api.stopAutopilotRun(run.id, sessions));

  const accountName = (id: string) => accounts.find((a) => a.id === id)?.name ?? 'a deleted account';
  const itemTitle = (id: string | null) => items.find((i) => i.id === id)?.title ?? 'a deleted item';

  /** How a past run ended, as a badge; `ended` has the whole of it, for its tooltip. */
  const endings = {
    done: { label: 'done', color: 'success' },
    dropped: { label: 'target dropped', color: 'secondary' },
    ended: { label: 'ended', color: 'info' },
    spent: { label: 'spent', color: 'info' },
    stuck: { label: 'stuck', color: 'warning' },
    stopped: { label: 'stopped', color: 'secondary' },
  } as const;
  function ended(run: AutopilotRun): string {
    if (run.stop_reason === 'done') return `${itemTitle(run.target)} is done`;
    if (run.stop_reason === 'dropped') return `${itemTitle(run.target)} was dropped: its sessions wrapped up and parked`;
    if (run.stop_reason === 'ended') return 'Ended at its time';
    if (run.stop_reason === 'spent') return 'Ended early: its last window was too short for another session';
    if (run.stop_reason === 'stuck') return 'Ended after 12 hours with nothing it could start and nothing of its own to move it';
    if (run.released) return 'Stopped: its sessions let go';
    return run.stop_requested_at ? 'Stopped: its sessions wrapped up and parked' : 'Stopped: its sessions parked';
  }

  /** The items a past run's sessions were on that are done, by the graph's items as they are now. */
  const itemsDone = (run: AutopilotRun) =>
    new Set(run.sessions.flatMap((s) => (s.item_id && items.find((i) => i.id === s.item_id)?.state === 'done' ? [s.item_id] : []))).size;

  /** The past runs whose sessions are shown. */
  let expanded = $state<string[]>([]);
  const toggle = (id: string) => (expanded = expanded.includes(id) ? expanded.filter((e) => e !== id) : [...expanded, id]);
</script>

{#snippet waiting(run: AutopilotRun)}
  {@const groups = [
    { on: 'owner', label: 'On you', help: 'Mark it unattended or finish it', testid: 'autopilot-waiting-on-you' },
    { on: 'session', label: 'On sessions', help: 'A session is on it', testid: 'autopilot-waiting-on-sessions' },
  ].map((g) => ({ ...g, items: (run.waiting_on ?? []).filter((w) => w.on === g.on) }))}
  {#if groups.some((g) => g.items.length > 0)}
    <dl class="flex flex-col gap-1 text-sm" data-testid="autopilot-waiting">
      {#each groups.filter((g) => g.items.length > 0) as group (group.on)}
        <div class="flex flex-wrap items-center gap-2" data-testid={group.testid}>
          <dt class="text-muted w-24 shrink-0 text-xs" title={group.help}>{group.label}</dt>
          <dd class="flex flex-wrap gap-1">
            {#each group.items as w (w.item_id)}
              <a
                class="border-light-300 hover:bg-light-100 rounded-full border px-2 py-0.5 text-xs"
                href={w.on === 'session' && w.session_id ? `/sessions/${w.session_id}` : `/work/${graphId}?item=${encodeURIComponent(w.item_id)}`}
                data-testid="autopilot-waiting-item">{w.title}</a
              >
            {/each}
          </dd>
        </div>
      {/each}
    </dl>
  {/if}
{/snippet}

{#snippet sessions(run: AutopilotRun)}
  {#if run.sessions.length === 0}
    <Text size="small" color="muted" data-testid="autopilot-no-sessions">No sessions</Text>
  {:else}
    <div class="overflow-x-auto">
      <table class="w-full text-sm" data-testid="autopilot-run-sessions">
        <thead>
          <tr class="text-muted text-left text-xs">
            <th class="py-1 pe-3 font-normal">Phase</th>
            <th class="py-1 pe-3 font-normal">Session</th>
            <th class="py-1 pe-3 font-normal">Item</th>
            <th class="py-1 pe-3 text-end font-normal" title="How long it has held one of the run's slots">Slot time</th>
            <th class="py-1 font-normal">Flags</th>
          </tr>
        </thead>
        <tbody>
          {#each run.sessions as session (session.session_id)}
            {@const flags = sessionFlags(run, session)}
            <tr class="border-light-200 border-t align-middle" data-testid="autopilot-run-session" data-session={session.session_id}>
              <td class="py-1 pe-3"><PhaseBadge phase={session.phase} /></td>
              <td class="py-1 pe-3"><a class="underline" href="/sessions/{session.session_id}">{session.title}</a></td>
              <td class="py-1 pe-3" data-testid="autopilot-session-item">
                {#if session.item_id}
                  <a class="underline" href="/work/{graphId}?item={encodeURIComponent(session.item_id)}">{session.item_title ?? itemTitle(session.item_id)}</a>
                {:else}
                  <span class="text-muted">—</span>
                {/if}
              </td>
              <td class="py-1 pe-3 text-end tabular-nums" data-testid="autopilot-session-slot-time">{hoursMinutes(session.slot_seconds ?? 0)}</td>
              <td class="py-1">
                <span class="flex flex-wrap gap-1">
                  {#each flags as flag (flag.flag)}
                    <Badge size="tiny" shape="round" color="secondary" title={flag.help} data-testid="autopilot-session-flag" data-flag={flag.flag}>
                      {flag.label}
                    </Badge>
                  {/each}
                </span>
              </td>
            </tr>
          {/each}
        </tbody>
      </table>
    </div>
  {/if}
{/snippet}

<section class="flex flex-col gap-3" data-testid="autopilot">
  <div class="flex items-center gap-1">
    <Heading tag="h2" size="tiny">Autopilot</Heading>
    <Icon
      icon={mdiInformationOutline}
      size="1rem"
      class="text-muted"
      title="While you're away, a run starts sessions for ready items marked unattended, until a time or an item you aim it at is done. Their pull requests merge once review and checks pass."
      data-testid="autopilot-about"
    />
  </div>
  {#if error}
    <Alert color="danger" size="small">{error}</Alert>
  {:else if autopilot}
    {@const run = autopilot.run}
    {@const windows = autopilot.windows}
    {#if run}
      {@const state = runState(run)}
      {@const window = fiveHour(run.account)}
      <div class="flex flex-col gap-3 rounded-lg border p-3" data-testid="autopilot-run">
        <div class="flex flex-wrap items-center gap-2">
          <Heading tag="h3" size="tiny">Run going</Heading>
          <Badge size="small" shape="round" color={state.color} data-testid="autopilot-state" data-state={state.state}>{state.label}</Badge>
        </div>
        <dl class="grid grid-cols-2 gap-x-4 gap-y-1 text-sm sm:grid-cols-4" data-testid="autopilot-run-figures">
          <div class="flex flex-col">
            <dt class="text-muted text-xs">Account</dt>
            <dd data-testid="autopilot-account">{accountName(run.account)}</dd>
          </div>
          <div class="flex flex-col">
            <dt class="text-muted text-xs">Started</dt>
            <dd data-testid="autopilot-started">{clockTime(run.started_at)}</dd>
          </div>
          {#if run.target}
            <div class="flex flex-col" title="It goes until this item is done">
              <dt class="text-muted text-xs">Target</dt>
              <dd>
                <a class="underline" href="/work/{graphId}?item={encodeURIComponent(run.target)}" data-testid="autopilot-target">{itemTitle(run.target)}</a>
              </dd>
            </div>
          {:else}
            <div class="flex flex-col">
              <dt class="text-muted text-xs">Ends</dt>
              <dd data-testid="autopilot-ends">{clockTime(run.ends_at)}</dd>
            </div>
            <div class="flex flex-col">
              <dt class="text-muted text-xs">Time left</dt>
              <dd data-testid="autopilot-time-left">{hoursMinutes((Date.parse(run.ends_at) - now) / 1000)}</dd>
            </div>
          {/if}
          {#if run.groomer && run.grooming}
            <div class="flex flex-col" title="Grooming what the target needs that isn't marked: approve its proposals to mark them, and the run starts them">
              <dt class="text-muted text-xs">Groomer</dt>
              <dd data-testid="autopilot-groomer"><a class="underline" href="/sessions/{run.groomer}">grooming</a></dd>
            </div>
          {/if}
        </dl>
        {#if window}
          {@const used = Math.min(1, window.utilization ?? 0)}
          <div class="flex flex-col gap-1 text-sm" data-testid="autopilot-window" title={window.resets_at ? `Resets ${absoluteTime(window.resets_at)}` : undefined}>
            <div class="flex flex-wrap items-baseline justify-between gap-x-4">
              <span class="text-muted text-xs">Five-hour window</span>
              <span class="flex gap-3 text-xs">
                <span><span class="text-muted">Used</span> <span data-testid="autopilot-window-used">{Math.round(used * 100)}%</span></span>
                <span><span class="text-muted">Left</span> <span data-testid="autopilot-window-left">{Math.round((1 - used) * 100)}%</span></span>
                {#if window.resets_at}
                  <span><span class="text-muted">Resets</span> <span data-testid="autopilot-window-resets">{clockTime(window.resets_at)}</span></span>
                {/if}
              </span>
            </div>
            <div class="bg-light-200 h-1.5 overflow-hidden rounded-full">
              <div class="bg-primary h-full rounded-full" style:width="{used * 100}%"></div>
            </div>
          </div>
        {/if}
        {#if run.pace}
          <AutopilotPace pace={run.pace} taken={run.sessions.filter(holdsSlot).length} slots={autopilot.settings.slots} />
        {/if}
        {@render waiting(run)}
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
        <div class="flex items-center gap-1">
          <Heading tag="h3" size="tiny">Start a run</Heading>
          <Icon
            icon={mdiInformationOutline}
            size="1rem"
            class="text-muted"
            title="To run until one item is done, start a session for it, or open it if it's under way: one that waits on others offers a run aimed at it."
          />
        </div>
        <div class="grid items-start gap-3 sm:grid-cols-2">
          {#if windows}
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
              (windows ? !windows.metrics_query || windows.boundaries.length === 0 : !endsAt)}
          >
            Start a run
          </Button>
          {#if unsaved}
            <Badge size="small" shape="round" color="warning" title="A run starts with the settings as saved: save them first" data-testid="autopilot-unsaved">
              unsaved settings
            </Badge>
          {:else if !autopilot.settings.account}
            <Badge size="small" shape="round" color="warning" title="Choose the account it runs on in the settings, and save them" data-testid="autopilot-no-account">
              no account
            </Badge>
          {:else if windows && !windows.metrics_query}
            <Badge
              size="small"
              shape="round"
              color="warning"
              title="A run on this account paces itself by its windows, read from the metrics query API, and the deployment has none (telemetry.metricsQuery)"
              data-testid="autopilot-no-metrics"
            >
              no metrics query API
            </Badge>
          {/if}
        </div>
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
          <Field label="Leave out" description="Paths a pull request may touch only with your approval, separated by commas.">
            <Input bind:value={excluded} placeholder="docs/adr/" data-testid="autopilot-excluded" />
          </Field>
        </div>
      </div>
      <div><Button type="submit" shape="round" size="small" disabled={busy}>Save settings</Button></div>
    </form>

    {#if autopilot.runs.length > 0}
      <div class="flex flex-col gap-2" data-testid="autopilot-past-runs">
        <Heading tag="h3" size="tiny">Past runs</Heading>
        <div class="overflow-x-auto">
          <table class="w-full text-sm">
            <thead>
              <tr class="text-muted text-left text-xs">
                <th class="py-1 pe-3 font-normal">Started</th>
                <th class="py-1 pe-3 font-normal">Ended</th>
                <th class="py-1 pe-3 font-normal">How</th>
                <th class="py-1 pe-3 font-normal">Account</th>
                <th class="py-1 pe-3 text-end font-normal">Sessions</th>
                <th class="py-1 pe-3 text-end font-normal" title="Items its sessions were on that are done now">Done</th>
                <th class="py-1 text-end font-normal" title="Sessions that handed their item back unfinished">Wrapped up</th>
              </tr>
            </thead>
            <tbody>
              {#each autopilot.runs as past (past.id)}
                {@const reason = past.stop_reason ?? 'stopped'}
                {@const open = expanded.includes(past.id)}
                {@const stuck = past.stop_reason === 'stuck' && (past.waiting_on?.length ?? 0) > 0}
                <tr class="border-light-200 border-t align-middle" data-testid="autopilot-past-run" data-run={past.id}>
                  <td class="py-1 pe-3 tabular-nums" data-testid="autopilot-past-started">{clockTime(past.started_at)}</td>
                  <td class="py-1 pe-3 tabular-nums" data-testid="autopilot-past-ended">{clockTime(past.stopped_at ?? past.ends_at)}</td>
                  <td class="py-1 pe-3">
                    <Badge
                      size="tiny"
                      shape="round"
                      color={endings[reason].color}
                      title={ended(past)}
                      data-testid="autopilot-past-how"
                      data-reason={reason}
                    >
                      {endings[reason].label}
                    </Badge>
                  </td>
                  <td class="py-1 pe-3" data-testid="autopilot-past-account">{accountName(past.account)}</td>
                  <td class="py-1 pe-3 text-end tabular-nums">
                    {#if past.sessions.length > 0}
                      <button
                        type="button"
                        class="inline-flex items-center underline"
                        aria-expanded={open}
                        aria-label="{past.sessions.length} sessions"
                        onclick={() => toggle(past.id)}
                        data-testid="autopilot-past-sessions"
                      >
                        {past.sessions.length}
                        <Icon icon={mdiChevronRight} size="1rem" class="transition-transform {open ? 'rotate-90' : ''}" aria-hidden />
                      </button>
                    {:else}
                      <span data-testid="autopilot-past-sessions">0</span>
                    {/if}
                  </td>
                  <td class="py-1 pe-3 text-end tabular-nums" data-testid="autopilot-past-done">{itemsDone(past)}</td>
                  <td class="py-1 text-end tabular-nums" data-testid="autopilot-past-wrapped-up">{past.sessions.filter((s) => s.wrapped_up_at).length}</td>
                </tr>
                {#if stuck || open}
                  <tr data-testid="autopilot-past-run-detail" data-run={past.id}>
                    <td colspan="7" class="pb-2 ps-4">
                      <div class="flex flex-col gap-2">
                        {#if stuck}
                          {@render waiting(past)}
                        {/if}
                        {#if open}
                          {@render sessions(past)}
                        {/if}
                      </div>
                    </td>
                  </tr>
                {/if}
              {/each}
            </tbody>
          </table>
        </div>
      </div>
    {/if}
  {/if}
</section>
