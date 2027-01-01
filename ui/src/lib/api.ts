import type { Attachment } from './images.ts';
import { fetchRetrying, idempotent } from './retry.ts';
import { newTraceparent } from './trace.ts';

export type Phase = 'starting' | 'idle' | 'working' | 'waiting' | 'disconnected' | 'parked' | 'stopped';

export type Session = {
  id: string;
  title: string;
  repo: string | null;
  branch: string | null;
  grants: Grant[];
  phase: Phase;
  agent: string;
  /** The model the agent runs on, if one was chosen rather than the agent's default. */
  model?: string;
  /** A model picked that needs the agent started again; the session moves onto it before its next message (#461). */
  pending_model?: string;
  /** 'work', or 'review' for a session that reviews a proposal. */
  kind: string;
  review: ReviewPolicy;
  created_at: string;
  updated_at: string;
  /** When something last happened in the session; the session list is ordered by it. */
  active_at: string;
  /** When it was deleted; it can be restored until it's purged a week later. */
  deleted_at?: string;
  /** What the pod is doing while the agent starts, e.g. cloning the repository. */
  agent_status?: string;
  /** Why the cluster can't place the session's pod, while it can't, e.g. "waiting for room (insufficient memory)". */
  unschedulable?: string;
  /** How much of its workspace volume is used, as its supervisor last said; kept while it's parked. */
  disk?: { used: number; size: number; seen_at: string };
  /** How full its context is, in tokens, as its agent last said; kept while it's parked (#508). */
  context?: { used: number; size: number };
  /** Whether the user keeps a stopped session's volume, otherwise removed a week after it stopped. */
  volume_kept?: boolean;
  /** From before repositories were tracked, so other sessions can't read its history until the user verifies it (#506). */
  history_unverified?: boolean;
  /** When it settled, while it's parked for that: its pull requests had all merged or closed, or it declared itself done, and it went quiet (#509). */
  settled_at?: string;
  /** Whether the user pinned it (ADR 25): it's never archived by itself, and it's listed first. */
  pinned?: boolean;
  /** Its checkouts with work only in its workspace, as its supervisor last said (ADR 25); absent when it hasn't said. */
  unpushed_work?: { path: string; head?: string; uncommitted: boolean; unpushed: number; branches?: string[]; stashes?: number }[];
  /** When it was archived (ADR 25): its pod, volume and keys are gone, and it's read-only until it's resumed (woken). */
  archived_at?: string;
  /** The owner asked for it to be archived, which happens once its pod is gone. */
  archiving?: boolean;
  /** While its agent's declaration that it's done stands (`finish_session`): when, and what it said it did. */
  finished?: { at: string; summary: string };
  /** Why the agent last failed to start or exited; it's started again meanwhile. */
  agent_error?: string;
  /** Why the repository's tools weren't installed as its pod last started; it stays once the agent is ready, until a start reports no problem. */
  tools_problem?: string;
  /** The session that spawned it, for a sub-session. */
  parent_id?: string;
  /** When the session, waiting for its usage limit to reset, carries on by itself. */
  limited_until?: string;
  /** How many of the agent's commands are running, foreground or background; `null` when its supervisor hasn't said. */
  commands?: number | null;
  /** Those commands' command lines, when the runtime has them. */
  command_lines?: string[];
  /** What waits on the user in the session (#368). */
  waiting?: Waiting;
  /** The seq of the last event the user has scrolled past in this session (#48); follows them between devices. */
  read_seq?: number;
  /** The seq of its last agent message (tool calls and notices aside); past `read_seq`, its reply is unread. */
  reply_seq?: number;
  /** Labels to find it by (ADR 31), in the order they were added. */
  tags: SessionTag[];
  /** What the agent did last: its latest tool call's title, or the start of its latest message; kept live, not stored. */
  doing?: Doing;
  /** How many messages wait behind the running turn. */
  queued?: number;
  /** When its agent was last heard from (an update, or its commands running), or its turn last started or carried on
   * after a question; to within 30 s. */
  heard_at?: string;
  /** The work item the session is for (ADR 30), while it's open or active. */
  work_item?: { id: string; title: string; parts?: { done: number; total: number } };
  /** What its agent says it's working on (`set_status`, ADR 35), and when it said so; gone once it settles or finishes. */
  status?: { text: string; at: string };
  /** How far along its agent's latest plan is (ADR 35): entries done, of how many, and the one in progress. */
  plan?: { done: number; total: number; current?: string };
  /** How many waits its agent has open (`wait_for`, #72): `api.listWaits` lists them. */
  waits?: number;
  /** How many times one of its waits fired and asked it to act. */
  condition_wakes?: number;
};

export type Doing = { kind: 'tool' | 'message'; text: string; at: string };

export type SessionTag = { id: string; name: string };

/** One of the user's tags (ADR 31): a label, with repository patterns (`owner/name`, `*` for any run) that apply it. */
export type Tag = {
  id: string;
  name: string;
  rules: string[];
  /** Added to the instructions of every session it's on; `null` for a tag that's only a label. */
  instructions: string | null;
  /** How many of the user's sessions carry it. */
  sessions: number;
  created_at: string;
};


/** Where one of the user's skills comes from in a GitHub repository: a directory (`""` its root) at a commit. */
export type SkillSource = { repo: string; path: string; commit: string };

export type SkillFileInfo = { path: string; size: number; executable: boolean };

/** One of the user's skills (#403), in the Agent Skills format, which every one of their work sessions gets. */
export type Skill = {
  id: string;
  name: string;
  description: string;
  /** Absent for one written in Settings. */
  git?: SkillSource;
  files: SkillFileInfo[];
  /** The agents whose sessions go without it, and why. */
  refused: { agent: string; reason: string }[];
  created_at: string;
  updated_at: string;
};

/** A skill's file as the API takes and gives it: text in `content`, anything else base64 in `content_b64`. */
export type SkillFile = { path: string; content?: string; content_b64?: string; executable?: boolean };

export type SkillWithContents = Skill & { contents: SkillFile[] };

/** How a file differs from the skill an update would replace. */
export type SkillChange = {
  path: string;
  status: 'added' | 'removed' | 'changed';
  /** A text file's change, as a unified diff. */
  patch?: string;
  /** A file that isn't text: its size before and after. */
  sizes?: [number | null, number | null];
  /** Whether it's executable now, when that changes. */
  executable?: boolean;
};

/** A skill as fetched from a repository, before it's stored. */
export type FetchedSkill = {
  git: SkillSource;
  name: string;
  description: string;
  files: SkillFileInfo[];
  skill_md: string;
  /** Against the skill it would replace, when one was named. */
  changes?: SkillChange[];
};

/** A skill a session proposes for the user (`sloppod.skill.save`): written into the proposal (`contents`) or from a
 * repository pinned to a commit (`git`), updating the user's skill of its name when they had one (`replaces`). */
export type SkillProposalPayload = {
  name: string;
  description: string;
  reason: string;
  git: SkillSource | null;
  files: SkillFileInfo[];
  contents: SkillFile[] | null;
  replaces: string | null;
};

/** What a session has open for the user to answer. */
export type Waiting = {
  /** Proposals awaiting a decision. */
  proposals: number;
  /** Questions from the agent. */
  questions: number;
  /** The agent's permission requests. */
  permissions: number;
  /** What the agent highlighted for the user and they haven't marked seen (#439). */
  highlights?: number;
  /** Secrets the agent asked for that the user hasn't sealed or declined (ADR 36). */
  secrets?: number;
};

/** An issue or pull request the session has acted on, from its carried-out proposals (#205). */
export type WorkDone = {
  /** `owner/repo`, lower case. */
  repo: string;
  number: number;
  kind: 'pull_request' | 'issue';
  /** What the proposals call it, when one did. */
  title?: string;
  url: string;
  /** What was done, in order: `opened`, `filed`, `commented`, `closed`... */
  did: string[];
  /** When the last of it was carried out. */
  at: string;
  /** Where a pull request stands now, if the runtime watches it. */
  state?: { state: 'open' | 'merged' | 'closed'; checks?: 'success' | 'failure' | 'error'; failing?: string[] };
};

/** Something the agent asked the user to see with its `highlight` tool; open until they mark it seen. */
/** A file the agent showed the user with `show_user` (ADR 34). */
export type ShownFile = {
  id: string;
  session_id: string;
  /** Relative to the workspace root. */
  path: string;
  /** The path's last segment. */
  name: string;
  title?: string;
  size: number;
  /** By magic bytes for PNG, JPEG, GIF and WebP, which show inline; by extension otherwise. */
  content_type: string;
  /** When it was last read from the session's pod: what a copy is as of while the pod is down. */
  read_at: string;
  /** Whether a copy is kept for while the session is parked. */
  kept: boolean;
  /** Whether the last open found it gone from the running pod and served its copy, as of `read_at`. */
  gone: boolean;
  /** Whether the files host shows it (an image, SVG, HTML, PDF or text) rather than sending it as an attachment: only those open in the pane. */
  pane: boolean;
  created_at: string;
  retracted_at?: string;
  retraction_reason?: string;
  /** Its live public link, when it's published (ADR 34, 2026-12-21). */
  publication?: Publication;
};

/** A shown file published at a public link: anyone with `url` reads the snapshot, without signing in. */
export type Publication = {
  id: string;
  session_id: string;
  shown_id: string;
  name: string;
  /** Absolute when the runtime knows where `/public/` is routed, else a path on this origin; empty once revoked. */
  url: string;
  content_type: string;
  size: number;
  created_at: string;
  /** When its snapshot was last replaced, by publishing the file again. */
  updated_at: string;
  expires_at?: string;
  last_served_at?: string;
  revoked_at?: string;
  /** A site (ADR 34, 2026-12-22): the file is its entry page, published with the other files under its directory. */
  site?: boolean;
  /** How many files it serves, the entry page among them. */
  files?: number;
  /** How many more times the link answers with the file before it's revoked; none: no limit. */
  views_left?: number;
  /** The app it was published to open in, by the handler's name: not the file's link, but one of its own. */
  handler?: string;
};

