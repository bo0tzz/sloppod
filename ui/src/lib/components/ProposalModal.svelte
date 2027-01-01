<script lang="ts">
  import {
    Alert,
    Badge,
    Button,
    Checkbox,
    Field,
    Heading,
    Icon,
    IconButton,
    Input,
    LoadingSpinner,
    ModalBody,
    ModalFooter,
    Text,
    Textarea,
    modalManager,
  } from '@immich/ui';
  import Dialog from './Dialog.svelte';
  import PublishedLink from './PublishedLink.svelte';
  import { publishCopy, startCopy, type CopyState, type PendingCopy } from '#lib/copy.svelte.ts';
  import { mdiChevronRight, mdiClose, mdiOpenInNew } from '@mdi/js';
  import { tick, untrack } from 'svelte';
  import {
    api,
    type IssueDraft,
    type IssuesPayload,
    type IssueUpdate,
    type IssueUpdatesPayload,
    type MergePayload,
    type Proposal,
    type ChangeRequest,
    type ProposalDetail,
    type ProposalEdits,
    type PullRequestPayload,
    type RepoGrantPayload,
    type SkillProposalPayload,
    type StackPayload,
  } from '#lib/api.ts';
  import { diffStats, diffTexts, parseUnifiedDiff } from '#lib/diff.ts';
  import { readStored, writeStored } from '#lib/storage.ts';
  import { workHref, workTitle } from '#lib/work-refs.svelte.ts';
  import { absoluteTime, bytes } from '#lib/format.ts';
  import { forgeName, treeUrl } from '#lib/forge.ts';
  import { INLINE_TYPES, publicLink, snapshotUrl } from '#lib/shown.ts';
  import { DEFAULT_PUBLISH_FOR, PUBLISH_FOR, publishExpiry, publishedHere, type PublishFor } from '#lib/publishing.svelte.ts';
  import SiteReview from './SiteReview.svelte';
  import {
    actingAs,
    planChanges,
    planChangeText,
    proposalKinds,
    proposalStatus,
    proposalSummary,
    updateChanges,
    updateHref,
  } from '#lib/presentation.ts';
  import DiffView from './DiffView.svelte';
  import Markdown from './Markdown.svelte';
  import PullRequestChanges from './PullRequestChanges.svelte';
  import ReviewHistory from './ReviewHistory.svelte';
  import ChangeRequests from './ChangeRequests.svelte';
  import { LineComments } from '#lib/comments.svelte.ts';
  import SkillChanges from './SkillChanges.svelte';

  let {
    proposal,
    previous,
    onChange,
    onDecided,
    onClose,
  }: {
    proposal: Proposal;
    /** The proposal decided just before this one opened in its place, to confirm what became of it. */
    previous?: Proposal;
    onChange: (proposal: Proposal) => void;
    /** A decision landed and didn't fail: the caller moves on to the next proposal waiting, or closes. */
    onDecided: (proposal: Proposal) => void;
    onClose: () => void;
  } = $props();
  const as = $derived(actingAs(proposal));

  const kind = $derived(proposal.kind);

  let detail = $state<ProposalDetail | null>(null);
  /** What's shown: the detail once it's in, and the proposal as the list has it until then, so nothing waits on it
   * but what only the detail has (diffs, commits, what an update replaces). */
  const shown = $derived<ProposalDetail>(detail ?? proposal);
  /** The detail is taking long enough to say so where it'll go; a quick one shows nothing meanwhile. */
  let slow = $state(false);
  $effect(() => {
    if (detail) {
      slow = false;
      return;
    }
    const timer = setTimeout(() => (slow = true), 300);
    return () => clearTimeout(timer);
  });
  let loadError = $state<string | null>(null);
  let actionError = $state<string | null>(null);
  let busy = $state<'approve' | 'reject' | null>(null);

  let editing = $state(false);
  // Off by default would hide most of a docs change, whose paragraphs are single long lines.
  let wrapLines = $state(readStored('sloppod.diff.wrap') !== 'false');
  $effect(() => {
    writeStored('sloppod.diff.wrap', String(wrapLines));
  });
  let title = $state('');
  let body = $state('');
  let rejecting = $state(false);
  let autoMerge = $state(false);
  let reason = $state('');
  /** The user's earlier requests for changes to this proposal (#52). */
  let changeRequests = $state<ChangeRequest[]>([]);
  let drafts = $state<(IssueDraft & { file: boolean })[]>([]);

  const pr = $derived(shown.kind === 'github.pr.create' ? (shown.payload as PullRequestPayload) : null);
  const merge = $derived(shown.kind === 'github.pr.merge' ? (shown.payload as MergePayload) : null);
  const grant = $derived(shown.kind === 'sloppod.repo.grant' ? (shown.payload as RepoGrantPayload) : null);
  const issues = $derived(shown.kind === 'github.issue.create' ? (shown.payload as IssuesPayload) : null);
  // Updates to pull requests are shown like updates to issues: the same fields, and a draft can be marked ready.
  const issueUpdates = $derived(
    shown.kind === 'github.issue.update' || shown.kind === 'github.pr.update' ? (shown.payload as IssueUpdatesPayload) : null,
  );
  const filing = $derived(drafts.filter((draft) => draft.file).length);
  /** What's typed into each issue draft's "add a label" field, by its position (#108). */
  let labelDrafts = $state<Record<number, string>>({});

  /** Adds the typed label to a draft, unless it's empty or already there. */
  function addLabel(index: number) {
    const label = (labelDrafts[index] ?? '').trim();
    const draft = drafts[index];
    if (!label || !draft) return;
    if (!draft.labels.includes(label)) draft.labels = [...draft.labels, label];
    labelDrafts[index] = '';
  }

  function removeLabel(index: number, label: string) {
    const draft = drafts[index];
    if (draft) draft.labels = draft.labels.filter((existing) => existing !== label);
  }
  let updateDrafts = $state<(IssueUpdate & { make: boolean })[]>([]);
  const making = $derived(updateDrafts.filter((draft) => draft.make).length);
  // What the issues an update rewrites say now, to show its change against.
  const currentIssue = (number: number) => detail?.current?.find((issue) => issue.number === number);
  const summary = $derived(proposalSummary(shown));
  const stack = $derived(shown.kind === 'github.stack.create' ? (shown.payload as StackPayload) : null);
  // GitHub doesn't merge a draft, and one in a stack holds up the layers above it, so neither is offered auto-merge.
  const canAutoMerge = $derived((pr !== null && !pr.draft) || (stack !== null && !stack.pull_requests.some((layer) => layer.draft)));
  const plan = $derived(shown.kind === 'sloppod.work.plan' ? planChanges(shown) : null);
  const skill = $derived(shown.kind === 'sloppod.skill.save' ? (shown.payload as SkillProposalPayload) : null);
  const newTag = $derived(shown.kind === 'sloppod.tag.create' ? (shown.payload as { name: string; reason?: string | null }) : null);
  const publishing = $derived(
    shown.kind === 'sloppod.shown.publish'
      ? (shown.payload as {
          snapshot: string;
          name: string;
          content_type: string;
          size: number;
          site?: boolean;
          files?: number;
          update?: boolean;
          expires_at?: string | null;
          scripts_off?: boolean;
        })
      : null,
  );
  /** For publishing: how long the link lasts, in days, or never. */
  let publishFor = $state<PublishFor>(DEFAULT_PUBLISH_FOR);
  /** What approving a publish here made: its link, and whether that went to the clipboard by itself. The modal stays on
   * it to say so, rather than moving on. */
  let published = $state<{ proposal: string; id: string; link: string | null; copied: CopyState; missing: 'unloaded' | 'revoked' | 'unknown' | null } | null>(null);
  // The titles of the items a plan's moves point at, from the graph as it is now.
  let planTitles = $state(new Map<string, string>());
  $effect(() => {
    const graph = shown.kind === 'sloppod.work.plan' ? shown.payload.graph : undefined;
    if (typeof graph !== 'string') return;
    api
      .getWorkGraph(graph)
      .then((fetched) => (planTitles = new Map(fetched.items.map((item) => [item.id, item.title]))))
      .catch(() => {});
  });
  const pending = $derived(shown.status === 'pending');

  // Line comments on a change waiting for the user (#52), kept per proposal and version: a push moves the lines.
  const commentsOn = $derived(pending && (pr || stack) ? `${shown.id}\n${shown.version ?? ''}` : '');
  const comments = $derived.by(() => {
    if (!commentsOn) return undefined;
    const [id, version] = commentsOn.split('\n');
    return new LineComments(id, version);
  });
  const drafted = $derived(comments?.drafts.length ?? 0);
  // Line comments go only with a rejection; approving drops them, so Reject takes the emphasis while there are some.
  const commenting = $derived(drafted > 0 || !!comments?.composing);
  // The reviewer's findings on this version, at their lines: the last finished round's, if it reviewed this commit.
  $effect(() => {
    const lines = comments;
    const head = pr?.head_sha;
    if (!lines || !head) return;
    api
      .listReviews(lines.proposal)
      .then((rounds) => {
        const last = rounds.filter((round) => round.verdict).at(-1);
        if (last?.head_sha === head) lines.findings = last.findings.filter((finding) => finding.path && finding.line);
      })
      .catch(() => {});
  });

  // The proposal changes while the modal is open: it's decided in another tab, passes review, or a review round
  // re-pins it to a new head. Fetch the detail (with its diff) again then, and put the form back to the new payload.
  // Another proposal in its place (the next one waiting, after a decision) starts the modal over, in the same frame.
  const version = $derived(`${proposal.id}\n${proposal.status}\n${JSON.stringify(proposal.payload)}`);
  let loaded = '';
  let loadedId = '';
  let loads = 0;
  $effect(() => {
    if (version === loaded) return;
    loaded = version;
    if (proposal.id !== loadedId) {
      loadedId = proposal.id;
      startOver();
    }
    if (!detail || JSON.stringify(detail.payload) !== JSON.stringify(proposal.payload)) {
      // What's shown is the new payload at once; its diff follows with the detail.
      detail = null;
      resetForm();
    }
    void load();
  });

  /** Forgets everything of the proposal shown before. */
  function startOver() {
    detail = null;
    loadError = null;
    actionError = null;
    busy = null;
    rejecting = false;
    reason = '';
    changeRequests = [];
    planTitles = new Map();
  }

  /** Puts the form back to the proposal's payload. */
  function resetForm() {
    editing = false;
    autoMerge = canAutoMerge && (shown.payload as { auto_merge?: boolean }).auto_merge === true;
    resetDrafts();
  }

  async function load() {
    const load = ++loads;
    try {
      const fetched = await api.getProposal(proposal.id);
      if (load !== loads) return;
      detail = fetched;
      loadError = null;
      if (fetched.kind === 'github.pr.create' || fetched.kind === 'github.stack.create') {
        const requests = await api.listChangeRequests(fetched.id).catch(() => null);
        if (requests && load === loads) changeRequests = requests;
      }
    } catch (error) {
      if (load === loads) loadError = error instanceof Error ? error.message : String(error);
    }
  }

  const diffCounts = (diff: string) => diffStats(parseUnifiedDiff(diff) ?? []);

  function resetDrafts() {
    if (shown.kind === 'github.issue.update' || shown.kind === 'github.pr.update') {
      updateDrafts = (shown.payload as IssueUpdatesPayload).updates.map((update) => ({ ...update, make: true }));
    }
    if (shown.kind !== 'github.issue.create') return;
    drafts = (shown.payload as IssuesPayload).issues.map((issue) => ({ ...issue, labels: [...issue.labels], file: true }));
    // A label half-typed into a field isn't part of the payload a fresh form starts from (#108), and the next
    // proposal's issue at the same position would show it.
    labelDrafts = {};
  }

  /** Records the decision; the modal only stays on this proposal to show a failure, or the link it published. */
  function applyResult(proposal: Proposal, stay = false) {
    if (proposal.status !== 'pending' && proposal.status !== 'failed') comments?.clear();
    if (detail) detail = { ...detail, ...proposal };
    onChange(proposal);
    if (proposal.status !== 'failed' && !stay) onDecided(proposal);
  }

  async function approve() {
    if (!detail) return;
    busy = 'approve';
    actionError = null;
    const edits: ProposalEdits = {};
    if (editing && pr && title !== pr.title) edits.title = title;
    if (editing && pr && body !== pr.body) edits.body = body;
    if (issues) edits.issues = drafts.filter((draft) => draft.file).map(({ file: _file, ...issue }) => issue);
    if (issueUpdates) edits.updates = updateDrafts.filter((draft) => draft.make).map(({ make: _make, ...update }) => update);
    if (pr && autoMerge !== (pr.auto_merge === true)) edits.auto_merge = autoMerge;
    if (stack && autoMerge !== (stack.auto_merge === true)) edits.auto_merge = autoMerge;
    const expiresAt = publishing ? publishExpiry(publishFor) : undefined;
    if (expiresAt) edits.expires_at = expiresAt;
    if (publishing?.site && detail.files) edits.reviewed_files = detail.files.length;
    // The link exists only once it's carried out, but the clipboard write starts now, in the click, for browsers that
    // count that strictly.
    let waiting: LinkWait | null = null;
    if (publishing) {
      linkWait?.copy?.give(null);
      waiting = linkWait = { proposal: detail.id, copy: publishCopy.enabled ? startCopy() : null };
      publishedHere.approved.add(detail.id);
    }
    try {
      applyResult(await api.approveProposal(detail.id, edits, detail.version), waiting !== null);
      editing = false;
    } catch (error) {
      actionError = error instanceof Error ? error.message : String(error);
      waiting?.copy?.give(null);
      if (waiting && linkWait === waiting) linkWait = null;
    } finally {
      busy = null;
    }
  }

  type LinkWait = { proposal: string; copy: PendingCopy | null };
  /** A publish approved here, until it's carried out: the runtime does that after answering, and its result names only
   * the publication (results are kept in the clear), so the link is fetched once it's there. */
  let linkWait = $state<LinkWait | null>(null);

  $effect(() => {
    const wait = linkWait;
    if (!wait || shown.id !== wait.proposal || shown.status === 'pending' || shown.status === 'approved') return;
    linkWait = null;
    const id = shown.status === 'executed' ? shown.result?.publication : undefined;
    if (typeof id === 'string') void lookUpLink(wait.proposal, id, wait.copy);
    else wait.copy?.give(null);
  });
  // Its outcome reaches the modal as an update of the proposal where the page follows it; a page that doesn't (the
  // dashboard leaves out one approved but not yet carried out) is caught up by asking, for as long as it waits.
  $effect(() => {
    const wait = linkWait;
    if (!wait) return;
    const started = Date.now();
    const timer = setInterval(async () => {
      if (Date.now() - started > 120_000) {
        clearInterval(timer);
        // Stopped asking: say so, and offer to ask again rather than show progress forever.
        if (linkWait === wait) {
          linkWait = null;
          wait.copy?.give(null);
          published = { proposal: wait.proposal, id: '', link: null, copied: 'idle', missing: 'unknown' };
        }
        return;
      }
      const fetched = await api.getProposal(wait.proposal).catch(() => null);
      if (fetched && linkWait === wait && proposal.id === wait.proposal && fetched.status !== 'approved') detail = fetched;
    }, 2000);
    return () => clearInterval(timer);
  });
  /** The copy a link lookup will fill, until it does. */
  let lookupCopy: PendingCopy | null = null;
  let closed = false;
  // Closed before it's carried out or its link is in: there's nothing left to copy into.
  $effect(() => () => {
    closed = true;
    untrack(() => linkWait)?.copy?.give(null);
    lookupCopy?.give(null);
  });

  /** Asks again whether approving `proposal` has published, after the modal stopped asking by itself. */
  async function recheck(proposal: string) {
    const fetched = await api.getProposal(proposal).catch(() => null);
    if (closed || !fetched) return;
    const id = fetched.status === 'executed' ? fetched.result?.publication : undefined;
    if (typeof id === 'string') void lookUpLink(proposal, id, null);
    if (fetched.status !== 'approved' && shown.id === proposal) detail = fetched;
  }

  /** Fetches the link of what approving `proposal` published, and copies it if `copy` waits for it. */
  async function lookUpLink(proposal: string, id: string, copy: PendingCopy | null) {
    published = { proposal, id, link: null, copied: 'idle', missing: null };
    lookupCopy = copy;
    const list = await api.listPublications().catch(() => null);
    if (lookupCopy === copy) lookupCopy = null;
    if (closed) return copy?.give(null);
    const publication = list?.find((p) => p.id === id);
    // Revoked meanwhile (from another tab) there's no link to give; one live with no link is a lookup to try again.
    if (!publication?.url || publication.revoked_at) {
      copy?.give(null);
      published = { proposal, id, link: null, copied: 'idle', missing: publication?.revoked_at ? 'revoked' : 'unloaded' };
      return;
    }
    const link = publicLink(publication);
    copy?.give(link);
    published = { proposal, id, link, copied: copy ? await copy.outcome : 'idle', missing: null };
  }

  /** The change's version a rejection being written was opened on: its comments are on that version's lines. */
  let rejectingOn = '';
  const MOVED = 'Its branch moved while you were rejecting it: look at the new diff, then reject again.';
  // A newer version while it still waits, from the list or the detail, closes the form rather than sending it on a diff
  // the user didn't see; once decided, the footer offers no decision anyway.
  $effect(() => {
    if (rejecting && pending && commentsOn !== rejectingOn) {
      rejecting = false;
      actionError = MOVED;
    }
  });

  async function reject() {
    if (pending && commentsOn !== rejectingOn) {
      rejecting = false;
      actionError = MOVED;
      return;
    }
    busy = 'reject';
    actionError = null;
    try {
      // The line comments drafted on a change go with it, on the version they're on (#52).
      const sent = comments?.comments() ?? [];
      applyResult(await api.rejectProposal(shown.id, reason.trim() || undefined, sent, sent.length > 0 ? shown.version : undefined));
      rejecting = false;
    } catch (error) {
      actionError = error instanceof Error ? error.message : String(error);
    } finally {
      busy = null;
    }
  }

  function startEditing() {
    if (pr) {
      title = pr.title;
      body = pr.body;
    }
    editing = true;
  }

  function discardEdits() {
    resetDrafts();
    editing = false;
  }

  /** Whether there are edits that closing the modal, or leaving editing, would throw away. */
  const dirty = $derived.by(() => {
    if (!editing) return false;
    if (pr) return title !== pr.title || body !== pr.body;
    const strip = <T extends object>(items: T[], key: string) =>
      JSON.stringify(items.map((item) => Object.fromEntries(Object.entries(item).filter(([k]) => k !== key))));
    if (issues) return strip(drafts, 'file') !== JSON.stringify(issues.issues);
    if (issueUpdates) return strip(updateDrafts, 'make') !== JSON.stringify(issueUpdates.updates);
    return false;
  });

  /** Asks before unsaved edits are thrown away; says whether to go on. */
  async function mayDiscard(action: string): Promise<boolean> {
    if (!dirty) return true;
    return (
      (await modalManager.showDialog({
        title: 'Discard your edits?',
        prompt: `Your edits haven't been used yet. ${action} throws them away.`,
        confirmText: 'Discard edits',
      })) === true
    );
  }

  async function requestClose() {
    if (await mayDiscard('Closing')) onClose();
  }

  async function leaveEditing() {
    if (await mayDiscard('Leaving editing')) discardEdits();
  }

  function startRejecting() {
    rejectingOn = commentsOn;
    rejecting = true;
    void tick().then(() => document.querySelector<HTMLTextAreaElement>('textarea[name="reason"]')?.focus());
  }

  function cancelRejecting() {
    rejecting = false;
    void tick().then(() => document.querySelector<HTMLButtonElement>('[data-testid="proposal-reject"]')?.focus());
  }

  // Esc undoes one step before it closes anything: it cancels a line comment being written or a rejection, then leaves
  // editing, then closes (#366).
  function onEscape(event: KeyboardEvent) {
    event.preventDefault();
    if (comments?.composing) comments.cancel();
    else if (rejecting) cancelRejecting();
    else if (editing) void leaveEditing();
    else void requestClose();
  }
