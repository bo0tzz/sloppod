<script lang="ts">
  import { editableMessage, editFolds, writingCalls, type MessageItem, type ToolItem, type TranscriptItem } from '#lib/acp/transcript.svelte.ts';
  import { SvelteSet } from 'svelte/reactivity';
  import type { Highlight, SecretRequest, Shown } from '#lib/api.ts';
  import { clipboardCards } from '#lib/clipboard.ts';
  import { matchHighlights } from '#lib/highlights.ts';
  import { matchSecretRequests } from '#lib/secrets.ts';
  import { matchShown, type PaneTarget } from '#lib/shown.ts';
  import ClipboardCard from './ClipboardCard.svelte';
  import CompactionView from './CompactionView.svelte';
  import HighlightCard from './HighlightCard.svelte';
  import MessageView from './MessageView.svelte';
  import NoticeView from './NoticeView.svelte';
  import PlanView from './PlanView.svelte';
  import SecretRequestCard from './SecretRequestCard.svelte';
  import ShownCard from './ShownCard.svelte';
  import SystemNotice from './SystemNotice.svelte';
  import ThoughtView from './ThoughtView.svelte';
  import ToolCallView from './ToolCallView.svelte';
  import ToolFold from './ToolFold.svelte';
  import TranscriptView from './TranscriptView.svelte';
  import WritingCalls from './WritingCalls.svelte';

  let {
    items,
    running = false,
    sessionId,
    highlights = [],
    onSeen,
    onSnooze,
    secretRequests = [],
    shown = [],
    copies = false,
    onOpenShown,
    onSeal,
    onDecline,
    onResume,
    awaiting = new Set<string>(),
    unreadAfter = null,
    onEdit,
    foldEdits = true,
  }: {
    items: TranscriptItem[];
    running?: boolean;
    sessionId?: string;
    /** What the agent highlighted: a `highlight` tool call that made one shows as its card. */
    highlights?: Highlight[];
    onSeen?: (highlight: Highlight) => Promise<void>;
    /** Puts a highlight off until later (#467). */
    onSnooze?: (highlight: Highlight, until: Date) => Promise<void>;
    /** The secrets the agent asked for (ADR 36): a `request_secret` call that made one shows as its form. */
    secretRequests?: SecretRequest[];
    /** The files and ports the agent showed (ADR 34): a `show_user` call whose record is loaded shows as its card. */
    shown?: Shown[];
    /** Whether what's served of shown files is their copies, as of when they were read: the session isn't running. */
    copies?: boolean;
    /** Opens a shown port or file in the pane beside the chat; without it, cards offer only what the UI origin serves. */
    onOpenShown?: (target: PaneTarget) => void;
    onSeal?: (request: SecretRequest, sealed: string) => Promise<void>;
    onDecline?: (request: SecretRequest, reason: string) => Promise<void>;
    onResume?: () => void;
    /** The ids of the tool calls waiting for the user's permission: they stay out of a fold. */
    awaiting?: Set<string>;
    /** The seq of the last event read (#48): an "Unread" bar goes above the first item after it. `null` for no bar. */
    unreadAfter?: number | null;
    /** Edits the user's latest message (#47): offered on it while it can be edited. */
    onEdit?: (message: MessageItem) => void;
    /** Folds edited messages' earlier versions under them; off under such a fold, which shows every version flat. */
    foldEdits?: boolean;
  } = $props();
  const highlighted = $derived(matchHighlights(items, highlights));
  const clips = $derived(clipboardCards(items));
  const secrets = $derived(matchSecretRequests(items, secretRequests));
  const shownFiles = $derived(matchShown(items, shown));

  /** The sloppod tools that put something in front of the user: a question, a proposal, a report. */
  const ASKS = /(^|__|\.)(ask_user|AskUserQuestion|propose_[a-z_]+|request_repository|request_owner_identity|report_done)$/;
  /** What stays out of a fold because the user needs to see it: a highlight, text to copy, a shown file, a failed call, a permission request... */
  const needsUser = (item: ToolItem) =>
    highlighted.has(item.toolCallId) ||
    secrets.matched.has(item.toolCallId) ||
    clips.has(item.toolCallId) ||
    shownFiles.has(item.toolCallId) ||
    item.status === 'failed' ||
    awaiting.has(item.toolCallId) ||
    ASKS.test(item.title) ||
    /(^|__|\.)(highlight|retract_highlight|retract_clipboard|retract_shown|withdraw_secret_request)$/.test(item.title);

  /** A card the user acts on (a highlight, a secret to seal, text to copy, a shown file, a permission to answer): it stays in the
   * chat, out of an edit's fold, since what it asks for doesn't go away with the message (#47). */
  const actionable = (item: TranscriptItem) =>
    item.type === 'tool' &&
    (highlighted.has(item.toolCallId) ||
      secrets.matched.has(item.toolCallId) ||
      clips.has(item.toolCallId) ||
      shownFiles.has(item.toolCallId) ||
      awaiting.has(item.toolCallId));

  /** Edited messages (#47): where each one's earlier versions begin, and the items those take, drawn only under it. */
  const folds = $derived(foldEdits ? editFolds(items) : new Map<number, number>());
  const folded = $derived.by(() => {
    const folded = new Set<number>();
    for (const [edited, from] of folds)
      for (let index = from; index < edited; index++) if (!actionable(items[index])) folded.add(index);
    return folded;
  });
  /** The edited messages whose earlier versions are shown, by key: folded again by default. */
  const unfolded = new SvelteSet<string>();
  const editable = $derived(onEdit ? editableMessage(items) : null);
  /** The calls of the response the model is writing; none while one of them waits on the user instead. */
  const writing = $derived.by(() => {
    const calls = running ? writingCalls(items) : [];
    return calls.some((call) => awaiting.has(call.toolCallId)) ? [] : calls;
  });

  /**
   * What's drawn: each item as it is, except that a run with two or more tool calls folds into one block (#446). A run is
   * tool calls with nothing in them the user needs, and the thoughts between them, which agents interleave with their
   * calls; the fold goes from its first call to its last, so a thought before or after it, such as the live one at the
   * end of a running turn, stays out in the open. It keeps the place of its first call.
   */
  type Folded = ToolItem | MessageItem;
  type Row = { item: TranscriptItem; index: number } | { fold: Folded[]; key: string; index: number };
  const rows = $derived.by((): Row[] => {
    const rows: Row[] = [];
    let run: { item: Folded; index: number }[] = [];
    const flush = () => {
      const calls = run.flatMap((entry, at) => (entry.item.type === 'tool' ? [at] : []));
      if (calls.length >= 2) {
        const first = calls[0];
        const last = calls[calls.length - 1];
        rows.push(...run.slice(0, first));
        const folded = run.slice(first, last + 1);
        rows.push({ fold: folded.map((entry) => entry.item), key: `fold-${folded[0].item.key}`, index: folded[0].index });
        rows.push(...run.slice(last + 1));
      } else {
        rows.push(...run);
      }
      run = [];
    };
    items.forEach((item, index) => {
      if (folded.has(index)) return;
      if ((item.type === 'tool' && !needsUser(item)) || item.type === 'thought') {
        run.push({ item, index });
      } else {
        flush();
        rows.push({ item, index });
      }
    });
    flush();
    return rows;
  });

  const rowItems = (row: Row) => ('fold' in row ? row.fold : [row.item]);
  /** What an item is called, where it has a name the rows of an older page don't share: a message's id or a tool call's. */
  const nameOf = (item: TranscriptItem) => {
    if (item.type === 'user' || item.type === 'agent') return item.messageId ? `message:${item.messageId}` : '';
    if (item.type === 'tool') return `tool:${item.toolCallId}`;
    return '';
  };
  /**
   * What a row holds, for finding it again once the chat's history has grown above it: a page going in there leaves
   * these alone, and the updates a live turn adds to a row don't change them. A fold carries every tool call it folds,
   * not only the first: a page from before it can widen the fold to older calls.
   */
  const rowNames = (row: Row) => rowItems(row).map(nameOf).filter(Boolean);
  /** The last event that touched the row, the first one that made an item in it, and the last that added to one: the bar goes above the first row with something added after the read position. */
  const rowSeq = (row: Row) => Math.max(...rowItems(row).map((item) => item.seq));
  const rowFirstSeq = (row: Row) => Math.min(...rowItems(row).map((item) => item.firstSeq));
  const rowAddedSeq = (row: Row) => Math.max(...rowItems(row).map((item) => item.addedSeq));
  const firstUnread = $derived(
    unreadAfter === null ? -1 : rows.findIndex((row) => rowAddedSeq(row) > unreadAfter),
  );

  // The turn each item is part of, as the debug bundle's query names it: the message that started it, steered
  // messages aside. Loaded history can begin part way through a turn: what comes before the first message loaded is
  // in the turn before that message's or, with no message loaded, in the latest.
  const turns = $derived.by(() => {
    const starts = (item: TranscriptItem) =>
      item.type === 'user' && !item.steering && item.messageId ? item.messageId : null;
    const first = items.map(starts).find((id) => id !== null);
    let turn = first ? `?before=${encodeURIComponent(first)}` : '';
    return items.map((item) => {
      const id = starts(item);
      if (id) turn = `?message=${encodeURIComponent(id)}`;
      return turn;
    });
  });

  function bundleUrl(index: number): string | undefined {
    if (!sessionId) return undefined;
    return `/api/v1/sessions/${encodeURIComponent(sessionId)}/debug-bundle${turns[index]}`;
  }