/** An app a shown file opens in from its card (ADR 34, 2026-12-23): one of the runtime's, or one its owner added. */
export type OpenHandler = {
  /** A built-in one's lowercase name (`orcaslicer`), else the id of the owner's. */
  id: string;
  name: string;
  /** File extensions, lowercase without the dot, or media types (`model/3mf`, `image/*`). */
  accepts: string[];
  /** A URL with `{url}` where the file's link goes, URL-encoded. */
  template: string;
  hint?: string;
  /** How many requests its link answers. */
  views: number;
  builtin?: boolean;
};

export type NewOpenHandler = { name: string; accepts: string[]; template: string; hint?: string; views?: number };

/** A port the agent showed the user with `show_user {port}` (ADR 34): it opens on the preview domain. */
export type ShownPort = {
  id: string;
  session_id: string;
  port: number;
  title?: string;
  created_at: string;
  /** Taken back: it leaves the header's list, and the UI mints no more tokens for it. */
  retracted_at?: string;
  retraction_reason?: string;
};

/** What `GET /sessions/{id}/shown` lists: a file (with a `path`) or a port. */
export type Shown = ShownFile | ShownPort;

export type Highlight = {
  id: string;
  session_id: string;
  /** Markdown. */
  text: string;
  created_at: string;
  /** When the user marked it seen; absent while it's open. */
  seen_at?: string;
  /** Until when the user put it off (#467): while that's ahead it stops counting as waiting, and the runtime brings it
   * back (clears it) when the time passes. Absent when it isn't snoozed. */
  snoozed_until?: string;
  /** When the agent took it back (it was wrong, or no longer applies): no longer open, and kept in the chat with why. */
  retracted_at?: string;
  retraction_reason?: string;
};

/** A wait the agent set with `wait_for` (#72): the first of its timer and its events to fire ends it. */
export type Wait = {
  id: string;
  /** What the agent waits for, as it told the user. */
  reason: string;
  /** When its timer runs out. */
  until: string;
  /** GitHub webhook events that also end it, each where its CEL `filter` holds of the delivery. */
  events: { event: string; repo: string; filter?: string }[];
  created_at: string;
  /** A wasm module of the agent's the runtime runs every so often, which ends the wait once a run says to wake. */
  check?: WaitCheck;
  /** A sloppod commit that also ends it, once the runtime's build has it in its history (a deploy brings it). */
  deployed?: string;
  /** A pull request whose checks end the wait once they've all finished (`done`), or at the first failure (`failed`). */
  pull?: { repo: string; number: number; checks: 'done' | 'failed'; head?: string; set_on?: string; passed_at?: string; passed_checks?: string };
};

export type WaitCheck = {
  every_secs: number;
  /** The module's input. */
  config: unknown;
  /** When it runs next. */
  next_at?: string;
  /** How many runs in a row have failed: three end the wait. */
  failures: number;
  /** The latest runs, the latest first: what each said, or why it failed. */
  runs: { at: string; wake: boolean; note?: string; error?: string }[];
};

/** One value the secret form asks for, for the placeholder `{{secret:NAME}}` of the same name. */
export type SecretField = {
  name: string;
  label: string;
  description?: string;
  /** It takes several lines: a certificate, a key, a kubeconfig. */
  multiline?: boolean;
  /** `base64` where the file holds the value base64-encoded; the user types it plain. */
  encoding: 'plain' | 'base64';
};

/**
 * A secret the agent asked for with `request_secret` (ADR 36). It holds no secret: the template and fields are the
 * agent's own text, the keys are public. The values the user types are sealed in the browser by the module registered
 * under `sealer`, and only the sealed file is sent back.
 */
export type SecretRequest = {
  id: string;
  session_id: string;
  sealer: string;
  repo: string;
  /** Where the sealed file goes, relative to the repository's root. */
  path: string;
  format: string;
  template: string;
  fields: SecretField[];
  keys: {
    /** What it seals to, e.g. age recipients. */
    keys: string[];
    /** Where they came from: never anything the session can write. */
    source: { description: string; url?: string; commit?: string };
    /** The sealer's settings, for its module (for sops, the matched creation rule). */
    settings: unknown;
  };
  state: 'open' | 'sealed' | 'declined' | 'withdrawn';
  reason?: string;
  created_at: string;
  closed_at?: string;
  /** When the session's pod wrote the sealed file into its checkout, or why it couldn't. */
  delivered_at?: string;
  delivery_error?: string;
};

export type NewSession = {
  /** The first message. The runtime records it right away and derives the repository from it. */
  prompt: string;
  /** Absent, it's derived from the prompt; `null` means no repository. Not with `grants`. */
  repo?: string | null;
  title?: string;
  /** What it starts with, from the starting set's capabilities; all of them when absent. Not with `grants`. */
  capabilities?: string[];
  /** The starting set as grants, instead of `repo` and `capabilities`: model access and docs always come, and GitHub with a repository. */
  grants?: StartingGrant[];
  /** Instead of the user's default model. */
  model?: string;
  /** The work item it's for: linked from the start, which claims it, with a `work` grant of its graph. Needs `grants`. */
  work_item?: string;
  /** Images sent with the first message; with any, `prompt` may be empty. */
  images?: Attachment[];
  /** Files uploaded for the first message (`api.uploadFile` without a session), by id; with any, `prompt` may be empty. */
  uploads?: string[];
  /** Tags it's given as it's created, by name, made where the user has none by that name. */
  tags?: string[];
  /** The agent to run: `claude-code` (the default) or `codex`. */
  agent?: string;
};

/** A file uploaded for a message to link to, and where it will be in the session's pod. */
export type Upload = { id: string; name: string; path: string; mimeType: string; size: number };

/** One grant of a starting set: a built-in offered, `repo` with its repository, or one of the user's own capabilities by name. */
export type StartingGrant = {
  capability: string;
  /** For `repo`, which repository, and `branches: 'named'` to have the session name its own branches there (ADR 2,
   * 2026-12-10); for `work`, which of the user's graphs, by id, and at which level (`track` if not given); for a
   * server a source offers, its reference, added as the user's under `capability` if it isn't yet. */
  params?: { repo?: string; branches?: 'named'; graph?: string; level?: 'read' | 'track' | 'plan'; offered?: string };
  /** For `repo` only: one of the user's `github-user` or `forgejo` tokens that reaches it, to act with there; else the GitHub App. */
  credential?: string;
};

/** A saved way to start a session: picking it fills the new-session page, and Start grants what it holds. */
export type Preset = {
  id: string;
  name: string;
  /** Absent for the user's default model. */
  model?: string;
  grants: StartingGrant[];
  tags: string[];
  /** The first message, where `{text}` stands for text given with it. */
  template: string;
  created_at: string;
  updated_at: string;
};

export type PresetChange = Pick<Preset, 'name' | 'model' | 'grants' | 'tags' | 'template'>;

/** What the runtime suggests a new session starts with for a first message as it's written (#232); advisory. It's
 * the defaults plus a repository the message names, never less. */
export type StartingSet = {
  repo: string | null;
  /** Where `repo` was found: the message, or the work item the session is for. */
  repo_from: 'message' | 'work_item' | null;
  /** The token it's granted with: a bot's on its Forgejo, or the one the work item's graph's autopilot settings grant it
   * with, along with that grant's `branches`. Otherwise it's through the GitHub App. */
  credential?: string;
  branches?: 'named';
  capabilities: string[];
  /** The built-ins the user can choose from, those suggested among them. */
  offered: string[];
  /** Why there's no repository: listing the GitHub App's repositories failed. */
  repos_error?: string;
};

export type Grant = {
  /** Set on a session's own grants, which the owner can change. */
  id?: string;
  capability: string;
  params: Record<string, unknown>;
  description?: string;
  created_at?: string;
  /** When it runs out; it stops counting then. */
  expires_at?: string;
  /** For a grant that runs out once idle (`web:read`): each use moves `expires_at` this many seconds on. */
  idle_for?: number;
};

/** A change to one of a session's grants: when it runs out (`null`: never), narrowing it, or the accounts a model grant
 * acts with, in order (ADR 29). */
export type GrantChange = { expires_at?: string | null; narrow?: true; credentials?: string[] };

/** One session's work on a repository's board (ADR 33, `docs/api.md` "Boards"). */
export type BoardSession = {
  id: string;
  title: string;
  phase: Phase;
  parent_id: string | null;
  item: { id: string; title: string; graph_id: string } | null;
  /** Its session post; null for a session that only pushes there. */
  started_at: string | null;
  branches: { branch: string; base: string; files: string[]; updated_at: string }[];
  pull_requests: { number: number; url: string; branch: string; base: string; state: 'OPEN'; created_at: string; updated_at: string }[];
  /** Plans it posted: what it means to do, and the paths it touches. */
  plans: BoardPlan[];
};
/** A plan a session posted to its repository's board (ADR 33, step 2). */
export type BoardPlan = { id: string; text: string; paths: string[]; branch: string; created_at: string; updated_at: string };
/** What the user's sessions are doing on one repository; `repo` is owner/name, lowercase. */
export type Board = { repo: string; sessions: BoardSession[] };

/** One of the user's work graphs (ADR 30). */
/** `inbox_id` and `inbox_waiting` (#611) come with the list of graphs, once the sweep has made an Inbox. */
export type WorkGraph = { id: string; name: string; created_at: string; inbox_id?: string; inbox_waiting?: number };
/** What a `work` grant lets a session do with its graph. */
export type WorkLevel = 'read' | 'track' | 'plan';

