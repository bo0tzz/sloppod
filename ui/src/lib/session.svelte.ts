import { ConnectionClosedError, type ConnectionState, type RequestId } from './acp/connection.ts';
import { Transcript } from './acp/transcript.svelte.ts';
import type {
  ContentBlock,
  LoadSessionResponse,
  ElicitationRequest,
  ElicitationResponse,
  RequestPermissionRequest,
  SessionConfigOption,
  SessionNotification,
  SessionUpdate,
  StopReason,
} from './acp/types.ts';
import { app, type Consumer } from './app-connection.svelte.ts';
import {
  api,
  ApiError,
  newerProposal,
  newerSession,
  type Highlight,
  type Proposal,
  type SecretRequest,
  type Session,
  type Shown,
  type WorkDone,
} from './api.ts';
import { loadUnconfirmed, saveAnswer, saveUnconfirmed, type Outgoing } from './drafts.ts';
import { fileLink } from './files.ts';
import { publishedHere } from './publishing.svelte.ts';
import { sessions } from './sessions.svelte.ts';
import { newTraceparent } from './trace.ts';

export type PendingPermission = RequestPermissionRequest & { rpcId: RequestId };
/**
 * A question from the agent. `stale` while the connection is down: it can't be answered then, and the runtime sends
 * it again once the session has loaded, as a new request that takes its place.
 */
export type PendingQuestion = ElicitationRequest & {
  rpcId: RequestId;
  stale?: boolean;
  /** What tells it apart: see `questionKey`. */
  key: string;
  /** Whether `key` stays the same when it's sent again, so it can be matched and its answer kept across reloads. */
  stable: boolean;
};

/** Numbers questions that have no identity of their own, uniquely for as long as the page lives. */
let unidentified = 0;

/**
 * What tells a question apart, across reconnects too: the id sloppod gives it — an `ask_user` question's, or a tool's
 * question's own (`cardId`, which is sloppod's because a server's `elicitationId` isn't unique: two servers can choose
 * the same one) — then the agent's tool call. A question with none gets a key of its own for this page, never matched
 * with another; request ids can't serve, since every connection numbers them from 1.
 */
export function questionKey(question: ElicitationRequest): { key: string; stable: boolean } {
  const stable =
    question._meta?.sloppod?.questionId ?? question._meta?.sloppod?.cardId ?? question.elicitationId ?? question.toolCallId;
  return stable ? { key: stable, stable: true } : { key: `unidentified:${++unidentified}`, stable: false };
}

/** How long a question shown while reconnecting waits to be sent again before it's taken down. */
const STALE_QUESTION_GRACE_MS = 10_000;
/** A message waiting for the running turn to end (`_sloppod/queue`). `edits`: an edit of the message with that id (#47), which runs once the turn it stopped ends: it can't be steered in. */
export type QueuedMessage = { id: string; prompt: ContentBlock[]; edits?: string };

/**
 * Where the reader was in a session's chat, for showing it to them again where they left it (#93): the rows at the top
 * of the view by the names they have (#485), the offset the first of them was at, and whether the view was following
 * the bottom.
 */
export type ReaderPlace = { names: string[]; seq: number; offset: number; atBottom: boolean };

/** How many sessions' views are kept for switching back to (#93): the chat then shows at once, without a replay. */
const RECENT_VIEWS = 4;

/** How many pages of history catching a view up fills in before starting it over instead (#93). */
const GAP_PAGES = 10;

/** The views of the sessions opened lately, least recently shown first. */
const recentViews = new Map<string, SessionView>();

/**
 * The view of a session: the one it had if it's among those opened lately, so switching back shows its chat at once
 * (#93), and what it missed is caught up from a load underneath.
 */
export function sessionView(id: string): SessionView {
  const kept = recentViews.get(id);
  // Only one with its chat already: a session whose load is still on its way has nothing to show, and the load in
  // flight belongs to the view that asked for it, which a new one waits out (#454).
  if (kept?.loaded) {
    // Shown again: last in the map, so the one that goes first is the one left alone longest.
    recentViews.delete(id);
    recentViews.set(id, kept);
    return kept;
  }
  const view = new SessionView(id);
  recentViews.set(id, view);
  // The oldest goes, so a few sessions' transcripts at most are held in memory.
  while (recentViews.size > RECENT_VIEWS) {
    recentViews.delete(recentViews.keys().next().value!);
  }
  return view;
}

/** How long a running turn goes without word from its agent before UIs say so. A healthy agent streams its model calls
 * as they go, and a long command counts as word, so five quiet minutes is well past what one takes. */
export const QUIET_AFTER_MS = 5 * 60_000;

