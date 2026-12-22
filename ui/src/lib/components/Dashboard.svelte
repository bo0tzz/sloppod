<script lang="ts">
  import { Badge, Heading, Icon, Text } from '@immich/ui';
  import { mdiAlertCircleOutline, mdiCheckCircleOutline, mdiCommentQuestionOutline, mdiFileTreeOutline, mdiKeyAlertOutline, mdiLoginVariant, mdiRobotOutline, mdiSourceMerge } from '@mdi/js';
  import { api, type Dashboard, type DashboardProposal, type Proposal } from '#lib/api.ts';
  import { isNew, reviewOrder } from '#lib/dashboard.ts';
  import { absoluteTime, clockTime, timeAgo } from '#lib/format.ts';
  import { presence } from '#lib/presence.svelte.ts';
  import { credentialKinds, proposalSummary } from '#lib/presentation.ts';
  import { sessions } from '#lib/sessions.svelte.ts';
  import AutopilotRunView from './AutopilotRunView.svelte';
  import ProposalCard from './ProposalCard.svelte';
  import ProposalModal from './ProposalModal.svelte';
  import SessionList from './SessionList.svelte';

  /**
   * What needs the user, what's running and what happened since their last visit (#137), or, anchored on an autopilot
   * `run`, since it started and only what its sessions did.
   */
  let { run: runId }: { run?: string } = $props();

  let data = $state<Dashboard | null>(null);
  let error = $state<string | null>(null);

  /** As often as the runtime's own sweeps look; what sessions push makes it sooner. */
  const REFRESH_MS = 30_000;

  async function load() {
    try {
      data = await api.getDashboard(runId ? { run: runId } : {});
      error = null;
    } catch (cause) {
      error = cause instanceof Error ? cause.message : String(cause);
    }
  }

  // Once the runtime knows this visit, and again when a new one starts, since that moves what it counts from.
  $effect(() => {
    if (!presence.known) return;
    void presence.lastVisit;
    void load();
  });
  $effect(() => {
    const timer = setInterval(() => {
      if (document.visibilityState === 'visible') void load();
    }, REFRESH_MS);
    return () => clearInterval(timer);
  });
  // Proposals and questions come and go with what waits in sessions and their phases, which are pushed: read again
  // a moment after those change.
  const pushed = $derived(
    sessions.sorted.map((s) => `${s.id}:${s.phase}:${s.waiting?.proposals}:${s.waiting?.questions}:${s.settled_at ?? ''}`).join(),
  );
  let firstPush = true;
  $effect(() => {
    void pushed;
    if (firstPush) {
      firstPush = false;
      return;
    }
    const timer = setTimeout(() => void load(), 1000);
    return () => clearTimeout(timer);
  });

  /** The sessions it covers: all of them, or the run's. */
  const scoped = $derived(runId ? sessions.sorted.filter((s) => data?.run?.sessions.includes(s.id)) : sessions.sorted);
  const byId = $derived(new Map(sessions.sorted.map((session) => [session.id, session])));
  const sessionTitle = (id: string | null | undefined) => (id && byId.get(id)?.title) || 'A session';
  /** The session's own word on its work: what the runtime has, else what's pushed live. */
  const summaryOf = (id: string | null | undefined): string | undefined => {
    if (!id) return undefined;
    const live = byId.get(id);
    return data?.summaries[id]?.text ?? live?.finished?.summary ?? live?.status?.text;
  };

  const proposals = $derived(data?.proposals ?? []);
  const toReview = $derived(reviewOrder(proposals.filter((p) => p.status === 'pending')));
  const inReview = $derived(proposals.filter((p) => p.status === 'in_review' || p.status === 'changes_requested'));
  const failedProposals = $derived(proposals.filter((p) => p.status === 'failed'));
  const carriedOut = $derived(proposals.filter((p) => p.status === 'executed').reverse());
  const questions = $derived(data?.questions ?? []);
  const signIns = $derived(data?.sign_ins ?? []);
  const refused = $derived(data?.rejected ?? []);
  const nounOf = (kind: string) => credentialKinds.find((spec) => spec.kind === kind)?.noun ?? 'credential';
  const since = $derived(data?.since);
  const newToReview = $derived(toReview.filter((p) => isNew(p.created_at, since)).length);
  const newToAnswer = $derived(questions.filter((q) => isNew(q.asked_at, since)).length);
  const waitingSessions = $derived(scoped.some((s) => s.phase === 'waiting' || Object.values(s.waiting ?? {}).some((n) => n > 0)));
  const workingSessions = $derived(scoped.some((s) => s.phase === 'working' || s.phase === 'starting'));
  /** Sessions whose agents declared them done since, with what they said. */
  const finishedSessions = $derived(scoped.filter((s) => s.finished && isNew(s.finished.at, since)));
  const doneCount = $derived((data?.merged.length ?? 0) + carriedOut.length + (data?.done_items.length ?? 0) + finishedSessions.length);

  function upsert(proposal: Proposal) {
    if (!data) return;
    const at = data.proposals.findIndex((p) => p.id === proposal.id);
    if (at >= 0) data.proposals[at] = { ...data.proposals[at], ...proposal };
  }

  let openId = $state<string | null>(null);
  let previousId = $state<string | null>(null);
  /** The open proposal as last seen: a refresh leaves out one that's approved but not yet carried out, and the modal
   * stays on it until it is. */
  let lastOpened = $state<Proposal | null>(null);
  $effect(() => {
    const found = proposals.find((p) => p.id === openId);
    if (found) lastOpened = found;
  });
  const opened = $derived(proposals.find((p) => p.id === openId) ?? (lastOpened?.id === openId ? lastOpened : undefined));
  const previous = $derived(proposals.find((p) => p.id === previousId));
  /** Decided, the next in review order opens in its place: the one after it, else the first left. */
  function decided(proposal: Proposal) {
    const order = reviewOrder(proposals.filter((p) => p.status === 'pending' || p.id === proposal.id));
    const left = (p: Proposal) => p.id !== proposal.id && p.status === 'pending';
    const next = order.slice(order.findIndex((p) => p.id === proposal.id) + 1).find(left) ?? order.find(left);
    previousId = proposal.id;
    openId = next?.id ?? null;
  }

  const verdicts = { pass: { label: 'Review passed', color: 'success' }, changes: { label: 'Changes requested', color: 'warning' } } as const;
  const stackTitles = (proposal: Proposal): string[] =>
    proposal.kind === 'github.stack.create' && Array.isArray(proposal.payload.pull_requests)
      ? (proposal.payload.pull_requests as { title?: string }[]).map((pull) => pull.title ?? '')
      : [];

  let now = $state(Date.now());
  $effect(() => {
    const timer = setInterval(() => (now = Date.now()), 30_000);
    return () => clearInterval(timer);
  });