</script>

<Dialog
  title={proposalKinds[kind]?.title ?? 'Proposal'}
  icon={summary.icon}
  size={pr || stack || merge ? 'giant' : issues || skill ? 'large' : 'medium'}
  onClose={requestClose}
  onEscapeKeydown={onEscape}
>
  <ModalBody>
    <div class="flex flex-col gap-5 pb-4" data-testid="proposal-detail">
      {#if previous}
        {@const previousStatus = proposalStatus(previous)}
        {@const previousSummary = proposalSummary(previous)}
        <div data-testid="proposal-previous">
          <Alert color={previousStatus.color} size="small" title="{previousStatus.label}: {previousSummary.label.toLowerCase()}">
            {previousSummary.title}
            {#if previous.result?.url}
              <a href={previous.result.url} target="_blank" rel="noopener noreferrer" class="inline-flex items-center gap-1 underline">
                #{previous.result.number}
                <Icon icon={mdiOpenInNew} aria-hidden />
              </a>
            {/if}
          </Alert>
        </div>
      {/if}
      <!-- Keyed: the next proposal in the same frame gets its parts afresh (its review history, which files are open). -->
      {#key shown.id}
      {#if loadError}
        <Alert color="danger" title="Couldn't load the proposal's details" size="small">{loadError}</Alert>
      {/if}
      {#if shown}
        {@const status = proposalStatus(shown)}
        <div class="flex flex-wrap items-center gap-2 text-sm">
          <Badge color={status.color} shape="round" size="small" data-testid="proposal-status">{status.label}</Badge>
          {#if pr?.draft}
            <Badge color="secondary" shape="round" size="small">Draft</Badge>
          {/if}
          {#if pr?.auto_merge}
            <Badge color="info" shape="round" size="small" data-testid="proposal-auto-merge">Merges when checks pass</Badge>
          {/if}
          {#if as}
            <Badge color="warning" shape="round" size="small" data-testid="proposal-acts-as" title="Carried out with {as}'s own {forgeName(String(shown.payload.repo ?? ''))} token, in their name">
              Acts as {as}
            </Badge>
          {/if}
          {#if pr}
            <span class="text-muted min-w-0 font-mono text-xs break-all">{pr.repo}: {pr.head} → {pr.base}</span>
          {:else if issues}
            <span class="text-muted min-w-0 font-mono text-xs break-all">{issues.repo}</span>
          {:else if issueUpdates}
            <span class="text-muted min-w-0 font-mono text-xs break-all">{issueUpdates.repo}</span>
          {:else if stack}
            <span class="text-muted min-w-0 font-mono text-xs break-all">{stack.repo}: {stack.pull_requests.length} pull requests → {stack.base}</span>
          {/if}
        </div>

        {#if shown.status === 'executed' && pr && shown.result}
          <Alert color="success" size="small" title="Pull request opened">
            <a href={shown.result.url} target="_blank" rel="noopener noreferrer" class="inline-flex items-center gap-1 underline" data-testid="proposal-result">
              #{shown.result.number}
              <Icon icon={mdiOpenInNew} aria-hidden />
            </a>
          </Alert>
        {:else if shown.status === 'executed' && stack && shown.result?.pull_requests}
          <Alert color="success" size="small" title="Pull requests opened">
            <ul class="flex flex-col gap-1">
              {#each shown.result.pull_requests as opened (opened.number)}
                <li>
                  <a href={opened.url} target="_blank" rel="noopener noreferrer" class="inline-flex items-center gap-1 underline" data-testid="proposal-result">
                    #{opened.number}
                    <Icon icon={mdiOpenInNew} aria-hidden />
                  </a>
                </li>
              {/each}
            </ul>
            {#if shown.result.message}<p class="mt-1">{shown.result.message}</p>{/if}
          </Alert>
        {:else if shown.status === 'executed' && grant}
          <Alert color="success" size="small" title="Access granted">
            {#if grant.branches === 'named'}
              The session can now push to {grant.repo}: each branch it names, once you grant it.
            {:else}
              The session can now push to <span class="font-mono">{grant.branch}</span> on {grant.repo}.
            {/if}
          </Alert>
        {:else if shown.status === 'executed' && issues && shown.result?.issues}
          <Alert color="success" size="small" title="Issues filed">
            <ul class="flex flex-col gap-1">
              {#each shown.result.issues as filed (filed.number)}
                <li>
                  <a href={filed.url} target="_blank" rel="noopener noreferrer" class="inline-flex items-center gap-1 underline" data-testid="filed-issue">
                    #{filed.number} {filed.title}
                    <Icon icon={mdiOpenInNew} aria-hidden />
                  </a>
                </li>
              {/each}
              {#each shown.result.failed ?? [] as failure, index (index)}
                <li class="text-danger">{failure.title}: {failure.error}</li>
              {/each}
            </ul>
          </Alert>
        {:else if shown.status === 'executed' && skill}
          <Alert color="success" size="small" title={skill.replaces ? 'Skill updated' : 'Skill added'}>
            Your sessions get {skill.name} from their agent's next start. It's in <a class="underline" href="/settings">Settings</a> with your other skills.
          </Alert>
        {:else if shown.status === 'failed'}
          <Alert color="danger" size="small" title="Execution failed">{shown.error ?? 'Unknown error'}</Alert>
        {:else if shown.status === 'rejected'}
          <Alert color="secondary" size="small" title="Rejected">{shown.reason || 'No reason given.'}</Alert>
        {/if}

        {#if shown.review_skipped && shown.status === 'pending'}
          <div data-testid="review-skipped">
            <Alert color="warning" size="small" title="Not reviewed">
            No review covers this version: its review ended after its last round, or a round got no verdict. Any review
            below is of an earlier version, or didn't finish.
            </Alert>
          </div>
        {/if}
        {#if shown.review_session_id}
          <ReviewHistory proposalId={shown.id} reviewSessionId={shown.review_session_id} />
        {/if}
        {#if changeRequests.length > 0}
          <ChangeRequests requests={changeRequests} />
        {/if}

        {#if pr}
          {@render pullRequest(detail, pr)}
        {:else if stack}
          {@render stackedPullRequests(detail, stack)}
        {:else if merge}
          {@render mergeProposal(detail, merge)}
        {:else if issues}
          {@render issueList()}
        {:else if issueUpdates}
          <ul class="flex flex-col gap-3" data-testid="issue-updates">
            <!-- By position: one proposal may update the same issue twice. -->
            {#each updateDrafts as update, index (index)}
              {@const current = currentIssue(update.number)}
              <li
                class={['border-light-200 flex flex-col gap-1 rounded-xl border p-3', !update.make && 'opacity-60']}
                data-testid="issue-update"
              >
                <div class="flex items-center justify-between gap-2">
                  <Text fontWeight="semi-bold">
                    <a
                      class="underline"
                      href={updateHref(issueUpdates.repo, update.number, shown.kind === 'github.pr.update' ? 'pull_request' : 'issue')}
                      target="_blank"
                      rel="noopener noreferrer"
                      data-testid="issue-update-link"
                      >#{update.number}{current ? ` ${current.title}` : ''}</a
                    >
                  </Text>
                  {#if pending}
                    <label class="text-muted flex shrink-0 items-center gap-2 text-xs">
                      <Checkbox bind:checked={update.make} aria-label="Make this update" size="tiny" />
                      Make this update
                    </label>
                  {/if}
                </div>
                <!-- What it changes, each named, in the order it's carried out (#289). -->
                <ul class="text-muted flex flex-col text-xs" data-testid="issue-update-changes">
                  {#each updateChanges(update, shown.kind === 'github.pr.update' ? 'pull_request' : 'issue') as change, index (index)}
                    <li>{change}</li>
                  {/each}
                </ul>
                {#if update.title && current}
                  <Text size="small" data-testid="issue-update-title">Title: <s class="text-muted">{current.title}</s> → {update.title}</Text>
                {:else if update.title}
                  <Text size="small" data-testid="issue-update-title">New title: {update.title}</Text>
                {/if}
                {#if editing && update.make}
                  <Field label="Comment">
                    <Textarea bind:value={update.comment} />
                  </Field>
                {:else if update.comment}
                  <div class="bg-light-100 rounded-lg p-2 text-sm"><Markdown text={update.comment} /></div>
                {/if}
                {#if !detail && (update.title || update.body !== undefined)}
                  {@render loadingChanges()}
                {/if}
                {#if current && update.body !== undefined}
                  {@const bodyDiff = diffTexts(`Body of #${update.number}`, current.body, update.body)}
                  {#if bodyDiff.additions + bodyDiff.deletions === 0}
                    <Text size="small" color="muted">The body stays as it is</Text>
                  {:else}
                    <DiffView diff={bodyDiff} wrap />
                  {/if}
                {/if}
                {#if update.body === ''}
                  <Text size="small">Clears the body</Text>
                {:else if update.body}
                  <details>
                    <summary class="text-muted cursor-pointer text-sm">{current ? 'New body, rendered' : 'New body'}</summary>
                    <div class="bg-light-100 mt-1 rounded-lg p-2 text-sm"><Markdown text={update.body} /></div>
                  </details>
                {/if}
              </li>
            {/each}
          </ul>
        {:else if grant}
          <div class="flex flex-col gap-3">
            <Heading tag="h2" size="tiny" data-testid="proposal-title">{summary.title}</Heading>
            <div class="flex flex-col gap-1">
              <Text size="small" fontWeight="semi-bold">The agent's reason</Text>
              <p class="bg-light-100 rounded-xl p-3 text-sm whitespace-pre-wrap" data-testid="proposal-reason">
                {grant.reason || 'No reason given.'}
              </p>
            </div>
            <Text color="muted" size="small">
              {#if grant.branches === 'named'}
                Approving lets the session push to {grant.repo}{grant.login ? `, as your bot ${grant.login},` : ''} the branches it names, each of which you approve, never a
                <span class="font-mono">sloppod/*</span> branch, and propose pull requests from them. Merging stays with you.
              {:else}
                Approving lets the session push to <span class="font-mono">{grant.branch}</span> on {grant.repo}{grant.login ? ` as your bot ${grant.login}` : ''} and propose
                pull requests from it. Merging stays with you.
              {/if}
            </Text>
          </div>
        {:else if publishing}
          <div class="flex flex-col gap-3" data-testid="proposal-publish">
            <Heading tag="h2" size="tiny" data-testid="proposal-title">{summary.title}</Heading>
            {#if published && published.proposal === shown.id && published.link}
              <PublishedLink link={published.link} copied={published.copied} />
            {:else if published && published.proposal === shown.id && published.missing === 'revoked'}
              <Text size="small" data-testid="proposal-published-missing">Published, but its link was revoked since.</Text>
            {:else if published && published.proposal === shown.id && published.missing === 'unloaded'}
              {@const { proposal, id } = published}
              <div class="flex flex-wrap items-center gap-2 text-sm" data-testid="proposal-published-missing">
                <span class="text-danger">Published, but its link couldn't be loaded.</span>
                <Button size="small" shape="round" variant="ghost" onclick={() => lookUpLink(proposal, id, null)}>Try again</Button>
                <a class="text-primary underline" href="/settings#sessions">Published files</a>
              </div>
            {:else if published && published.proposal === shown.id && published.missing === 'unknown'}
              {@const { proposal } = published}
              <div class="flex flex-wrap items-center gap-2 text-sm" data-testid="proposal-published-missing">
                <span class="text-danger">Approved, but whether it's published yet couldn't be checked.</span>
                <Button size="small" shape="round" variant="ghost" onclick={() => recheck(proposal)}>Check again</Button>
              </div>
            {:else if linkWait?.proposal === shown.id || (published && published.proposal === shown.id)}
              <Text color="muted" size="small" data-testid="proposal-publishing">Publishing…</Text>
            {/if}
            <Text color="muted" size="small">
              {#if publishing.site}
                A site of {publishing.files} files, {bytes(publishing.size)} in all, opening at {publishing.name}. This is every file as
                it was when the agent proposed it:
              {:else}
                {bytes(publishing.size)} · {publishing.content_type.split(';')[0]}. This is the file as it was when the agent proposed
                it:
              {/if} approving publishes exactly these bytes, which anyone with the link can open without signing in, until you
              revoke it in Settings.
            </Text>
            {#if publishing.scripts_off}
              <Text size="small" data-testid="proposal-publish-scripts-off">
                It seems to have a <code>&lt;script&gt;</code>, which won't run at its public link: published pages run scripts only
                on a publish host of their own.
              </Text>
            {/if}
            <div class="grid gap-3 {detail?.previous_snapshot ? 'md:grid-cols-2' : ''}">
              {#if detail?.previous_snapshot}
                <div class="flex flex-col gap-1">
                  <Text size="small" fontWeight="semi-bold">Published now</Text>
                  {#if detail.previous_site}
                    <SiteReview
                      sessionId={shown.session_id}
                      snapshot={detail.previous_snapshot}
                      entry={detail.previous_name ?? publishing.name}
                      testid="proposal-publish-previous"
                    />
                  {:else}
                    {@render snapshotView(detail.previous_snapshot, detail.previous_content_type ?? publishing.content_type, 'proposal-publish-previous')}
                  {/if}
                </div>
              {/if}
              <div class="flex flex-col gap-1">
                {#if detail?.previous_snapshot}<Text size="small" fontWeight="semi-bold">Proposed</Text>{/if}
                {#if publishing.site}
                  <SiteReview
                    sessionId={shown.session_id}
                    snapshot={publishing.snapshot}
                    entry={publishing.name}
                    files={detail?.files}
                    testid="proposal-publish-snapshot"
                  />
                {:else}
                  {@render snapshotView(publishing.snapshot, publishing.content_type, 'proposal-publish-snapshot')}
                {/if}
              </div>
            </div>
            {#if pending && !publishing.update}
              <label class="flex items-center gap-2 text-sm">
                The link lasts
                <select class="bg-light-100 rounded-lg px-2 py-1" bind:value={publishFor} data-testid="proposal-publish-expiry">
                  {#each PUBLISH_FOR as choice (choice.value)}
                    <option value={choice.value}>{choice.label}</option>
                  {/each}
                </select>
              </label>
            {/if}
          </div>
        {:else if newTag}
          <div class="flex flex-col gap-3">
            <Heading tag="h2" size="tiny" data-testid="proposal-title">{summary.title}</Heading>
            <div class="flex flex-col gap-1">
              <Text size="small" fontWeight="semi-bold">The agent's reason</Text>
              <p class="bg-light-100 rounded-xl p-3 text-sm whitespace-pre-wrap" data-testid="proposal-reason">
                {newTag.reason || 'No reason given.'}
              </p>
            </div>
            <Text color="muted" size="small">
              Approving creates the tag {newTag.name}, only a name, and puts it on the session; give it rules or instructions
              in Settings → Tags. If you've made a tag by that name meanwhile, that one is used, unless it carries instructions:
              then approving fails, and the agent can propose adding that tag.
            </Text>
          </div>
        {:else if skill}
          {@render skillProposal(skill)}
        {:else if plan}
          <div class="flex flex-col gap-3">
            <Heading tag="h2" size="tiny" data-testid="proposal-title">{summary.title}</Heading>
            <div class="flex flex-col gap-1">
              <Text size="small" fontWeight="semi-bold">The agent's reason</Text>
              <p class="bg-light-100 rounded-xl p-3 text-sm whitespace-pre-wrap" data-testid="proposal-reason">
                {(shown.payload.reason as string) || 'No reason given.'}
              </p>
            </div>
            <ul class="flex flex-col gap-1 text-sm">
              {#each plan as change, index (index)}
                <li data-testid="plan-change">
                  {planChangeText(change, planTitles)}
                  {#if change.action === 'mark_unattended'}
                    <span class="text-muted text-xs">
                      Its description, as you approve it (<a class="underline" href="/work/{shown.payload.graph}">open the graph</a>):
                    </span>
                    <p class="bg-light-100 mt-1 rounded-xl p-3 whitespace-pre-wrap" data-testid="plan-change-description">
                      {change.description || 'No description.'}
                    </p>
                  {/if}
                </li>
              {/each}
            </ul>
          </div>
        {:else}
          <div class="flex flex-col gap-2">
            <Heading tag="h2" size="tiny" data-testid="proposal-title">{summary.title}</Heading>
            <Text color="muted" size="small">This UI doesn't know this kind of proposal yet. Its payload:</Text>
            <pre class="bg-light-100 max-h-[50dvh] overflow-auto rounded-lg p-3 font-mono text-xs" data-testid="proposal-payload">{JSON.stringify(shown.payload, null, 2)}</pre>
          </div>
        {/if}

        <Text color="muted" size="tiny">
          Proposed {absoluteTime(shown.created_at)}{#if shown.decided_at}, decided {absoluteTime(shown.decided_at)}{/if}{#if shown.decided_by?.startsWith('standing-approval:')}
            by a standing approval{/if}
        </Text>
      {/if}
      {/key}
    </div>
  </ModalBody>

  <!-- The footer stays mounted: @immich/ui's Modal throws if a footer child unmounts while open. -->
  <ModalFooter>
    <div class="flex w-full flex-col gap-3">
      {#if actionError}
        <Alert color="danger" size="small">{actionError}</Alert>
      {/if}
      {#if !pending}
        <div class="flex justify-end">
          <Button color="secondary" shape="round" onclick={onClose}>Done</Button>
        </div>
      {:else if rejecting}
        <Field label="Reason (optional)">
          <Textarea
            bind:value={reason}
            rows={2}
            name="reason"
            placeholder={comments ? 'Tell the agent why, and whether to change it and propose again' : 'Tell the agent why'}
          />
        </Field>
        <div class="flex flex-wrap items-center justify-end gap-2">
          {#if comments}
            <Text size="small" color="muted" class="mr-auto" data-testid="reject-comments-count">
              {#if drafted === 0}
                No comments on lines: add some with the + beside a line.
              {:else}
                {drafted === 1 ? '1 comment on lines goes' : `${drafted} comments on lines go`} with it.
              {/if}
            </Text>
          {/if}
          <Button color="secondary" variant="ghost" shape="round" onclick={cancelRejecting}>Cancel</Button>
          <Button color="danger" shape="round" loading={busy === 'reject'} onclick={reject}>Reject</Button>
        </div>
      {:else}
        <div class="flex flex-wrap items-center justify-end gap-2">
          {#if canAutoMerge}
            <label class="text-muted mr-auto flex items-center gap-2 text-sm">
              <Checkbox bind:checked={autoMerge} aria-label="Merge when checks pass" />
              {stack ? 'Merge the stack when checks pass' : 'Merge when checks pass'}
            </label>
          {/if}
          <Button
            color="danger"
            variant={commenting ? 'filled' : 'outline'}
            shape="round"
            disabled={busy !== null}
            onclick={startRejecting}
            data-testid="proposal-reject"
          >
            Reject{drafted ? ` (${drafted})` : ''}…
          </Button>
          {#if editing}
            <Button color="secondary" variant="ghost" shape="round" onclick={discardEdits}>Discard edits</Button>
          {:else if pr || issues || issueUpdates}
            <Button color="secondary" variant="outline" shape="round" onclick={startEditing}>Edit</Button>
          {/if}
          <Button
            color="success"
            variant={commenting ? 'outline' : 'filled'}
            shape="round"
            title={commenting ? 'Approving drops your line comments: they go only with Reject' : undefined}
            loading={busy === 'approve'}
            disabled={!detail || busy === 'reject' || (issues !== null && filing === 0) || (issueUpdates !== null && making === 0)}
            onclick={approve}
            data-testid="proposal-approve"
          >
            {proposalSummary(shown, issues ? filing : issueUpdates ? making : undefined).approve}
          </Button>
        </div>
      {/if}
    </div>
  </ModalFooter>
</Dialog>

{#snippet snapshotView(snapshot: string, type: string, testid: string)}
  {#if INLINE_TYPES.includes(type)}
    <img src={snapshotUrl(snapshot)} alt="The snapshot" class="border-light-200 max-h-96 max-w-full self-start rounded-lg border" data-testid={testid} />
  {:else if /^(text\/|image\/svg\+xml|application\/(pdf|json))/.test(type)}
    <!-- Served sandboxed, with no scripts and no requests of its own (ADR 34). -->
    <iframe
      src={snapshotUrl(snapshot)}
      title="The snapshot"
      sandbox=""
      referrerpolicy="no-referrer"
      class="border-light-200 h-96 w-full rounded-lg border bg-white"
      data-testid={testid}
    ></iframe>
  {:else}
    <a href={snapshotUrl(snapshot)} download class="text-primary text-sm" data-testid={testid}>Download the snapshot</a>
  {/if}
{/snippet}

{#snippet issueList()}
  <div class="flex flex-col gap-3">
    {#each drafts as draft, index (index)}
      <section
        class="border-light-200 flex flex-col gap-2 rounded-xl border p-3 {draft.file ? '' : 'opacity-50'}"
        data-testid="issue-draft"
      >
        <div class="flex items-start gap-2">
          {#if pending}
            <Checkbox bind:checked={draft.file} aria-label="File this issue" class="mt-0.5" />
          {/if}
          {#if editing && draft.file}
            <Input bind:value={draft.title} aria-label="Issue title" class="grow" />
          {:else}
            <Heading tag="h3" size="tiny" data-testid="issue-title">{draft.title}</Heading>
          {/if}
        </div>
        {#if draft.work}
          {@const work = draft.work as { item?: string; role?: string; parent_id?: string }}
          {@const target = work.item ?? work.parent_id}
          {#if target}
            <!-- Where filing it puts it in the work graph (#611), which approving it approves too. -->
            <Text size="small" color="muted" data-testid="issue-work">
              {#if work.item}
                Linked from <a class="underline" href={workHref(target)}>{workTitle(target) ?? target}</a>, which it
                {work.role === 'related' ? 'relates to' : 'completes'}
              {:else}
                A new item of its own, part of <a class="underline" href={workHref(target)}>{workTitle(target) ?? target}</a>
              {/if}
            </Text>
          {/if}
        {/if}
        {#if editing && draft.file}
          <!-- Labels a reviewer can change, so a wrong one doesn't mean rejecting the whole proposal (#108). -->
          <div class="flex flex-wrap items-center gap-2" data-testid="issue-labels">
            {#each draft.labels as label (label)}
              <span class="flex items-center gap-1">
                <Badge size="tiny" shape="round" color="secondary">{label}</Badge>
                <IconButton
                  icon={mdiClose}
                  aria-label="Remove label {label}"
                  variant="ghost"
                  shape="round"
                  size="tiny"
                  color="secondary"
                  onclick={() => removeLabel(index, label)}
                />
              </span>
            {/each}
            {#if draft.labels.length === 0}
              <Text size="small" color="muted">No labels</Text>
            {/if}
          </div>
          <form
            class="flex items-end gap-2"
            onsubmit={(event) => {
              event.preventDefault();
              addLabel(index);
            }}
          >
            <div class="w-48">
              <Field label="Add a label">
                <Input bind:value={labelDrafts[index]} placeholder="priority" />
              </Field>
            </div>
            <Button type="submit" size="small" shape="round" disabled={!(labelDrafts[index] ?? '').trim()}>Add</Button>
          </form>
        {:else if draft.labels.length > 0}
          <div class="flex flex-wrap gap-1">
            {#each draft.labels as label (label)}
              <Badge size="tiny" shape="round" color="secondary">{label}</Badge>
            {/each}
          </div>
        {/if}
        {#if editing && draft.file}
          <Textarea bind:value={draft.body} rows={6} aria-label="Issue description" class="font-mono" />
        {:else if draft.body.trim()}
          <div class="bg-light-100 rounded-xl p-3 text-sm">
            <Markdown text={draft.body} />
          </div>
        {/if}
      </section>
    {/each}
  </div>
{/snippet}

{#snippet stackedPullRequests(detail: ProposalDetail | null, stack: StackPayload)}
  <Text color="muted" size="small">
    Each pull request merges into the one before it, the first into <span class="font-mono">{stack.base}</span>. Approving
    opens them all and links them as a stack on GitHub.
  </Text>
  {#each stack.pull_requests as layer, index (layer.head)}
    {@const changes = detail?.layers?.[index]}
    {@const counts = changes ? diffCounts(changes.diff) : null}
    <details class="group/layer border-light-200 rounded-2xl border" data-testid="stack-layer">
      <summary class="flex cursor-pointer list-none items-start gap-2 p-3">
        <Icon icon={mdiChevronRight} size="1.25rem" class="text-muted mt-0.5 shrink-0 transition-transform group-open/layer:rotate-90" aria-hidden />
        <div class="flex min-w-0 grow flex-col gap-1">
          <Heading tag="h2" size="tiny">{index + 1}. {layer.title}</Heading>
          <span class="text-muted font-mono text-xs break-all">
            {layer.head} → {layer.base}{#if counts}
              <span class="ms-2 font-sans">
                <span class="text-success-600">+{counts.additions}</span>
                <span class="text-danger-600">−{counts.deletions}</span>
              </span>{/if}
          </span>
        </div>
      </summary>
      <div class="flex flex-col gap-3 px-3 pb-3">
        {#if layer.body.trim()}
          <div class="bg-light-100 rounded-xl p-3 text-sm">
            <Markdown text={layer.body} />
          </div>
        {/if}
        {#if changes}
          <PullRequestChanges diff={changes.diff} commits={changes.commits} bind:wrap={wrapLines} {comments} head={layer.head} />
        {:else if !detail}
          {@render loadingChanges()}
        {/if}
      </div>
    </details>
  {/each}
{/snippet}

{#snippet pullRequest(detail: ProposalDetail | null, pr: PullRequestPayload)}
  {#if editing}
    <div class="flex flex-col gap-3">
      <Field label="Title">
        <Input bind:value={title} name="title" />
      </Field>
      <Field label="Description">
        <Textarea bind:value={body} rows={10} name="body" class="font-mono" />
      </Field>
    </div>
  {:else}
    <div class="flex flex-col gap-2">
      <Heading tag="h2" size="tiny" data-testid="proposal-title">{pr.title}</Heading>
      {#if pr.body.trim()}
        <div class="bg-light-100 rounded-xl p-3 text-sm">
          <Markdown text={pr.body} />
        </div>
      {:else}
        <Text color="muted" size="small">No description.</Text>
      {/if}
    </div>
  {/if}

  {#if detail}
    <PullRequestChanges diff={detail.diff ?? ''} commits={detail.commits ?? []} bind:wrap={wrapLines} {comments} />
  {:else}
    {@render loadingChanges()}
  {/if}
{/snippet}

{#snippet mergeProposal(detail: ProposalDetail | null, merge: MergePayload)}
  <div class="flex flex-col gap-2" data-testid="merge-proposal">
    <Heading tag="h2" size="tiny" data-testid="proposal-title">
      <a href={merge.url} target="_blank" rel="noopener noreferrer" class="inline-flex items-center gap-1 underline">
        #{merge.number} {merge.title}
        <Icon icon={mdiOpenInNew} aria-hidden />
      </a>
    </Heading>
    <Text size="small">
      Sets it to merge once its required checks pass, at <code class="font-mono">{merge.head_sha.slice(0, 7)}</code>{#if merge.author}, by {merge.author}{/if}.
      {#if merge.reviewed_sha}
        Its change moved since it was approved at <code class="font-mono">{merge.reviewed_sha.slice(0, 7)}</code>.
      {/if}
      {#if forgeName(merge.repo) === 'Forgejo'}
        Forgejo merges whatever its head is by then, so sloppod calls the merge off before any push to it lets the push through.
      {/if}
    </Text>
    {#if merge.body.trim()}
      <div class="bg-light-100 rounded-xl p-3 text-sm">
        <Markdown text={merge.body} />
      </div>
    {/if}
  </div>

  {#if detail}
    {#if merge.reviewed_sha}
      <section class="flex flex-col gap-2" data-testid="interdiff">
        <Heading tag="h3" size="tiny">What changed since it was approved</Heading>
        {#if detail.interdiff_error !== undefined}
          <Text color="muted" size="small">The change approved before couldn't be read ({detail.interdiff_error}); the whole change is below.</Text>
        {:else if !detail.interdiff?.trim()}
          <Text color="muted" size="small">Nothing in the change itself: only what it's based on moved.</Text>
        {:else}
          {@const files = parseUnifiedDiff(detail.interdiff)}
          {#if files === null}
            <pre class="bg-light-100 max-h-[60dvh] overflow-auto rounded-lg p-3 font-mono text-xs">{detail.interdiff}</pre>
          {:else}
            <Text color="muted" size="small">Lines of the change added (+) or dropped (−) since then, file by file.</Text>
            {#each files as file, index (index)}
              <DiffView diff={file} wrap={wrapLines} />
            {/each}
          {/if}
        {/if}
      </section>
    {/if}
    <PullRequestChanges diff={detail.diff ?? ''} commits={detail.commits ?? []} bind:wrap={wrapLines} />
  {:else}
    {@render loadingChanges()}
  {/if}
{/snippet}

<!-- Where the changes will be, while they're fetched: nothing for a quick fetch, a small note for a slow one. -->
{#snippet loadingChanges()}
  {#if slow && !loadError}
    <div class="text-muted flex items-center gap-2 text-sm" data-testid="proposal-changes-loading">
      <LoadingSpinner size="small" />
      Loading the changes…
    </div>
  {/if}
{/snippet}

{#snippet skillProposal(skill: SkillProposalPayload)}
  <div class="flex flex-col gap-3" data-testid="skill-proposal">
    <div class="flex flex-col gap-1">
      <Heading tag="h2" size="tiny" data-testid="proposal-title">{summary.title}</Heading>
      <Text size="small">{skill.description}</Text>
      <Text color="muted" size="small">
        {#if skill.git}
          From <a class="underline" href={treeUrl(skill.git.repo, skill.git.commit, skill.git.path)} target="_blank" rel="noopener noreferrer"
            >{skill.git.repo}{skill.git.path ? `/${skill.git.path}` : ''}</a
          >
          at <span class="font-mono">{skill.git.commit.slice(0, 7)}</span>,
        {:else}
          Written by the session,
        {/if}
        {skill.files.length} file{skill.files.length === 1 ? '' : 's'}. Its scripts would run in all your sessions’ pods.
      </Text>
    </div>
    <div class="flex flex-col gap-1">
      <Text size="small" fontWeight="semi-bold">The agent's reason</Text>
      <p class="bg-light-100 rounded-xl p-3 text-sm whitespace-pre-wrap" data-testid="proposal-reason">{skill.reason || 'No reason given.'}</p>
    </div>
    {#if detail?.changes}
      <Text size="small" fontWeight="semi-bold">
        {detail.existing ? `What changes from your ${skill.name}` : 'Its files'}
      </Text>
      {#if skill.replaces && detail.existing?.id !== skill.replaces}
        <Alert color="warning" size="small">Your skill {skill.name} that this updates was deleted or renamed since it was proposed, so approving it fails.</Alert>
      {:else if !skill.replaces && detail.existing}
        <Alert color="warning" size="small">You've added a skill named {skill.name} since this was proposed, so approving it fails.</Alert>
      {/if}
      <SkillChanges changes={detail.changes} />
    {:else if !detail}
      {@render loadingChanges()}
    {/if}
  </div>
{/snippet}