/** How many whole minutes `session`'s running turn has had no word from its agent, once that's past `QUIET_AFTER_MS`;
 * otherwise null, as while the turn waits on the user or the agent's commands run. */
export function quietMinutes(session: Session | undefined, now: number): number | null {
  if (session?.phase !== 'working' || !session.heard_at || (session.commands ?? 0) > 0) return null;
  const quiet = now - Date.parse(session.heard_at);
  return quiet >= QUIET_AFTER_MS ? Math.floor(quiet / 60_000) : null;
}

export const quietText = (minutes: number) => `No word from the agent for ${minutes} minutes`;

export const queuedText = (message: QueuedMessage) =>
  message.prompt.map((block) => (block.type === 'text' ? block.text : '')).join('');

/** A message as the prompt it's sent as: its text, then its images, then links to its files. */
const promptBlocks = ({ text, images = [], files = [] }: Outgoing): ContentBlock[] => [
  ...(text ? [{ type: 'text' as const, text }] : []),
  ...images.map((image) => ({ type: 'image' as const, ...image })),
  ...files.map(fileLink),
];

/**
 * The sessions being closed on the app's connection, by id: what a view coming back to one waits for, or its load could
 * be undone by the close of the one before.
 */
/** An update with its place in the session's log (0 where it has none). */
type LoggedUpdate = { update: SessionUpdate; seq: number; at: string | null };

const READ_THROTTLE_MS = 1000;
const READ_RETRY_MS = 3000;

const closing = new Map<string, Promise<unknown>>();

/** Puts `done` into the barrier for `id`, after whatever it already holds, and takes it out once it's the last. */
function reserve(id: string, done: Promise<unknown>) {
  const barrier = Promise.all([closing.get(id), done]).finally(() => {
    if (closing.get(id) === barrier) closing.delete(id);
  });
  closing.set(id, barrier);
}

/** One open session: its ACP connection, transcript, and the REST state that goes with it. */
export class SessionView {
  readonly id: string;

  session = $state<Session | null>(null);
  notFound = $state(false);
  transcript = $state(new Transcript());
  /** True once the first `session/load` has finished replaying. */
  loaded = $state(false);
  connection = $state<ConnectionState>('connecting');
  connectionError = $state<string | null>(null);
  /** Why the session's REST side (the session and its proposals) didn't load; it's retried meanwhile. */
  loadError = $state<string | null>(null);
  /** True once `proposals` is what the runtime listed, so counts taken from it can be trusted. */
  proposalsLoaded = $state(false);
  /** The issues and pull requests the session has acted on, newest first. */
  workDone = $state<WorkDone[]>([]);
  /** What the agent highlighted for the user in this session, oldest first, the ones marked seen included (#439). */
  highlights = $state<Highlight[]>([]);
  /** The secrets the agent asked for (ADR 36), oldest first, closed ones included. */
  secretRequests = $state<SecretRequest[]>([]);
  /** The files the agent showed (ADR 34), retracted ones included. */
  shown = $state<Shown[]>([]);
  /** When the request for `shown` was sent: what was published here since is newer than they are. */
  shownAsOf = $state(0);
  /** Shown-list requests started, and the latest one whose answer was taken: an older answer that comes back later is
   * dropped, or it could bring back a card retracted since. */
  #shownAsked = 0;
  #shownTaken = 0;
  #loadFailures = 0;
  /** Refreshes started, and the latest one that succeeded: a failure of an older one than that isn't an error to show. */
  #refreshes = 0;
  #refreshed = 0;
  #loadRetry: ReturnType<typeof setTimeout> | undefined;
  #stopped = false;
  /** A `session/load` is on its way over the shared connection. */
  #loading = false;
  /**
   * Which showing of this session the view is on: a load started for an earlier one is abandoned where it stands rather
   * than installing what the view has moved past (#93). Counted by `start`.
   */
  #generation = 0;
  /** Lifts the barrier a stop put up for a load that was still on its way. */
  #lifted: (() => void) | undefined;

  configOptions = $state<SessionConfigOption[]>([]);
  /** The agent's model picker, if it offers one. */
  model = $derived(this.configOptions.find((option) => option.id === 'model' && option.type === 'select'));
  get steeringSupported() {
    return app.steeringSupported;
  }
  /** Whether the agent takes images in a prompt. */
  get imagesSupported() {
    return app.imagesSupported;
  }

  permissions = $state<PendingPermission[]>([]);
  /** Open questions from the agent (form elicitations), answered like permission requests. */
  questions = $state<PendingQuestion[]>([]);
  proposals = $state<Proposal[]>([]);