</script>

<div class="flex flex-col gap-3" data-testid="transcript">
  {#each rows as row, at ('fold' in row ? row.key : row.item.key)}
    {#if at === firstUnread}
      <div class="text-primary flex items-center gap-3 text-xs font-medium" data-testid="unread-divider" data-unread-divider>
        <span class="bg-primary/40 h-px grow"></span>
        Unread
        <span class="bg-primary/40 h-px grow"></span>
      </div>
    {/if}
    <!-- Off-screen rows aren't laid out or painted until they come near (a long transcript stays smooth). -->
    <div
      class="[contain-intrinsic-size:auto_4rem] [content-visibility:auto]"
      data-seq={rowSeq(row)}
      data-first-seq={rowFirstSeq(row)}
      data-row-names={rowNames(row).join(' ') || undefined}
    >
      {#if 'fold' in row}
        <ToolFold items={row.fold} />
      {:else}
        {@const item = row.item}
        {@const index = row.index}
        {#if item.type === 'user' && item.notice}
          <SystemNotice message={item} />
        {:else if item.type === 'user' || item.type === 'agent'}
          <MessageView
            message={item}
            bundleUrl={item.type === 'agent' ? bundleUrl(index) : undefined}
            streaming={running && index === items.length - 1}
            edited={folds.has(index)}
            earlierShown={unfolded.has(item.key)}
            onToggleEarlier={() => (unfolded.has(item.key) ? unfolded.delete(item.key) : unfolded.add(item.key))}
            onEdit={index === editable && onEdit ? () => onEdit(item) : undefined}
          />
          {#if folds.has(index) && unfolded.has(item.key)}
            <!-- The earlier versions and the agent's replies to them, as they were, under the version that replaced them. -->
            <div
              class="border-light-300 mt-2 ms-auto max-w-[85%] border-s-2 ps-3 opacity-75"
              data-testid="earlier-versions"
            >
              <TranscriptView
                items={items.slice(folds.get(index), index).filter((earlier) => !actionable(earlier))}
                {sessionId}
                foldEdits={false}
              />
            </div>
          {/if}
        {:else if item.type === 'thought'}
          <ThoughtView thought={item} active={running && index === items.length - 1} />
        {:else if item.type === 'tool' && highlighted.has(item.toolCallId) && onSeen}
          <HighlightCard highlight={highlighted.get(item.toolCallId)!} {onSeen} {onSnooze} />
        {:else if item.type === 'tool' && secrets.matched.has(item.toolCallId) && onSeal && onDecline}
          <SecretRequestCard request={secrets.matched.get(item.toolCallId)!} {onSeal} {onDecline} />
        {:else if item.type === 'tool' && clips.has(item.toolCallId)}
          <ClipboardCard clip={clips.get(item.toolCallId)!} />
        {:else if item.type === 'tool' && shownFiles.has(item.toolCallId)}
          <ShownCard shown={shownFiles.get(item.toolCallId)!} copy={copies} onOpen={onOpenShown} />
        {:else if item.type === 'tool'}
          <ToolCallView tool={item} />
        {:else if item.type === 'plan'}
          <PlanView plan={item} />
        {:else if item.type === 'compaction'}
          <CompactionView compaction={item} />
        {:else if item.type === 'notice'}
          <!-- Resume only from the last thing in the transcript: anything sent since has carried on already. -->
          <NoticeView notice={item} onResume={item.resume && !running && index === items.length - 1 ? onResume : undefined} />
        {/if}
      {/if}
    </div>
  {/each}
  {#if writing.length > 0}
    <WritingCalls calls={writing} />
  {/if}
  <!-- An open request no call in the transcript claims (an agent that doesn't pass results on) still shows, after it. -->
  {#if onSeal && onDecline}
    {#each secrets.unmatched.filter((request) => request.state === 'open') as request (request.id)}
      <SecretRequestCard {request} {onSeal} {onDecline} />
    {/each}
  {/if}
</div>