export type WorkState = 'open' | 'active' | 'done' | 'dropped';
export type WorkLinkKind = 'issue' | 'pull_request' | 'session' | 'proposal';
/** What an item links to (`docs/api.md`, "Work"). */
export type WorkLink = {
  id: string;
  item_id: string;
  kind: WorkLinkKind;
  /** `owner/repo#n` for issues and pull requests; an id otherwise. */
  target: string;
  role: 'completes' | 'related';
  status: 'open' | 'finished' | 'abandoned';
  created_at: string;
  /** Why its status isn't followed, while it isn't: on a Forgejo, none of the user's bots' tokens reaches the repository. */
  unfollowed?: string;
};
/** A session's wrap-up of an item: what's done and what's left, and where it pushed its work. */
export type WorkWrapUp = {
  note: string;
  session_id: string;
  repo: string | null;
  branch: string | null;
  /** The autopilot run the session was held to. */
  run_id: string | null;
  at: string;
};
export type WorkItem = {
  id: string;
  graph_id: string;
  parent_id: string | null;
  title: string;
  description: string;
  state: WorkState;
  rank: number;
  /** Whether you marked it ready to run unattended (#542): its description says what done looks like, and nothing in it waits on you. */
  unattended: boolean;
  /** Handed back unfinished by the session that worked on it (ADR 32), until a session links it again or it's done. */
  wrapped_up: WorkWrapUp | null;
  links: WorkLink[];
  /** The items it blocks. */
  blocks: string[];
  /** The items that block it. */
  blocked_by: string[];
  /** For each of `blocked_by` that holds it for a while after it's done, how long, in seconds. */
  delays: Record<string, number>;
  /** The date it's blocked until, if it waits for one. */
  blocked_until: string | null;
  /** When it was done or dropped. */
  settled_at: string | null;
  /** When the time blockers holding it now (its own, or those of an item it's part of) let it go. */
  waits_until: string | null;
  created_at: string;
  updated_at: string;
};
/** An item's estimated cost (ADR 37), in dollars at API prices: the graph's, averaged with a model's. */
export type WorkCostEstimate = {
  /** The figure for the item: `graph_usd` and `model_usd` averaged, or `graph_usd` alone. */
  usd: number;
  /** The range half of the costed items fell within around their estimates. */
  low: number;
  high: number;
  /** The figure for adding items up: its neighbours' mean. */
  mean_usd: number;
  /** The ancestor whose costed items it goes by; null for the whole graph's. */
  ancestor: string | null;
  neighbours: number;
  /** Whether a model's reading of the item went into it. */
  model: boolean;
  /** The graph's estimate: its neighbours' median. */
  graph_usd: number;
  /** The model's estimate, corrected. */
  model_usd: number | null;
};
export type WorkCost = {
  /** What a done item cost, once all its sessions are read. */
  actual: number | null;
  /** An open or active item's estimate, once the graph has enough costed items. */
  estimate: WorkCostEstimate | null;
  /** Its estimate when its first session was linked. */
  started: number | null;
};
/** A graph's costs (ADR 37, `docs/api.md` "Work", costs). */
export type WorkCosts = {
  /** Whether the runtime has a query API to read costs from; without one there are none. */
  available: boolean;
  costed: number;
  enough: boolean;
  /** How many costed items the graph needs before it estimates anything. */
  least: number;
  spread: number | null;
  account: string | null;
  /** The share of `account`'s five-hour window a dollar takes, when it's known. */
  window_per_dollar: number | null;
  items: Record<string, WorkCost>;
};
export type WorkEvent = {
  id: string;
  graph_id: string;
  item_id: string | null;
  actor: string;
  session_id: string | null;
  kind: string;
  before: Record<string, unknown> | null;
  after: Record<string, unknown> | null;
  automatic: boolean;
  undoes: string | null;
  at: string;
};

/** A graph's autopilot settings (ADR 32, `docs/api.md` "Autopilot"). */
export type AutopilotSettings = {
  graph_id: string;
  /** The account a run hands over: a Claude account, or one of the user's endpoints. */
  account: string | null;
  /** How many sessions a run has going at once. */
  slots: number;
  /** The agent's default when null; one of the endpoint's models on an endpoint. */
  model: string | null;
  /** What each session starts with beyond what its item gives it. */
  grants: StartingGrant[];
  /** Paths a pull request may not touch and still be approved without the user; a directory ends in `/`. */
  excluded_paths: string[];
  /** Whether a run's sessions get a standing approval of their pull requests and stacks, with auto-merge; off, they wait
   * for the user, and so does anything waiting on them. */
  auto_approve: boolean;
  /** Whether a run ends with a session that writes its digest (#137). */
  digest: boolean;
};
/** A session an autopilot run started, or woke held from an earlier run. */
export type AutopilotRunSession = {
  session_id: string;
  title: string;
  phase: Phase;
  deleted: boolean;
  item_id: string | null;
  item_title: string | null;
  woken: boolean;
  added_at: string;
  /** Still the run's: not let go, settled, woken by the user or taken over by a later run. */
  current: boolean;
  /** When the run told it to wrap up, and when it did. */
  told_to_wrap_up_at: string | null;
  wrapped_up_at: string | null;
  /** How long it has held one of the run's slots, counted a minute at a time. */
  slot_seconds: number;
};
export type AutopilotRun = {
  id: string;
  graph_id: string;
  account: string;
  started_at: string;
  ends_at: string;
  /** The item it's aimed at: it goes until that's done, `ends_at` being only the week's cap. */
  target: string | null;
  /** The session started with an aimed run to groom what its target needs that isn't marked unattended. */
  groomer: string | null;
  /** Whether that session is still at it: not finished, parked, stopped or deleted. */
  grooming: boolean;
  stopped_at: string | null;
  /** `ended` at its time, `spent` once its last window had nothing to start, `stopped` by the user, its target `done` or
   * `dropped`, or `stuck` once it had been stuck on what only the user moves for 12 hours. */
  stop_reason: 'ended' | 'spent' | 'stopped' | 'done' | 'dropped' | 'stuck' | null;
  /** Its sessions were let go to finish when it was stopped, rather than parked and held. */
  released: boolean;
  /** When you stopped it to wrap its sessions up: it starts nothing more, and ends at `ends_at`, 20 minutes on. */
  stop_requested_at: string | null;
  /** Whether its sessions' pull requests and stacks are approved once their review passes: the settings' value when it
   * started. */
  auto_approve: boolean;
  sessions: AutopilotRunSession[];
  /**
   * What it waited on when its last pass with a free slot found nothing it may start (empty for a run until a time);
   * null once it starts or wakes something, or its slots are full.
   */
  waiting_on: AutopilotWaiting[] | null;
  /** Since when an aimed run has been stuck: nothing it may start, and nothing of its own to move it. */
  stuck_since: string | null;
  /** When a stuck run going ends, `stuck`, unless something changes before. */
  ends_stuck_at?: string | null;
  /** How the run going paces itself by its account's windows, as last decided; absent on an endpoint and once stopped. */
  pace?: AutopilotPace | null;
  /** The account's windows as it started and as it stopped; null on an endpoint or from before they were kept. */
  quota_at_start?: AutopilotQuota | null;
  quota_at_stop?: AutopilotQuota | null;
  /** The session that writes its digest (#137), what it wrote and when, or why it couldn't start. */
  digest_session?: string | null;
  digest?: string | null;
  digest_at?: string | null;
  digest_error?: string | null;
};
export type AutopilotQuota = {
  five_hour?: { utilization: number | null; resets_at: string | null };
  seven_day?: { utilization: number | null; resets_at: string | null };
};
/**
 * An item a run aimed at it needs and can't start: the user has to mark or finish it, a session is on it, or only a time
 * blocker holds it, until `until`.
 */
export type AutopilotWaiting = {
  item_id: string;
  title: string;
  on: 'owner' | 'session' | 'time';
  session_id: string | null;
  until?: string;
};
/** How a run paces itself (ADR 32): the rate measured, the sessions the window has room for, and why it waits. */
export type AutopilotPace = {
  at: string;
  /** Utilization of the five-hour window per hour, per session holding a slot. */
  rate: number | null;
  /** What the rate is by: `spend`, `blend`, `finished`, `last` or `slots` (docs/api.md, Pacing). */
  rate_by?: 'spend' | 'blend' | 'finished' | 'last' | 'slots' | null;
  /** Utilization per hour the account's other use takes, when the rate is by what the run's sessions spend. */
  others?: number | null;
  target: number | null;
  /** Utilization of the five-hour window a session takes to see it through, once known. */
  need?: number | null;
  /** The account's fit the pass went by, once fitted: utilization per dollar its sessions spend, and per hour its use outside sloppod takes. */
  per_dollar?: number | null;
  baseline?: number | null;
  last_window: boolean;
  waiting: string | null;
};
/** The windows a run on the settings' account can end at; null for an endpoint, which has none. */
export type AutopilotWindows = {
  /** When each five-hour window from now resets. */
  boundaries: string[];
  /** Windows after it spend the next week's quota. */
  weekly_reset: string | null;
  /** When the resets of its limits the account holds expire, offered as ends too: a reset that runs out unused is lost. */
  reset_expiries?: AutopilotResetExpiry[];
  /** Whether the deployment has the metrics query API a run on this account needs. */
  metrics_query: boolean;
  /** How much of the week a run ending at each boundary could use, as a suggestion's estimate; null when the account's past week doesn't say. */
  projection?: AutopilotProjection | null;
};
/** A held reset's expiry, offered as an end. */
export type AutopilotResetExpiry = {
  at: string;
  /** How many of the account's resets expire then. */
  count: number;
  /** What a run ending then could use, as a boundary's; null without a projection or past the weekly reset. */
  caps: AutopilotSuggestionCaps | null;
};
/** A run's estimate at each boundary, with what its caps go by, as a suggestion carries them. */
export type AutopilotProjection = {
  /** How much of the week is left, 0 to 1. */
  left: number;
  /** One a boundary: null past the weekly reset, which spends the next week's. */
  caps: (AutopilotSuggestionCaps | null)[];
  slots: number;
  ready: number;
  rate_per_session: number;
  other_use_per_hour: number;
  need: number | null;
};
export type Autopilot = {
  settings: AutopilotSettings;
  windows: AutopilotWindows | null;
  run: AutopilotRun | null;
  runs: AutopilotRun[];
};
/** A run the runtime suggests before an account's weekly reset or a reset it holds expiring, so quota that would lapse is spent (ADR 32). */
export type AutopilotSuggestion = {
  account: string;
  graph_id: string;
  graph_name: string;
  /** Null only on a run until a held reset expires, when the weekly reset isn't known. */
  weekly_reset: string | null;
  /** How much of the week is left, 0 to 1. */
  left: number;
  /** What the run ends by: the weekly reset, or a held reset expiring. */
  until?: 'weekly_reset' | 'reset_expiry';
  /** The last five-hour boundary before the weekly reset, or when a held reset expires. */
  ends_at: string;
  /** How many of the account's resets expire at `ends_at`; 0 for a run until the weekly reset. */
  resets_expiring?: number;
  windows: number;
  /** How much of the week those windows could use, from the account's past week: the least of `caps`; null when that doesn't say. */
  estimate: number | null;
  /** What the estimate is the least of, in week; null with it. */
  caps: AutopilotSuggestionCaps | null;
  /** What the caps go by: the graph's slots, the items a run could start, and in week, a session's use per hour, the account's other use per hour and what a session takes to see an item through. */
  slots: number;
  ready: number;
  rate_per_session: number | null;
  other_use_per_hour: number | null;
  need: number | null;
};
export type AutopilotSuggestionCaps = {
  /** What the run's windows could use. */
  windows: number;
  /** What's left of the week less the account's other use until the run's end. */
  week: number;
  /** The ready items, each a session's need; null without a need to go by. */
  work: number | null;
  /** The one the estimate is. */
  binding: 'windows' | 'week' | 'work';
};