</script>

<!-- `brief` where the session's card, which says the same, is in the same section: on a phone, repeating it under
  every proposal and question to answer made the section screens long. -->
{#snippet sessionLine(id: string | null | undefined, brief = false)}
  {#if id}
    {@const summary = summaryOf(id)}
    <div class="flex min-w-0 flex-col text-xs">
      <a class="text-muted truncate hover:underline" href="/sessions/{id}" data-testid="dashboard-session">{sessionTitle(id)}</a>
      {#if summary}
        <p class="line-clamp-2 {brief ? 'max-sm:hidden' : ''}" title={summary} data-testid="dashboard-summary">{summary}</p>
      {/if}
    </div>
  {/if}
{/snippet}

{#snippet newMark(at: string | undefined | null)}
  {#if isNew(at, since)}
    <Badge size="tiny" shape="round" color="primary" class="shrink-0" data-testid="dashboard-new">new</Badge>
  {/if}
{/snippet}

{#snippet reviewItem(proposal: DashboardProposal)}
  <li class="flex flex-col gap-1" data-testid="dashboard-proposal" data-id={proposal.id} data-new={isNew(proposal.created_at, since)}>
    <ProposalCard {proposal} onOpen={() => (openId = proposal.id)} onChange={upsert} />
    <!-- The marks above what they mark rather than beside it, which on a phone left the text a narrow column. -->
    <div class="flex min-w-0 flex-col gap-1 px-3">
      {#if isNew(proposal.created_at, since) || proposal.review?.verdict}
        <div class="flex flex-wrap items-center gap-2">
          {@render newMark(proposal.created_at)}
          {#if proposal.review?.verdict}
            {@const verdict = verdicts[proposal.review.verdict]}
            <Badge size="tiny" shape="round" color={verdict.color} class="shrink-0" data-testid="dashboard-verdict">{verdict.label}</Badge>
          {/if}
        </div>
      {/if}
      {#if proposal.review?.summary}
        <p class="text-muted line-clamp-2 text-xs" data-testid="dashboard-review-summary">{proposal.review.summary}</p>
      {/if}
      {#if stackTitles(proposal).length}
        <ol class="text-muted list-inside list-decimal text-xs" data-testid="dashboard-stack">
          {#each stackTitles(proposal) as title, i (i)}
            <li class="truncate">{title}</li>
          {/each}
        </ol>
      {/if}
      {@render sessionLine(proposal.session_id, true)}
    </div>
  </li>
{/snippet}

<div class="flex flex-col gap-8" data-testid="dashboard">
  {#if error}
    <Text size="small" color="danger">Couldn't load the dashboard: {error}</Text>
  {/if}
  {#if data?.run}
    <AutopilotRunView run={data.run} />
  {/if}

  <section class="flex flex-col gap-3" data-testid="dashboard-needs-you">
    <Heading tag="h2" size="tiny">Needs you</Heading>
    <SessionList sessions={scoped} only="waiting" testid="dashboard-waiting" />
    {#if toReview.length}
      <div class="flex flex-col gap-2" id="dashboard-to-review">
        <Text size="tiny" color="muted" fontWeight="semi-bold">To review ({toReview.length})</Text>
        <ol class="flex flex-col gap-3" data-testid="dashboard-to-review">
          {#each toReview as proposal (proposal.id)}
            {@render reviewItem(proposal)}
          {/each}
        </ol>
      </div>
    {/if}
    {#if questions.length}
      <div class="flex flex-col gap-2" id="dashboard-to-answer">
        <Text size="tiny" color="muted" fontWeight="semi-bold">To answer ({questions.length})</Text>
        <ul class="flex flex-col gap-2" data-testid="dashboard-questions">
          {#each questions as question (question.id)}
            <li class="border-light-200 flex items-start gap-3 rounded-2xl border px-4 py-3" data-testid="dashboard-question" data-new={isNew(question.asked_at, since)}>
              <Icon icon={mdiCommentQuestionOutline} size="1.3em" class="text-primary mt-0.5 shrink-0" aria-hidden />
              <div class="flex min-w-0 grow flex-col gap-1">
                {#each question.questions as text, i (i)}
                  <a class="text-sm font-medium hover:underline" href="/sessions/{question.session_id}">{text}</a>
                {/each}
                {@render sessionLine(question.session_id, true)}
              </div>
              {@render newMark(question.asked_at)}
            </li>
          {/each}
        </ul>
      </div>
    {/if}
    {#if failedProposals.length}
      <div class="flex flex-col gap-2">
        <Text size="tiny" color="muted" fontWeight="semi-bold">Failed proposals</Text>
        <ul class="flex flex-col gap-3" data-testid="dashboard-failed-proposals">
          {#each failedProposals as proposal (proposal.id)}
            <li class="flex flex-col gap-1" data-testid="dashboard-proposal" data-id={proposal.id}>
              <ProposalCard {proposal} onOpen={() => (openId = proposal.id)} onChange={upsert} />
              <div class="px-3">{@render sessionLine(proposal.session_id)}</div>
            </li>
          {/each}
        </ul>
      </div>
    {/if}
    {#if signIns.length}
      <div class="flex flex-col gap-2">
        <Text size="tiny" color="muted" fontWeight="semi-bold">To sign in again ({signIns.length})</Text>
        <ul class="flex flex-col gap-2" data-testid="dashboard-sign-ins">
          {#each signIns as signIn (signIn.credential)}
            <li class="border-light-200 flex items-start gap-3 rounded-2xl border px-4 py-3" data-testid="dashboard-sign-in">
              <Icon icon={mdiLoginVariant} size="1.3em" class="text-warning mt-0.5 shrink-0" aria-hidden />
              <div class="flex min-w-0 grow flex-col gap-1">
                <a class="text-sm font-medium hover:underline" href="/settings#capabilities">
                  The <span class="font-mono">{signIn.name}</span> server's sign-in has lapsed
                </a>
                <span class="text-muted text-xs">{signIn.signed_out.reason}</span>
              </div>
            </li>
          {/each}
        </ul>
      </div>
    {/if}
    {#if refused.length}
      <div class="flex flex-col gap-2">
        <Text size="tiny" color="muted" fontWeight="semi-bold">Refused by their provider ({refused.length})</Text>
        <ul class="flex flex-col gap-2" data-testid="dashboard-refused">
          {#each refused as credential (credential.id)}
            <li class="border-light-200 flex items-start gap-3 rounded-2xl border px-4 py-3" data-testid="dashboard-refused-credential">
              <Icon icon={mdiKeyAlertOutline} size="1.3em" class="text-danger mt-0.5 shrink-0" aria-hidden />
              <div class="flex min-w-0 grow flex-col gap-1">
                <a class="text-sm font-medium hover:underline" href="/settings?replace={credential.id}#credential-{credential.id}">
                  The {nounOf(credential.kind)} <span class="font-mono">{credential.name}</span> was refused: sign in again
                </a>
                {#if credential.rejected}
                  <span class="text-muted text-xs" title={absoluteTime(credential.rejected.at)}>
                    Refused {timeAgo(credential.rejected.at)}: {credential.rejected.reason}
                  </span>
                {/if}
              </div>
            </li>
          {/each}
        </ul>
      </div>
    {/if}
    {#if !waitingSessions && !toReview.length && !questions.length && !failedProposals.length && !signIns.length && !refused.length}
      <Text size="small" color="muted" data-testid="dashboard-nothing-needs-you">Nothing needs you.</Text>
    {/if}
  </section>

  <section class="flex flex-col gap-3" data-testid="dashboard-running-section">
    <Heading tag="h2" size="tiny">Running</Heading>
    <SessionList sessions={scoped} only="working" testid="dashboard-running" />
    {#if inReview.length}
      <div class="flex flex-col gap-2">
        <Text size="tiny" color="muted" fontWeight="semi-bold">In review</Text>
        <ul class="flex flex-col gap-2" data-testid="dashboard-in-review">
          {#each inReview as proposal (proposal.id)}
            {@const summary = proposalSummary(proposal)}
            <li class="border-light-200 flex flex-col gap-1 rounded-2xl border px-4 py-3" data-testid="dashboard-proposal" data-id={proposal.id}>
              <div class="flex min-w-0 items-center gap-2">
                <Icon icon={summary.icon} size="1.2em" class="text-muted shrink-0" aria-hidden />
                <span class="min-w-0 grow truncate text-sm font-medium" title={summary.title}>{summary.title || summary.label}</span>
                <Badge size="tiny" shape="round" color={proposal.status === 'changes_requested' ? 'warning' : 'info'} class="shrink-0">
                  {proposal.status === 'changes_requested' ? 'back with the agent' : `in review${proposal.review ? `, round ${proposal.review.round}` : ''}`}
                </Badge>
              </div>
              {@render sessionLine(proposal.session_id)}
            </li>
          {/each}
        </ul>
      </div>
    {/if}
    {#if !workingSessions && !inReview.length}
      <Text size="small" color="muted" data-testid="dashboard-nothing-running">Nothing's running.</Text>
    {/if}
  </section>

  {#if data}
    <section class="flex flex-col gap-3" data-testid="dashboard-since" data-since={data.since}>
      <div class="flex flex-wrap items-baseline gap-x-2">
        <Heading tag="h2" size="tiny">{data.run ? 'During the run' : data.last_visit ? 'Since you were last here' : 'In the last day'}</Heading>
        <time class="text-muted text-xs" datetime={data.since} title={absoluteTime(data.since)}>{timeAgo(data.since, now)}</time>
      </div>
      {#if newToReview || newToAnswer}
        <p class="flex flex-wrap gap-x-3 text-sm" data-testid="dashboard-since-new">
          {#if newToReview}<a class="hover:underline" href="#dashboard-to-review" data-testid="dashboard-since-review">{newToReview} new to review</a>{/if}
          {#if newToAnswer}<a class="hover:underline" href="#dashboard-to-answer" data-testid="dashboard-since-answer">{newToAnswer} new to answer</a>{/if}
        </p>
      {/if}

      {#if !data.run && data.runs.length}
        <div class="flex flex-col gap-2">
          <Text size="tiny" color="muted" fontWeight="semi-bold">Autopilot runs</Text>
          <ul class="flex flex-col gap-2" data-testid="dashboard-runs">
            {#each data.runs as past (past.id)}
              <li class="flex items-start gap-3 px-1" data-testid="dashboard-run" data-run={past.id}>
                <Icon icon={mdiRobotOutline} size="1.2em" class="text-muted mt-0.5 shrink-0" aria-hidden />
                <div class="flex min-w-0 grow flex-col">
                  <a class="truncate text-sm hover:underline" href="/?run={encodeURIComponent(past.id)}">
                    {past.graph}, {clockTime(past.started_at)} to {clockTime(past.stopped_at)}
                  </a>
                  <span class="text-muted text-xs">{past.digest ? 'its digest and what it did' : 'what it did'}</span>
                </div>
              </li>
            {/each}
          </ul>
        </div>
      {/if}

      {#if data.unfinished.length}
        <div class="flex flex-col gap-2">
          <Text size="tiny" color="muted" fontWeight="semi-bold">Unfinished</Text>
          <ul class="flex flex-col gap-2" data-testid="dashboard-unfinished">
            {#each data.unfinished as item (item.id)}
              <li class="border-light-200 flex items-start gap-3 rounded-2xl border px-4 py-3" data-testid="dashboard-unfinished-item">
                <Icon icon={mdiFileTreeOutline} size="1.3em" class="text-muted mt-0.5 shrink-0" aria-hidden />
                <div class="flex min-w-0 grow flex-col gap-1">
                  <a class="truncate text-sm font-medium hover:underline" href="/work/{item.graph_id}?item={encodeURIComponent(item.id)}">{item.title}</a>
                  <p class="line-clamp-3 text-xs whitespace-pre-line" data-testid="dashboard-unfinished-note">{item.note}</p>
                  {@render sessionLine(item.session_id)}
                </div>
                <span class="text-muted shrink-0 text-xs">{item.graph}</span>
              </li>
            {/each}
          </ul>
        </div>
      {/if}

      {#if data.failures.length}
        <div class="flex flex-col gap-2">
          <Text size="tiny" color="muted" fontWeight="semi-bold">Failed</Text>
          <ul class="flex flex-col gap-2" data-testid="dashboard-failures">
            {#each data.failures as failure (failure.session_id)}
              <li class="border-light-200 flex items-start gap-3 rounded-2xl border px-4 py-3" data-testid="dashboard-failure">
                <Icon icon={mdiAlertCircleOutline} size="1.3em" class="text-danger mt-0.5 shrink-0" aria-hidden />
                <div class="flex min-w-0 grow flex-col gap-1">
                  <a class="truncate text-sm font-medium hover:underline" href="/sessions/{failure.session_id}">{sessionTitle(failure.session_id)}</a>
                  <p class="text-danger line-clamp-2 text-xs" data-testid="dashboard-failure-text">
                    {failure.title}{failure.description ? `: ${failure.description}` : ''}{failure.count > 1 ? ` (${failure.count} times)` : ''}
                  </p>
                  {#if summaryOf(failure.session_id)}
                    <p class="line-clamp-2 text-xs" data-testid="dashboard-summary">{summaryOf(failure.session_id)}</p>
                  {/if}
                </div>
                <time class="text-muted shrink-0 text-xs" datetime={failure.at} title={absoluteTime(failure.at)}>{timeAgo(failure.at, now)}</time>
              </li>
            {/each}
          </ul>
        </div>
      {/if}

      {#if doneCount}
        <div class="flex flex-col gap-2">
          <Text size="tiny" color="muted" fontWeight="semi-bold">Done</Text>
          <ul class="flex flex-col gap-2" data-testid="dashboard-done">
            {#each data.merged as pull (`${pull.repo}#${pull.number}`)}
              <li class="flex items-start gap-3 px-1" data-testid="dashboard-done-item" data-kind="merged">
                <Icon icon={mdiSourceMerge} size="1.2em" class="text-success mt-0.5 shrink-0" aria-label="Merged" />
                <div class="flex min-w-0 grow flex-col">
                  <a class="truncate text-sm hover:underline" href={pull.url} target="_blank" rel="noreferrer">
                    {pull.title ?? `${pull.repo}#${pull.number}`} <span class="text-muted text-xs">merged, {pull.repo}#{pull.number}</span>
                  </a>
                  {@render sessionLine(pull.session_id)}
                </div>
              </li>
            {/each}
            {#each carriedOut as proposal (proposal.id)}
              {@const summary = proposalSummary(proposal)}
              <li class="flex items-start gap-3 px-1" data-testid="dashboard-done-item" data-kind="proposal">
                <Icon icon={mdiCheckCircleOutline} size="1.2em" class="text-success mt-0.5 shrink-0" aria-label="Carried out" />
                <div class="flex min-w-0 grow flex-col">
                  {#if proposal.result?.url}
                    <a class="truncate text-sm hover:underline" href={proposal.result.url} target="_blank" rel="noreferrer">{summary.title || proposal.summary || summary.label}</a>
                  {:else}
                    <span class="truncate text-sm">{summary.title || proposal.summary || summary.label}</span>
                  {/if}
                  <span class="text-muted text-xs">{summary.label}, carried out</span>
                  {@render sessionLine(proposal.session_id)}
                </div>
              </li>
            {/each}
            {#each finishedSessions as session (session.id)}
              <li class="flex items-start gap-3 px-1" data-testid="dashboard-done-item" data-kind="session">
                <Icon icon={mdiCheckCircleOutline} size="1.2em" class="text-success mt-0.5 shrink-0" aria-label="Session done" />
                <div class="flex min-w-0 grow flex-col">
                  <a class="truncate text-sm hover:underline" href="/sessions/{session.id}" data-testid="dashboard-session">{session.title || 'New session'}</a>
                  <p class="line-clamp-2 text-xs" title={session.finished?.summary} data-testid="dashboard-summary">{session.finished?.summary}</p>
                </div>
              </li>
            {/each}
            {#each data.done_items as item (item.id)}
              <li class="flex items-start gap-3 px-1" data-testid="dashboard-done-item" data-kind="item">
                <Icon icon={mdiFileTreeOutline} size="1.2em" class="text-success mt-0.5 shrink-0" aria-label="Work item done" />
                <div class="flex min-w-0 grow flex-col">
                  <a class="truncate text-sm hover:underline" href="/work/{item.graph_id}?item={encodeURIComponent(item.id)}">{item.title}</a>
                  <span class="text-muted text-xs">done in {item.graph}</span>
                </div>
              </li>
            {/each}
          </ul>
        </div>
      {/if}

      {#if !newToReview && !newToAnswer && !(!data.run && data.runs.length) && !data.unfinished.length && !data.failures.length && !doneCount}
        <Text size="small" color="muted" data-testid="dashboard-nothing-new">{data.run ? 'Nothing from its sessions yet.' : 'Nothing new since then.'}</Text>
      {/if}
    </section>
  {/if}
</div>

{#if opened}
  <ProposalModal proposal={opened} {previous} onChange={upsert} onDecided={decided} onClose={() => (openId = null)} />
{/if}