  /** Prompts sent from here whose turn hasn't ended. Queued prompts all resolve when their shared turn ends. */
  promptsInFlight = $state(0);
  /** Messages waiting for the running turn to end. */
  queue = $state<QueuedMessage[]>([]);
  /** The user's steers the agent hasn't taken yet: sent, but not in the chat until it does (`_sloppod/queue`). */
  steering = $state<QueuedMessage[]>([]);
  /** The message the user is editing in the box (#47), with what it said: sending the box replaces it. */
  editing = $state<{ messageId: string; text: string } | null>(null);

  turnRunning = $derived(
    this.promptsInFlight > 0 || this.session?.phase === 'working' || this.session?.phase === 'waiting',
  );

  /** What this session registers on the app's connection while it's shown. */
  #consumer: Consumer;
  #unregister: (() => void) | undefined;
  /** Receives the history replay of a (re)load, and replaces `transcript` once the load completes. */
  #replay: Transcript | null = null;
  /** The updates `transcript` is built from, oldest first, so older history can go in front of them. */
  #updates: LoggedUpdate[] = [];
  #replayUpdates: LoggedUpdate[] | null = null;
  /** How far this user has read, as far as this device knows: the runtime's word or what was scrolled past since. */
  #read = $state(0);
  #readSent = 0;
  #readTimer: ReturnType<typeof setTimeout> | undefined;
  /** Where to ask for older history, when the session has more than was loaded; `null` once it's all here. */
  historyBefore = $state<number | null>(null);
  loadingHistory = $state(false);
  /** Why the last page of older history didn't arrive; the reader asks for it again from there. */
  historyError = $state<string | null>(null);
  /** Messages a dropped connection cut off before the runtime confirmed them; the next load settles each. */
  #unconfirmed: Outgoing[] = [];
  /** Messages written while the connection was down, shown as waiting; the next load sends them. */
  unsent = $state<Outgoing[]>([]);
  /** Messages that couldn't be delivered, kept until the user puts each back or dismisses it. */
  undelivered = $state<Outgoing[]>([]);
  /**
   * Where the reader was in the chat, kept up to date while this view is shown and used the next time it is (#93):
   * showing the session again puts them back there rather than at the bar or the bottom.
   */
  place: ReaderPlace | null = null;