export type ProposalStatus =
  | 'in_review'
  | 'changes_requested'
  | 'pending'
  | 'approved'
  | 'rejected'
  | 'executed'
  | 'failed'
  | 'withdrawn';

export type PullRequestPayload = {
  repo: string;
  base: string;
  head: string;
  /** The commit proposed. */
  head_sha?: string;
  title: string;
  body: string;
  draft: boolean;
  /** Merge once required checks pass; the agent asks, the reviewer decides. */
  auto_merge?: boolean;
};
/** `github.pr.merge`: an open pull request set to merge at `head_sha`; `reviewed_sha` is the head approved before, for one
 * whose change moved since. */
export type MergePayload = {
  repo: string;
  number: number;
  url: string;
  author?: string;
  title: string;
  body: string;
  base: string;
  head: string;
  head_sha: string;
  reviewed_sha?: string;
};
/** `branches: 'named'`: the session names its own branches there, each granted by a person (ADR 2, 2026-12-10). */
/** `login`: on a Forgejo, the user's bot it's granted as (ADR 40). */
export type RepoGrantPayload = { repo: string; reason: string; branch: string; branches?: 'session' | 'named'; login?: string };
/** `work`, where it goes in a work graph once filed, is the session's and kept as it is through edits. */
export type IssueDraft = { title: string; body: string; labels: string[]; work?: Record<string, unknown> };
export type IssuesPayload = { repo: string; issues: IssueDraft[] };
/** An update to an issue, or to a pull request: a pull request's `close` is just `true`, and it can be marked `ready`. */
export type IssueUpdate = {
  number: number;
  comment?: string;
  close?: 'completed' | 'not_planned' | 'duplicate' | true;
  reopen?: boolean;
  ready?: boolean;
  title?: string;
  body?: string;
  add_labels?: string[];
  remove_labels?: string[];
};
export type IssueUpdatesPayload = { repo: string; updates: IssueUpdate[] };
export type ProposalEdits = {
  title?: string;
  body?: string;
  auto_merge?: boolean;
  issues?: IssueDraft[];
  updates?: IssueUpdate[];
  /** `sloppod.repo.act_as_owner`: which of the user's tokens to act with. */
  credential?: string;
  /** `sloppod.grant.request`: when the grant runs out, or `null` for never; `sloppod.shown.publish`: when the link does. */
  expires_at?: string | null;
  /** `sloppod.shown.publish` of a site: how many files its review listed, which the runtime requires to approve one. */
  reviewed_files?: number;
  /** `sloppod.grant.request` for a `host`: this session, or all the user's sessions. */
  scope?: 'session' | 'owner';
};

export type Proposal = {
  id: string;
  session_id: string;
  /** The kinds this UI renders are in `proposalSummary`; others show their `summary`. */
  kind: string;
  status: ProposalStatus;
  payload: Record<string, unknown>;
  result?: {
    url?: string;
    number?: number;
    issues?: { title: string; url: string; number: number }[];
    pull_requests?: { url: string; number: number }[];
    message?: string;
    failed?: { title: string; error: string }[];
    /** `sloppod.repo.act_as_owner`: whose token it ended up acting with. */
    login?: string;
    /** `sloppod.shown.publish`: the publication it made; its link isn't here, since results are kept in the clear. */
    publication?: string;
  };
  error?: string;
  reason?: string;
  created_at: string;
  decided_at?: string;
  /** The user who decided, or `standing-approval:<id>`. */
  decided_by?: string;
  /** The session reviewing it, or that did. */
  review_session_id?: string;
  /** It waits for the user at a version no review covers: sent on after the last review round, or after a round that
   * got no verdict. The rounds shown are of an earlier version, or unfinished. */
  review_skipped?: boolean;
  /** What it does, in a line: the runtime's summary of its kind, for kinds this UI doesn't render. */
  summary?: string;
  /** A digest of its payload, which changes as an undecided proposal follows its branch; an approval sends it back as
   * `seen`, so it applies only to the proposal as it was shown. */
  version?: string;
  /** What carrying out an approved proposal waits on, while it does: when it said so, and about when it gives up. */
  progress?: { note: string; at?: string; until?: string };
  /** Why it reached the user without the review it was to have (a round that stalled, a reviewer that couldn't run, a
   * review that couldn't start); gone once a round starts again. */
  unreviewed?: string;
};

/** A proposal on the dashboard, with its latest review round's verdict (ADR 24), absent while the round runs. */
export type DashboardProposal = Proposal & { review?: { round: number; verdict?: 'pass' | 'changes'; summary?: string } };

/** What a session's agent last said of its work: its finish summary, else its report to its parent, else its status. */
export type SessionSummary = { text: string; source: 'finish' | 'report' | 'status'; at?: string };

/** The home page's dashboard (#137), past what sessions themselves say; see docs/api.md. */
export type Dashboard = {
  /** What "since you were last here" counts from. */
  since: string;
  last_visit: string | null;
  proposals: DashboardProposal[];
  questions: { id: string; session_id: string; questions: string[]; asked_at: string }[];
  failures: { session_id: string; title: string; description?: string; at: string; count: number }[];
  merged: { session_id: string; repo: string; number: number; title?: string; url: string; at: string }[];
  unfinished: {
    id: string;
    graph_id: string;
    graph: string;
    title: string;
    note: string;
    session_id: string | null;
    repo?: string;
    branch?: string;
    at: string | null;
  }[];
  done_items: { id: string; graph_id: string; graph: string; title: string; at: string | null }[];
  summaries: Record<string, SessionSummary>;
  /** The user's autopilot runs that stopped since, newest first, to open each one's view. */
  runs: { id: string; graph_id: string; graph: string; started_at: string; stopped_at: string; stop_reason: string | null; digest: boolean }[];
  /** The user's sign-ins to MCP servers that have lapsed (ADR 21), until they sign in again or delete them. */
  sign_ins?: LapsedSignIn[];
  /** The user's credentials whose provider refuses them. */
  rejected?: Credential[];
  /** The run it's anchored on, with `?run=`. */
  run?: DashboardRun;
};

/** The autopilot run a dashboard is anchored on (#137): what it went through and spent, and its digest. */
export type DashboardRun = {
  id: string;
  graph_id: string;
  graph: string;
  account: string;
  account_name?: string;
  started_at: string;
  ends_at: string;
  stopped_at?: string;
  stop_reason?: string;
  target?: string;
  /** What it started or woke, its groomer and its digest session: what the dashboard keeps to. */
  sessions: string[];
  /** The five-hour windows it went through; absent on an endpoint or from before they were kept. */
  windows?: { from: string; to: string }[];
  /** The account's weekly utilization as it started and stopped; `spent` is absent when the week reset during it. */
  week?: { at_start: number; at_stop: number; spent?: number; reset_during: boolean };
  digest: { on: boolean; session_id?: string; text?: string; at?: string; error?: string };
};

/** A change a `sloppod.work.plan` proposal makes to a work graph (ADR 30). */
export type WorkPlanChange = {
  item: string;
  title: string;
  action: 'move' | 'drop' | 'reopen' | 'mark_unattended';
  /** For a move: the new parent, `null` for the top level, left out to stay. */
  parent_id?: string | null;
  /** For a move: the sibling it goes after, `null` for first, left out for last. */
  after?: string | null;
  /** For a mark: the description it approves, as it was proposed; a mark is refused once that has changed. */
  description?: string;
};

/** A pre-approved proposal pattern: matching proposals are approved as they're made. */
export type StandingApproval = {
  id: string;
  kind: string;
  /** A repository as owner/name; absent matches any. */
  target?: string;
  session_id?: string;
  edits: { auto_merge?: boolean };
  expires_at?: string;
  created_at: string;
};

export type NewStandingApproval = Omit<StandingApproval, 'id' | 'created_at'>;

/** One of the hosts the user lets all their sessions reach directly (#95). */
export type OwnerHost = {
  host: string;
  /** The grant request it was approved from, if it was. */
  proposal_id: string | null;
  added_at: string;
};

/** The hosts sessions reach directly besides their own `host` grants: the built-in package hosts, which sessions
 * with `packages` reach, and the user's own, which all their sessions reach. */
export type DirectHosts = { packages: string[]; own: OwnerHost[] };

/** A reviewer's finding; an id carried over from an earlier round marks the same finding. */
export type ReviewFinding = {
  id: string;
  severity: 'p0' | 'p1' | 'p2';
  category: string;
  title: string;
  explanation: string;
  path?: string;
  line?: number;
  end_line?: number;
  suggested_fix?: string;
};

/** One round of a proposal's review by another model (ADR 24). */
export type Review = {
  round: number;
  head_sha: string;
  /** The author's replies to the previous round's findings. */
  replies?: string;
  /** Absent while the round runs. */
  verdict?: 'pass' | 'changes';
  summary?: string;
  findings: ReviewFinding[];
  /** Ids of the previous round's findings that no longer hold. */
  resolved: string[];
  created_at: string;
  finished_at?: string;
};


/** A user's comment on lines of a proposal's diff (#52): `side` is `old` for removed lines; `head` names a stack's branch. */
export type LineComment = {
  path: string;
  side: 'old' | 'new';
  line: number;
  end_line?: number;
  body: string;
  /** Code to replace the lines with, for the agent to weigh. */
  suggestion?: string;
  head?: string;
};

