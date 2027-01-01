<script lang="ts">
  import { Icon, Text } from '@immich/ui';
  import {
    mdiChevronDown,
    mdiChevronRight,
    mdiFileTreeOutline,
    mdiMessageTextOutline,
    mdiPin,
    mdiSourceBranch,
    mdiTimerSandComplete,
    mdiTrayFull,
    mdiWrenchOutline,
  } from '@mdi/js';
  import { goto } from '$app/navigation';
  import type { Doing, Session } from '#lib/api.ts';
  import { absoluteTime, bytes, clockTime, CONTEXT_FULL, plainLine, timeAgo, tokens } from '#lib/format.ts';
  import { openMenu } from '#lib/menu.ts';
  import { finishing, unread, waitingParts } from '#lib/presentation.ts';
  import { sessionActions } from '#lib/session-actions.ts';
  import { tagFilter } from '#lib/tags.svelte.ts';
  import PhaseBadge from './PhaseBadge.svelte';
  import RepoName from './RepoName.svelte';
  import TagFilter from './TagFilter.svelte';

  let {
    sessions: all,
    activeId,
    compact = false,
    unknown = false,
    only,
    skip = [],
    testid = 'session-list',
  }: {
    sessions: Session[];
    activeId?: string;
    compact?: boolean;
    unknown?: boolean;
    /** Only this group of running sessions, as cards, with no tag filter and nothing put aside: a dashboard's section. */
    only?: 'waiting' | 'working';
    /** Groups of running sessions the page shows already, as the dashboard on a phone does. */
    skip?: ('waiting' | 'working')[];
    testid?: string;
  } = $props();

  // Narrowed to the tags chosen (ADR 31), parked sessions included: finding one again later is what tags are for. A
  // section of the dashboard shows everything in it.
  const sessions = $derived(only ? all : tagFilter.apply(all));
  // The repository's tag says what the line under the title already does.
  const shownTags = (session: Session) => session.tags.filter((tag) => tag.name.toLowerCase() !== session.repo?.toLowerCase());
  // A session at work is active at every tool call, so going by its last activity, as the rest of the list does, would
  // shuffle the running ones (and the row under the pointer) all the time. They go by when they were started instead,
  // the newest first, pinned ones still leading, and sub-sessions under their parent the same, in every group. The id
  // settles a tie, as sub-sessions spawned together can have, so activity can't.
  const steady = (a: Session, b: Session): number =>
    Number(Boolean(b.pinned)) - Number(Boolean(a.pinned)) ||
    Date.parse(b.created_at) - Date.parse(a.created_at) ||
    a.id.localeCompare(b.id);
  // Sub-sessions are listed under their parent, and a tree counts as running while any of it is.
  const children = $derived.by(() => {
    const ids = new Set(sessions.map((session) => session.id));
    const byParent = new Map<string, Session[]>();
    for (const session of sessions) {
      if (session.parent_id && ids.has(session.parent_id)) {
        byParent.set(session.parent_id, [...(byParent.get(session.parent_id) ?? []), session]);
      }
    }
    for (const list of byParent.values()) list.sort(steady);
    return byParent;
  });
  const roots = $derived(sessions.filter((session) => !session.parent_id || !sessions.some((s) => s.id === session.parent_id)));
  const isRunning = (session: Session): boolean =>
    session.phase !== 'parked' || (children.get(session.id) ?? []).some(isRunning);
  // What the user does first: a session with something open for them (a question, a permission request, a proposal, a
  // highlight), then one at work, then the rest (#445). A tree goes by its most urgent session.
  const rank = (session: Session): number => {
    const own =
      session.phase === 'waiting' ||
      Object.values(session.waiting ?? {}).some((count) => count > 0)
        ? 0
        : session.phase === 'working' || session.phase === 'starting'
          ? 1
          : 2;
    return Math.min(own, ...(children.get(session.id) ?? []).map(rank));
  };
  // A parked or settled session that something waits in, such as a snoozed highlight come back, or whose agent's last
  // reply the user hasn't read, is listed with the running ones rather than put aside, or it would wait out of sight.
  const isListed = (session: Session): boolean => isRunning(session) || rank(session) === 0 || unread(session);
  const running = $derived(
    roots.filter(isListed).sort((a, b) => rank(a) - rank(b) || (rank(a) < 2 ? steady(a, b) : 0)),
  );
  // Declared done by their agents, they're on their way to Done once quiet with their pull requests landed; settled
  // ones kept here until read are done already.
  const isFinished = (session: Session): boolean => Boolean(finishing(session) || session.settled_at);
  const groups = $derived(
    [
      { key: 'waiting', title: 'Waiting on you', sessions: running.filter((s) => rank(s) === 0) },
      { key: 'working', title: 'Working', sessions: running.filter((s) => rank(s) === 1) },
      { key: 'rest', title: 'Other', sessions: running.filter((s) => rank(s) === 2 && !isFinished(s)) },
      { key: 'finished', title: 'Finished', sessions: running.filter((s) => rank(s) === 2 && isFinished(s)) },
    ].filter((group) => group.sessions.length > 0 && (!only || group.key === only) && !skip.includes(group.key as 'waiting' | 'working')),
  );
  // Only told apart by a heading when there's more than one group; a long working group can be folded away.
  const FOLDABLE = 5;
  let workingFolded = $state(false);
  const stopped = $derived(roots.filter((session) => !isListed(session)));
  // Settled ones, whose pull requests have all landed or that declared themselves done (#509), are done rather than
  // put aside, so they're kept apart.
  // Archived ones (ADR 25) are kept apart from both, folded away until asked for.
  const archived = $derived(stopped.filter((session) => session.archived_at));
  const parked = $derived(stopped.filter((session) => !session.settled_at && !session.archived_at));
  const done = $derived(stopped.filter((session) => session.settled_at && !session.archived_at));
  let archivedShown = $state(false);

  // As cards (the list page, not the sidebar), a running session says what it's doing and what waits on the user in
  // it, so it can be followed without opening it, and its sub-sessions are folded under it into a line saying how they
  // stand.
  const live = (session: Session) => session.phase !== 'parked' && session.phase !== 'stopped';
  // A message's start is Markdown; a tool call's title is shown as the agent gave it.
  const doingText = (doing: Doing) => (doing.kind === 'message' ? plainLine(doing.text) : doing.text);
  let unfolded = $state<Record<string, boolean>>({});
  const subSummary = (session: Session): string => {
    const all = (s: Session): Session[] => (children.get(s.id) ?? []).flatMap((child) => [child, ...all(child)]);
    const tree = all(session);
    const waiting = tree.filter((s) => s.phase === 'waiting' || waitingParts(s.waiting).length > 0).length;
    const working = tree.filter((s) => s.phase === 'working' || s.phase === 'starting').length;
    return [
      `${tree.length} ${tree.length === 1 ? 'sub-session' : 'sub-sessions'}`,
      waiting ? `${waiting} waiting on you` : '',
      working ? `${working} working` : '',
    ]
      .filter(Boolean)
      .join(' · ');
  };

  let container = $state<HTMLElement>();

  /** Arrow keys move between the rows, in the order they're shown, sub-sessions included. */
  function onkeydown(event: KeyboardEvent) {
    const step = { ArrowDown: 1, ArrowUp: -1 }[event.key];
    if (!step || event.altKey || event.ctrlKey || event.metaKey || event.shiftKey) return;
    const rows = [...(container?.querySelectorAll<HTMLElement>('[data-testid="session-row"]') ?? [])];
    const index = rows.indexOf(event.target as HTMLElement);
    if (index === -1) return;
    event.preventDefault();
    rows[Math.min(Math.max(index + step, 0), rows.length - 1)].focus();
  }

  /** A session's lifecycle actions (ADR 25), on a right click or the keyboard's menu key. */
  function oncontextmenu(event: MouseEvent, session: Session) {
    event.preventDefault();
    const deleted = () => {
      if (session.id === activeId) void goto('/');
    };
    void openMenu(event.currentTarget as HTMLElement, sessionActions(session, { deleted }), event.button !== 2, 'top-left');
  }

  let now = $state(Date.now());
  $effect(() => {
    const timer = setInterval(() => (now = Date.now()), 30_000);
    return () => clearInterval(timer);
  });