  constructor(id: string) {
    this.id = id;
    // Sent before a reload and never confirmed: settled like any other once the session loads.
    this.#unconfirmed = loadUnconfirmed(id);
    this.#consumer = {
      sessionId: id,
      onReady: () => this.#onReady(),
      onNotification: (method, params) => this.#onNotification(method, params),
      onRequest: (rpcId, method, params) => this.#onRequest(rpcId, method, params),
      onStateChange: (state, error) => {
        this.connection = state;
        this.connectionError = error ?? null;
        // Once the connection is fully up: messages cut off by the last drop, or written while it was down.
        if (state === 'open' && this.loaded) this.#settleUnconfirmed();
        if (state === 'open') this.#dropStaleQuestionsLater();
        if (state !== 'open') {
          // Requests from a dropped socket can no longer be answered; a reload re-sends live ones. Questions stay
          // shown meanwhile, so the answer being written isn't lost from view.
          this.permissions = [];
          this.questions = this.questions.map((question) => ({ ...question, stale: true }));
        }
      },
    };
  }

  start() {
    this.#stopped = false;
    this.#generation += 1;
    void this.refresh();
    this.#unregister = app.register(this.#consumer);
  }

  /** Tries to reconnect at once, instead of waiting out the backoff. */
  retryNow() {
    app.reconnectNow(this.#consumer);
  }

  stop() {
    this.#stopped = true;
    clearTimeout(this.#loadRetry);
    this.#sendRead();
    this.#unregister?.();
    this.#unregister = undefined;
    // The runtime stops sending this session's events and requests on the shared connection; what it left open waits.
    // A load still on its way ends with the close instead, or it would install what the close removed. Meanwhile
    // the barrier is up, so a view that comes back to the session waits for both.
    if (this.#loading) {
      // One reservation per load, not one per stop: leaving the session again while the same load is still on its way
      // mustn't replace the promise the earlier waiters hold, or the first of them waits forever (#93).
      if (!this.#lifted) reserve(this.id, new Promise<void>((resolve) => (this.#lifted = resolve)));
    } else if (this.loaded) {
      void this.#close();
    }
  }

  /** Tells the runtime this view is done with the session, and holds the barrier until it has. */
  #close(): Promise<void> {
    const closed = app
      .request('session/close', { sessionId: this.id })
      .then(() => {}, () => {});
    reserve(this.id, closed);
    return closed;
  }

  /**
   * Refetches the REST side: the session itself and its proposals. A failure is retried with backoff, since nothing
   * else would fetch them again until a reconnect.
   */
  async refresh() {
    if (this.#stopped) return;
    clearTimeout(this.#loadRetry);
    const refresh = ++this.#refreshes;
    const shownAsk = ++this.#shownAsked;
    const shownSent = Date.now();
    try {
      const [session, proposals, highlights, secretRequests, shown] = await Promise.all([
        api.getSession(this.id),
        api.listProposals({ session: this.id }),
        api.listHighlights(this.id),
        api.listSecretRequests(this.id),
        api.listShown(this.id),
      ]);
      this.setSession(session);
      // The work done is fetched once below, not for each proposal that turns out to be executed.
      this.#listing = true;
      for (const proposal of proposals) this.upsertProposal(proposal);
      this.#listing = false;
      for (const highlight of highlights) this.upsertHighlight(highlight);
      for (const request of secretRequests) this.upsertSecretRequest(request);
      this.#takeShown(shownAsk, shown, shownSent);
      // After the proposals, so what it lists is at least as new as they are. A log beside the chat: not worth failing
      // the load for.
      await this.#fetchWorkDone().catch(() => {});
      this.proposalsLoaded = true;
      this.loadError = null;
      this.#loadFailures = 0;
      this.#refreshed = Math.max(this.#refreshed, refresh);
    } catch (error) {
      if (error instanceof ApiError && error.status === 404) {
        this.notFound = true;
        this.stop();
        return;
      }
      // Overlapping refreshes (the one after `session/load`, a reconnect) can come back in any order; a late failure
      // of one that a newer refresh has already made up for would show an error over what has loaded.
      if (this.#stopped || refresh < this.#refreshed) return;
      this.loadError = error instanceof Error ? error.message : String(error);
      // Overlapping refreshes (a reconnect during a retry) can both fail; only one retry stays scheduled.
      clearTimeout(this.#loadRetry);
      const delay = Math.min(30_000, 1000 * 2 ** this.#loadFailures++);
      this.#loadRetry = setTimeout(() => void this.refresh(), delay);
    }
  }

  async #onReady() {
    const generation = this.#generation;
    // Back on a session just left: its close has to be through, or it could land after this load and end it.
    await closing.get(this.id);
    // Left and shown again while that was waiting: the load this call was for isn't this view's any more, and starting
    // one here would run beside the one that is (#93).
    if (this.#stopped || generation !== this.#generation) return;
    // Where this view's own copy ends, which it tells the runtime when it loads again: then it's sent only what came
    // after it rather than the latest page all over again (#449). A view with nothing to resume from asks for the
    // page, as it always did.
    const top = this.#updates.reduce((top, u) => Math.max(top, u.seq), 0);
    this.#replay = new Transcript();
    this.#replayUpdates = [];
    this.#loading = true;
    try {
      const response = await app.request<LoadSessionResponse>('session/load', {
        sessionId: this.id,
        cwd: '/',
        mcpServers: [],
        ...(top > 0 ? { _meta: { sloppod: { after: top } } } : {}),
      });
      // The view was left while the runtime read the session: it has subscribed this socket by now, and stops.
      if (this.#stopped) {
        await this.#close();
        return;
      }
      if (generation !== this.#generation) return;
      const meta = (response?._meta?.sloppod ?? {}) as { historyBefore?: number | null; resumed?: boolean };
      const before = meta.historyBefore ?? null;
      const replay = this.#replayUpdates;
      const catchingUp = this.#updates.length > 0;
      if (meta.resumed === true && catchingUp) {
        // The runtime sent only what this view was missing (#449): everything it has is still right, so the updates go
        // onto the end of the transcript it shows — as live ones do, being the same kind of thing — and the boundary it
        // holds for older pages is still the one to ask from.
        const missed = replay.filter((u) => u.seq > top);
        for (const { update, seq, at } of missed) this.transcript.apply(update, seq, at);
        this.#updates = [...this.#updates, ...missed];
      } else {
        // A session this view already had is caught up rather than started over (#93): the replay is the latest page,
        // so what it doesn't cover goes in front of it — the older pages the reader read into and the part of its last
        // page that has since fallen off the end. Its own boundary is still the one to ask for the page before, since
        // the log only grows.
        // The log can grow past this view by more than a page: then the replay starts beyond what it has, and what lies
        // between is fetched before the two are joined, or the conversation would show a hole it could never fill. A
        // session's log only grows, so the run is whole; more than a few pages of it is more than this is worth, and the
        // view starts over from the replay instead.
        let between: LoggedUpdate[] = [];
        let ask = before;
        for (let page = 0; catchingUp && ask !== null && ask > top + 1 && page < GAP_PAGES; page++) {
          const fetched = await this.#historyPage(ask);
          // The page's own sequence numbers, which have gaps in them — one sequence serves every session — so the part
          // of it the view doesn't already have is everything above its own top. Nothing is worked out from the count.
          const piece: LoggedUpdate[] = fetched.updates.map((update, index) => ({
            update,
            seq: fetched.seqs[index],
            at: fetched.at?.[index] ?? null,
          }));
          between = [...piece.filter((u) => u.seq > top), ...between];
          ask = fetched.before;
        }
        // Left while those pages were on their way: the close ends this load, as it does above, and a newer showing's
        // load is the one to go on (#93).
        if (this.#stopped) {
          await this.#close();
          return;
        }
        if (generation !== this.#generation) return;
        const joined = ask === null || ask <= top + 1;
        const kept = catchingUp && joined ? this.#updates.filter((u) => u.seq === 0 || (before !== null && u.seq < before)) : [];
        const updates = [...kept, ...(joined ? between : []), ...replay];
        // Nothing kept is the usual case: the replay is the transcript, as it was built.
        const transcript = kept.length === 0 && between.length === 0 ? this.#replay! : new Transcript();
        if (transcript !== this.#replay) {
          for (const { update, seq, at } of updates) transcript.apply(update, seq, at);
        }
        this.transcript = transcript;
        this.#updates = updates;
        if (!catchingUp || !joined) this.historyBefore = before;
      }
      this.historyError = null;
      this.configOptions = response?.configOptions ?? [];
    } finally {
      // What this call was going to install isn't the view's any more if it was left and shown again meanwhile: its
      // barrier still comes down, so whoever waits on that goes on, but the fields are the newer load's (#93).
      if (generation === this.#generation) {
        this.#loading = false;
        this.#replay = null;
        this.#replayUpdates = null;
      }
      this.#lifted?.();
      this.#lifted = undefined;
    }
    if (generation !== this.#generation) return;
    this.loaded = true;
    // Fetched again only now that `session/load` has subscribed this socket: a proposal made since the last fetch
    // then comes one way or the other, where fetching alongside the load could miss it (#423).
    await this.refresh();
  }

  /** A page of the session's history before `before`, as `session/load`'s boundary says to ask for it. */
  async #historyPage(before: number) {
    return app.request<{ updates: SessionUpdate[]; at?: string[]; seqs: number[]; before: number | null }>('_sloppod/history', {
      sessionId: this.id,
      before,
    });
  }

  #onNotification(method: string, params: unknown) {
    switch (method) {
      case 'session/update': {
        const notification = params as SessionNotification;
        if (notification.sessionId === this.id) this.#applyUpdate(notification.update, notification._meta?.sloppod?.seq, notification._meta?.sloppod?.at);
        break;
      }
      case '_sloppod/session': {
        const { session } = params as { session: Session };
        if (session.id === this.id) this.setSession(session);
        break;
      }
      case '_sloppod/queue': {
        const { sessionId, messages, steering } = params as {
          sessionId: string;
          messages: QueuedMessage[];
          steering?: QueuedMessage[];
        };
        if (sessionId === this.id) {
          this.queue = messages;
          this.steering = steering ?? [];
        }
        break;
      }
      case '_sloppod/proposal': {
        const { proposal } = params as { proposal: Proposal };
        if (proposal.session_id === this.id) this.upsertProposal(proposal);
        break;
      }
      case '_sloppod/secret_request': {
        const { secret_request } = params as { secret_request: SecretRequest };
        if (secret_request.session_id === this.id) this.upsertSecretRequest(secret_request);
        break;
      }
      case '_sloppod/highlight': {
        const { highlight } = params as { highlight: Highlight };
        if (highlight.session_id === this.id) this.upsertHighlight(highlight);
        break;
      }
      case '_sloppod/permission_resolved': {
        const { sessionId, toolCallId, requestId } = params as {
          sessionId: string;
          toolCallId?: string | null;
          requestId?: RequestId | null;
        };
        if (sessionId !== this.id) break;
        // `requestId` is this connection's id for the request; questions from MCP servers may have no tool call.
        const resolved = (rpcId: RequestId, callId: string | undefined) =>
          requestId !== undefined && requestId !== null ? rpcId === requestId : callId === toolCallId;
        this.permissions = this.permissions.filter((request) => !resolved(request.rpcId, request.toolCall.toolCallId));
        this.#closeQuestions((question) => resolved(question.rpcId, question.toolCallId));
        break;
      }
    }
  }

  #onRequest(rpcId: RequestId, method: string, params: unknown) {
    if (method === 'session/request_permission') {
      const request = params as RequestPermissionRequest;
      if (request.sessionId === this.id) {
        this.permissions.push({ ...request, rpcId });
        return;
      }
    }
    if (method === 'elicitation/create') {
      const request = params as ElicitationRequest;
      if (request.sessionId === this.id) {
        // A URL elicitation the agent couldn't represent at all: asked to open nothing.
        if (request.mode === 'url' && !request.url) {
          app.respondError(rpcId, -32602, 'A URL elicitation without a URL');
          return;
        }
        if (request.mode !== 'form' && request.mode !== 'url') {
          app.respondError(rpcId, -32602, `Unsupported elicitation mode: ${request.mode}`);
          return;
        }
        const pending = { ...request, rpcId, ...questionKey(request) };
        this.questions = [
          ...this.questions.filter((question) => !(pending.stable && question.key === pending.key)),
          pending,
        ];
        return;
      }
    }
    app.respondError(rpcId, -32601, `Method not found: ${method}`);
  }

  #applyUpdate(update: SessionUpdate, seq = 0, at: string | null = null) {
    switch (update.sessionUpdate) {
      case 'config_option_update':
        this.configOptions = update.configOptions;
        return;
      case 'available_commands_update':
        return;
      case 'session_info_update':
        if (update.title && this.session) this.setSession({ ...this.session, title: update.title });
        return;
    }
    (this.#replay ?? this.transcript).apply(update, seq, at);
    (this.#replayUpdates ?? this.#updates).push({ update, seq, at });
  }

  /**
   * Puts the page of history before what's loaded in front of it. A failure is kept for the reader to ask again, since
   * nothing else would: the page is fetched by itself as they read up.
   */
  async loadEarlier() {
    const before = this.historyBefore;
    if (before === null || this.loadingHistory || this.#replay) return;
    this.loadingHistory = true;
    this.historyError = null;
    try {
      const page = await this.#historyPage(before);
      // A reload meanwhile has replaced what this page goes in front of.
      if (this.historyBefore !== before || !page) return;
      const transcript = new Transcript();
      // Their own sequence numbers, as the page gives them: they are before whatever was read, so they count as read
      // all the same, and a row of one can still be told apart by where it is (#48, #485, #93).
      const updates = [
        ...page.updates.map((update, index) => ({ update, seq: page.seqs[index], at: page.at?.[index] ?? null })),
        ...this.#updates,
      ];
      for (const { update, seq, at } of updates) transcript.apply(update, seq, at);
      this.#updates = updates;
      this.transcript = transcript;
      this.historyBefore = page.before;
    } catch (error) {
      this.historyError = error instanceof Error ? error.message : String(error);
    } finally {
      this.loadingHistory = false;
    }
  }

  /** The seq of the last event read, in any of the user's UIs. */
  readSeq = $derived(Math.max(this.session?.read_seq ?? 0, this.#read));

  /** Notes that everything up to `seq` has been scrolled past. Only moves forward; reported to the runtime a moment later. */
  markRead(seq: number) {
    if (seq <= this.readSeq) return;
    this.#read = seq;
    this.#readTimer ??= setTimeout(() => this.#sendRead(), READ_THROTTLE_MS);
  }

  #sendRead() {
    clearTimeout(this.#readTimer);
    this.#readTimer = undefined;
    if (this.#read <= this.#readSent) return;
    const seq = this.#read;
    const before = this.#readSent;
    this.#readSent = seq;
    // A failure costs only a bar in the wrong place on another device, so it's tried again later, not shown.
    api.setRead(this.id, seq).catch((error) => {
      if (this.#readSent === seq) this.#readSent = before;
      if (this.#stopped || (error instanceof ApiError && error.status < 500)) return;
      this.#readTimer ??= setTimeout(() => this.#sendRead(), READ_RETRY_MS);
    });
  }

  setSession(session: Session) {
    this.session = newerSession(this.session, session);
    sessions.upsert(session);
  }

  /** Fetches the shown files again, as a `show_user` or `retract_shown` call completes. Missing one is shown as its tool call until the next refresh, so a failure is let go. */
  async refreshShown() {
    const ask = ++this.#shownAsked;
    const sent = Date.now();
    try {
      this.#takeShown(ask, await api.listShown(this.id), sent);
    } catch {
      // Fetched again with the next refresh.
    }
  }

  #takeShown(ask: number, shown: Shown[], sent: number) {
    if (ask < this.#shownTaken) return;
    this.#shownTaken = ask;
    this.shown = shown;
    this.shownAsOf = sent;
  }

  /** Adds a highlight or updates it; once seen or retracted, a copy that says it's open (a slow fetch's) doesn't reopen it. */
  upsertHighlight(highlight: Highlight) {
    const index = this.highlights.findIndex((existing) => existing.id === highlight.id);
    if (index === -1) {
      this.highlights.push(highlight);
      this.highlights.sort((a, b) => a.created_at.localeCompare(b.created_at));
    } else if (!this.highlights[index].seen_at && !this.highlights[index].retracted_at) {
      this.highlights[index] = highlight;
    }
  }

  /**
   * Adds a secret request or updates it. It only moves on (open, then closed, then a sealed one delivered), so a copy
   * from a slow fetch doesn't take it back a step.
   */
  upsertSecretRequest(request: SecretRequest) {
    const step = (r: SecretRequest) => (r.state === 'open' ? 0 : r.delivered_at || r.delivery_error ? 2 : 1);
    const index = this.secretRequests.findIndex((existing) => existing.id === request.id);
    if (index === -1) {
      this.secretRequests.push(request);
      this.secretRequests.sort((a, b) => a.created_at.localeCompare(b.created_at));
    } else if (step(request) >= step(this.secretRequests[index])) {
      this.secretRequests[index] = request;
    }
  }

  /** Sends the sealed file, and nothing the user typed: the values stay in the form that sealed them. */
  async sealSecretRequest(request: SecretRequest, sealed: string) {
    this.upsertSecretRequest(await api.sealSecretRequest(this.id, request.id, sealed));
  }

  async declineSecretRequest(request: SecretRequest, reason: string) {
    this.upsertSecretRequest(await api.declineSecretRequest(this.id, request.id, reason));
  }

  /** The user has seen a highlight. That's all: no turn starts and the agent isn't told. */
  async markHighlightSeen(highlight: Highlight) {
    this.upsertHighlight(await api.markHighlightSeen(this.id, highlight.id));
  }

  /** The user puts a highlight off until later (#467); the runtime brings it back at its time. No turn starts. */
  async snoozeHighlight(highlight: Highlight, until: Date) {
    this.upsertHighlight(await api.snoozeHighlight(this.id, highlight.id, until.toISOString()));
  }

  upsertProposal(proposal: Proposal) {
    const index = this.proposals.findIndex((existing) => existing.id === proposal.id);
    const before = this.proposals[index]?.status;
    if (index === -1) {
      this.proposals.push(proposal);
    } else {
      this.proposals[index] = newerProposal(this.proposals[index], proposal);
    }
    // Carried out: the item it acted on belongs in the work done.
    if (proposal.status === 'executed' && before !== 'executed' && !this.#listing) {
      this.#fetchWorkDone().catch(() => {});
      // Published: the side panel lists it once the shown records carry it, marked if this tab approved it.
      if (proposal.kind === 'sloppod.shown.publish') {
        if (publishedHere.approved.delete(proposal.id) && proposal.result?.publication) publishedHere.publish(proposal.result.publication);
        void this.refreshShown();
      }
    }
  }

  #listing = false;
  #workRequests = 0;
  #workApplied = 0;

  /** Fetches the work done. Answers can come back in any order, so one is only kept if no later request has been kept. */
  async #fetchWorkDone() {
    const request = ++this.#workRequests;
    const work = await api.listWorkDone(this.id);
    if (this.#stopped || request < this.#workApplied) return;
    this.#workApplied = request;
    this.workDone = work;
  }

  /**
   * Starts a turn. The returned promise settles with the stop reason when the turn ends. The message carries an id
   * the runtime records it under, so if the connection drops first, the next load can tell whether it arrived: if
   * not, it's sent again once, and if that fails it ends up in `undelivered`.
   */
  async prompt(message: Outgoing): Promise<StopReason | undefined> {
    const { id } = message;
    this.promptsInFlight++;
    // Kept until the runtime answers, so a page reload before then can still tell whether it arrived.
    this.#keepSending(message);
    try {
      const result = await app.request<{ stopReason: StopReason }>('session/prompt', {
        sessionId: this.id,
        prompt: promptBlocks(message),
        _meta: { traceparent: newTraceparent(), sloppod: { messageId: id } },
      });
      this.#doneSending(id);
      return result?.stopReason;
    } catch (error) {
      if (error instanceof ConnectionClosedError) this.#unconfirmed.push(message);
      else this.#doneSending(id);
      throw error;
    } finally {
      this.promptsInFlight--;
    }
  }

  /**
   * Keeps a message written while the connection is down and sends it once the session has loaded again, the same
   * way as one a dropped connection cut off: under its id, so it can't arrive twice.
   */
  sendWhenConnected(message: Outgoing) {
    this.#keepSending(message);
    this.#unconfirmed.push(message);
    this.unsent.push(message);
  }

  #keepSending(message: Outgoing) {
    const kept = loadUnconfirmed(this.id).filter((kept) => kept.id !== message.id);
    saveUnconfirmed(this.id, [...kept, message]);
  }

  #doneSending(id: string) {
    saveUnconfirmed(
      this.id,
      loadUnconfirmed(this.id).filter((message) => message.id !== id),
    );
  }

  /** Whether the runtime has a message: recorded in the transcript, waiting in the queue, or on its way to the agent. */
  received(id: string): boolean {
    return (
      this.transcript.items.some((item) => item.type === 'user' && item.messageId === id) ||
      this.queue.some((message) => message.id === id) ||
      this.steering.some((message) => message.id === id)
    );
  }

  /** After a load: messages that arrived are done; ones that didn't are sent again, once. */
  #settleUnconfirmed() {
    const unconfirmed = this.#unconfirmed.splice(0);
    this.unsent = this.unsent.filter((message) => !unconfirmed.some((settled) => settled.id === message.id));
    for (const message of unconfirmed) {
      if (this.received(message.id)) {
        this.#doneSending(message.id);
        continue;
      }
      this.prompt(message).catch((error) => {
        if (error instanceof ConnectionClosedError || this.received(message.id)) return;
        this.undelivered.push(message);
      });
    }
  }

  /**
   * Replaces the user's latest message, `edits`, with `message` (#47): the runtime stops the reply to it if one is
   * running and sends this as a correction. Settles with the stop reason when its turn ends. Not kept for sending
   * again after a dropped connection: an edit only applies to the transcript it was made on, so one that didn't arrive
   * goes back in the box.
   */
  async editMessage(edits: string, message: Outgoing): Promise<StopReason | undefined> {
    this.promptsInFlight++;
    try {
      const result = await app.request<{ stopReason: StopReason }>('_sloppod/edit_message', {
        sessionId: this.id,
        messageId: edits,
        prompt: promptBlocks(message),
        _meta: { traceparent: newTraceparent(), sloppod: { messageId: message.id } },
      });
      return result?.stopReason;
    } finally {
      this.promptsInFlight--;
    }
  }

  /** Moves a queued message into the running turn. */
  steerQueued(id: string) {
    return app.request('_sloppod/steer_queued', { sessionId: this.id, id });
  }

  /** Takes a queued message out of the queue without running it; resolves with what it held. */
  async removeQueued(id: string): Promise<ContentBlock[]> {
    const { prompt } = await app.request<{ prompt: ContentBlock[] }>('_sloppod/remove_queued', {
      sessionId: this.id,
      id,
    });
    this.#doneSending(id);
    return prompt;
  }

  /**
   * Stops the turn. The runtime answers the turn's open requests as cancelled and tells every UI they're resolved;
   * questions asked with `ask_user` aren't the turn's, so they stay open.
   */
  cancel() {
    app.notify('session/cancel', { sessionId: this.id });
  }

  async setConfigOption(configId: string, value: string) {
    const previous = this.configOptions;
    // Show the choice right away; the response carries the authoritative options.
    this.configOptions = previous.map((option) =>
      option.id === configId && option.type === 'select' ? { ...option, currentValue: value } : option,
    );
    try {
      const response = await app.request<{ configOptions?: SessionConfigOption[] }>('session/set_config_option', {
        sessionId: this.id,
        configId,
        value,
      });
      if (response?.configOptions) this.configOptions = response.configOptions;
    } catch (error) {
      this.configOptions = previous;
      throw error;
    }
  }

  /** Questions the runtime didn't send again after a reconnect are no longer open, e.g. answered elsewhere. */
  #dropStaleQuestionsLater() {
    setTimeout(() => {
      if (this.connection === 'open') this.#closeQuestions((question) => question.stale === true);
    }, STALE_QUESTION_GRACE_MS);
  }

  /** Takes down questions that are no longer open (answered elsewhere, say), with the answers kept for them. */
  #closeQuestions(closed: (question: PendingQuestion) => boolean) {
    for (const question of this.questions.filter(closed)) if (question.stable) saveAnswer(this.id, question.key, null);
    this.questions = this.questions.filter((question) => !closed(question));
  }

  answerQuestion(question: PendingQuestion, response: ElicitationResponse) {
    if (question.stale) return;
    app.respond(question.rpcId, response);
    this.questions = this.questions.filter((pending) => pending.rpcId !== question.rpcId);
  }

  answerPermission(request: PendingPermission, optionId: string) {
    app.respond(request.rpcId, { outcome: { outcome: 'selected', optionId } });
    this.permissions = this.permissions.filter((pending) => pending.rpcId !== request.rpcId);
  }
}