/** Comments the user left on a proposal's lines: a rejection's, or an earlier request for changes and how its agent answered. */
export type ChangeRequest = {
  id: string;
  /** The proposal's `version` the comments are on. */
  version: string;
  note?: string;
  comments: (LineComment & { id: string })[];
  requested_by: string;
  created_at: string;
  answered_at?: string;
  replies?: string;
};
/** Pull requests add their diff and commits, issue and pull request updates the current text of what they rewrite. */
export type ProposalDetail = Proposal & {
  diff?: string;
  commits?: { sha: string; message: string }[];
  /** Stacks: each pull request's diff and commits, bottom first. */
  layers?: { diff: string; commits: { sha: string; message: string }[] }[];
  /** Issue updates: each issue whose title or body they replace, as it is now. */
  current?: { number: number; title: string; body: string }[];
  /** `sloppod.skill.save`: what it changes from the user's skill of its name, or every file as added for a new one. */
  changes?: SkillChange[];
  /** `sloppod.skill.save`: the user's skill of its name, as it is now. */
  existing?: { id: string; git: SkillSource | null } | null;
  /** `github.pr.merge` approved before: how its change differs from the one approved, file by file. */
  interdiff?: string;
  /** Why that couldn't be shown. */
  interdiff_error?: string;
  /** `sloppod.shown.publish` of a file published already: the snapshot its link serves now. */
  previous_snapshot?: string | null;
  /** The type of that snapshot, which may differ from the proposed one's. */
  previous_content_type?: string | null;
  /** `sloppod.shown.publish`: the entry page's name and whether it's a site, of what its link serves now. */
  previous_name?: string | null;
  previous_site?: boolean;
  /** `sloppod.shown.publish`: every file the snapshot holds, its entry page first. */
  files?: { path: string; content_type: string; size: number }[];
};

/** Pull requests that build on each other, bottom first; each merges into the one below it. */
export type StackPayload = {
  repo: string;
  base: string;
  pull_requests: { head: string; base: string; head_sha: string; title: string; body: string; draft: boolean }[];
  auto_merge?: boolean;
};

export type CredentialKind = 'claude' | 'github-app' | 'memini' | 'chatgpt' | 'github-user' | 'forgejo' | 'token' | 'endpoint' | 'oauth';

export type Credential = {
  id: string;
  kind: CredentialKind;
  name: string;
  /** Strings, except a `github-user`'s, which is a {@link GitHubUserConfig}, a `forgejo`'s, a {@link ForgejoConfig}, and a `github-app`'s `webhook`, whether its webhook secret is set. */
  config: Record<string, unknown>;
  default: boolean;
  created_at: string;
  /** When its provider first refused it since it last worked, and what was said: it needs signing in again. */
  rejected?: { at: string; reason: string };
};

/** What the runtime learned of a GitHub token when it was added, or last read it again. */
export type GitHubUserConfig = {
  login: string;
  expires_at: string | null;
  repositories: string[];
  /** Of those, the ones the token can push to, as GitHub reports the user's role (#352); absent on a credential added
   * before the runtime kept it. */
  writable?: string[];
  /** The list stops short: the token reaches more. */
  more_repositories: boolean;
};

/** What the runtime keeps of a Forgejo access token (ADR 40): what the user said of it, and what it learned when it was
 * added or last read again. */
export type ForgejoConfig = {
  host: string;
  /** Whose account it is: a bot's is used as the GitHub App is, a personal one only where the user says so. */
  account: 'bot' | 'personal';
  login: string;
  user_id?: number | null;
  version?: string;
  /** Whole names, `host/owner/name`. */
  repositories: string[];
  /** Of those, the ones the token can push to. */
  writable?: string[];
  /** The list stops short: the token reaches more. */
  more_repositories: boolean;
  /** The user named the repositories, since the token can't list them. */
  listed?: boolean;
  checked_at?: string;
  /** Whether its webhook secret is set, so the Forgejo's deliveries are taken. */
  webhook?: boolean;
};

/** A sign-in to a definition's server that has lapsed: only signing in again mends it. */
export type LapsedSignIn = { credential: string; definition: string; name: string; signed_out: { at: string; reason: string } };

/** How the user would sign in to a definition's server that takes only OAuth (ADR 21), discovered when it's asked. */
export type OAuthDiscovery = {
  /** The protected resource metadata's resource; absent when discovery stopped before it. */
  resource?: string;
  /** The authorization server it would sign in at. */
  issuer?: string;
  /** Which client it would use; `none`: give one (`client` when starting). */
  registration: 'pre-registered' | 'cimd' | 'dcr' | 'none';
  /** What it would ask for, which the user can change. */
  scopes: string[];
  /** To register a client by hand. */
  redirect_uri: string;
  /** The definition's `oauth` credential, once it has been signed in to. */
  signed_in?: string;
  /** For `none`, or discovery that stopped: what went wrong. */
  why?: string;
};

/** `client.issuer` is the authorization server Settings showed, which the client was registered with. */
export type StartOAuth = { scopes?: string[]; client?: { client_id: string; client_secret?: string; issuer: string } };

/** One of the user's own capabilities (ADR 2): an MCP server the runtime serves to the sessions granted it, by name. */
export type Definition = {
  id: string;
  name: string;
  description: string;
  mcp_url: string;
  /** A `token` credential, or its own `oauth` sign-in (ADR 21): either is attached to every request. */
  credential_id?: string;
  created_at: string;
  /** Added from a definition source (#405): the object it follows. Its URL is the source's, not the owner's to edit. */
  source?: { reference: string; kind: string; object: string };
  /** A sourced one's: whether its object is available now. */
  available?: boolean;
};

export type NewDefinition = { name: string; description: string; mcp_url: string; credential_id?: string };

/** Changes to a definition; what's absent stays, a `null` credential takes it off. Not `mcp_url` for a sourced one. */
export type DefinitionUpdate = { description?: string; mcp_url?: string; credential_id?: string | null };

/** An MCP server a definition source offers every user (#405), e.g. one the ToolHive operator runs. */
export type OfferedServer = {
  /** How its source names it, e.g. `toolhive/MCPServer/tools/fetch`: what adding it takes. */
  reference: string;
  /** The object's name. */
  name: string;
  /** Its name as a definition's: what it's added under when granted straight away, and suggested when added. None when
   * sloppod keeps that name. */
  grant_as?: string;
  /** The source's kind of object (`MCPServer`, `MCPServerEntry`, …), and which (`namespace/name`). */
  kind: string;
  object: string;
  /** Where it's reached now; empty while it has no address. */
  url: string;
  available: boolean;
  /** Headers it takes from Secrets the runtime doesn't read: adding it takes a token credential naming one. */
  headers: string[];
};

/** What the deployment offers of `kube` (ADR 2): its levels, where they may be granted, and how long one that writes runs. */
export type KubeOffer = {
  /** In the order offered; `unavailable` says why one can't be granted now, `writes` whether one that can writes. */
  levels: { name: string; cluster_role: string; writes?: boolean; unavailable?: string }[];
  /** Those listed and those the selector matches now. */
  namespaces: string[];
  cluster: boolean;
  max_write_hours: number;
};
/** A `kube` grant's params: a level, and the namespaces it's in or `cluster: true`. */
export type KubeParams = { level: string; namespaces?: string[]; cluster?: boolean; checked?: string };
/** A `kube` grant checked but not made. */
/** `checked` is what it was checked as: given with the grant, the runtime refuses it (409) if that changed since. */
export type KubeCheck = { description: string; writes: boolean; sensitive: boolean; warnings: string[]; checked: string };
/** A session namespace's quota (ADR 13): each part a Kubernetes quantity, `pods` a count. */
export type NamespaceQuota = { cpu: string; memory: string; storage: string; pods: string };
/** What the deployment offers of `namespace` (ADR 13): the quota a grant gets by default, and the most it may ask for. */
export type NamespaceOffer = { default: NamespaceQuota; max: NamespaceQuota };
export type AddOfferedServer = { reference: string; name: string; description: string; credential_id?: string };

export type NewCredential = {
  kind: CredentialKind;
  name: string;
  /** Strings, except a `forgejo`'s `repositories`. */
  config: Record<string, string | string[]>;
  secret: string;
};

/** What's left of an inference credential's usage limits, as last reported. `utilization` is a fraction, usually 0 to 1. */
export type Quota = {
  credential_id: string;
  kind: CredentialKind;
  name: string;
  /** The provider refuses its requests now, until `resets_at`. */
  limited: boolean;
  resets_at: string | null;
  windows: QuotaWindow[];
  observed_at: string;
  /** The resets of its limits it holds to use when it chooses; absent or `null` when it holds none. */
  banked_resets?: BankedResets | null;
};

/** Resets of an account's limits it holds (a ChatGPT login's reset credits): `resets` lists them where the provider said. */
export type BankedResets = {
  count: number;
  resets: BankedReset[];
  observed_at: string;
};

export type BankedReset = {
  id: string;
  /** The provider's kind, e.g. `codex_rate_limits`. */
  kind: string;
  label: string | null;
  count: number;
  expires_at: string | null;
  /** The windows it refills, where known. */
  clears: string[] | null;
  usable_now: boolean | null;
  use_requires_limit: boolean | null;
};

/** What ChatGPT said of using a reset: `already_redeemed` is an earlier try's having got through. */
export type ResetOutcome = 'reset' | 'already_redeemed' | 'nothing_to_reset' | 'no_credit';

export type UsedReset = {
  outcome: ResetOutcome;
  windows_reset: number;
  /** The login's quota, read again just after. */
  quota: Quota | null;
};

/** What sessions on endpoint models have spent, as the endpoints last said (#461). */
export type Spend = {
  /** In dollars, over every key the user's sessions used. */
  total: number;
  keys: SpentKey[];
};

/** One key's spend: a session's own, or one several share (an endpoint credential's). */
export type SpentKey = {
  key_id: string;
  session_id: string | null;
  /** The session's title, or the shared key's name. */
  name: string;
  spend: number;
  max_budget: number | null;
  observed_at: string;
};

export type QuotaStatus = 'allowed' | 'warning' | 'rejected';

