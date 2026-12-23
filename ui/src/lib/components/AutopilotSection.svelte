<script lang="ts">
  import { Alert, Badge, Button, Checkbox, Field, Heading, Icon, Input, Select, Text, toastManager } from '@immich/ui';
  import { mdiChevronRight, mdiInformationOutline } from '@mdi/js';
  import { onMount, untrack } from 'svelte';
  import {
    api,
    type Autopilot,
    type AutopilotResetExpiry,
    type AutopilotRun,
    type AutopilotRunSession,
    type AutopilotSuggestionCaps,
    type AutopilotWindows,
    type Credential,
    type Settings,
    type StartingGrant,
    type WorkItem,
  } from '#lib/api.ts';
  import { holdsSlot, runState, weekShare } from '#lib/autopilot.ts';
  import { clockTime, hoursMinutes } from '#lib/format.ts';
  import AutopilotEstimateWhy from './AutopilotEstimateWhy.svelte';
  import AutopilotPace from './AutopilotPace.svelte';
  import AutopilotWindow from './AutopilotWindow.svelte';
  import ModelField from './ModelField.svelte';
  import RepoGrantRows from './RepoGrantRows.svelte';
  import type { RepoRow, TokenChoice } from './StartingCard.svelte';
  import { reachedAs, refreshedToken, tokenChoice, withToken } from '#lib/repos.ts';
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
  /** The repositories each session gets, each acting as the GitHub App or one of the user's tokens. */
  let repoRows = $state<RepoRow[]>([]);
  let nextRow = 0;
  /** The user's GitHub tokens, and what the App reaches (none if that can't be listed). */
  let tokens = $state<TokenChoice[]>([]);
  let appRepos = $state<string[]>([]);
  /** Other grants with parameters (a graph, an offered server), set through the API: kept as they are. */
  let structured = $state<StartingGrant[]>([]);
  let excluded = $state('');
  let autoApprove = $state(true);
  let digest = $state(true);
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
    const repoGrant = (g: StartingGrant) => g.capability === 'repo' && !!g.params?.repo;
    repoRows = s.grants.filter(repoGrant).map((g) => ({
      id: nextRow++,
      repo: g.params?.repo ?? '',
      credential: g.credential ?? null,
      named: g.params?.branches === 'named',
    }));
    structured = s.grants.filter((g) => !plain(g) && !repoGrant(g));
    excluded = s.excluded_paths.join(', ');
    autoApprove = s.auto_approve ?? true;
    digest = s.digest ?? true;
    savedForm = formState();
  }

  /** The form as fill() left it, compared as typed rather than parsed, since a saved path may hold a space. */
  let savedForm = $state<string | null>(null);
  const formState = () =>
    JSON.stringify([account, slots, model, extra, excluded, autoApprove, digest, repoRows.map((r) => [r.repo, r.credential, !!r.named])]);

  /** A row's grant: its repository, acting as its token if it has one, and naming its own branches if it did. */
  const repoGrant = (row: RepoRow): StartingGrant => ({
    capability: 'repo',
    params: row.named ? { repo: row.repo, branches: 'named' } : { repo: row.repo },
    ...(row.credential ? { credential: row.credential } : {}),
  });

  /** The repositories the graph's issues and pull requests are in, the most linked first: offered first. */
  const graphRepos = $derived.by(() => {
    const counts = new Map<string, number>();
    for (const item of items)
      for (const repo of new Set(
        item.links.filter((l) => l.kind === 'issue' || l.kind === 'pull_request').map((l) => l.target.split('#')[0]),
      ))
        counts.set(repo, (counts.get(repo) ?? 0) + 1);
    return [...counts].sort((a, b) => b[1] - a[1]).map(([repo]) => repo);
  });

  /** `repo` as the App or a token reaches it, so a row keeps its repository when it changes who it acts as; else ''. */
  function reachedBy(credential: string | null, repo: string): string {
    if (!repo) return '';
    const token = tokens.find((t) => t.id === credential);
    if (token) return reachedAs(token, repo) ?? '';
    return appRepos.find((r) => r.toLowerCase() === repo.toLowerCase()) ?? '';
  }

  function changeRow(id: number, change: Partial<RepoRow>) {
    repoRows = repoRows.map((row) => (row.id === id ? { ...row, ...change } : row));
  }

  /** A token read again: a repository picked with it is spelled as it lists it, or unpicked if it no longer reaches it. */
  function applyRefreshed(fresh: TokenChoice | null) {
    if (!fresh) return;
    tokens = withToken(tokens, fresh);
    repoRows = repoRows.map((row) =>
      row.credential === fresh.id && row.repo ? { ...row, repo: reachedAs(fresh, row.repo) ?? '' } : row,
    );
  }

  async function load() {
    try {
      const [loaded, credentials, settings] = await Promise.all([api.getAutopilot(graphId), api.listCredentials(), api.getSettings()]);
      accounts = credentials.filter((c) => c.kind === 'claude' || c.kind === 'endpoint');
      tokens = credentials.filter((c) => c.kind === 'github-user').map(tokenChoice);
      // Without the App's list, a repository can still be given to a token.
      api.listRepos().then(
        (listed) => (appRepos = listed),
        () => (appRepos = []),
      );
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
    const timer = setInterval(() => {
      now = Date.now();
      void refresh();
    }, REFRESH_MS);
    return () => clearInterval(timer);
  });

  /** A link to the run's waiting list (the home card's "on you") lands on it once the run has loaded, which is after the page's scroll. */
  let landed = false;
  $effect(() => {
    if (landed || !autopilot?.run?.waiting_on?.length || location.hash !== '#autopilot-waiting') return;
    landed = true;
    document.getElementById('autopilot-waiting')?.scrollIntoView({ block: 'center' });
  });

  /** A run's session's flags, as short badges. */
  function sessionFlags(run: AutopilotRun, s: AutopilotRunSession): { flag: string; label: string; help: string }[] {
    const flags = [];
    if (s.woken) flags.push({ flag: 'woken', label: 'woken', help: 'Held from an earlier run, and woken by this one' });
    if (s.wrapped_up_at) flags.push({ flag: 'wrapped_up', label: 'wrapped up', help: `Handed its item back at ${clockTime(s.wrapped_up_at)}` });
    else if (s.told_to_wrap_up_at && s.current) flags.push({ flag: 'told_to_wrap_up', label: 'wrap-up told', help: `Told to wrap up at ${clockTime(s.told_to_wrap_up_at)}` });
    if (run.stopped_at && s.current && !s.deleted) flags.push({ flag: 'held', label: 'held', help: 'Held to the run: news about its own work (its pull request or proposal) wakes it to deal with that; anything else waits for you or the next run' });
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
  /** Or a held reset's expiry, picked by when it is; null for a boundary. */
  let expiryPicked = $state<string | null>(null);
  $effect(() => {
    const expiries = autopilot?.windows?.reset_expiries ?? [];
    if (expiryPicked !== null && !expiries.some((e) => e.at === expiryPicked)) expiryPicked = null;
  });

  /** The ends offered, soonest first: the boundaries, as how many windows, and the held resets' expiries. */
  function endOptions(windows: AutopilotWindows): { value: string; label: string; at: number }[] {
    const bounds = windows.boundaries.map((at, index) => ({ value: String(index + 1), label: boundaryLabel(at, index, windows), at: Date.parse(at) }));
    const expiries = (windows.reset_expiries ?? []).map((e) => ({ value: `reset:${e.at}`, label: expiryLabel(e), at: Date.parse(e.at) }));
    return [...bounds, ...expiries].sort((a, b) => a.at - b.at);
  }

  /** A held reset's expiry as offered: lost unless used by then, which only the owner does. */
  function expiryLabel(expiry: AutopilotResetExpiry): string {
    const resets = expiry.count === 1 ? 'your reset expires' : `${expiry.count} of your resets expire`;
    return `Until ${resets} on ${clockTime(expiry.at)}${expiry.caps ? ` ~${weekShare(estimate(expiry.caps))} of the week` : ''}`;
  }

  /** The picked end's caps, a boundary's or an expiry's. */
  function pickedCaps(windows: AutopilotWindows): AutopilotSuggestionCaps | null {
    if (expiryPicked !== null) return windows.reset_expiries?.find((e) => e.at === expiryPicked)?.caps ?? null;
    return windows.projection?.caps[(windowsPicked ?? 1) - 1] ?? null;
  }

  /** A boundary as offered: when, how many windows, whether it spends the next week's, and how much of the week it could use. */
  function boundaryLabel(at: string, index: number, windows: AutopilotWindows): string {
    const count = index + 1 === 1 ? '1 window' : `${index + 1} windows`;
    const reset = windows.weekly_reset;
    const after = reset && Date.parse(at) > Date.parse(reset) ? `, past the weekly reset at ${clockTime(reset)}` : '';
    const caps = windows.projection?.caps[index];
    return `${clockTime(at)} (${count}${after})${caps ? ` ~${weekShare(estimate(caps))} of the week` : ''}`;
  }

  /** A projection's estimate: the cap that binds. */
  const estimate = (caps: AutopilotSuggestionCaps) => caps[caps.binding] ?? caps.windows;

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
        grants: [
          ...repoRows.filter((row) => row.repo).map(repoGrant),
          ...structured,
          ...list(extra).map((capability) => ({ capability })),
        ],
        excluded_paths: list(excluded, /,/),
        auto_approve: autoApprove,
        digest,
      }),
    );
  }

  function start(event: SubmitEvent) {
    event.preventDefault();
    const ends_at = autopilot?.windows
      ? (expiryPicked ?? autopilot.windows.boundaries[(windowsPicked ?? 1) - 1])
      : new Date(endsAt).toISOString();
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

{#snippet waiting(run: AutopilotRun, id?: string)}
  {@const groups = [
    { on: 'owner', label: 'On you', help: 'Mark it unattended or finish it', testid: 'autopilot-waiting-on-you' },
    { on: 'session', label: 'On sessions', help: 'A session is on it', testid: 'autopilot-waiting-on-sessions' },
    { on: 'time', label: 'On a date', help: 'Only a time blocker holds it: it is ready once its time comes', testid: 'autopilot-waiting-on-time' },
  ].map((g) => ({ ...g, items: (run.waiting_on ?? []).filter((w) => w.on === g.on) }))}
  {#if groups.some((g) => g.items.length > 0)}
    <dl class="flex flex-col gap-1 text-sm" {id} data-testid="autopilot-waiting">
      {#each groups.filter((g) => g.items.length > 0) as group (group.on)}
        <div class="flex flex-wrap items-center gap-2" data-testid={group.testid}>
          <dt class="text-muted w-24 shrink-0 text-xs" title={group.help}>{group.label}</dt>
          <dd class="flex flex-wrap gap-1">
            {#each group.items as w (w.item_id)}
              <a
                class="border-light-300 hover:bg-light-100 rounded-full border px-2 py-0.5 text-xs"
                href={w.on === 'session' && w.session_id ? `/sessions/${w.session_id}` : `/work/${graphId}?item=${encodeURIComponent(w.item_id)}`}
                data-testid="autopilot-waiting-item">{w.title}{#if w.until}<span class="text-muted">&nbsp;· {clockTime(w.until)}</span>{/if}</a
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
        <AutopilotWindow account={run.account} />
        {#if run.pace}
          <AutopilotPace pace={run.pace} taken={run.sessions.filter(holdsSlot).length} slots={autopilot.settings.slots} />
        {/if}
        {@render waiting(run, 'autopilot-waiting')}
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
              <Field label="Until" description="The end of a five-hour window, or when a reset the account holds expires: a run fills the account's windows until then. It never uses a reset: that stays yours to do.">
                <Select
                  options={endOptions(windows).map(({ value, label }) => ({ value, label }))}
                  value={expiryPicked === null ? String(windowsPicked ?? 1) : `reset:${expiryPicked}`}
                  onChange={(value) => {
                    if (value.startsWith('reset:')) expiryPicked = value.slice('reset:'.length);
                    else [expiryPicked, windowsPicked] = [null, Number(value)];
                  }}
                  />
              </Field>
            </div>
            {#if windows.projection}
              {@const projection = windows.projection}
              {@const caps = pickedCaps(windows)}
              <div class="flex flex-col gap-1.5 text-sm" data-testid="autopilot-projection">
                <dl class="grid grid-cols-[auto_1fr] items-baseline gap-x-3 gap-y-0.5">
                  <dt class="text-muted">Week left</dt>
                  <dd class="flex items-center gap-2" data-testid="autopilot-projection-left">
                    <div class="bg-light-200 h-1 grow overflow-hidden rounded-full">
                      <div class="bg-primary h-full rounded-full" style:width="{Math.min(100, projection.left * 100)}%"></div>
                    </div>
                    <span>{weekShare(projection.left)}</span>
                  </dd>
                  <dt class="text-muted" title={caps ? 'Of the week, the least of its caps' : 'Past the weekly reset, it spends the next week’s'}>Estimate</dt>
                  <dd class="text-end" data-testid="autopilot-projection-estimate">{caps ? `~${weekShare(estimate(caps))}` : '—'}</dd>
                </dl>
                {#if caps}
                  <AutopilotEstimateWhy
                    {caps}
                    slots={projection.slots}
                    ready={projection.ready}
                    rate_per_session={projection.rate_per_session}
                    other_use_per_hour={projection.other_use_per_hour}
                    need={projection.need}
                    testid="autopilot-projection"
                  />
                {/if}
              </div>
            {/if}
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
        <div class="flex flex-col gap-1 sm:col-span-2" data-testid="autopilot-repositories">
          <Text size="small" class="font-medium">Repositories</Text>
          <Text size="small" color="muted">Each session gets these beyond its item's, acting as the GitHub App or one of your GitHub tokens.</Text>
            <RepoGrantRows
              rows={repoRows}
              {tokens}
              repos={appRepos}
              preferred={graphRepos}
              testid="autopilot"
              onAdd={() => (repoRows = [...repoRows, { id: nextRow++, repo: '', credential: null }])}
              onRemove={(id) => (repoRows = repoRows.filter((row) => row.id !== id))}
              onRepo={(id, repo) => changeRow(id, { repo })}
              onIdentity={(id, credential) => {
                const repo = repoRows.find((row) => row.id === id)?.repo ?? '';
                changeRow(id, { credential, repo: reachedBy(credential, repo) });
                // It may reach repositories now that it didn't when it was last read.
                if (credential) void refreshedToken(credential).then(applyRefreshed);
              }}
            />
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
        {#if autoApprove}
          <div>
            <Field label="Leave out" description="Paths a pull request may touch only with your approval, separated by commas.">
              <Input bind:value={excluded} placeholder="docs/adr/" data-testid="autopilot-excluded" />
            </Field>
          </div>
        {/if}
      </div>
      <label class="flex items-center gap-2 text-sm">
        <Checkbox bind:checked={autoApprove} aria-label="Approve the run's pull requests" size="tiny" data-testid="autopilot-auto-approve" />
        Approve the run's pull requests and stacks once their review passes, to merge when their checks pass. Off, each
        waits for you, and an item that waits on one doesn't start until you merge it
      </label>
      <label class="flex items-center gap-2 text-sm">
        <Checkbox bind:checked={digest} aria-label="End each run with a digest" size="tiny" data-testid="autopilot-digest" />
        End each run with a digest: one more session, in the last window's margin, writes what the run's list can't say
      </label>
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
                <th class="py-1 pe-3 text-end font-normal" title="Sessions that handed their item back unfinished">Wrapped up</th>
                <th class="py-1 font-normal"><span class="sr-only">View</span></th>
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
                  <td class="py-1 pe-3 text-end tabular-nums" data-testid="autopilot-past-wrapped-up">{past.sessions.filter((s) => s.wrapped_up_at).length}</td>
                  <td class="py-1 text-end">
                    <a class="underline" href="/?run={encodeURIComponent(past.id)}" title="What it did, on the dashboard, with its digest" data-testid="autopilot-past-view">
                      {past.digest ? 'Digest' : 'View'}
                    </a>
                  </td>
                </tr>
                {#if stuck || open}
                  <tr data-testid="autopilot-past-run-detail" data-run={past.id}>
                    <td colspan="8" class="pb-2 ps-4">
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