</script>

{#snippet row(session: Session)}
  {@const active = session.id === activeId}
  <li>
    <a
      href="/sessions/{session.id}"
      aria-current={active ? 'page' : undefined}
      data-testid="session-row"
      oncontextmenu={(event) => oncontextmenu(event, session)}
      class="flex flex-col gap-1 transition-colors {compact
        ? 'rounded-xl px-3 py-2'
        : 'border-light-200 bg-light-50 rounded-2xl border px-4 py-3'} {active
        ? 'bg-primary/10 text-primary'
        : 'hover:bg-light-100'}"
    >
      <div class="flex items-center gap-2">
        {#if unread(session)}
          <span class="bg-primary size-2 shrink-0 rounded-full" role="img" title="Unread reply" aria-label="Unread reply" data-testid="session-unread"></span>
        {/if}
        {#if session.pinned}
          <Icon icon={mdiPin} size="1em" class="text-muted shrink-0" aria-label="Pinned" data-testid="session-pinned" />
        {/if}
        <span class="min-w-0 grow truncate font-medium {compact ? 'text-sm' : ''}">
          {session.title || 'New session'}
        </span>
        {#if session.limited_until}
          <span class="text-warning shrink-0" title="Waiting for the usage limit; carries on at {clockTime(session.limited_until, now)}" data-testid="session-limited">
            <Icon icon={mdiTimerSandComplete} size="1.1em" aria-label="Waiting for the usage limit" />
          </span>
        {/if}
        <PhaseBadge phase={session.phase} commands={session.commands} commandLines={session.command_lines} waiting={session.waiting} archived={Boolean(session.archived_at)} finished={finishing(session)} {unknown} />
      </div>
      <div class="text-muted flex min-w-0 items-center gap-1.5 text-xs">
        {#if session.repo}
          <Icon icon={mdiSourceBranch} size="1.1em" class="shrink-0" aria-hidden />
          <RepoName repo={session.repo} title={session.branch ?? undefined} />
          <span aria-hidden="true">·</span>
        {/if}
        <time class="shrink-0" datetime={session.active_at} title={absoluteTime(session.active_at)}>
          {timeAgo(session.active_at, now)}
        </time>
        {#if session.disk}
          <span aria-hidden="true">·</span>
          <span class="shrink-0" title="{bytes(session.disk.used)} of {bytes(session.disk.size)} of its volume used" data-testid="session-disk">{bytes(session.disk.used)}</span>
        {/if}
        {#if session.context && session.context.used >= CONTEXT_FULL}
          <span aria-hidden="true">·</span>
          <span class="text-warning shrink-0" title="{tokens(session.context.used)} of {tokens(session.context.size)} tokens of context used" data-testid="session-context">{tokens(session.context.used)}{compact ? '' : ' context'}</span>
        {/if}
        {#if session.phase === 'parked' && !session.archived_at && session.unpushed_work?.length}
          <span aria-hidden="true">·</span>
          <span class="text-warning shrink-0" title="Work not pushed in {session.unpushed_work.map((checkout) => checkout.path).join(', ')}: it isn't archived by itself" data-testid="session-unpushed">unpushed work</span>
        {/if}
        {#if session.parent_id && session.model}
          <span aria-hidden="true">·</span>
          <span class="truncate" title="Runs on {session.model}" data-testid="session-model">{session.model}</span>
        {/if}
      </div>
      {#if session.status}
        <!-- What the agent says it's working on (ADR 35), with its age: the runtime's own state around it wins where they disagree. -->
        <p class="flex min-w-0 items-baseline gap-1.5 {compact ? 'text-xs' : 'text-sm'}" data-testid="session-status">
          <span class="min-w-0 {compact ? 'text-muted truncate' : 'line-clamp-2'}" title={session.status.text} data-testid="session-status-text">{session.status.text}</span>
          <time class="text-muted shrink-0 text-xs" datetime={session.status.at} title="Status set {absoluteTime(session.status.at)}">{timeAgo(session.status.at, now)}</time>
        </p>
      {/if}
      {#if !compact}
        {#if session.plan && !session.settled_at}
          {@const plan = session.plan}
          <div class="flex min-w-0 items-center gap-2 text-xs" data-testid="session-plan">
            <div
              class="bg-light-200 h-1.5 w-20 shrink-0 overflow-hidden rounded-full"
              role="progressbar"
              aria-label="Plan"
              aria-valuemin={0}
              aria-valuemax={plan.total}
              aria-valuenow={plan.done}
            >
              <div class="bg-primary h-full rounded-full" style:width="{(100 * plan.done) / plan.total}%"></div>
            </div>
            <span class="text-muted shrink-0" data-testid="session-plan-count">{plan.done}/{plan.total}</span>
            {#if plan.current}
              <span class="text-muted min-w-0 truncate" title={plan.current} data-testid="session-plan-current">{plan.current}</span>
            {/if}
          </div>
        {/if}
        {@const open = waitingParts(session.waiting)}
        {#if open.length > 0}
          <p class="text-warning truncate text-sm" data-testid="session-waiting">Waiting on you: {open.join(', ')}</p>
        {/if}
        {#if live(session) && (session.doing || session.queued)}
          <div class="flex min-w-0 items-center gap-1.5 text-sm" data-testid="session-doing" data-kind={session.doing?.kind}>
            {#if session.doing}
              <Icon
                icon={session.doing.kind === 'tool' ? mdiWrenchOutline : mdiMessageTextOutline}
                size="1.1em"
                class="text-muted shrink-0"
                aria-label={session.doing.kind === 'tool' ? 'Tool call' : 'Message'}
              />
              <span class="min-w-0 grow truncate {session.phase === 'working' ? '' : 'text-muted'}" title={doingText(session.doing)} data-testid="session-doing-text">{doingText(session.doing)}</span>
            {/if}
            {#if session.queued}
              <span class="text-muted ms-auto flex shrink-0 items-center gap-1 text-xs" data-testid="session-queued">
                <Icon icon={mdiTrayFull} size="1.1em" aria-hidden />{session.queued} queued
              </span>
            {/if}
          </div>
        {/if}
        {#if session.work_item}
          <div class="text-muted flex min-w-0 items-center gap-1.5 text-xs" data-testid="session-work-item">
            <Icon icon={mdiFileTreeOutline} size="1.1em" class="shrink-0" aria-label="Work item" />
            <span class="truncate">{session.work_item.title}</span>
            {#if session.work_item.parts}
              <span class="shrink-0" title="Parts of the item done" data-testid="session-work-parts">· {session.work_item.parts.done}/{session.work_item.parts.total} parts</span>
            {/if}
          </div>
        {/if}
      {/if}
      {#if session.finished?.summary && (session.settled_at || !compact)}
        <p class="text-muted line-clamp-2 text-xs" title={session.finished.summary} data-testid="session-finish-summary">{session.finished.summary}</p>
      {/if}
      {#if shownTags(session).length > 0}
        <div class="flex min-w-0 flex-wrap gap-1" data-testid="session-tags">
          {#each shownTags(session) as tag (tag.id)}
            <span class="bg-light-200 text-muted max-w-40 truncate rounded-full px-1.5 text-[0.7rem]" data-testid="session-tag">{tag.name}</span>
          {/each}
        </div>
      {/if}
    </a>
    {#if children.get(session.id)?.length && !compact}
      <button
        type="button"
        class="text-muted hover:text-primary mt-1 ml-4 flex items-center gap-1 text-xs"
        aria-expanded={!!unfolded[session.id]}
        onclick={() => (unfolded[session.id] = !unfolded[session.id])}
        data-testid="sub-sessions-toggle"
      >
        <Icon icon={unfolded[session.id] ? mdiChevronDown : mdiChevronRight} size="1.2em" aria-hidden />
        {subSummary(session)}
      </button>
    {/if}
    {#if children.get(session.id)?.length && (compact || unfolded[session.id])}
      <ul class="border-light-200 mt-0.5 ml-4 flex flex-col border-l pl-2 {compact ? 'gap-0.5' : 'gap-2 pt-2'}" data-testid="sub-sessions">
        {#each children.get(session.id) ?? [] as child (child.id)}
          {@render row(child)}
        {/each}
      </ul>
    {/if}
  </li>
{/snippet}

<!-- The rows are links, focusable as they are; the handler only adds the arrow keys. -->
<!-- svelte-ignore a11y_no_static_element_interactions -->
<div bind:this={container} {onkeydown} class="contents">
{#if !only}
  <TagFilter sessions={all} {compact} />
{/if}
<ul class="flex flex-col {compact ? 'gap-0.5 p-2' : 'gap-2'}" data-testid={testid}>
  {#each groups as group (group.key)}
    {@const foldable = group.key === 'working' && group.sessions.length > FOLDABLE}
    <!-- The heading, and with it the control that unfolds, stays while a working group can be folded, other groups or not. -->
    {#if groups.length > 1 || foldable}
      <li class="flex items-center justify-between {compact ? 'px-3 pt-1' : 'pt-1'}" data-testid="session-group" data-group={group.key}>
        <Text size="tiny" color="muted" fontWeight="semi-bold">{group.title}{group.key === 'working' ? ` (${group.sessions.length})` : ''}</Text>
        {#if foldable}
          <button type="button" class="text-muted text-xs underline" aria-expanded={!workingFolded} onclick={() => (workingFolded = !workingFolded)}>
            {workingFolded ? 'Show' : 'Fold'}
          </button>
        {/if}
      </li>
    {/if}
    {#if !(foldable && workingFolded)}
      {#each group.sessions as session (session.id)}
        {@render row(session)}
      {/each}
    {/if}
  {:else}
    {#if !only && !running.length}
      <li>
        <Text color="muted" size="small" class="px-3 py-6 text-center">{stopped.length ? 'No running sessions.' : 'No sessions yet.'}</Text>
      </li>
    {/if}
  {/each}
</ul>
{#if parked.length > 0 && !only}
  <section class="flex flex-col {compact ? 'px-2 pb-2' : 'mt-6 gap-2'}" data-testid="parked-sessions">
    <Text size="tiny" color="muted" fontWeight="semi-bold" class={compact ? 'px-3 py-1' : ''}>Parked</Text>
    <ul class="flex flex-col {compact ? 'gap-0.5' : 'gap-2'}">
      {#each parked as session (session.id)}
        {@render row(session)}
      {/each}
    </ul>
  </section>
{/if}
{#if done.length > 0 && !only}
  <section class="flex flex-col {compact ? 'px-2 pb-2' : 'mt-6 gap-2'}" data-testid="done-sessions">
    <Text size="tiny" color="muted" fontWeight="semi-bold" class={compact ? 'px-3 py-1' : ''}>Done</Text>
    <ul class="flex flex-col {compact ? 'gap-0.5' : 'gap-2'}">
      {#each done as session (session.id)}
        {@render row(session)}
      {/each}
    </ul>
  </section>
{/if}
{#if archived.length > 0 && !only}
  <section class="flex flex-col {compact ? 'px-2 pb-2' : 'mt-6 gap-2'}" data-testid="archived-sessions">
    <div class="flex items-center justify-between {compact ? 'px-3 py-1' : ''}">
      <Text size="tiny" color="muted" fontWeight="semi-bold">Archived ({archived.length})</Text>
      <button type="button" class="text-muted text-xs underline" aria-expanded={archivedShown} onclick={() => (archivedShown = !archivedShown)}>
        {archivedShown ? 'Fold' : 'Show'}
      </button>
    </div>
    {#if archivedShown || archived.some((session) => session.id === activeId)}
      <ul class="flex flex-col {compact ? 'gap-0.5' : 'gap-2'}">
        {#each archived as session (session.id)}
          {@render row(session)}
        {/each}
      </ul>
    {/if}
  </section>
{/if}
</div>