export type QuotaWindow = {
  /** `five_hour` and `seven_day` for the session and weekly limits; `seven_day_<model>` (`seven_day_overage_included` for Fable) for one model's weekly limit; `overage` for usage credits. */
  window: string;
  utilization: number | null;
  resets_at: string | null;
  status: QuotaStatus;
  /** When the window started: its reset less its length, unless it started over before its reset. */
  started_at?: string | null;
  /** How much of it would be used at its reset at the pace since it started: over 1 when it runs out before. */
  projected?: number | null;
  /** When it runs out at that pace, if that's before its reset. */
  runs_out_at?: string | null;
  /** One model's window, spent with no usage credits to go on: that model's requests are refused now. */
  refused?: boolean;
};

/** Defaults for new sessions. `models` is what the agent offered most recently; empty before the first session. */
export type Settings = {
  model: string | null;
  /** What sub-sessions run on unless their parent names a model: a model, `parent` for their parent's, or `null` for a
   * cheaper model than the agent's default where it has one (Sonnet for Claude Code). */
  sub_session_model: string | null;
  models: { value: string; name: string }[];
  /** Each agent's own models, as a session of it last offered them; a session on an endpoint's model offers its agent's (#461). */
  agent_models?: Record<string, { value: string; name: string }[]>;
  review: ReviewPolicy;
  /** The user's timezone, e.g. `Europe/Amsterdam`, for the times agents are told and their pods' clocks. */
  timezone: string | null;
  /** The user's own instructions for all their sessions, like a user-level CLAUDE.md; a change reaches a running
   * session at its agent's next start. */
  instructions: string | null;
  /** The most a session on an endpoint's model may spend, in dollars, where the endpoint keeps a budget per key (a
   * LiteLLM operator proxy); `null` for no limit. */
  session_budget: number | null;
  /** A run is suggested when an account's weekly reset is within this many hours (0 for never)... */
  autopilot_suggest_hours: number;
  /** ...and at least this much of the week is left, 0 to 1. */
};

/** Whether proposals are reviewed by another model before a human sees them. */
export type ReviewPolicy = 'off' | 'required';

/** The kinds of error the runtime answers with (`docs/api.md`), in `error.code`. */
export type ErrorCode = 'invalid' | 'unauthenticated' | 'forbidden' | 'not_found' | 'conflict' | 'gone' | 'unsupported_type' | 'unavailable' | 'upstream' | 'internal';

export class ApiError extends Error {
  constructor(
    public status: number,
    message: string,
    /** The kind of error, when the runtime said; absent for an answer that isn't the runtime's, e.g. a proxy's. */
    public code?: ErrorCode,
  ) {
    super(message);
  }
}

const RELOADED_AT = 'sloppod.reloaded-for-sign-in';

/** On a 401, the token the gateway forwards has lapsed (ADR 23): reloading the page once sends the browser through
 * its login. A second 401 straight after is shown as an error rather than reloading again. */
function signInAgain() {
  const last = Number(sessionStorage.getItem(RELOADED_AT) ?? 0);
  if (Date.now() - last < 60_000) return;
  sessionStorage.setItem(RELOADED_AT, String(Date.now()));
  location.reload();
}

/** A failed answer as an error, with the runtime's message where it gave one. */
async function failure(response: Response): Promise<ApiError> {
  if (response.status === 401) signInAgain();
  let message = `${response.status} ${response.statusText}`;
  let code: ErrorCode | undefined;
  try {
    const { error } = await response.json();
    if (typeof error?.message === 'string') message = error.message;
    if (typeof error?.code === 'string') code = error.code;
  } catch {
    // not JSON; keep the status line
  }
  return new ApiError(response.status, message, code);
}

/** The image at a link, fetched by the runtime since the browser can't read it across origins (#282); null for a link
 * to something that isn't an image. */
async function imageLink(url: string): Promise<Blob | null> {
  // It only reads the image, so it's safe to repeat.
  const response = await fetchRetrying(
    fetch,
    '/api/v1/image-link',
    { method: 'POST', headers: { 'content-type': 'application/json', traceparent: newTraceparent() }, body: JSON.stringify({ url }) },
    { repeatable: true },
  );
  if (!response.ok) {
    const error = await failure(response);
    if (error.code === 'invalid') return null;
    throw error;
  }
  return response.blob();
}

/**
 * Uploads a file to a session, or for the first message of one about to start (`session` null). Through
 * XMLHttpRequest, since fetch doesn't report how much of a body is sent.
 */
function uploadFile(
  session: string | null,
  file: File,
  onProgress?: (sent: number) => void,
  signal?: AbortSignal,
): Promise<Upload> {
  const path = session ? `/sessions/${encodeURIComponent(session)}/uploads` : '/uploads';
  return new Promise((resolve, reject) => {
    const request = new XMLHttpRequest();
    request.open('POST', `/api/v1${path}?name=${encodeURIComponent(file.name)}`);
    request.setRequestHeader('content-type', file.type || 'application/octet-stream');
    request.upload.onprogress = (event) => onProgress?.(event.loaded);
    request.onerror = () => reject(new Error("the upload didn't get through"));
    request.onabort = () => reject(new Error('the upload was cancelled'));
    signal?.addEventListener('abort', () => request.abort(), { once: true });
    request.onload = () => {
      if (request.status >= 200 && request.status < 300) {
        try {
          resolve(JSON.parse(request.responseText) as Upload);
        } catch {
          reject(new Error("the runtime's answer wasn't an upload"));
        }
        return;
      }
      const response = new Response(request.responseText, { status: request.status, statusText: request.statusText });
      failure(response).then(reject, reject);
    };
    request.send(file);
  });
}

/**
 * A call to the REST API. One that's safe to repeat (an idempotent method, or a `POST` that only reads, marked
 * `repeatable`) is tried again on a `502`, `503` or `504` or a dropped connection, as during a rolling deploy; any other
 * is sent once, since it may have been carried out before it failed.
 */
async function call<T>(method: string, path: string, body?: unknown, options: { repeatable?: boolean } = {}): Promise<T> {
  const response = await fetchRetrying(
    fetch,
    `/api/v1${path}`,
    {
      method,
      headers: {
        traceparent: newTraceparent(),
        ...(body === undefined ? {} : { 'content-type': 'application/json' }),
      },
      body: body === undefined ? undefined : JSON.stringify(body),
    },
    { repeatable: options.repeatable ?? idempotent(method) },
  );
  if (!response.ok) throw await failure(response);
  if (response.status === 204) {
    return undefined as T;
  }
  return response.json();
}

export const api = {
  imageLink,
  uploadFile,
  listSessions: () => call<Session[]>('GET', '/sessions'),
  /** The user is here now; says when their visit before this one ended. */
  seen: () => call<{ last_visit: string | null }>('POST', '/me/seen', {}),
  getDashboard: (anchor: { since?: string; run?: string } = {}) =>
    call<Dashboard>('GET', `/dashboard${anchor.run ? `?run=${encodeURIComponent(anchor.run)}` : anchor.since ? `?since=${encodeURIComponent(anchor.since)}` : ''}`),
  getSession: (id: string) => call<Session>('GET', `/sessions/${encodeURIComponent(id)}`),
  createSession: (body: NewSession) => call<Session>('POST', '/sessions', body),
  /** With `workItem`, what's suggested follows that item too. */
  suggestSession: (prompt: string, workItem?: string) =>
    call<StartingSet>('POST', '/sessions/suggest', { prompt, ...(workItem ? { work_item: workItem } : {}) }),
  listCapabilities: () => call<Definition[]>('GET', '/capabilities'),
  createCapability: (body: NewDefinition) => call<Definition>('POST', '/capabilities', body),
  updateCapability: (id: string, body: DefinitionUpdate) =>
    call<Definition>('PATCH', `/capabilities/${encodeURIComponent(id)}`, body),
  deleteCapability: (id: string) => call<void>('DELETE', `/capabilities/${encodeURIComponent(id)}`),
  getOAuth: (id: string) => call<OAuthDiscovery>('GET', `/capabilities/${encodeURIComponent(id)}/oauth`),
  startOAuth: (id: string, body: StartOAuth) =>
    call<{ authorize_url: string }>('POST', `/capabilities/${encodeURIComponent(id)}/oauth`, body),
  listOfferedServers: () => call<OfferedServer[]>('GET', '/capabilities/offered'),
  addOfferedServer: (body: AddOfferedServer) => call<Definition>('POST', '/capabilities/offered', body),
  /** `null` where the deployment doesn't offer Kubernetes access. */
  getKubeOffer: () => call<KubeOffer | null>('GET', '/kube'),
  /** `null` where the deployment doesn't offer sessions namespaces of their own. */
  getNamespaceOffer: () => call<NamespaceOffer | null>('GET', '/namespace'),
  /** What a `kube` grant would reach and its warnings, before it's made; refused as granting it would be. */
  checkKube: (params: KubeParams) => call<KubeCheck>('POST', '/kube/check', params, { repeatable: true }),
  /** Renames it (the agent doesn't rename it after this), or pins or unpins it. */
  updateSession: (id: string, change: { title?: string; pinned?: boolean }) =>
    call<Session>('PATCH', `/sessions/${encodeURIComponent(id)}`, change),
  deleteSession: (id: string) => call<void>('DELETE', `/sessions/${encodeURIComponent(id)}`),
  listDeletedSessions: () => call<Session[]>('GET', '/sessions/deleted'),
  restoreSession: (id: string) => call<Session>('POST', `/sessions/${encodeURIComponent(id)}/restore`, {}),
  parkSession: (id: string) => call<Session>('POST', `/sessions/${encodeURIComponent(id)}/park`, {}),
  /** Restarts the agent in its running turn, which has gone quiet; it's told, and carries on. */
  restartAgent: (id: string) => call<Session>('POST', `/sessions/${encodeURIComponent(id)}/restart`, {}),
  /** Every session volume the cluster holds that the user should see (#455): their sessions', and unknown ones. */
  getStorage: () => call<Storage>('GET', '/storage'),
  /** The user's word that a session's history may be read by their other sessions on the same repositories (#506). */
  verifyHistory: (id: string) => call<Session>('POST', `/sessions/${encodeURIComponent(id)}/history/verify`, {}),
  setVolumeKept: (id: string, kept: boolean) =>
    call<Session>('PUT', `/sessions/${encodeURIComponent(id)}/volume`, { kept }),
  wakeSession: (id: string) => call<Session>('POST', `/sessions/${encodeURIComponent(id)}/wake`, {}),
  /** Parks it if it isn't, and archives it once its pod is gone (ADR 25). */
  archiveSession: (id: string) => call<Session>('POST', `/sessions/${encodeURIComponent(id)}/archive`, {}),
  /** Write access to `repo`; with `credential`, one of the user's GitHub or Forgejo tokens, the session acts on it with that (ADR 29, 40). */
  addSessionRepo: (id: string, repo: string, credential?: string) =>
    call<Session>('POST', `/sessions/${encodeURIComponent(id)}/repos`, { repo, credential }),
  /** `params` for `work`: the graph and the level (ADR 30); for a server a source offers, its reference. */
  grantSession: (
    id: string,
    capability: string,
    expires_at?: string,
    params?: { graph: string; level: WorkLevel } | { offered: string } | { host: string } | KubeParams | { quota: Partial<NamespaceQuota> },
  ) =>
    call<Session>('POST', `/sessions/${encodeURIComponent(id)}/grants`, { capability, expires_at, params }),
  /** The repositories whose boards have posts, with how many sessions each. */
  listBoards: () => call<{ repo: string; sessions: number }[]>('GET', '/boards'),
  getBoard: (repo: string) => call<Board>('GET', `/boards/${repo.split('/').map(encodeURIComponent).join('/')}`),
  listWorkGraphs: () => call<WorkGraph[]>('GET', '/work/graphs'),
  createWorkGraph: (name: string) => call<WorkGraph>('POST', '/work/graphs', { name }),
  getWorkGraph: (id: string) => call<WorkGraph & { items: WorkItem[] }>('GET', `/work/graphs/${encodeURIComponent(id)}`),
  renameWorkGraph: (id: string, name: string) => call<WorkGraph>('PATCH', `/work/graphs/${encodeURIComponent(id)}`, { name }),
  /** Deletes the graph with its items and history, for good; refused (409) while an autopilot run goes on it. */
  deleteWorkGraph: (id: string) => call<void>('DELETE', `/work/graphs/${encodeURIComponent(id)}`),
  workFrontier: (id: string) => call<WorkItem[]>('GET', `/work/graphs/${encodeURIComponent(id)}/frontier`),
  workCosts: (id: string) => call<WorkCosts>('GET', `/work/graphs/${encodeURIComponent(id)}/costs`),
  getWorkItem: (id: string) => call<WorkItem>('GET', `/work/items/${encodeURIComponent(id)}`),
  /** `after`: the sibling it goes right after; `null` for first, left out for last. */
  addWorkItem: (graph: string, item: { title: string; description?: string; parent_id?: string | null; after?: string | null }) =>
    call<WorkItem>('POST', `/work/graphs/${encodeURIComponent(graph)}/items`, item),
  /** Changing the description clears `unattended` unless the same edit sets it. */
  editWorkItem: (id: string, edit: { title?: string; description?: string; unattended?: boolean }) =>
    call<WorkItem>('PATCH', `/work/items/${encodeURIComponent(id)}`, edit),
  setWorkState: (id: string, state: WorkState) => call<WorkItem>('POST', `/work/items/${encodeURIComponent(id)}/state`, { state }),
  /** Reparents and reranks: `parent_id` `null` for the top level, left out to stay; `after` as for `addWorkItem`. */
  moveWorkItem: (id: string, to: { parent_id?: string | null; after?: string | null }) =>
    call<WorkItem>('POST', `/work/items/${encodeURIComponent(id)}/move`, to),
  /** With a `delay` in seconds, `blocked` also waits that long after `blocker` is done; on an edge that's there, it sets the delay. */
  addWorkBlock: (blocker: string, blocked: string, delay: number | null = null) =>
    call<WorkItem>('POST', `/work/items/${encodeURIComponent(blocker)}/blocks`, { item: blocked, delay }),
  /** Blocks it until a time, or with `null` lets it go of the one it had. */
  blockWorkItemUntil: (id: string, until: string | null) =>
    call<WorkItem>('POST', `/work/items/${encodeURIComponent(id)}/until`, { until }),
  removeWorkBlock: (blocker: string, blocked: string) =>
    call<WorkItem>('DELETE', `/work/items/${encodeURIComponent(blocker)}/blocks/${encodeURIComponent(blocked)}`),
  addWorkLink: (item: string, link: { kind: WorkLinkKind; target: string; role: 'completes' | 'related' }) =>
    call<WorkLink>('POST', `/work/items/${encodeURIComponent(item)}/links`, link),
  setWorkLinkStatus: (id: string, status: WorkLink['status']) =>
    call<WorkLink>('PATCH', `/work/links/${encodeURIComponent(id)}`, { status }),
  removeWorkLink: (id: string) => call<void>('DELETE', `/work/links/${encodeURIComponent(id)}`),
  workItemHistory: (id: string) => call<WorkEvent[]>('GET', `/work/items/${encodeURIComponent(id)}/history`),
  undoWorkEvent: (id: string) => call<WorkEvent>('POST', `/work/events/${encodeURIComponent(id)}/undo`, {}),
  getAutopilot: (graph: string) => call<Autopilot>('GET', `/work/graphs/${encodeURIComponent(graph)}/autopilot`),
  saveAutopilotSettings: (graph: string, settings: Omit<AutopilotSettings, 'graph_id'>) =>
    call<AutopilotSettings>('PUT', `/work/graphs/${encodeURIComponent(graph)}/autopilot/settings`, settings),
  /** Starts a run now, until `ends_at` (RFC 3339), or aimed at an item (`target`) until it's done. */
  startAutopilotRun: (graph: string, until: { ends_at: string } | { target: string; groom?: boolean }) =>
    call<AutopilotRun & { groom_error?: string }>('POST', `/work/graphs/${encodeURIComponent(graph)}/autopilot/runs`, until),
  /** What a run aimed at the item would work through, not done or dropped; only those marked unattended are started. */
  autopilotNeeds: (graph: string, item: string) =>
    call<{ items: WorkItem[] }>('GET', `/work/graphs/${encodeURIComponent(graph)}/autopilot/needs/${encodeURIComponent(item)}`),
  listAutopilotSuggestions: () =>
    call<{ suggestions: AutopilotSuggestion[]; recheck_at: string | null }>('GET', '/autopilot/suggestions'),
  /**
   * `finish` lets its sessions carry on as ordinary ones; `wrap_up` tells them to wrap up and parks them 20 minutes on;
   * `park` parks them now, held as at the run's end.
   */
  stopAutopilotRun: (run: string, sessions: 'finish' | 'wrap_up' | 'park') =>
    call<AutopilotRun>('POST', `/work/autopilot/runs/${encodeURIComponent(run)}/stop`, { sessions }),
  changeGrant: (id: string, grant: string, change: GrantChange) =>
    call<Session>('PATCH', `/sessions/${encodeURIComponent(id)}/grants/${encodeURIComponent(grant)}`, change),
  revokeGrant: (id: string, grant: string) =>
    call<Session>('DELETE', `/sessions/${encodeURIComponent(id)}/grants/${encodeURIComponent(grant)}`),
  listSkills: () => call<Skill[]>('GET', '/skills'),
  getSkill: (id: string) => call<SkillWithContents>('GET', `/skills/${encodeURIComponent(id)}`),
  /** Written in Settings (`files`), or from a repository at a commit fetched before (`git`). */
  createSkill: (body: { files: SkillFile[] } | { git: SkillSource }) => call<Skill>('POST', '/skills', body),
  replaceSkill: (id: string, body: { files: SkillFile[] } | { git: SkillSource }) =>
    call<Skill>('PUT', `/skills/${encodeURIComponent(id)}`, body),
  deleteSkill: (id: string) => call<void>('DELETE', `/skills/${encodeURIComponent(id)}`),
  /** Fetches a skill from a repository's directory at `ref` (its default branch when empty), diffed against `skill`. */
  fetchSkill: (body: { repo: string; path?: string; ref?: string; skill?: string }) =>
    call<FetchedSkill>('POST', '/skills/fetch', body, { repeatable: true }),
  listPresets: () => call<Preset[]>('GET', '/presets'),
  createPreset: (body: PresetChange) => call<Preset>('POST', '/presets', body),
  /** Replaces it whole. */
  replacePreset: (id: string, body: PresetChange) => call<Preset>('PUT', `/presets/${encodeURIComponent(id)}`, body),
  deletePreset: (id: string) => call<void>('DELETE', `/presets/${encodeURIComponent(id)}`),
  listTags: () => call<Tag[]>('GET', '/tags'),
  createTag: (body: { name: string; rules?: string[]; instructions?: string | null }) => call<Tag>('POST', '/tags', body),
  editTag: (id: string, body: { name?: string; rules?: string[]; instructions?: string | null }) =>
    call<Tag>('PATCH', `/tags/${encodeURIComponent(id)}`, body),
  deleteTag: (id: string) => call<void>('DELETE', `/tags/${encodeURIComponent(id)}`),
  /** `into` gains this tag's sessions and rules, and this one goes. */
  mergeTag: (id: string, into: string) => call<Tag>('POST', `/tags/${encodeURIComponent(id)}/merge`, { into }),
  /** Makes the tag if the user has none by that name. */
  tagSession: (id: string, name: string) => call<Session>('POST', `/sessions/${encodeURIComponent(id)}/tags`, { name }),
  untagSession: (id: string, tag: string) =>
    call<Session>('DELETE', `/sessions/${encodeURIComponent(id)}/tags/${encodeURIComponent(tag)}`),
  /** What a session can be given without saying who it acts as: the GitHub App's, and what the user's bots can push to. */
  listRepos: () => call<string[]>('GET', '/repos'),
  /** Who we are, and the runtime's version and the commit or tag it was built from, if it knows them. */
  me: () => call<{ user: string; version: string | null; build: string | null; previews?: boolean }>('GET', '/me'),
  getSettings: () => call<Settings>('GET', '/settings'),
  updateSettings: (body: {
    model?: string | null;
    sub_session_model?: string | null;
    session_budget?: number | null;
    review?: ReviewPolicy;
    autopilot_suggest_hours?: number;
    timezone?: string;
    instructions?: string | null;
  }) =>
    call<Settings>('PUT', '/settings', body),
  setSessionReview: (id: string, review: ReviewPolicy) =>
    call<Session>('PUT', `/sessions/${encodeURIComponent(id)}/review`, { review }),
  listCredentials: () => call<Credential[]>('GET', '/credentials'),
  listQuotas: () => call<Quota[]>('GET', '/quotas'),
  getSpend: () => call<Spend>('GET', '/spend'),
  listPublications: () => call<Publication[]>('GET', '/publications'),
  revokePublication: (id: string) => call<void>('DELETE', `/publications/${encodeURIComponent(id)}`),
  /** The owner publishes a shown file as it is now, or again at its link, with no proposal. */
  publishShown: (session: string, shown: string, expiresAt?: string, views?: number) =>
    call<Publication>('POST', `/sessions/${encodeURIComponent(session)}/shown/${encodeURIComponent(shown)}/publish`, {
      ...(expiresAt ? { expires_at: expiresAt } : {}),
      ...(views ? { views } : {}),
    }),
  /** Publishes it as it is now at a link of its own, for a handler's app to fetch: it leaves the file's link as it is. */
  openShown: (session: string, shown: string, handler: string) =>
    call<Publication>('POST', `/sessions/${encodeURIComponent(session)}/shown/${encodeURIComponent(shown)}/open`, { handler }),
  listHandlers: () => call<OpenHandler[]>('GET', '/handlers'),
  addHandler: (handler: NewOpenHandler) => call<OpenHandler>('POST', '/handlers', handler),
  removeHandler: (id: string) => call<void>('DELETE', `/handlers/${encodeURIComponent(id)}`),
  /** Publishes it again only at that link while it's live, with the expiry it has then: a 409 once it ended. */
  republishShown: (session: string, shown: string, publication: string, views?: number) =>
    call<Publication>(
      'POST',
      `/sessions/${encodeURIComponent(session)}/shown/${encodeURIComponent(shown)}/publish/${encodeURIComponent(publication)}`,
      views ? { views } : undefined,
    ),
  listStandingApprovals: () => call<StandingApproval[]>('GET', '/standing-approvals'),
  createStandingApproval: (approval: NewStandingApproval) =>
    call<StandingApproval>('POST', '/standing-approvals', approval),
  revokeStandingApproval: (id: string) => call<void>('DELETE', `/standing-approvals/${encodeURIComponent(id)}`),
  listHosts: () => call<DirectHosts>('GET', '/hosts'),
  addHost: (host: string) => call<OwnerHost[]>('POST', '/hosts', { host }),
  removeHost: (host: string) => call<void>('DELETE', `/hosts/${encodeURIComponent(host)}`),
  createCredential: (body: NewCredential) => call<Credential>('POST', '/credentials', body),
  makeDefaultCredential: (id: string) => call<Credential>('POST', `/credentials/${encodeURIComponent(id)}/default`, {}),
  deleteCredential: (id: string) => call<void>('DELETE', `/credentials/${encodeURIComponent(id)}`),
  /** `repositories`, for a Forgejo's: the ones the new token is limited to, or none to have them read from it. */
  replaceCredentialSecret: (id: string, secret: string, otherAccount = false, repositories?: string[]) =>
    // Not repeated: a ChatGPT login is checked by a refresh, which spends its refresh token.
    call<Credential>('PUT', `/credentials/${encodeURIComponent(id)}/secret`, { secret, other_account: otherAccount, repositories }, { repeatable: false }),
  /** Reads again what one of the user's GitHub or Forgejo tokens reaches, keeping the credential. */
  /** With `repositories`, a Forgejo token limited to chosen ones is read again for those instead of the ones named before. */
  refreshCredential: (id: string, repositories?: string[]) =>
    call<Credential>('POST', `/credentials/${encodeURIComponent(id)}/refresh`, repositories === undefined ? {} : { repositories }),
  /** Uses one of a ChatGPT login's resets; `redeemRequestId` is made once per confirm and sent again on every retry, so it's safe to repeat. */
  useReset: (id: string, redeemRequestId: string, creditId?: string) =>
    call<UsedReset>('POST', `/credentials/${encodeURIComponent(id)}/resets/use`, { redeem_request_id: redeemRequestId, credit_id: creditId }, { repeatable: true }),
  setWebhookSecret: (id: string, secret: string | null) =>
    call<Credential>('PUT', `/credentials/${encodeURIComponent(id)}/webhook-secret`, { secret }),
  setRead: (session: string, seq: number) =>
    call<{ seq: number }>('PUT', `/sessions/${encodeURIComponent(session)}/read`, { seq }),
  listWorkDone: (session: string) => call<WorkDone[]>('GET', `/sessions/${encodeURIComponent(session)}/work-done`),
  listWaits: (session: string) => call<Wait[]>('GET', `/sessions/${encodeURIComponent(session)}/waits`),
  endWait: (session: string, wait: string) =>
    call<Wait>('DELETE', `/sessions/${encodeURIComponent(session)}/waits/${encodeURIComponent(wait)}`),
  listSecretRequests: (session: string) =>
    call<SecretRequest[]>('GET', `/sessions/${encodeURIComponent(session)}/secret-requests`),
  /** Sends the sealed file, and only that: never the values it was sealed from. */
  sealSecretRequest: (session: string, request: string, sealed: string) =>
    call<SecretRequest>('POST', `/sessions/${encodeURIComponent(session)}/secret-requests/${encodeURIComponent(request)}/seal`, { sealed }),
  declineSecretRequest: (session: string, request: string, reason: string) =>
    call<SecretRequest>('POST', `/sessions/${encodeURIComponent(session)}/secret-requests/${encodeURIComponent(request)}/decline`, { reason }),
  listHighlights: (session: string) => call<Highlight[]>('GET', `/sessions/${encodeURIComponent(session)}/highlights`),
  listShown: (session: string) => call<Shown[]>('GET', `/sessions/${encodeURIComponent(session)}/shown`),
  /** A one-time login on a preview host (ADR 34), to open within 30 seconds: one of the session's ports, or its files host. */
  mintPreview: (session: string, body: { port: number; path?: string } | { files: true; path?: string }) =>
    call<{ url: string }>('POST', `/sessions/${encodeURIComponent(session)}/previews`, body),
  markHighlightSeen: (session: string, highlight: string) =>
    call<Highlight>('POST', `/sessions/${encodeURIComponent(session)}/highlights/${encodeURIComponent(highlight)}/seen`, {}),
  snoozeHighlight: (session: string, highlight: string, until: string) =>
    call<Highlight>('POST', `/sessions/${encodeURIComponent(session)}/highlights/${encodeURIComponent(highlight)}/snooze`, { until }),
  listProposals: (query: { session?: string; status?: ProposalStatus }) => {
    const params = new URLSearchParams();
    if (query.session) params.set('session', query.session);
    if (query.status) params.set('status', query.status);
    return call<Proposal[]>('GET', `/proposals?${params}`);
  },
  getProposal: (id: string) => call<ProposalDetail>('GET', `/proposals/${encodeURIComponent(id)}`),
  listReviews: (id: string) => call<Review[]>('GET', `/proposals/${encodeURIComponent(id)}/reviews`),
  approveProposal: (id: string, edits: ProposalEdits = {}, seen?: string) =>
    call<Proposal>(
      'POST',
      `/proposals/${encodeURIComponent(id)}/approve${seen ? `?seen=${encodeURIComponent(seen)}` : ''}`,
      edits,
    ),
  /** `comments` on lines of a change go with it, on the `seen` version whose diff they're on. */
  rejectProposal: (id: string, reason?: string, comments: LineComment[] = [], seen?: string) =>
    call<Proposal>(
      'POST',
      `/proposals/${encodeURIComponent(id)}/reject${seen ? `?seen=${encodeURIComponent(seen)}` : ''}`,
      { ...(reason ? { reason } : {}), ...(comments.length > 0 ? { comments } : {}) },
    ),
  listChangeRequests: (id: string) => call<ChangeRequest[]>('GET', `/proposals/${encodeURIComponent(id)}/change-requests`),
};

/**
 * Keeps whichever copy of a session is newer, so a slow REST response can't undo a live update. The read position
 * moves without `updated_at`, so a response sent before it moved can tie with the push that moved it: it's kept at the
 * higher of the two, as the runtime keeps it.
 */
export function newerSession(current: Session | null | undefined, incoming: Session): Session {
  if (current && Date.parse(current.updated_at) > Date.parse(incoming.updated_at)) {
    return current;
  }
  const read = Math.max(current?.read_seq ?? 0, incoming.read_seq ?? 0);
  return read > (incoming.read_seq ?? 0) ? { ...incoming, read_seq: read } : incoming;
}

/**
 * How far along a proposal is; it only ever moves forward, apart from going back and forth between review rounds, and
 * from waiting for a decision back to review when its change moved by itself (#141) or to its agent when the user asks
 * for changes (#52).
 */
const proposalStage: Record<ProposalStatus, number> = {
  in_review: 0,
  changes_requested: 0,
  pending: 0,
  approved: 1,
  rejected: 2,
  executed: 2,
  failed: 2,
  withdrawn: 2,
};

const progressAt = (proposal: Proposal) => (proposal.progress?.at ? Date.parse(proposal.progress.at) : 0);

/** Keeps whichever copy of a proposal is further along, so a stale copy (e.g. a slow refetch) can't undo a decision. */
export function newerProposal(current: Proposal | undefined, incoming: Proposal): Proposal {
  if (current && proposalStage[current.status] > proposalStage[incoming.status]) {
    return current;
  }
  // Both still being carried out: the one that said last what it waits on is the newer.
  if (current?.status === 'approved' && incoming.status === 'approved' && progressAt(current) > progressAt(incoming)) {
    return current;
  }
  return incoming;
}

/** Pinned sessions first (ADR 25), then the most recently active. */
export function sortSessions(sessions: Session[]): Session[] {
  return [...sessions].sort(
    (a, b) => Number(Boolean(b.pinned)) - Number(Boolean(a.pinned)) || Date.parse(b.active_at) - Date.parse(a.active_at),
  );
}

/** A session's workspace volume in the cluster: its claim's name and size, and its session, absent when unknown. */
export type StoredVolume = { name: string; capacity: number | null; session?: Session };

export type Storage = { volumes: StoredVolume[] };
