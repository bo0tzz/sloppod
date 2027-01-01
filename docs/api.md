# Runtime API

The runtime serves everything on one HTTP port (default 8080): the REST API under `/api/v1`, ACP over WebSocket at `/acp`, GitHub's webhook at `/webhooks/github` and Forgejos' at `/webhooks/forgejo` (below), the OAuth client's document and callback at `/oauth/client` and `/oauth/callback` (below), and the UI's static files at `/`.

Deploy it behind an authenticating proxy that forwards the user's OIDC ID token (`Authorization: Bearer`, or a configured header or cookie); with an issuer configured, the runtime checks the token and takes the user from a configured claim (ADR 23).
A request without a valid token is `401` (`unauthenticated`, below) with the message `not signed in: <the check that failed>`, and `503` (`unavailable`) when the identity provider's keys can't be fetched.
Without an issuer (dev clusters), requests act as the user in a header (default `X-Forwarded-User`), or as the configured default user, or are refused if there is none.
Every request acts as that user, and users only see their own sessions, proposals and credentials.

## REST

All bodies are JSON.
A request may carry a W3C `traceparent` header: when the runtime traces (`docs/deploy.md`, Telemetry), its span joins that trace.
The web UI sends one on each call.

### Errors

The runtime's errors come in a few kinds ([#67](https://github.com/bo0tzz/sloppod/issues/67)), the same on each surface.
The REST API answers `{"error": {"code": "<kind>", "message": "<message>"}}` with the kind's status; ACP and sloppod's MCP server answer a JSON-RPC error with the kind's code and `data: {code: "<kind>"}`; and a tool call that fails is an MCP tool result with `isError: true` and a short message.

| Kind | Status | JSON-RPC code | Meaning |
|---|---|---|---|
| `invalid` | 400 | -32602 | the request is malformed or asks for something that doesn't apply |
| `unauthenticated` | 401 | -32000 | the caller isn't signed in |
| `forbidden` | 403 | -32003 | the caller may not do this |
| `not_found` | 404 | -32002 | what the request names doesn't exist, or isn't the caller's |
| `conflict` | 409 | -32004 | the request clashes with the state it acts on, e.g. a proposal already decided |
| `gone` | 410 | -32007 | what it names was taken back for good, e.g. a retracted shown file |
| `unsupported_type` | 415 | -32008 | what it names can't be served the way asked, e.g. a shown file that isn't a raster image, inline |
| `unavailable` | 503 | -32006 | what it acts on can't take it now, e.g. a session whose agent isn't running yet, or the identity provider can't be reached; it may later |
| `upstream` | 502 | -32005 | something the runtime depends on (GitHub, a server it fetches from) failed or refused |
| `internal` | 500 | -32603 | the runtime failed |

An internal error's detail (a database, Kubernetes or GitHub failure) is logged, not sent: its message only says it was an internal error.
A request the API can't take as it is (a body that isn't the JSON the route reads, a path parameter that isn't a UUID) is `invalid` with the reason, like any other.
The codes for `unauthenticated` and `not_found` are ACP's own; JSON-RPC's protocol errors (parse error, method not found) keep their codes.
An answer that doesn't come from the runtime (a proxy in front of it, say) may not have this shape, so a client falls back to the status.

#### Which errors to retry

During a rolling deploy (ADR 38) a call can fail for a moment: the replica it reached forwards a call on a session to the replica that owns it, and while the session moves that answers `503` (`unavailable`), "can't be reached; try again" or "the link ... dropped; the call may not have been made".
A replica that's stopping answers `503` with `retry-after`, and the gateway in front may answer `502`, `503` or `504`, or drop the connection.
A client tries a call again on `503`, `504`, a `502` that isn't the runtime's own `upstream`, or a network error before the answer's headers, but only a call that's safe to repeat: `GET`, `HEAD`, `PUT` (except `PUT /credentials/{id}/secret`, which checks a ChatGPT login by spending its refresh token), a `POST` that only reads (`/kube/check`, `/skills/fetch`, `/image-link`), and `POST /credentials/{id}/resets/use`, whose `redeem_request_id` makes it use at most one reset however often it is sent.
Any other `POST`, every `PATCH` and every `DELETE` is sent once, since it may have been carried out before it failed (a `DELETE` repeated after it went through answers `404`); its error goes to the user.
The web UI waits 250 ms, then 1 s, then 2 s (three more tries), or what `retry-after` says when that's at most 10 s; an error after the last try, or a longer `retry-after`, is shown.
The web UI repeats nothing over `/acp` by itself: a `session/load` that fails is tried again with the connection's own backoff, as on a reconnect, and a call cut off by the socket closing fails, since the runtime may have received it.
`502` `upstream` and the other codes are the runtime's answer about something else (GitHub refusing, say), which trying again at once doesn't mend.

### Sessions

```
GET    /api/v1/sessions             -> Session[]   (most recently active first)
POST   /api/v1/sessions             -> Session     body: NewSession; 502 when it needs the GitHub App's repositories (a `repo` grant of one on GitHub without `credential`, `repo` naming one, or neither `grants` nor `repo` given, so one is derived from the prompt) and listing them fails
POST   /api/v1/sessions/suggest     -> StartingSet body: {prompt, work_item?}; the starting set suggested for a first message as it's written (#232): what's on by default, plus a repository the message names; with `work_item`, one of the user's items (ADR 30), it follows that item's title, description and the repositories of the issues and pull requests it links too (for an item that links none, its nearest ancestor's that does, or else the one most of the graph's items link, none on a tie), and a repository of the item's that its graph's autopilot settings grant with one of the user's tokens comes with that token (ADR 29); when listing the GitHub App's repositories fails, it suggests no repository the App reaches and says why in `repos_error`
GET    /api/v1/sessions/{id}        -> Session
PATCH  /api/v1/sessions/{id}        -> Session     body: {title?: string, pinned?: boolean}; renames it (one line, 1 to 80 characters; the agent and its adapter don't rename it after this) or pins or unpins it (ADR 25); 400 for a title that isn't one
DELETE /api/v1/sessions/{id}        -> 204         parks the session (cancelling its turn) and marks it deleted, and its sub-sessions at any depth with it, including any restored below one already deleted; restorable for 7 days, then purged with its pod, volume and keys
GET    /api/v1/sessions/deleted     -> Session[]   deleted sessions not purged yet, most recently deleted first
POST   /api/v1/sessions/{id}/restore -> Session    brings a deleted session back, parked
POST   /api/v1/sessions/{id}/park   -> Session     ends its pod and keeps its volume, transcript, branch, grants and keys; 409 during a turn
POST   /api/v1/sessions/{id}/wake   -> Session     brings a parked session back (no-op otherwise); a message sent to it does too; an archived one is resumed: placed afresh on a new volume, once what archiving removed is gone (if it isn't within 2 minutes, 500 with the reason, and the session stays archived to be resumed again), its repositories cloned at their session branches and its transcript restored
POST   /api/v1/sessions/{id}/previews -> {url: string}  body: {port: number, path?: string} or {files: true, path?: string}; a one-time login to the port, or to the session's files host (see Shown files), on the preview domain (ADR 34, below): `url` is `https://<host>/_sloppod/auth?token=…`, to open within 30 seconds, once; `path` (default `/`) is where it lands, a path starting with a single `/`. 409 when previews are off (no `previews.domain`) or the session is archived, 400 for port 0, neither or both of `port` and `files`, or a path that isn't one, 404 for a session that isn't the user's or is deleted. A parked session's port answers with a page to wake it, not a wake
POST   /api/v1/sessions/{id}/restart -> Session  restarts the agent in its pod in the middle of its running turn, for one that has gone quiet (`heard_at`, below) and may not take a cancel either: the supervisor stops it and the next link launches it afresh, which loads the session again. The turn's messages go to it again, as after a runtime restart, since it may not have taken them, and it's told the user restarted it and to check what had finished and carry on. 409 when no turn is running, the agent isn't linked, its supervisor is too old to restart it in a turn (`restart_in_turn` in its hello, which pods started before 2026-12-10 lack: they restart the agent without looking for its commands, so they aren't asked until the pod is next recreated), or any of its commands run by the supervisor's count (or it hasn't given one), or the agent was heard from, or its turn started or carried on, within the last count's reach (`COMMANDS_EVERY` and 2 s), which may not have a command it started yet: the supervisor stops only the agent's own process, and a command left behind would go on beside the next agent. A 200 means the request went to the supervisor, which looks for the agent's commands itself as it gets it: if one runs by then, it keeps the agent and says so (`RestartRefused`, with the count), the runtime drops its notice for the next start, and the turn goes on with the UI showing the command. The runtime doesn't check that the turn is quiet; the UI offers it only then. The web UI offers it next to Stop where it says the agent has gone quiet
DELETE /api/v1/previews/logins -> 204  ends all of the user's preview logins, and their tokens not yet used (Settings)
POST   /api/v1/sessions/{id}/archive -> Session    parks it if it isn't (409 during a turn, or if it woke before the archive could be asked for, to try again) and archives it once its pod is gone (ADR 25): its Sandbox and volume, keys and egress policy go, and its transcript, grants and proposals stay; `archiving` is true until then. Pinned or with work unpushed, it's archived all the same: the web UI warns first; no-op for one archived already
POST   /api/v1/sessions/{id}/repos  -> Session     body: {repo: string, credential?: string, branches?: "session" | "named"}; grants write access to another repository and tells the agent (no-op if it has it); with `branches: "named"` the session names its own branches there, each granted by the user, and pushes no `sloppod/*` branch (ADR 2's 2026-12-10 note); with `credential`, one of the user's `github-user` or `forgejo` tokens, the session acts on it with that token (see below); without, as the GitHub App, or on a Forgejo as the first of the user's bots that can push there (`400` when none can); 502 when listing the GitHub App's repositories fails, for a `repo` on GitHub without `credential`
POST   /api/v1/sessions/{id}/history/verify -> Session; the owner's word that a session from before migration 0048 (#506) held no repositories but the ones it names, which opens its history to the `history` tools of their other sessions; 409 if it wasn't waiting for it
POST   /api/v1/sessions/{id}/grants -> Session (201) body: {capability, expires_at?, params?}; grants model, github, packages, web:read, docs, history, subsessions or codex, `work` with `params: {graph, level?}` (one of the user's work graphs, at `read`, `track` (the default) or `plan`; one grant per graph), `branch` with `params: {repo, branch, force?}` (a branch other than the session's own on a repository it can push to, which it may push from then on; with `force: true` it may also rewrite its history; one grant per branch, see the `sloppod.grant.request` kind), `host` with `params: {host}` (one host the session reaches directly, see Hosts below; one grant per host), `kube` with `params: {level, namespaces: [...]}` or `{level, cluster: true}` where the deployment offers it (below; 400 for what `POST /kube/check` refuses, and for an `expires_at` past `max_write_hours` on one that writes; 409 if `params.checked` no longer matches), `namespace` with `params: {quota?: {cpu?, memory?, storage?, pods?}}` where the deployment offers it (below; a session already holding one gets its quota changed in place rather than a 409; 400 above the deployment's maximum), or one of the user's own capabilities by name (below), or an offered server with `params: {offered}` (below); 409 if the session has it
PATCH  /api/v1/sessions/{id}/grants/{grant} -> Session  body: {expires_at?: string | null, narrow?: true, credentials?: string[]}; changes when it runs out (null: never), narrows it (a repository it can push to becomes read only), or, for a `model` or `codex` grant, sets the accounts it acts with, in order (below)
DELETE /api/v1/sessions/{id}/grants/{grant} -> Session  revokes it
GET    /api/v1/kube             -> KubeOffer | null  what the deployment offers of `kube` to grant (below); `null` where it offers none
GET    /api/v1/namespace        -> NamespaceOffer | null  what the deployment offers of `namespace` (below); `null` where it offers none
POST   /api/v1/kube/check       -> KubeCheck   body: a `kube` grant's params; checks it as granting it would, without granting it; 400 with why it would be refused
PUT    /api/v1/sessions/{id}/review -> Session     body: {review: "off" | "required"}
PUT    /api/v1/sessions/{id}/volume -> Session     body: {kept: boolean}; keeps a stopped session's volume, or lets it be removed a week after the session stopped (#455)
GET    /api/v1/storage          -> {volumes: {name: string, capacity: number | null, session?: Session}[]}  every session volume the cluster holds (through the placement backend) that the user should see: their sessions', of any kind and deleted ones included, with the session (its `disk`, absent when never measured), and those of sessions the database doesn't know, without one; not other users'. `capacity` is the volume's size now in bytes: what it's been asked to grow to while an expansion is under way, which the cluster catches up with (#479)
PUT    /api/v1/sessions/{id}/read   -> {seq: number}  body: {seq: number}; the user has read the session up to the event `seq` (below); only moves forward, so a late report from another UI changes nothing, and answers the position as it stands; 400 for a negative one
GET    /api/v1/sessions/{id}/debug-bundle?message={messageId} -> DebugBundle  downloads (`Content-Disposition: attachment`) a debug bundle of the turn the user message `messageId` started; with `before={messageId}` instead, of the turn before that one; with neither, of the latest turn; 404 when the session has no such turn (below)
GET    /api/v1/sessions/{id}/work-done -> WorkDone[]  the issues and pull requests the session has acted on (#205), newest first, built from its carried-out proposals and their results (nothing of it is stored): one entry per item, with what was done to it (below)
GET    /api/v1/sessions/{id}/highlights -> Highlight[]  what the agent highlighted for the user in this session (#439), oldest first, the ones marked seen included
GET    /api/v1/sessions/{id}/shown -> (ShownFile | ShownPort)[]  the files and ports the agent showed with `show_user` (ADR 34), oldest first, retracted ones included; see Shown files
GET    /api/v1/sessions/{id}/shown/{shown}[?download] -> the file's bytes  a shown PNG, JPEG, GIF or WebP inline, or any shown file with `?download`; see Shown files
POST   /api/v1/sessions/{id}/shown/{shown}/publish {expires_at?} -> Publication  the owner publishes a shown file at a public link; see Published files
POST   /api/v1/sessions/{id}/shown/{shown}/publish/{publication} -> Publication  the owner publishes it again only at that live link, keeping its expiry; see Published files
GET    /api/v1/publications -> Publication[]  the owner's published files; see Published files
DELETE /api/v1/publications/{id} -> 204  revokes a public link; see Published files
GET    /api/v1/publications/snapshots/{id} -> the snapshot's bytes  a publish proposal's snapshot, for its owner; see Published files
GET    /api/v1/publications/snapshots/{id}/files/{*path} -> the file's bytes  one of a publish proposal's snapshot's files, for its owner, as an attachment; see Published files
POST   /api/v1/sessions/{id}/highlights/{highlight}/seen -> Highlight  the user marks it seen; that's all it does: no turn starts and the agent isn't told. Marking one seen again changes nothing
POST   /api/v1/sessions/{id}/highlights/{highlight}/snooze -> Highlight  body: {until: string}; the user puts it off until then (#467), an RFC 3339 time: it stops counting in `waiting.highlights` until then, and the runtime brings it back at that time itself (below). 400 for a time that isn't one, 404 when it isn't the session's open highlight, or the agent has taken it back
GET    /api/v1/sessions/{id}/waits -> Wait[]  the session's open waits (#72), the soonest timer first (see "Waits" below)
DELETE /api/v1/sessions/{id}/waits/{wait} -> Wait  the user ends one of its open waits without it firing; its agent is told, as information only. 404 when it isn't one of the session's open waits
GET    /api/v1/sessions/{id}/secret-requests -> SecretRequest[]  the secrets the agent asked for with `request_secret` (ADR 36), oldest first, closed ones included
POST   /api/v1/sessions/{id}/secret-requests/{request}/seal -> SecretRequest  body: {sealed: string}; the sealed file the browser's sealer made from the form, and nothing else of it. Checked against the template and keys (400 saying why it isn't what they promised, or when the request isn't open), kept as ciphertext until the session's pod has written it, then the agent is told. A parked session is woken for it
POST   /api/v1/sessions/{id}/secret-requests/{request}/decline -> SecretRequest  body: {reason?: string}; the user declines it, and the agent hears why. 400 when it isn't open
POST   /api/v1/sessions/{id}/uploads?name={name} -> Upload  ({id, name, path, mimeType, size}: the name it was sent with, for showing, and where it will be in the pod) body: the file's bytes, with its type as `Content-Type`; uploads a file for a message to link to (below). Only the session's owner, and not to a deleted session; 404 otherwise. 413 `{error: {code: "invalid", message: "a file can be at most 25 MB"}}` for a larger one, refused as soon as the body passes that. Its content waits in the blob store until the pod has it; a file no message links to within a day is forgotten
POST   /api/v1/uploads?name={name}  -> Upload      the same, for the first message of a session the user is about to start (`NewSession.uploads`)
GET    /api/v1/repos                -> string[]    repositories sessions can be granted without naming a credential, e.g. ["bo0tzz/sloppod", "git.example.com/o/r"]: the GitHub App's, and those the user's bots can push to on a Forgejo, as last read; 502 when listing them from the GitHub App fails, rather than an empty list
GET    /api/v1/me                   -> {user: string, version: string | null, build: string | null, previews: boolean}   previews: whether the deployment has a preview domain (below); version: the release, e.g. 0.1.2-main.153 (SLOPPOD_VERSION, the chart's version); build: the commit or tag it was built from (SLOPPOD_BUILD, which the image it runs was built with)
GET    /api/v1/settings             -> Settings
POST   /api/v1/image-link           -> the image's bytes, with its `Content-Type`   body: {url: string}; the runtime fetches an image at a link the user is sending as a prompt (#282), since the browser can't read one across origins: http(s), public addresses only (checked on every redirect, at most 3), no proxy, an `image/*` answer up to 20 MB within 15 seconds. `invalid` when what's there isn't an image, `forbidden` with the reason when the link is one the runtime won't fetch, `upstream` when the fetch fails
PUT    /api/v1/settings             -> Settings    body: {model?: string | null, sub_session_model?: string | null, review?: "off" | "required", timezone?: string, instructions?: string | null, session_budget?: number | null, autopilot_suggest_hours?: number}; fields left out stay as they are; 400 for a timezone that isn't one, instructions over 32 KiB, a session_budget that isn't a number of dollars above 0 or autopilot_suggest_hours outside 0 to 168
```

```ts
// The user's defaults for new sessions. `models` is what the agent offered in the user's most recent session
// on its own models (empty before the first one; a session on an endpoint's model doesn't count, since Claude Code lists its aliases there with the endpoint's model behind each), then the models of the user's endpoints (below); `agent_models` is each agent's own, from the user's latest session of that agent on its own models, keyed by agent. `model` null means the agent's default. `review` is new sessions' review policy.
// `timezone` is the user's, as an IANA name (e.g. "Europe/Amsterdam"), null until set; the UI sets the browser's
// for a user without one. The time line agents get after a gap is in it, and their agents run with it as `TZ` from
// their next start (#253); without one, both are UTC.
// `sub_session_model` is what sub-sessions run on unless `spawn_session` names a model (#283): a model, "parent" for
// their parent's, or null (the default) for the agent's cheaper model where it has one, Sonnet for Claude Code, and their
// parent's otherwise.
// `instructions` are the user's own for all their sessions, like a user-level CLAUDE.md (#342), null until set, at most
// 32 KiB, trimmed. Work sessions and their sub-sessions get their owner's after the deployment's (the chart's
// `instructions`), from their agent's next start: in Claude Code's user-level CLAUDE.md, and in Codex's AGENTS.md ahead
// of the session prompt, followed by those of the tags the session carries (see "Tags"). Review sessions keep the
// reviewer's own.
type Settings = {
  model: string | null;
  sub_session_model: string | null;
  session_budget: number | null;  // the most a session on a LiteLLM operator model may spend, in dollars: its virtual key's maxBudget (#461); null for none
  models: { value: string; name: string }[];
  agent_models: { [agent: string]: { value: string; name: string }[] };
  review: "off" | "required";
  timezone: string | null;
  instructions: string | null;
  autopilot_suggest_hours: number;  // a run is suggested when an account's week resets within this many hours, 0 for never (see Autopilot)
};
```

**Debug bundles** ([#378](https://github.com/bo0tzz/sloppod/issues/378)) are for reporting a response the model provider stopped, e.g. with a safety classifier, to the provider.
A bundle is one JSON file the user downloads, reads, and sends on themselves; sloppod never sends it anywhere.
It covers the turn the user message `messageId` started (a turn runs from a message that isn't steered into a running turn to the next one; notices start turns too) and up to three turns before it.
The chat offers it on each of the agent's messages, for the turn that message is in; where the loaded history begins part way through a turn, the messages before the first user message loaded ask with `before` (or for the latest turn, when no user message is loaded).
Redaction covers object keys as well as strings.
Credentials never reach a session's pod (ADR 11); the placeholders that stand in for them, and anything shaped like an Anthropic or GitHub token, are redacted anyway.

```ts
type DebugBundle = {
  format: "sloppod-debug-bundle/1";
  generated_at: string;
  note: string;
  runtime: { version: string | null; build: string | null };
  session: { id: string; agent: string; agent_session_id: string | null; model: string | null; created_at: string };
  // The ACP adapter's `agentInfo` from `initialize` (e.g. {name: "@agentclientprotocol/claude-agent-acp", version}),
  // kept with the session since #378; null for an agent that last started before then.
  adapter: { name?: string; title?: string; version?: string } | null;
  // From the agent's transcript in the turns covered: Claude Code's versions and the models it called.
  agent_versions: string[];
  models: string[];
  turn: string; // the chosen turn's messageId
  turns: {
    message_id: string;
    started_at: string;
    ended_at: string | null; // when the next turn started
    // Each model call in the turn, from the `requestId` Claude Code keeps on the assistant lines of its transcript
    // (ADR 1), matched to the turn by time; `stop_reason` is how the response ended (e.g. "refusal").
    model_calls: { request_id: string; timestamp: string; model: string | null; message_id: string | null;
                   stop_reason: string | null; file: string }[];
    events: { seq: number; at: string; update: SessionUpdate }[]; // the turn as the chat shows it
  }[];
  // The agent's own transcript (Claude Code's `<agent_session_id>.jsonl`), every line up to the end of the turn.
  transcript: { file: string | null; lines: unknown[] };
  // What couldn't be included, and why. A Codex session has no transcript the runtime keeps (ADR 24): its history
  // is in SQLite on the session's volume, so its bundle has no request ids, agent version or transcript.
  unavailable: string[];
};
```

A session starts from its first message: the UI opens an empty chat, and sending the first message creates the session.
The runtime derives the session's repository from that message: an `owner/name` the user's GitHub App can access, a `host/owner/name` one of the user's bots can push to on a Forgejo, or a bare repository name that matches exactly one of them.
A link to a repository on one of those Forgejos (`https://<host>/<owner>/<name>/…`) names that one, never GitHub's of the same owner and name.
Without one, the session has no repository ([ADR 1](adr/0001-sessions-decoupled-from-directories.md)).
Messages sent before the agent is up are queued and shown immediately.

```ts
type NewSession = {
  prompt: string;        // the first message; recorded right away and sent once the agent is up. May be empty with images: the title is then the first image's link, or "Image"
  images?: {mimeType: string; data: string; uri?: string}[]; // images sent with it, as `session/prompt`'s image blocks (below), prepared by the UI the same way, a link sent as its image included: at most 10, PNG, JPEG, GIF or WebP, each up to 5 MB base64-encoded (400 otherwise). They're kept with the first message and follow its text in the first turn
  uploads?: string[];    // files uploaded for it with `POST /api/v1/uploads`, by id: at most 10 (400 otherwise, and for an id that isn't one of the user's files waiting for a new session). They become the session's, and follow its text and images in the first turn as `resource_link` blocks (below); with any, `prompt` may be empty, and the title is then the first file's name
  repo?: string | null;  // "owner/name"; derived from the prompt when absent; null for none (e.g. a suggested one the user cleared)
  title?: string;        // kept as given; without one, the agent names the session (`name_session`, below)
  agent?: string;        // the agent to run: "claude-code" (the default) or "codex"
  capabilities?: string[]; // what it starts with, from "github", "packages", "history", "subsessions", "web:read" and, with a ChatGPT login, "codex"; all but "subsessions" and "codex" when absent (ADR 2, 2026-12-14 and 2026-12-22). Model access (the agent's own: "codex" for Codex) and "docs" always come, memory with the user's memini, and "github" with a repository on GitHub. 400 for anything else
  model?: string;        // instead of the user's default model
  grants?: StartingGrant[]; // the starting set as grants, instead of repo and capabilities (400 if both): see below
  work_item?: string;    // one of the user's work items (ADR 30) the session is for; needs grants (400 without). 400 if it isn't theirs, 409 unless it's open. A `work` grant of its graph is added at "track" if grants has none, and the session is linked to it ("completes") as it's created, which makes it active, so it's claimed before the agent is up
  tags?: string[];       // tags it's given as it's created, by name, each made if the user has none by that name (see "Tags"), before its agent first starts, so their instructions reach it; at most 20, each a name a tag can have (400 otherwise). A preset's tags come this way (see "Presets")
};

// One grant of a starting set (ADR 2, ADR 29). "model" and "docs" always come, and "github" with a repository on GitHub.
type StartingGrant = {
  capability: string;    // one of the built-ins offered (github, packages, history, subsessions, web:read, codex with a ChatGPT login), "repo", "work", one of the user's own capabilities by name, or the name an offered server is granted as
  params?: { repo?: string; graph?: string; level?: "read" | "track" | "plan"; offered?: string }; // for "repo": which repository; for "work": which of the user's work graphs, by id, and the level ("track" if absent); for an offered server, its reference (see Offered servers)
  credential?: string;   // for "repo" only: one of the user's github-user or forgejo tokens that reaches it, to act with there; else the GitHub App, which must reach it, or on a Forgejo the first of the user's bots that can push there
};

// A suggested starting set (ADR 2, #232). Advisory: the UI shows it as a card the user edits, and sends what the
// card says with POST /api/v1/sessions, which checks it again. It only ever adds to the defaults: no model judges it.
type StartingSet = {
  repo: string | null;   // one the message names that the user's GitHub App reaches, or a bot of theirs on a Forgejo, as its forge spells it, or failing that the work item's (below), or none
  repo_from: "message" | "work_item" | null; // which of them named it
  credential?: string;   // for the work item's repository, the token its graph's autopilot settings grant it with (ADR 29, 2026-12-23); on a Forgejo, otherwise, the bot's; absent, it's through the App
  branches?: "named";    // that grant's branches, when it has them
  capabilities: string[]; // all those on by default (not "subsessions" or "codex")
  offered: string[];     // the built-ins the user can choose from
  repos_error?: string;  // listing the GitHub App's repositories failed (it's left out otherwise); `repo` can still be one a token reaches (above). With no `repo` and the repositories left as suggested, the UI says so and a first send stops once
};

type Session = {
  id: string;            // UUID; also the ACP sessionId
  title: string;
  repo: string | null;   // from the session's repo grant, if any
  branch: string | null; // the session branch, e.g. "sloppod/3f2a…"; null where the session names its own branches
  grants: Grant[];
  phase: Phase;
  agent: string;         // "claude-code" or "codex"
  model?: string;        // the model it runs on, when one was chosen rather than the agent's default
  kind: "work" | "review" | "utility"; // "review": a session reviewing a proposal (ADR 24); "utility": an owner's session for the runtime's judgements (ADR 26); `GET /sessions` leaves both out
  review: "off" | "required"; // whether its pull requests are reviewed by another model first; from the user's settings
  created_at: string;    // RFC 3339
  updated_at: string;
  active_at: string;   // when something last happened (an event was recorded; a message counts when it starts and when it ends, not at each chunk, #64); `GET /sessions` is ordered by it, newest first
  deleted_at?: string;   // when it was deleted; `GET /sessions` leaves deleted sessions out
  agent_status?: string; // what the pod is doing while the agent starts, e.g. "cloning https://github.com/…"
  agent_error?: string;  // why the agent last failed to start or exited; it's started again meanwhile. Both clear once it's ready
  tools_problem?: string; // why the repository's tools weren't all installed as its pod last started (ADR 12), e.g. a tool the tool store refused; unlike the two above it stays once the agent is ready, and clears once a start reports no problem: one that installs them, or one whose repository has no mise configuration. The agent is told, without the text, when it appears or changes, and when it clears
  parent_id?: string;    // the session that spawned it, for a sub-session (ADR 27)
  read_seq?: number;      // the seq of the last event the user has read in this session, if they have (see "Read position" below)
  reply_seq?: number;     // the seq of its agent's last message (tool calls, notices and the user's own messages aside), if it has one since this was kept; its first chunk while it streams in, its last once it ends; past `read_seq`, or with no `read_seq`, the user hasn't read its reply (see "Read position" below)
  pending_model?: string; // a model the user picked that needs the agent started again (to or from an endpoint's, #461): the session moves onto it before its next message is sent (see "Endpoint models" below)
  limited_until?: string; // the session hit the account's usage limit and carries on by itself then (see "When a turn fails on the account's usage limit" below)
  commands: number | null; // how many of the agent's commands are running, foreground or background, as its supervisor last said (`null` until it says, e.g. no pod); an `idle` session with some running is waiting on them, not done (#413). Kept live, and stored with the session at most once a second as it's pushed, as `doing` is: a read or push can lag the supervisor's report by up to a second, and a dropped link makes it `null` again, stored and pushed within that second
  command_lines?: string[]; // those commands' command lines, each cut to 300 characters, when the supervisor sends them
  waiting: { proposals: number; questions: number; permissions: number; highlights: number; secrets: number }; // what waits on the user: proposals awaiting a decision, open questions (`ask_user`'s too), the agent's permission requests, highlights neither marked seen nor retracted (#439) and not snoozed until later (#467), and secret requests neither sealed, declined nor withdrawn (ADR 36), so a list of sessions can say which need them (#368). Counted when the session is sent (proposals, highlights and secret requests from the database; questions and permission requests kept live and stored with the session at most once a second, as `doing` is) and pushed as `_sloppod/session` whenever it changes
  unschedulable?: string; // why the cluster can't place the session's pod, once it has been unschedulable for 20 s (#454): "waiting for room (insufficient memory)" when it's short of resources, otherwise the scheduler's own message (a taint, a volume that can't attach, a quota). Absent while a pod is merely being placed. Kept live and pushed as `_sloppod/session` when it changes
  disk?: { used: number; size: number; seen_at: string }; // its workspace volume's use and size in bytes, as its supervisor last said (every 5 minutes), and when; kept while it's parked (#455)
  context?: { used: number; size: number }; // how many tokens of its context are used, of how many, from the `used` and `size` of the latest `usage_update` its agent sent (not one replayed; one kept late, after a newer one, changes nothing); kept while it's parked, and pushed as `_sloppod/session` when it changes (#508). The web UI shows it in the session header, and from 200k on in the session list and as a hint in the composer to start a fresh session for the next task (docs/practice.md, "Short sessions")
  volume_kept: boolean; // whether the user keeps the volume of a stopped session, otherwise removed a week after it stopped
  history_unverified: boolean; // a session from before migration 0048 whose history is closed to other sessions until the owner verifies it with `POST /sessions/{id}/history/verify` (#506); the web UI offers it among the actions in the session's sidebar
  pinned: boolean;        // whether the user pinned it (ADR 25): pinned sessions still park when idle, but are never archived by themselves; the web UI lists them first
  unpushed_work?: { path: string; head?: string; uncommitted: boolean; unpushed: number; branches?: string[]; stashes?: number }[]; // its checkouts with work only in its workspace, as its supervisor last said (ADR 25): `path` relative to the workspace, changes not `uncommitted`, `unpushed` commits of its HEAD on no remote, and, with a repository's main worktree only, `branches` not checked out in any worktree that have commits on no remote and its `stashes` (each absent when there's none); empty when there's none, absent when its supervisor hasn't said or its last report couldn't read every checkout and found none (see "Unpushed work" below)
  archived_at?: string;   // when it was archived (ADR 25), while it is: parked with its pod, volume, keys and policy gone. A UI shows it read-only; waking it, or a message, resumes it and clears this; news doesn't wake it, but waits for then
  archiving: boolean;     // the owner asked for it to be archived (`POST /sessions/{id}/archive`), which happens once its pod is gone; news doesn't wake it meanwhile, but waits, as for an archived one
  settled_at?: string;    // when it settled, while it's parked for that: every pull request it opened merged or closed, or it declared itself done (`finished`), and it went quiet (#509, see "News wakes a parked session" below). Any change of phase, waking included, clears it; the web UI lists such sessions under Done, unless something in one waits on the user or it has a reply they haven't read
  finished?: { at: string; summary: string }; // while its agent's declaration that it's done stands (`finish_session`, below): when, and the summary it gave, which the web UI shows under Done once it has settled; until then it marks the session Finished (in place of Idle or Parked) and lists an idle one under Finished, apart from other idle sessions. Anything that reaches the agent after it, or waking the session, clears it, and declaring it pushes the session to UIs (`_sloppod/session`)
  tags: { id: string; name: string }[]; // its tags (ADR 31), in the order they were added (see "Tags" below)
  doing?: { kind: "tool" | "message"; text: string; at: string }; // what its agent did last, so a list of sessions can say what each is doing without loading it: the title of its latest tool call (followed as later updates of that call retitle it), or the first 200 characters of its latest message, which ends where the transcript separates messages: at a thought, a message from the user, or a chunk with another `messageId`; `at` is when it last changed. Kept live by the runtime replica that holds the session, which stores it with the session (as it does `commands`, `command_lines`, `queued` and the questions and permission requests in `waiting`) at most once a second, as it pushes it, so any replica serves it without that one (ADR 38): it can lag what the agent did by up to a second. Absent once the replica that stored it is gone (a runtime restart), or once the runtime has dropped the session's live state (no agent linked, no UI following it and nothing queued for it for a few minutes), until the agent does something. A push of the session that would say less than what changed waits until the change is stored. Changes are pushed as `_sloppod/session`, gathered for a second, so a stream of chunks is a push a second at most. The web UI shows it, with `waiting`, `queued` and `work_item`, on the home page's card for each session waiting on the user or working (the dashboard, below), its sub-sessions folded under it
  queued: number;        // how many messages wait behind the running turn (`_sloppod/queue`'s), pushed as `_sloppod/session` when it changes
  heard_at?: string;     // when its agent was last heard from: a `session/update`, or its commands running by its supervisor's count (as it reports them start and end), or the turn last started or carried on after a question or permission request (phase `working`), if later. Kept live and stored like `doing`, but moved on only once what was last given is 30 s old, so a stream of updates doesn't push it each second. Absent when `doing` would be. A UI tells a running turn that has gone quiet by it: the web UI says "No word from the agent for N minutes" in the composer and under What's happening while the phase is `working`, it's five minutes or more ago and none of the agent's `commands` run (a long command is the agent waiting on it), offering Restart the agent (`POST /sessions/{id}/restart`, above) beside the composer's Stop. A healthy agent streams its model calls as it goes (thoughts and messages are updates), so five quiet minutes is past what one takes; a tool call that runs no command, such as a sub-agent's, can be quiet that long, which the UI shows with the last tool call's title
  work_item?: { id: string; title: string parts?: { done: number; total: number } }; // the work item it's for (ADR 30): one of the owner's, open or active, that an open session link of it completes (the earliest linked, if several), with how many of its parts are done of how many, dropped ones aside (absent when it has none). Read when the session is sent, so a link made or ended shows with its next push
  status?: { text: string; at: string }; // what its agent says it's working on and where that stands (`set_status`, below; ADR 35), and when it set it. Stored on the session, so it survives a restart and parking; cleared when the session settles, declares itself done (`finished`'s summary takes its place) or is archived. Pushed as `_sloppod/session` when it changes. The web UI shows it with its age on each session's card and in the sidebar
  plan?: { done: number; total: number; current?: string }; // how far along its agent's latest plan is (ACP `plan` updates, e.g. Claude Code's todo list; ADR 35): entries completed, of how many, and the first one in progress (up to 200 characters). Stored on the session, so a parked one keeps it; a plan with no entries clears it. Pushed as `_sloppod/session` when it changes. The web UI shows it as a bar on the home page's card, with `work_item`'s parts next to the item
  waits: number; // how many waits its agent has open (`wait_for`, see "Waits" below); `GET /sessions/{id}/waits` lists them. Pushed as `_sloppod/session` when it changes
  condition_wakes: number; // how many times one of its waits fired and asked it to act, to see whether waits loop (#72)
};

// What the session may do (ADR 2). Capabilities so far: "model", "github" (read: public data, plus the "repo"
// grants), "packages" (package registries), "web:read" (any public host, `GET` and `HEAD` only, below), "codex" (Codex through
// the owner's ChatGPT login), "repo"
// {repo, access: "rw", branch, credential?, as?, account?} (`account`, on a Forgejo: "bot" or "personal", whose account `credential` is) (or `branches: "named"` and no `branch`, where the session names its own branches: a starting grant `{capability: "repo", params: {repo, branches: "named"}}`), "model" and "codex" {credentials: string[]} (below), "memory" {namespace, access: "rw"}, "docs" (library documentation through Context7's MCP server, which the runtime serves at `/servers/docs` and agents get as `docs` tools; granted by default). `description` says what the grant allows in plain
// terms, in the same words the agent's `list_grants` tool uses.
type Grant = {
  capability: string;
  params: Record<string, unknown>;
  description?: string;
  id?: string;           // for changing or revoking it
  created_at?: string;   // when it was granted
  expires_at?: string;   // when it runs out, if it does
  idle_for?: number;     // seconds: for a grant that runs out once idle ("web:read"), each use moves expires_at this long after it; absent once expires_at is set by hand
};

// Something the agent asked the user to see with `highlight` (below); open until the user marks it seen.
type Highlight = {
  id: string;
  session_id: string;
  text: string;          // Markdown; the UI shows raw HTML in it as text and links, not loads, images that aren't inline (`data:`, `blob:`)
  created_at: string;
  seen_at?: string;      // when the user marked it seen; absent while open
  snoozed_until?: string; // until when the user put it off (#467); absent when it isn't snoozed, cleared when the runtime brings it back
  retracted_at?: string; // when the agent took it back (it was wrong, or no longer applies); no longer open, kept in the chat with the reason
  retraction_reason?: string;
};

// A secret the agent asked for with `request_secret` (ADR 36). It holds no secret: the template and fields are the
// agent's own text, the keys are public.
type SecretRequest = {
  id: string;
  session_id: string;
  sealer: string;        // e.g. "sops"; the UI seals with the browser module registered under this name
  repo: string;
  path: string;          // where the sealed file goes, relative to the repository's root
  format: string;        // "yaml" or "json"
  template: string;      // the file, with `{{secret:NAME}}` as the whole of each secret value
  fields: { name: string; label: string; description?: string; multiline: boolean; encoding: "plain" | "base64" }[];
  keys: {
    keys: string[];      // what it seals to, e.g. age recipients
    source: { description: string; url?: string; commit?: string }; // where they came from: never the session's checkout
    settings: unknown;   // the sealer's own, for its browser module (sops: the matched creation rule)
  };
  state: "open" | "sealed" | "declined" | "withdrawn";
  reason?: string;       // why the user declined it, or the agent took it back
  created_at: string;
  closed_at?: string;
  delivered_at?: string; // when the session's pod wrote the sealed file into its checkout
  delivery_error?: string; // why it couldn't
};

type Phase =
  | "starting"           // pod being created or agent not connected yet
  | "idle"               // agent connected, no turn running
  | "working"            // a turn is running
  | "waiting"            // a turn is blocked on a permission request or a question
  | "disconnected"       // pod went away; the runtime is bringing it back
  | "parked"             // no pod (ADR 5); messages queue, and sending one wakes it; so does news it has to act on (#539)
  | "stopped";
```

`POST /api/v1/sessions` derives the repository and grants before it returns.
The owner changes a session's grants while it runs ([ADR 2](adr/0002-capabilities.md)): grant a capability it lacks, change when one runs out, narrow it, or revoke it.
A grant that has run out or been revoked stops counting at once, wherever the session's grants are read (the authorizer reads them on every request); egress that depends on grants (direct access to package hosts with `packages`, and to a `host` grant's host) is applied again, and the agent is told what changed.
A minute's sweep removes grants that have run out and tells their agents.
`web:read` ([ADR 11](adr/0011-enforcement-at-the-pod-boundary.md), 2026-12-14) lets a session read any public host: `GET` and `HEAD` without a body, no upgrade, to a public address, with the agent's own headers (`Authorization` included) and no credential of sloppod's, over HTTPS through the pod's proxy and over plain HTTP.
It's on in the starting set unless left out (ADR 2, 2026-12-22), so an autopilot run's sessions have it too, and can be granted from the grants list or asked for with `request_grant`.
With it, plain HTTP to a direct host (`packages`) goes through its rule too, so only `GET` and `HEAD` reach one on port 80.
Given without an expiry, it runs out a day after it was last used: it starts with `expires_at` a day on and `idle_for` 86400, and a request it lets through moves `expires_at` a day on again, at most every five minutes.
An expiry set or cleared by hand (`PATCH`) is fixed, and doesn't move.

**Kubernetes access** (`kube`, ADR 2's 2026-12-10 note; `docs/deploy.md` says how a deployment offers it) is off in the starting set, granted from the grants list or approved from a session's `request_grant`.
The grants list offers it where `GET /api/v1/kube` gives a `KubeOffer`, and previews a grant with `POST /api/v1/kube/check` before the owner makes it:

```ts
type KubeOffer = {
  levels: { name: string; cluster_role: string; writes?: boolean; unavailable?: string }[]; // in order; `unavailable` says why one can't be granted now (its ClusterRole isn't there or hasn't been read), `writes` whether one that can writes
  namespaces: string[];   // those a grant may name now: listed in `kube.namespaces`, or matched by `kube.namespaceSelector`
  cluster: boolean;       // whether `cluster: true` is offered
  max_write_hours: number; // the latest a grant that writes may run out, in hours from now (`kube.maxWriteHours`)
};
type KubeCheck = {
  description: string;    // what it would reach, in the grants list's words, without its warnings
  writes: boolean;        // so it must run out within max_write_hours; without an expires_at it runs out at that
  sensitive: boolean;     // its scope crosses a namespace sloppod, its MCP servers or LiteLLM run in
  warnings: string[];     // what it would get around sloppod there, each naming its namespace
  checked: string;        // what it was checked as (its level's rules and its scope, hashed): given as `params.checked` with the grant, `POST /grants` refuses it (409) if that changed since
};
```

The grants list shows the warnings, or for a sensitive grant without any that it reaches into such a namespace, before the owner grants it, and grants it with `checked`, checking it again when that's refused.
For one that writes it offers only expiries within `max_write_hours`, there and in the grant's menu; granting it with the longest gives no `expires_at`, so the runtime sets it by its own clock, while the grant's menu sends the time it picks.

**A namespace of its own** (`namespace`, [ADR 13](adr/0013-container-workloads.md)'s 2026-12-22 note; `docs/deploy.md` says how a deployment offers it) is off in the starting set, granted from the grants list or approved from a session's `request_grant`.
The grants list offers it where `GET /api/v1/namespace` gives a `NamespaceOffer`:

```ts
type NamespaceQuota = { cpu: string; memory: string; storage: string; pods: string }; // Kubernetes quantities; `pods` a count
type NamespaceOffer = {
  default: NamespaceQuota; // what a grant gets for each part it doesn't name; within it, a standing approval may cover a request
  max: NamespaceQuota;     // the most a grant may ask for of each
};
```

The grant's params, as stored, are `{namespace, quota, level, cluster_role, namespaces, own}`: the namespace is `sloppod-s-<session id>`, and `quota` is the whole quota, the parts left out filled from the quota held, or else the default.
Granting it to a session that holds one changes that grant's quota in place (the same grant `id`), and so does approving the session's request for another quota (the request's payload then has `held_quota`, the quota it replaces).
The namespace lives as long as the grant: parking keeps it, deleting the session keeps it until the purge, archiving deletes it (resuming makes a new, empty one), and revoking the grant or its running out deletes it.


Memory can't be granted mid-session, since its key is minted when the pod is placed.
An agent gets its MCP servers when its session starts, so when a grant change gives the session other ones (`docs`, or a capability the user defined, granted, revoked or run out), the runtime restarts the agent in its pod once the session is quiet: no turn, nothing queued, no open request, no task of the agent's in the background (a Workflow, a background Agent) running until its end is heard or it is an hour old, and none of its commands running by a report from after its last turn ended, so a busy one shortly after its turn ends.
It loads the session again and carries on with the conversation; what arrives meanwhile, the change's notice included, waits for it (#323).
When the restart brings it servers it didn't have, it's told which and gets a turn to use them, since a session asks for a server to use it now; a restart that only takes servers away starts none.
A new server that doesn't answer within the two minutes the agent waits stays due, kept with the session through a reconnect or a runtime restart: the turn comes with the restart once it answers.
An agent whose supervisor started it without servers or memory that didn't answer within two minutes is restarted the same way once they do.
A session gains more repositories later through `POST /api/v1/sessions/{id}/repos`.
Given a `credential`, the session acts on that repository with that token, such as the user's own GitHub token, instead of the GitHub App ([ADR 29](adr/0029-grants-name-their-credential.md)): the token has to reach it (one of the repositories it listed when it was last read from GitHub, or any when it listed more than a thousand; one it doesn't list is read again first, unless it was read within the last minute, see Credentials below), and the grant gains `credential` (its id) and `as` (whose it is).
A repository on a Forgejo (`host/owner/name`, [ADR 40](adr/0040-forges.md)) always has one, of a token added for that host, and the grant gains `account` too: `bot` or `personal`, as the user said when adding the token.
Given none, it's the first of the user's bots' tokens that can push there; a personal one is never picked for them.
The authorizer then attaches the token for git reads and pushes there and for API reads of `/repos/<that repository>/…`; the App's tokens never cover it, a token that's gone is refused rather than replaced by the App, and every request made with it is logged with the session and credential.
Pushes are still limited to the session's branches and the branches granted it (`branch`, below).
Only the user does this.
A sub-session inherits a bot's whole, as it does the App's.
It inherits a person's (a `github-user` token, or a personal Forgejo one) only to read the repository and push its own branches (and a branch granted to the parent, if the parent passes `branch` on): its grant keeps `credential` and `as` and gains `operations: ["read", "push"]` (a grant without `operations` covers everything), so its outward proposals there are refused, it gets no token on GraphQL there (see the narrow-token rule in ADR 29), and its report still goes through, for the parent to propose from; a reviewer of it reads the repository with the token, limited to `read`.
Repositories also come when the agent requests one and the user approves (`sloppod.repo.grant` proposals), and other capabilities when it asks with `request_grant` (`sloppod.grant.request` proposals, approved through the same checks as the user's grant).
`repo` is the repository the session was started for, which is checked out as its working directory, or else the first one it was given; `branch` is its session branch, the same in every repository.
Without a title given, the agent names the session: once it knows what the session is about, it calls `name_session` (below), and until then the title is what its adapter names it (Claude Code's automatic title), or else the first line of the first message.
A title given, by the user or by a parent to its sub-session, is kept, and its agent isn't offered `name_session`.
It returns `409` when the user has no credential for the agent's model (a Claude account for Claude Code, a ChatGPT login for Codex), and `400` with `{error}` when a given `repo` isn't accessible or `agent` isn't one the runtime has.

**Previews** ([ADR 34](adr/0034-reaching-what-a-session-serves.md)): with a preview domain set (`previews.domain`, `SLOPPOD_PREVIEW_DOMAIN`), the runtime serves what a session serves on a port at `https://<first 12 hex digits of the session id>-<port>.<domain>/`, on its own `previews` port (8082), never beside the API, and the files the session showed on its files host, `https://<first 12 hex digits>-files.<domain>/` (see Shown files).
The UI mints a token for a port or the files host (`POST /api/v1/sessions/{id}/previews`) and opens the `url` it gets, in the pane or a new tab.
`/_sloppod/auth` on the preview host uses the token up and sets `__Host-sloppod-preview` (HttpOnly, Secure, SameSite=Lax, host-only, 12 hours from the token, no sliding), then answers `303` to the landing path.
Every request there needs that login, for that host, for a session its owner still owns; a request from another origin (by `Sec-Fetch-Site`, and for a write by `Origin`) is refused unless it's a navigation that reads (`GET`, `HEAD`), so a form another origin posts here is refused, and so is a WebSocket handshake from another origin (by its `Origin`, whatever `Sec-Fetch-*` says).
Otherwise it gets a page saying to open the preview from sloppod.
The request goes to `localhost:<port>` in the session's pod (`Host: localhost:<port>`, `X-Forwarded-Host`, `X-Forwarded-Proto: https`), WebSocket upgrades included (a WebSocket closes when the login that opened it expires or is ended, checked every 30 seconds), without the login cookie, and the answer comes back without any `Set-Cookie` for it or `Clear-Site-Data` (which would reach the UI's cookies), with `Cache-Control: no-store` (a cached copy would skip the login), without anything that has the browser send reports (`Reporting-Endpoints`, `Report-To`, `NEL`, a report-only policy, and the `report-uri` and `report-to` directives of its own policy: reports go past `connect-src`), and with the preview `Content-Security-Policy` (`frame-ancestors` the UI origin that minted the token).
A request with `Service-Worker: script` gets `403`.
Paths under `/_sloppod/` are the runtime's.
A parked or stopped session's port answers with a page whose Wake button posts to `/_sloppod/wake`, which takes only the user's press of it (same origin, a user-activated navigation: `Sec-Fetch-Mode: navigate`, `Sec-Fetch-User: ?1`, which a script can't forge) and wakes it as `POST /sessions/{id}/wake` does, but never one that is archived or being archived, by the session as it is when it wakes, and only while the login still holds once the form is in; a starting session's, or one whose pod isn't connected, gets a page that reloads by itself; a port nothing listens on gets a page saying so.
Preview traffic counts as the session's activity (`active_at`, at most once a minute).
Deleting or archiving a session ends its logins.
With previews on, the UI's `Content-Security-Policy` has `frame-src 'self' https://*.<domain>`.

**Endpoint models** ([#461](https://github.com/bo0tzz/sloppod/issues/461)): an `endpoint` credential is an Anthropic-compatible endpoint the user runs or uses, such as a LiteLLM proxy, with the models it serves.
Each of its models is named `endpoint:<credential id>:<model>` wherever a model is chosen: settings' `models` lists them as `{value: <that id>, name: "<model> (<endpoint name>)"}`, so they're offered as the default model, as the model sub-sessions run on, and in a session's model selector; `POST /api/v1/sessions` and `spawn_session` take one by its id or, when only one of the user's endpoints serves it, by its bare name.
Only Claude Code runs on them (`400`, or a refusal, for Codex).
A session on one holds an `endpoint` grant naming that credential (`{credentials: [id]}`), which follows its model: it comes with the model, goes when the session moves off it, and is never granted on its own.
A sub-session gets the one its own model needs, whether or not its parent holds it ([ADR 27](adr/0027-sub-sessions.md)).
Such a session needs no Claude account.
Its agent is pointed at the runtime's `/inference` route (below) with a placeholder token, and told the model's context window when its provider knows it (a LiteLLM operator model's `spec.info.maxInputTokens`, or the credential's `context_windows`), as `CLAUDE_CODE_MAX_CONTEXT_TOKENS`, which its auto-compaction follows; otherwise Claude Code assumes its default window and says so, and the runtime sends its requests on to the endpoint with the endpoint's key, so the endpoint can be a cluster Service and the pod never holds the key.
Moving a session to or from an endpoint's model (`session/set_config_option` with `configId: "model"`) is a change of provider ([ADR 20](adr/0020-switchable-inference-accounts.md)): so that picking one doesn't restart the agent under the user, the runtime checks the pick and records it as the session's `pending_model`, and responds `{}`; picking the current model again takes it back, and so does a change between the agent's own models, which the agent makes at once as usual.
When the next `session/prompt` arrives, before it's sent, the runtime records the model and grant together and starts the agent again on a new pod, resuming its conversation, under the session's transition lock; the message waits for the new agent and then runs on the new model.
A parked session just records them and starts on them when the message wakes it.
A session that isn't quiet then (a turn running, something queued, an open request, a command running, a background task of the agent's running until its end is heard or it is an hour old) keeps the pick for the next message that finds it quiet.
If the move fails (provisioning a key, replacing the pod), every part of it is put back, the pick is dropped, the session stays on its old model and the message fails with why, unsent.
Moving off an endpoint onto the agent's own provider needs its account (a Claude account) and grant, or the pick is refused.
In the model selector, a session on an endpoint's model offers Claude's models (settings' `agent_models["claude-code"]`) and the endpoints', not the aliases its agent lists.
An endpoint grant's credential can't be changed through `PATCH /grants` (`400`): its endpoint changes with the model.
A user default naming an endpoint that's been deleted is ignored for new sessions, which start on the agent's default; a session whose endpoint was deleted is refused until it's moved onto another model.
Usage-limit handling (below) is Claude's and ChatGPT's: an endpoint's refusals (a budget spent, a rate limit) fail the turn with the endpoint's error, and Claude Code's quota reports aren't kept for it.
The runtime's judgements and reviewers keep their own models.

**LiteLLM operator models** (#461): where the deployment watches namespaces for the [LiteLLM operator](https://github.com/home-operations/litellm-operator)'s resources (`litellm.namespaces` in the chart, `SLOPPOD_LITELLM_NAMESPACES`: by default the runtime's own namespace, and an empty list turns it off; where the operator isn't installed, it says so once and looks again every 10 minutes), each `LiteLLMProxy` there is an endpoint too, offered to every user, with the `LiteLLMModel`s bound to it as the operator binds them: a model's `proxyRef` (and `proxyNamespace`), else the proxy's `modelSelector`, else every model in the proxy's namespace.
They're named `endpoint:litellm/<namespace>/<proxy>:<modelName>`, shown as `"<modelName> (LiteLLM <proxy>)"`, and chosen like an endpoint credential's.
A session on one holds an `endpoint` grant `{location: "litellm/<namespace>/<proxy>", model}`, and has a `LiteLLMVirtualKey` of its own in the runtime's namespace for that proxy, `sloppod-<session id>-<hash of the proxy's location>`: limited to its model, with `keyAlias` the same and `metadata` naming the session and its owner, its key in the Secret `<that name>-key` that the operator mints.
A session moving to another proxy gets a key of its own there, and its old one is deleted with its own proxy reference.
The runtime makes it when the session is placed (and updates it when the session moves to another of the proxy's models), reads the Secret when the session's first request comes (waiting up to 15 seconds for the operator), and attaches that key to the session's requests to the proxy's Service, `http://<proxy>.<namespace>.svc.<cluster domain>:<port>` (the proxy's `service.port`, 4000 by default); the pod never sees it.
The virtual key is deleted when the session stops or is purged, or moves off the proxy, and the operator deletes the remote key and its Secret with it.
A purge whose key couldn't be deleted is tried again by the next purge sweep, and an hourly sweep deletes any virtual key no live session holds (made over 10 minutes ago), e.g. one whose release after a move failed.
A move between models that fails part way is put back whole, keys included.
A model whose proxy or binding goes away can't be chosen any more, and a session on it is refused until it's moved onto another model.

**Which account a session uses** ([ADR 29](adr/0029-grants-name-their-credential.md)): a `model` grant names the user's Claude accounts in `params.credentials` (their ids, in order), and a `codex` grant their ChatGPT logins.
When the grant is made (a new session's starting set, a sub-session's copy of its parent's, which keeps the parent's list, a grant from the grants list, a review session), it lists all of the user's accounts of the kind, the default first, and it keeps that list until the user changes it: making another account the default changes what new grants get, not what running sessions use.
The authorizer attaches the first account on the list that still exists.
A grant whose accounts were all deleted is refused, with a message saying so, until the user gives it another; one made before the user had any account of the kind uses their default.
The user reorders, trims or extends the list with `PATCH /api/v1/sessions/{id}/grants/{grant}` and `credentials` (at least one, each one of their own of the grant's kind, none twice; `400` otherwise): putting another account first switches the session to it from its next request ([ADR 20](adr/0020-switchable-inference-accounts.md)), and a session waiting for the old account's usage limit waits for the new one's instead, or carries on at once if it isn't limited.
The runtime's own judgements ([ADR 26](adr/0026-runtime-inference.md)) always use the user's default Claude account.

### Credentials

Accounts and keys the runtime uses on a user's behalf ([ADR 21](adr/0021-credentials-live-in-the-runtime.md)).
Secrets are write-only: the API never returns them.
The first credential of a kind becomes the default for it; deleting the default promotes the oldest remaining one.
The default is what new grants get first (above) and what the runtime's judgements use; a running session uses the accounts its grants name.
An invalid credential (unknown kind, a private key that doesn't parse, a URL without a host) gets `400` with `{error}`.

**A credential its provider refuses** is kept as refused (`rejected: {at, reason}`), so the owner hears of it rather than sessions failing turn by turn: a ChatGPT login whose refresh the token endpoint refuses (a `4xx` other than `429`), or whose limits ChatGPT won't read (`401`, `403`); a GitHub or Forgejo token its forge refuses when its reach is read again (a Forgejo one's also when a repository the user named for it can't be seen with it any more); and the account a session's turn used when the turn fails with the provider refusing it (`401`, `authentication_error`, an expired or revoked token; not sloppod's own refusals, which say `sloppod:`, nor an endpoint's model's errors).
`at` is the first refusal since it last worked, and `reason` what the provider said then (up to 500 characters).
It's cleared once it works again: a ChatGPT login whose limits are read, a Claude account whose limits a session's agent reports, a GitHub or Forgejo token read again, or a new secret given to it.
Each change is kept once in the database, so it's told once across replicas: as the `sloppod.credential.rejected` or `.accepted` event (docs/deploy.md), and a `warn` in the runtime's log.
The dashboard lists the owner's refused credentials under Needs you (`rejected`, below), and Settings marks each, with a link from one to the other.
The dashboard's link (`/settings?replace={id}#credential-{id}`) opens the credential's form for a new secret in Settings, and every credential there has a "Replace" action for one.
A session that starts with a refused account on its grant says so in a warning notice (`An account was refused`), and `list_grants` says so for its accounts.
The runtime's own checks (a ChatGPT refresh or usage read, a GitHub or Forgejo token's reach read) count only for the exact secret they sent: a credential given a new secret or refreshed since isn't marked or cleared by them.
What a session's agent reports (a failed turn, a Claude usage report) is about the account attached to the session's requests as it came, with the secret it has then, since the runtime doesn't keep which secret each request carried; so one that comes within 5 minutes after the account was given a new secret (`config.replaced_at`) counts for neither, even when it was the new secret's, and the account's standing waits for the next report or check.
The hourly read of GitHub and Forgejo tokens keeps the standing it found in the same transaction as the reach, under its job's lease.
Any credential but an `oauth` sign-in is signed in to again by giving it a new secret in place (`PUT /credentials/{id}/secret`), so the grants naming it, its default and what's known of its limits stay with it.
The new secret is checked as one added would be, with the credential's config (what's derived from the secret read again); a ChatGPT login's waits for a refresh going on with the old one.
A GitHub token's reach is read again with the new token, which must be the same GitHub user's (`400` otherwise): the grants naming it chose to act as that user (ADR 29).
The user is told by GitHub's number for them (`config.user_id`), which a rename keeps; a token added before that was kept is told by its login.
A Forgejo token's is the same on its host: the new token must be of the same account there, and its `account` stays.
One made for specific repositories is made for others by making a new token, so `repositories` with it names those it's for, in place of the ones named before.
A reach read with the old token that ends after the replacement isn't kept, each replica builds its client for a GitHub App or token again from the new secret, and a GraphQL read allowed on a token's reach carries the token that reach was read for, not one given since.
A ChatGPT login is refreshed with ChatGPT's token endpoint before it's kept, so one already spent or revoked gets `400` (one ChatGPT can't be asked about is kept, for the next refresh to check), as does one whose refresh ChatGPT took but answered unreadably, leaving the credential as it was; one for another ChatGPT account than the credential's gets `409` unless the body says `other_account: true`, since what's known of its limits is the old account's.
An `oauth` sign-in gets `400`: it's renewed by signing in to its server again.

**Own capabilities** ([ADR 2](adr/0002-capabilities.md)): the user defines capabilities sloppod passes through without knowing what they are.
So far that's an MCP server, e.g. their VictoriaLogs or VictoriaMetrics one.
A definition is theirs alone, and is granted like a built-in, by its name, through `POST /api/v1/sessions/{id}/grants`; it's in no starting set.
Its grant's description is the definition's.
Like `docs`, a server granted while the agent runs reaches it once the session is quiet, when the agent is restarted in its pod for it (above); the agent is told so.
The runtime serves it to the sessions granted it on the sessions port (`/servers/<name>`, below), so a credential for it never enters the pod.

```
GET    /api/v1/capabilities       -> Definition[]
POST   /api/v1/capabilities       -> Definition (201)  body: {name, description, mcp_url, credential_id?}; 400 for an invalid one (or one whose host is the runtime itself, loopback, unspecified or link-local), 409 for a name taken
PATCH  /api/v1/capabilities/{id}  -> Definition   body: {description?, mcp_url?, credential_id?}; what's absent stays, a null credential_id takes it off; 400 as for POST, 404 for one not theirs, 409 for a sourced one's mcp_url
DELETE /api/v1/capabilities/{id}  -> 204   grants of it stay, and stop working
GET    /api/v1/capabilities/{id}/oauth  -> OAuthDiscovery   discovers now how the user would sign in to its server (below); 404 for one not theirs; 409 without a public URL
POST   /api/v1/capabilities/{id}/oauth  -> {authorize_url}  body: {scopes?: string[], client?: {client_id, client_secret?, issuer}}; starts a sign-in, and the UI sends the browser to authorize_url; 400 when discovery fails, no client works, or a given client's `issuer` isn't the one discovery finds now (saying why); 409 without a public URL
GET    /api/v1/capabilities/offered  -> OfferedServer[]
POST   /api/v1/capabilities/offered  -> Definition (201)  body: {reference, name, description, credential_id?}; 400 for an invalid name or description, or a credential that doesn't fit; 404 for a server no source offers now; 409 for a name taken
```

```ts
type Definition = {
  id: string;
  name: string;           // 1 to 32 lowercase letters, digits and dashes, starting with a letter; not a built-in's name, "sloppod" or "memini"
  description: string;    // what it's for; the agent's list_grants and the grants list show it
  mcp_url: string;        // the server's http(s) URL, without credentials in it; a sourced one's is where its object is now (or was last, when it has none)
  credential_id?: string; // a "token" credential, or its own "oauth" sign-in (below), attached to every request
  created_at: string;
  source?: {reference: string; kind: string; object: string}; // added from a source: the object it follows
  available?: boolean;    // a sourced one's: whether its object is available now
};

type OfferedServer = {
  reference: string;      // how its source names it, e.g. "toolhive/MCPServer/tools/fetch"
  name: string;           // the object's name, a suggestion for the definition's
  kind: string;           // the source's kind of object, e.g. "MCPServer", "MCPServerEntry"
  object: string;         // "namespace/name"
  url: string;            // where it's reached now; "" while it has no address
  available: boolean;     // Ready (an MCPServerEntry: Valid)
  headers: string[];      // headers it takes from Secrets the runtime doesn't read
};
```

**Offered servers** (ADR 2, 2026-12-05, [#405](https://github.com/bo0tzz/sloppod/issues/405)): definition sources offer MCP servers to every user, so far the ToolHive operator's (see `docs/deploy.md`); offering grants nothing.
`GET /api/v1/capabilities/offered` lists what they offer now, and `POST` adds one as the caller's own definition, with a name and description of their choosing.
A server with `headers` takes them from Secrets the runtime doesn't read, so adding it takes a `token` credential whose `config.header` is one of them, holding the same value.
A definition added this way records its object (`source`) and follows it: the proxy below sends each request to where the source says the object is then, and while it isn't available, or is gone from its source, a session's request gets `503` saying so (and the definition lists with `available: false`).
Its URL isn't the owner's, so it can't be edited; its description and credential can.
A server can also be granted straight from the offer, to a running session (`POST /api/v1/sessions/{id}/grants`) or in a starting set, with `params: {offered: <reference>}`: it's granted as the owner's definition following it, the one they have or else one added then under the grant's `capability`, described as `The <name> MCP server (<kind> <object>)`.
Each listed server's `grant_as` is that name: its own as a definition's, absent when that's a name sloppod keeps (a built-in's, `sloppod`, `memini`), so such a server is only added in Settings, under another.
Only a server with no `headers` is added this way (`400` otherwise: add it with its credential first); `404` when no source offers it, `409` for a name taken.
It's added only once the whole request is found good, so a refused request adds nothing; once added it stays, like one added in Settings (a session whose pod then fails to start is kept, stopped, with its grant of it).

A `token` credential is a secret such a server takes: sent as `Authorization: Bearer <token>`, or, with `config.header`, as that header's value.

**Signing in to a server that takes only OAuth** ([ADR 21](adr/0021-credentials-live-in-the-runtime.md), 2026-12-08; [#579](https://github.com/bo0tzz/sloppod/issues/579)): the runtime is the OAuth client, following MCP's authorization spec of 2026-07-28.
It needs the runtime's public URL (`publicUrl` in the chart, `docs/deploy.md`); without it, both routes answer `409`.
`GET /api/v1/capabilities/{id}/oauth` discovers how the user would sign in, now: it sends the server an unauthenticated `initialize` and reads the `resource_metadata` and `scope` of its `401` challenge, else the RFC 9728 well-known URIs (with the server's path, then at the root); the metadata's `resource` must equal the definition's URL in canonical form (scheme and host lowercased, default port and fragment dropped, the path as it is, a trailing slash included).
Then the authorization server's metadata: the first the metadata lists, or the one an earlier sign-in used if it's still listed; RFC 8414, then OpenID Connect Discovery, in the spec's order for an issuer with a path or without, its `issuer` identical to the one asked for.
It must list `S256`, and its endpoints must be `https`.
Every fetch goes through the same address checks as the proxy (below), follows no redirects, and takes at most 64 KiB and 10 seconds.
The client is, in order: one the user gives (`client`, with the `issuer` Settings showed, which it was registered with; one given for another issuer than discovery finds now is refused, so its secret goes to no other), or gave before for the same issuer; the client ID metadata document (`<publicUrl>/oauth/client`) when the authorization server says `client_id_metadata_document_supported`; one registered dynamically before with the same issuer, else a new registration (RFC 7591, as a public `web` client) when it has a `registration_endpoint`; else none, which `why` explains, with the redirect URI to register a client with by hand.
The scopes are the challenge's, else the resource metadata's `scopes_supported`, else none, plus `offline_access` when the authorization server offers it; a sign-in again to the same authorization server starts from the scopes it asked for last plus those a server asked for since (`insufficient_scope`, below).
The user can change them.
`POST` discovers again, registers a client if that's the one, and keeps the sign-in pending for 10 minutes under a hash of its `state` (32 random bytes), with its PKCE verifier (`S256`, sealed).
The authorization request carries `resource` (the metadata's, as it gave it) and the scopes.

```ts
type OAuthDiscovery = {
  resource?: string;     // the protected resource metadata's resource; absent when discovery stopped before it
  issuer?: string;       // the authorization server it would sign in at
  registration: "pre-registered" | "cimd" | "dcr" | "none"; // which client it would use; "none": give one (client in the POST)
  scopes: string[];      // what it would ask for
  redirect_uri: string;  // <publicUrl>/oauth/callback, to register a client by hand
  signed_in?: string;    // the definition's oauth credential, if it has one
  why?: string;          // for "none", or discovery that stopped: what went wrong
};
```

The authorization server sends the browser back to `GET /oauth/callback?code&state&iss` (below), which takes the pending sign-in (a `state` that's unknown, expired, used or another user's is refused before anything else is read), checks `iss` (RFC 9207: a present one must match, an absent one is refused when the server says it sends it), exchanges the code with the verifier and `resource`, and keeps the tokens as the definition's `oauth` credential: the one it has, replaced, so the definition and its grants don't change.
The definition then names it.
Keeping and naming it are one transaction that holds the definition's row, which deleting it holds too, so a definition deleted meanwhile leaves no sign-in behind.
The browser goes back to `/settings?oauth=<definition id>&result=signed-in`, or `&error=<why>`.
Deleting the definition deletes its sign-in, and deleting either revokes the refresh token where the authorization server says how (RFC 7009), best effort.

A `github-user` credential is the user's own GitHub identity, for acting as them where they grant it ([ADR 28](adr/0028-acting-as-the-owner.md), [ADR 29](adr/0029-grants-name-their-credential.md)): a session's repository grant can name one (`POST /api/v1/sessions/{id}/repos` with `credential`).
Only fine-grained tokens (`github_pat_…`) are taken: a classic one (`ghp_…`) reaches everything its user can, so it's refused.
When one is added, the runtime asks GitHub whose it is (`GET /user`), when it expires (the `github-authentication-token-expiration` header; `expires_at` is `null` for one that doesn't), and which repositories it reaches (`GET /user/repos`, the first thousand, with `more_repositories` when there are more) and which of those it can push to (`permissions.push`, kept as `writable`; `/user/repos` reports the user's role, so where a fine-grained token narrows further than that, it's an upper bound — a repository not in it can't be pushed to either way), and keeps that as its config.
A token GitHub refuses gets `400`.
It asks again, keeping the answer on the same credential with when it asked (`checked_at`), on `POST /credentials/{id}/refresh` (`400` if GitHub refuses the token now, which leaves it as it was; `404` for one that isn't one of the user's GitHub tokens), and when a repository is granted with a token that doesn't reach it as last read, unless that was within the last minute ([ADR 29](adr/0029-grants-name-their-credential.md)'s 2026-12-10 note).
Every GitHub and Forgejo token is also read again hourly, as one job across the replicas (`github_tokens`); a token its forge refuses then, or one that can't be read, is logged and left as it was.
GraphQL's narrow-token rule trusts a reach read within the last 90 minutes only, so GraphQL with a token whose reads keep failing reads as the App.
The web UI asks for a refresh when a token is picked to add a repository with, so its picker offers a repository given to the token on GitHub since.
Like the other secrets, the token stays in the runtime, sealed (ADR 21).

A `forgejo` credential is an access token of an account on a Forgejo ([ADR 40](adr/0040-forges.md)), which a session's grant of a repository there names.
It's added with `config: {url, account, login?, repositories?}`:

- `url` is the Forgejo's address, `https://git.example.com` (or `host`, the host alone).
  Only its host is kept, lowercase; plain HTTP, a username, a port, a path, an address in numbers and GitHub's hosts get `400`.
- `account` says whose account the token is of.
  A `bot`'s is treated like the GitHub App: it's what a repository there is granted with when no credential is named, by the user or by a session's `request_repository`, and sub-sessions inherit it whole.
  A `personal` one follows the rules of a `github-user` token: a session acts with it only where the user names it, or approves a `request_owner_identity`.
- `repositories`, a list or one string of names separated by commas or spaces, each `owner/name` or `host/owner/name`, and `login`, the account's username, are for a token made for specific repositories.
  Forgejo doesn't let such a token say whose it is or what it reaches, so the user says both, and each repository is checked with the token (`400` naming one it can't see).
  For any other token they're left out, and both are read from the Forgejo.

The config kept is `{host, account, login, user_id, version, repositories, writable, more_repositories, listed, checked_at}`: `repositories` and `writable`, those it can push to, are whole names, and `listed` says the user named them.
`writable` is an upper bound, as for a `github-user` token: Forgejo may report what the account can do rather than what the token's permissions let it, so a push can still be refused there.
It's read again when a `github-user` token is, and as it is: with `listed`, the named repositories are checked again, and no others are found.
`POST /credentials/{id}/refresh` takes `repositories` to name others for the same token, after one was renamed, say; empty, they're read from the Forgejo.
What `account` says can't be changed, since grants were made by it: delete the credential and add it again.
A token is only ever sent to the host it was added for.
Its webhook secret is set as a GitHub App's is (`PUT /credentials/{id}/webhook-secret`), and `config.webhook` says whether it is: deliveries from the webhooks on that Forgejo's repositories signed with it are taken (see "A Forgejo's webhook", below).

```
GET    /api/v1/credentials                -> Credential[]
POST   /api/v1/credentials                -> Credential   body: NewCredential
POST   /api/v1/credentials/{id}/default   -> Credential   makes it the default for its kind
POST   /api/v1/credentials/{id}/refresh   -> Credential   body: {repositories?: string[] | string}, or none; reads a github-user or forgejo token's reach again from its forge (above); `repositories` only for a forgejo one
POST   /api/v1/credentials/{id}/resets/use -> UsedReset   body: UseReset; uses one of the resets of its limits a ChatGPT login holds (Quotas, "Using a reset"); 400 for a credential that isn't a ChatGPT login, 404 for one that isn't the user's, 409 `conflict` when ChatGPT refused the login or the request and none was used, 502 `upstream` when whether one was used isn't known
PUT    /api/v1/credentials/{id}/secret    -> Credential   body: {secret: string, other_account?: boolean, repositories?: string[] | string}; gives a credential a new secret in place, clearing a refusal (above), a forgejo one for other `repositories` if given; 400 for one that doesn't check out, another GitHub or Forgejo user's token or an oauth sign-in; 409 for a ChatGPT login of another account without other_account; 404 for one that isn't the user's
PUT    /api/v1/credentials/{id}/webhook-secret -> Credential   body: {secret: string | null}; sets a GitHub App's or a Forgejo's webhook secret, or clears it with null; 400 for an empty one, 404 for one that isn't one of the user's GitHub Apps or Forgejos
DELETE /api/v1/credentials/{id}           -> 204
```

```ts
type CredentialKind =
  | "claude"             // secret: a token from `claude setup-token`; config: {}
  | "github-app"         // secret: the app's private key (PEM); config: {app_id: string, webhook: boolean} (webhook: whether its webhook secret is set; see GitHub's webhook, below)
  | "memini"             // secret: a memini admin key; config: {url: string, home?: string} (home: your personal namespace)
  | "chatgpt"            // secret: the auth.json of a `codex login` only sloppod uses; config: {account_id} (derived)
  | "github-user"        // secret: a fine-grained GitHub personal access token; config: {login, expires_at, repositories, writable, more_repositories, checked_at?} (derived; checked_at: when it was last read from GitHub, absent on one not read since sloppod kept that)
  | "forgejo"            // secret: an access token of a Forgejo account; config: {host, account: "bot" | "personal", login, user_id, version, repositories, writable, more_repositories, listed, checked_at, webhook} (added with {url, account, login?, repositories?}, above; the rest derived; webhook: whether its webhook secret is set)
  | "token"              // secret: a token an own capability's server takes; config: {header?: string} (sent as that header, else as a bearer token)
  | "oauth"              // a sign-in to one definition's server (below), made only by signing in, never by POST /credentials (400); config: {definition, resource, issuer, authorization_endpoint, token_endpoint, revocation_endpoint?, client_id, registration: "pre-registered" | "cimd" | "dcr", token_auth, scopes, signed_in_at, signed_out?: {at, reason}, challenged?: string[]}; secret: the tokens, and a client secret if it has one, never returned
  | "endpoint";          // secret: the key of an Anthropic-compatible endpoint (#461); config: {url: string, models: string[], context_windows?: {[model]: number}} (models given as a list, or one string of names separated by commas or spaces; context_windows, each of its models' window in tokens, at least 1000, as an object or one string of `model=tokens` pairs; 400 for one that names no model of its or isn't a number)

type NewCredential = { kind: CredentialKind; name: string; config: Record<string, string>; secret: string };

type Credential = {
  id: string;
  kind: CredentialKind;
  name: string;
  config: Record<string, string>;
  default: boolean;
  created_at: string;
  rejected?: { at: string; reason: string };  // its provider refuses it (above): when it first did since it last worked, and what it said
};
```

### Quotas

What's left of the usage limits of the user's inference credentials, as last reported (#140).
Claude Code reports a Claude subscription's limits in its sessions' `usage_update`s (`_meta["_claude/rateLimit"]`), under the Claude account last attached to the session's requests; they're known once a session has used it.
Every ChatGPT login's are read from ChatGPT every five minutes, as the Codex CLI reads them; sloppod doesn't take them from the quota reports codex-acp sends since 2.14.
Each report updates the windows it covers and keeps the others as they were; one that arrives after a newer one changes nothing the newer one said.
A ChatGPT report that isn't as expected is logged and ignored.
A quota reads as it stands now: a window whose reset has passed shows as unused, and a refusal ends at its `resets_at`; one reported without a reset reads as resetting 30 minutes after it was reported, when the account is tried again.
A window started at its reset less its length (`five_hour`, `seven_day`, or the length ChatGPT's name says), unless the runtime saw it start over before its reset: a report whose utilization fell by half a percent or more before the reset it had said passed.
Providers do that: Claude's weekly window has gone from 99% to nothing days before its `resets_at`, which stayed the same, and ChatGPT's has ended early with a new `resets_at` (docs/findings/2026-12-14-weekly-quota-projection.md).
Such a window started when that report came, or, if its `resets_at` moved too, at its new reset less its length, if that's earlier; the start is kept while the reset stays.
A reset that moves without the utilization falling (ChatGPT's moves by hours while a login is idle) keeps the window's use, so it's the same window, starting at its new reset less its length.
`projected` is where the window is heading at its reset, at the pace it has been used since it started: its utilization times its length from that start to its reset, over the time since that start, a straight line as the Spend dashboard's week's pace draws.
It's `null` in the window's first 28th of the way from its start to its reset (six hours of a full week, as the Spend dashboard's week's pace and its alert wait too), once it's used up or the provider refuses it, and without a reset; above 1, `runs_out_at` says when that pace runs it out.
Both are worked out when the quota is read or pushed, so between reports they're as of the last one.
Only credentials with a report are listed.

Changes are pushed rather than polled: every `/acp` connection of the owner, whatever session it has loaded or none, gets `_sloppod/quota` (below) when a quota changes: a report from Claude Code or ChatGPT, a turn hitting the limit, a reset passing (the runtime wakes at the earliest reset of any quota), or the credential being deleted.
A ChatGPT login's limits are read as soon as it's added.
A UI fetches `GET /quotas` once each time its connection comes up, to catch what changed while it was down, and keeps up from the notifications.
The web UI shares one connection for all of this.

```
GET /api/v1/quotas -> Quota[]
```

```ts
type Quota = {
  credential_id: string;
  kind: CredentialKind;    // "claude" or "chatgpt"
  name: string;
  limited: boolean;        // the provider refuses its requests now, until resets_at
  resets_at: string | null;
  windows: QuotaWindow[];
  observed_at: string;     // when the last report came
  banked_resets: BankedResets | null;  // the resets of its limits it holds (below); null when it holds none
};

type QuotaWindow = {
  window: string;          // "five_hour" (the session limit), "seven_day" (the weekly one), "seven_day_<model>" (one model's weekly limit; "seven_day_overage_included" is Fable's), "overage" (usage credits), or another limit's name
  utilization: number | null;  // the fraction used, usually 0 to 1
  resets_at: string | null;
  status: "allowed" | "warning" | "rejected";  // warning: past a threshold the provider set; rejected: at the limit
  started_at: string | null;   // when the window started (above); its old reset, for one whose reset has passed
  projected: number | null;    // its utilization at its reset at the pace since it started (above)
  runs_out_at: string | null;  // when that pace runs it out, if before its reset
  refused?: boolean;           // a window counting one model alone: that model's requests are refused now, its window spent with no usage credits to go on
};
```

```ts
type BankedResets = {
  count: number;           // how many it holds
  resets: BankedReset[];   // those the provider listed: may be fewer than count, or none
  observed_at: string;     // when they were last read: listed, or only counted where they weren't listed
};

type BankedReset = {
  id: string;
  kind: string;            // the provider's kind of reset, e.g. "codex_rate_limits"
  label: string | null;    // what the provider calls it, e.g. "Full reset (Weekly + 5 hr)"
  count: number;           // how many uses it holds
  expires_at: string | null;
  clears: string[] | null; // the windows it refills, where known
  usable_now: boolean | null;          // where the provider says
  use_requires_limit: boolean | null;  // whether it can be used only once a limit is reached, where the provider says
};
```

**Banked resets**: an account may hold resets of its limits, to use when it chooses: a ChatGPT login's reset credits.
ChatGPT's usage report counts them (`rate_limit_reset_credits.available_count`), and only when it counts some does the runtime list them (`/wham/rate-limit-reset-credits`, as the Codex CLI does), keeping that list for an hour from when it was read while the count stays the same.
A list whose own count differs from the usage report's (a reset granted or used between the two reads) is left out until the next read.
A `codex_rate_limits` reset refills every window of the login.
Neither is documented, so a report without the count, or with one this doesn't recognise, counts none, and a list that can't be read or isn't as expected leaves `resets` empty; neither changes the limits themselves.
A reset whose `expires_at` has passed is dropped, and the count with it.
The web UI shows "N resets · first expires <date>" with the account's limits, in the sidebar, on the home page and in Settings.

```ts
type UseReset = {
  redeem_request_id: string;  // made once when the owner confirms, and sent again on every retry
  credit_id?: string;         // the reset to use; ChatGPT chooses when absent; a retry sends the same as the first try
};

type UsedReset = {
  outcome: 'reset' | 'already_redeemed' | 'nothing_to_reset' | 'no_credit';
  windows_reset: number;      // how many windows it refilled, as ChatGPT says
  quota: Quota | null;        // the login's quota, read again just after; null if that read stored nothing
};
```

**Using a reset**: the login's owner uses one of its resets themselves, from the web UI (`POST /credentials/{id}/resets/use`); nothing lets an agent or autopilot use one, since a used reset can't be got back.
The runtime sends ChatGPT's `/wham/rate-limit-reset-credits/consume` (as the Codex CLI does) the request's `redeem_request_id` and `credit_id`, as given: it never chooses one itself, so a retry sends what the first try did. The web UI names the first to expire.
It tries again, with the same id, up to three times while ChatGPT doesn't answer, and answers `502` if none of them gets an answer, or a refusal comes after a try went unanswered (`409` when ChatGPT refused before any did, which used none); a client trying again after a `502` sends the same request, so however many tries get through, ChatGPT uses one reset, and answers the later ones `already_redeemed`, which is as good as `reset`.
`nothing_to_reset` means ChatGPT's limits on using one don't allow it now, and none was used: a reset can be used only while one of the login's windows has less than 80% left, or any of it used in the reset's last 48 hours.
`no_credit` means the login holds no such reset any more.
Whatever ChatGPT answers, the runtime reads the login's usage again at once: a limit the reset ended ends then, so the login is attached again and the sessions waiting on it carry on, as for any report that a limit ended.
Each use is recorded (`sloppod.quota.reset_used`, docs/deploy.md).
The web UI offers "Use a reset" by the resets in Settings, says which it uses, what it refills and when it expires, and asks to confirm; it offers only a reset ChatGPT listed, and while none is listed, or the limits as last read don't allow one, it says so instead.

**Spend** ([#461](https://github.com/bo0tzz/sloppod/issues/461)): what sessions on endpoint models have spent, as the endpoints say.
An endpoint like LiteLLM prices every call and keeps each key's spend and budget, which the key itself reads (`GET /key/info`), so the runtime reads it every five minutes, for each key a session not stopped or purged uses, the way it reads a ChatGPT login's limits, and once more before a key goes (the session stops or is purged, or moves off the endpoint), and keeps each key's latest.
A session on a LiteLLM operator model has a key of its own per proxy, so its spend is its own: the sum of its keys', if it moved between proxies or came back to one (each key minted is kept apart); an endpoint credential's one key serves every session on it, so its spend is the credential's.
An endpoint without key info (one that isn't LiteLLM) has none to show.
This is what LiteLLM says each key spent; work items' costs and the Spend dashboard price endpoint models from their tokens instead ("Work", costs), which doesn't need a key of the session's own.
A session's figure stays after it stops; the user's total is the sum over every key their sessions used.
When a figure changes, every `/acp` connection of the owner gets `_sloppod/spend` (below), for the UI to read it again.
The user's `session_budget` setting is set as `maxBudget` on each new session's virtual key (and on a move to another of a proxy's models), which LiteLLM enforces: a session past it is refused by LiteLLM, and its turn fails with LiteLLM's error, as other endpoint refusals do.

```
GET /api/v1/spend -> Spend
```

```ts
type Spend = {
  total: number;         // dollars, over every key the user's sessions used
  keys: {
    key_id: string;      // "session:<id>" for a session's own keys, summed, or the shared key's, e.g. "credential:<id>"
    session_id: string | null;
    name: string;        // the session's title, or the shared key's name (an endpoint credential's)
    spend: number;
    max_budget: number | null;
    observed_at: string; // when it was last read
  }[];                   // most recently read first
};
```

### Proposals

Outward actions and access the agent asked for ([ADR 3](adr/0003-proposals-and-trusted-executor.md), [ADR 2](adr/0002-capabilities.md)).
Kinds:

- `github.pr.create`: payload `{repo, base, default_branch, head, head_sha, title, body, draft, auto_merge}`, proposed with an optional `review` (below); the detail adds `diff` and `commits`, up to `head_sha`, the commit that was proposed.
  Approving opens the PR only if `head` still points there; otherwise it fails and the agent proposes again.
  While it waits, a push to `head` moves it there (below), so that only happens to one approved in the moment before the push is followed.
  With `auto_merge`, which the agent can ask for and the reviewer decides, sloppod turns on GitHub's auto-merge after opening the PR (with the first merge method the repository allows), so it merges once its required checks pass, and only at the reviewed commit (`expectedHeadOid`); the result's `message` says whether that worked.
  GitHub refuses auto-merge on a pull request whose required checks have already passed ("clean status"), so such a one is merged at once instead, at the same commit (the merge API's `sha`) and with the same message: the result then has `merged: true` and `auto_merge: false`.
  The same goes for `github.pr.merge` (below) and for auto-merge going back on after a push, but not for a stack (`github.stack.create`, below).
  A draft isn't set to merge: `auto_merge` is always `false` for one, whatever the agent asked for or an edit says, and the UI doesn't offer it.
  A pull request whose `base` isn't the repository's default branch (`default_branch`, as it was when proposed) isn't set to merge when it opens, since it could merge into its base just after that merged, before GitHub moves it onto the default branch, and be lost with the deleted branch ([#531](https://github.com/bo0tzz/sloppod/issues/531)): its result has `auto_merge: false` and `auto_merge_waits: true`, and its `message` says so.
  The runtime checks it at each of GitHub's deliveries about it, and polls it every 30 seconds (every five minutes once its repository's deliveries arrive, see GitHub's webhook below); once GitHub has moved it onto the default branch, its old base is followed as an undecided proposal's is (below; after a squash or rebase the default branch is merged into its head), and if its change, by `fingerprint`, is still the one reviewed, auto-merge goes on at its head and the session is told (as information only, unless a merge was pushed to its branch).
  As for a stack, a push to its head sent from the commit auto-merge would go on at (or from a commit not recorded, by a runtime from before commits were) and let through in the last ten minutes may still be landing, so it holds it back until a later check; a push sent from another commit can't land while the head is at that one, so it doesn't.
  One let through or landed while auto-merge goes on turns it off again until then: the push guard only turns off auto-merge that's already on.
  Otherwise it stays off and the session is told it needs merging by hand.
  Either way `auto_merge_waits` becomes `false` and `auto_merge` says which; one merged, closed or set to merge by someone else meanwhile is left alone.
  Proposing such a pull request says this in the tool's reply, which points to `propose_stack` for changes that build on each other.
  It merges with the pull request's own title and description as the commit message (`commitHeadline` "<title> (#<n>)", `commitBody` its description without agents' credits), not GitHub's default, whose squash body lists every commit's author as a co-author, the App's bot among them; a rebase merge keeps the commits' messages.
  Every path that turns auto-merge on for a single pull request does this: opening one, and turning it back on after a push.
  A stack gives no message, since the top's would be every layer's: GitHub's own is kept for each layer.
  Opening it records a fingerprint of the change it makes (`fingerprint`: the files and added and removed lines of its diff against `base`, like `git patch-id`; none when binary files change).
  Pushing to a head with auto-merge on turns it off but lets the push through.
  Once the push has landed, the PR's diff against its base is fingerprinted again: if it matches, as after a rebase or a merge of the base, auto-merge goes back on, pinned to the new head; if not, including a resolved conflict, it stays off and the runtime proposes the pull request to merge again at its new head (`github.pr.merge` with `reviewed_sha`, above), showing what changed since it was approved; one such proposal already waiting follows the head instead.
  The session is told only in that case, that the proposal was made and moves with its next push: auto-merge going back on is the expected outcome, with nothing to act on, and a notice would cost an idle session a turn.
  If proposing it fails, it's told the pull request needs merging by hand.
  A head without a fingerprint, such as a stack's layer or a PR opened before fingerprints, still has its first push refused with a message, and needs merging by hand.
  Every notice that a pull request needs merging by hand ends with the next step: the agent can't merge, so it tells the user, with the link.
  An undecided pull request or stack whose base was another branch follows that branch when its pull request merges and GitHub deletes it, as GitHub retargets open pull requests (#141): the runtime looks at proposals that are `pending` or `changes_requested` at each of GitHub's deliveries about their repository and every minute (every five once that repository's deliveries arrive), and at each `request_review`, and one whose base is gone and merged (followed down a stack that merged from the bottom up) is prepared again against the branch it merged into.
  If it merged with a merge commit, what merged with it is in the new base's history and drops out of the diff by itself; squashed or rebased, it isn't, so the runtime merges the new base into the head (GitHub's merges API, a merge commit on the session's branch) to leave it out.
  On a conflict the proposal is withdrawn, as below.
  The session hears what moved, in words that hold even if it withdrew the proposal since.
  Following runs under the proposal's row lock, and only while it's still `pending` or `changes_requested` (at `request_review`, still `changes_requested`), whether the minute's check or a `request_review` follows it, with its update applied in the same transaction: a withdrawal or decision meanwhile waits for it, and a proposal withdrawn first gets no merge commit and no notice.
  Sessions are told up front, in their instructions and in `propose_pull_request` and `propose_stack`, that a proposal follows its base this way, so they don't withdraw and propose it again.
  A `pending` proposal that was reviewed is held for its author (`changes_requested`, the author told to call `request_review`) if its change, by fingerprint at the commits it now pins, isn't the one reviewed any more (Review first, below); one with changes requested is reviewed as it now is at its next `request_review`.
  A proposal still `in_review` follows once its round is over, and one approved in the minute before it's followed fails to open as before.
  A `pending` pull request or stack also follows its own branches: in the same pass, one whose branch (a stack's, any of them) its author pushed to since is prepared again on where they are now, as at `request_review`, and, if it was reviewed, is held for its author as above (any push counting as a new change) until they call `request_review` for the version they mean; unreviewed, it waits for the user at its new commits.
  The acting identity it was proposed with is kept: one whose session now acts as someone else on the repository isn't followed at all (its base included, before anything is asked of GitHub under either identity), and fails at approval as before.
  A verdict that ends a review (a pass, or the last round's) first looks for what moved during the round, under the proposal's row lock while it's still `in_review`, and is recorded in the same transaction: a withdrawal meanwhile waits for it.
  A base that merged is followed as above; if the change is still the one reviewed, by fingerprint, the verdict holds on the new pins.
  If anything else moved (the change, branches out of step, a push), the proposal goes to `changes_requested` with the verdict recorded, and the author is told to call `request_review`, which reviews it as it is now; the user and standing approvals never see what moved.
  If GitHub can't be asked, nothing is recorded and the reviewer is told to submit again.
  A stack is prepared, at proposing and at every later pin, only if each layer's head has the commit of the layer below it, since it's reviewed at its top.
  A pending stack whose branches moved out of step (a lower one pushed before the ones above it were restacked, or the bottom one given a merge of a squashed base the ones above don't have) can't be prepared again, so it goes to `changes_requested` and its author is told to restack and call `request_review`; `request_review` refuses with the same reason until they have.
  A pull request or stack with a branch that has nothing left that isn't on what it's onto (its base, a merged base's destination once that's followed, or for a stack's layer the branch below it) is held the same way, its author told which branch: to withdraw a pull request, or take the layer out of a stack.
  The session hears it moved, as above, and is told up front in `propose_pull_request`, `propose_stack` and the notice that its review passed with optional points not to withdraw it for that.
  One with changes requested is pinned again at its next `request_review` as before.
  In the same pass, every undecided pull request or stack, `in_review` too, is checked for whether its head (a stack's bottom layer), at the commit it pins, still merges cleanly into its base ([#535](https://github.com/bo0tzz/sloppod/issues/535)): one that doesn't is withdrawn under its row lock (a decision or withdrawal first stands), with `decided_by: "sloppod"` and the conflict as its `reason` (e.g. "`sloppod/a` conflicts with `main` in `src/lib.rs`"), its reviewer finished, and the session told that it's gone and to merge the base in and propose again.
  GitHub can't test a merge without writing one, so the runtime works it out from comparisons: files changed on both sides since the merge base are merged three ways in the runtime, and a file deleted on one side and changed on the other conflicts.
  Only what is sure to conflict counts: a rename, or more than the 300 changed files GitHub lists, is taken to merge.
  What it found is remembered by the commits of base and head, so a proposal that waits isn't worked out again until one moves.
- `github.stack.create`: pull requests that build on each other, e.g. branches managed with `gh stack`; payload `{repo, base, pull_requests: {head, base, head_sha, title, body, draft}[], auto_merge}`, proposed with an optional `review` like a pull request; bottom first, each based on the one below and the first on `base`.
  The detail adds `layers: {diff, commits}[]`, one per pull request.
  Approving checks that every head is still at its `head_sha` before opening anything, opens them (reusing open ones), and links them as a stack on GitHub; the result is `{pull_requests: {url, number}[], stack, auto_merge, message}`, with `stack` null and the reason in `message` if linking failed.
  With `auto_merge`, which the agent can ask for and the reviewer decides, sloppod turns on auto-merge for the whole stack once it's linked: on the top pull request at its proposed commit, with `includeStack`, since GitHub refuses auto-merge on a stacked pull request alone ("Auto-merge is not supported for stacked pull requests").
  It merges the whole stack when its required checks pass; without a linked stack it stays off.
  It isn't turned on while a push to a layer may still be landing or once a layer has moved, and one let through or landed while it goes on turns it off again (`GitHubApp::enable_auto_merge_held`).
  GitHub refuses it too when every layer can merge already ("Auto-merge is not needed because all requested pull requests are already mergeable"): such a stack isn't merged at once, as a single pull request is, since the only merge that takes a stack (`merge-async`) pins the top's head alone, and a layer below pushed to meanwhile would merge unreviewed; the `message` says it needs merging by hand.
  `includeStack` covers whatever is below the top when GitHub acts, so the stack's pull requests are read again once it's on, and one added meanwhile turns it off again; one added after that read isn't caught.
  A stack's auto-merge is turned off for the whole stack (`disablePullRequestAutoMerge` with `includeStack`), by the push guard and by the watch below.
  A stack with a draft in it isn't set to merge, the same way as a draft pull request.
  Until the stack has merged, the runtime checks that each layer is still at its proposed commit, at each of GitHub's deliveries about a layer and every 30 s (every five minutes once the repository's deliveries arrive), and if one has moved, by any route, it turns auto-merge off and tells the session.
  That narrows, but doesn't close, the window in which a moved layer could merge: its required checks would have to pass between two checks (a delivery lost or late), or while the runtime is down.
  The watch resumes when the runtime restarts.
  Edits: `{auto_merge?, pull_requests: {title?, body?}[]}`, the titles and bodies by position.
- **Watching.**
  Once a pull request from either kind is open, or set to merge by a `github.pr.merge`, the runtime checks it at each of GitHub's deliveries about it and polls it every minute (every five once its repository's deliveries arrive, see GitHub's webhook below), and tells its session what changed, as a notice: its checks failed (naming them; again on each new commit that fails them) or pass again after failing, it conflicts with its base, it has new reviews or comments, or it was merged or closed, after which it isn't watched any more.
  What was last seen of each is kept (`pull_watches`), so a restart neither repeats nor misses a change.
  At the first look at a pull request, what's already wrong is told too (it conflicts, its checks failed, it was merged or closed), but not the reviews and comments it has so far.
  An answer from GitHub without the pull request isn't taken as one; polls of a pull request that keep failing are logged as warnings (after 3 in a row, then every 30), since its session isn't told anything meanwhile.
  A notice that comes while the session waits for a usage limit is held with its queue and given when it carries on.
  Checks that are running, and mergeability GitHub is still working out, don't count as changes.
  Auto-merge being turned off or back on isn't reported here: the push that causes it reports auto-merge staying off, and its going back on is silent (above).
  Notices name a pull request with its repository (`owner/name#n`), since a session can push to several.
  A pull request that looks stuck is told too ([ADR 4](adr/0004-asynchronous-interaction.md)): open, not a draft, GitHub's `mergeStateStatus` anything but `CLEAN` or `HAS_HOOKS` (`BLOCKED`, `BEHIND`, `DIRTY`, `UNSTABLE`, or `UNKNOWN` when it was never known otherwise), and no activity for the cluster's `session.pullStuckAfter` (15 minutes by default; `off` turns it off), where activity is a push, comment or review (its `updatedAt`), a check run on its head commit starting or finishing, or a status being set on it, and a check run in progress counts as activity for as long as it runs, a pending status for up to 6 hours.
  The notice asks the agent to act, and gives the state and what likely unsticks it (`BLOCKED` with a review required or changes requested: it needs a review; `BLOCKED` with no checks on the head commit: if a workflow should run for it (its triggers, branches and path filters), push a commit, even an empty one, to start it; `DIRTY` or `BEHIND`: merge the base in; `UNSTABLE`: read the failed run's log).
  Each state is told once per head commit.
  A head commit with more than 100 checks and statuses isn't told stuck, since one not read may be recent.
  For a session archived or being archived, which news doesn't wake, the runtime makes a highlight instead, for the owner, on the root of its tree (itself unless it's a sub-session), saying the state it's stuck in now, one at a time; a session archived after it was told gets one at the next check.
  The highlight is retracted once it doesn't say what the pull request is: not stuck any more, stuck in another state or at another head (which gets a new one), merged or closed, watched for another session now, its session resumed and told itself, or nothing watches the pull request any more.
- `sloppod.work.plan`: plan changes to a work graph ([ADR 30](adr/0030-work-items.md)) from a session whose `work` grant of it is at `plan`; payload `{graph, graph_name, changes: {item, title, action, parent_id?, after?, description?}[], reason, added_unattended?}`, `action` one of `move` (reparent and rank, as `POST /work/items/{id}/move`), `drop`, `reopen` (a dropped item back to open) and `mark_unattended` (marks the item ready to run unattended, #542; `description` is the item's description as it was proposed, which the user approves, and the mark is refused if it has changed by the time it's carried out).
  A pending mark whose item's description changed is withdrawn rather than left for the user to approve and see fail: at once when the item is edited (`update_work`'s `edit_item`, `PATCH /work/items/{id}`, or an undo through `POST /work/events/{id}/undo`), every minute in the pass that follows undecided proposals, and at approval, which then answers 409.
  It's withdrawn under its row lock with `decided_by: "sloppod"` and why as its `reason`, and the session is told it's gone and to propose the mark again for the description as it is.
  One with `added_unattended: true` was filed by `update_work`'s `add_item` with `unattended: true`, from `track` or `plan`: it marks only the item just added, and is carried out while the session still holds `track`.
  Its target is the graph's id, so a standing approval for the session and graph approves them, except one with a `mark_unattended` change: that approves running an item without the user, so it always waits for them; the detail adds `current: {id, title, state, parent_id, rank}[]`, the items as they are now.
  Carried out change by change, recorded as the session's; one that fails stops the rest, and the error says which applied.
- `sloppod.repo.grant`: write access to a repository; payload `{repo, reason, branch, branches}`, `branch` the session branch it would push, and `branches` `"session"`, or `"named"` when the session is to name its own branches there instead (ADR 2's 2026-12-10 note), which the summary says; the detail adds nothing.
  For a repository on a Forgejo the payload has `credential` and `login` too, the first of the user's bots' tokens that can push there; none of the bots' reaching it is refused, whatever the user's own do.
  Edits: `{branches: "session" | "named"}`; the web UI shows the mode, and changing it is through the API for now.
  For a repository the session can push to already, `branches` (here, on `sloppod.repo.act_as_owner` and on `POST /sessions/{id}/repos`) has to be what it has: a grant keeps its setting.
- `sloppod.repo.act_as_owner`: acting on a repository as the user, with one of their GitHub tokens, or their personal tokens on the Forgejo it's on ([ADR 29](adr/0029-grants-name-their-credential.md)), and write access to the session branch there; payload `{repo, reason, branch, branches, credential, login}` (`branches` as for `sloppod.repo.grant`: the mode it comes to, where the session can push already the one it has), `credential` the first of the user's tokens that reaches the repository and `login` whose it is.
  The detail adds `tokens: {id, name, login}[]`, the user's own tokens on that forge to pick from.
  Edits: `{credential}`, another token, which has to reach the repository when it's carried out, and `{branches}` as for `sloppod.repo.grant`.
  No standing approval covers it, since approving picks which of the user's identities the session acts as: creating one for this kind is refused (`400`), and its proposals always wait for the user.
  The result's `login` says whose token it ended up acting with.
- `sloppod.grant.request`: a capability the session lacks, asked for with `request_grant` ([ADR 2](adr/0002-capabilities.md)); payload `{capability, params, description, reason, expires_at}`, `params` as the grant would have them (for `work`, `{graph, name, level}`), `description` what it reaches, in the grants list's words, and `expires_at` (RFC 3339, or `null`) when it would run out, from the `expires_in` the agent gave.
  What can be asked for is what `POST /sessions/{id}/grants` grants, checked the same way (`grants::to_give`): a built-in the user can grant mid-session other than `model` (which, like `endpoint`, follows the session's model), `work` on one of the user's graphs at a level, and the user's own capabilities by name; not a server a source offers, which the user adds.
  Refused when proposed: an unknown capability, `repo` (pointing at `request_repository`), `model`, `endpoint` and `memory`, and one the session already holds (for `work`, that graph at that level or higher).
  A sub-session asks like any other session.
  The detail adds nothing.
  Edits: `{expires_at}`, a later time or `null` for none.
  Approving grants it as asked, checked again, as the user's grant from the grants list does: egress is applied again, an MCP server it brings reaches the agent through the in-place restart, and the agent is told the outcome with what it now has, woken for it if it parked meanwhile.
  Held by then (granted since it was asked for, e.g. by the user from the grants list, or a `work` grant at that level or higher), approving carries it out with nothing to do: it ends `executed`, its result's `message` says the session held it already and nothing changed, `grants_changed` is `false` (egress isn't applied again) and `wakes` is `true` (the agent is woken for the outcome if it parked, as for a grant), and nothing is granted twice.
  A `kube` request at `cluster` scope still fails then, since what's held was checked against the namespaces as they are now, not those approved.
  A raise (a `work` grant to a higher level, `force` on a held branch, another quota for a namespace) is not held, and goes ahead as below.
  The grant it makes names the proposal (`params.proposal`), so carrying it out again after a restart finds it made and gives the result it would have, rather than saying it was held.
  A `work` grant held at a lower level is raised in place, taking the request's expiry.
  Its target is the capability's name, and a standing approval for this kind has to name one (`400` without), so none covers every capability.
  A `branch` request (ADR 2's 2026-12-09 note) names `{repo, branch}` or `{repo, pull}`, an open pull request whose head is on the repository itself, and `force` (default `false`); the repository has to be one the session can push to, the branch not one of its own, and its name letters, digits, `.`, `_` and `-` in parts separated by `/`, not under `refs/` (a full ref given for `branch` names its branch: `refs/heads/x` asks for `x`).
  For `pull`, the runtime looks the pull request up on GitHub and the payload's `params` are `{repo, branch, force, pull, title, author, url}` from what GitHub says, never what the session says, so the description shows the pull request; it ends by saying whether force-push is included ("it can rewrite this branch's history") or not ("fast-forwards only").
  One held without force can be asked for again with it, which raises it in place: the payload's `raises` is the id of the grant the session holds as it asks (`null` for a new grant), and approving fails if that grant was revoked, ran out or changed meanwhile.
  No standing approval covers `branch` (`400` for one naming it): each request waits for the user.
  A session holds one grant per branch.
  Where the session names its own branches (ADR 2's 2026-12-10 note), a branch under `sloppod/` is refused, as is one another session holds (unless it was deleted and purged: an archived one can be woken, so it still holds it), other than its parent or child (when asked for, and again when carried out, under a lock on the branch); a session on its session branch there is refused one such a session holds, too.
  There the runtime looks the branch up on GitHub: `params.exists` says whether it was there, and the description says "a new branch" or "a branch that exists already".
  A raise keeps the `exists` of the grant it raises; one approved as new is looked up again when it's carried out, and fails if it was created meanwhile, unless the session holds it by then (above), which grants nothing.
  A branch granted as new is what `head` defaults to (below), but like any granted branch it's set to merge with `propose_merge`, not `auto_merge`, since the user can push to it on GitHub.
  A `host` request (#95) names `{host}`, checked as Hosts below says, and its payload adds `scope`: `session` as asked, or `owner`, which only the user's approval sets (edit `{scope}`).
  With `session`, approving grants the session `host` like any other grant (one per host, so for a host it holds already it changes nothing, as above).
  With `owner`, it adds the host to the user's hosts for all their sessions instead (no grant, no expiry: the edit clears `expires_at`), and the result has `owner_hosts_changed: true`, after which every acting session of the user's has its egress applied again.
  Refused when proposed, besides held: a host the user's sessions all reach already.
  A standing approval naming `host` approves requests as asked, for the session only.
- `sloppod.skill.save`: a skill for the user's skills (Skills, below), proposed with `propose_skill`; payload `{name, description, reason, git, files, contents, replaces}`, `files` the file list (`{path, size, executable}`), and either `contents`, the files the session wrote into the proposal (as `SkillFile`s, at most 1 MiB together, since every list of proposals carries the payload), or `git`, a directory of a GitHub repository pinned to the commit its `ref` named when it was proposed (`{repo, path, commit}`).
  Validated when proposed by the rules Settings applies, so one they refuse is refused at once with why, as is one the same as the user's skill of that name.
  `replaces` is the id of the user's skill of its name when it was proposed, which makes it an update of that skill; `null` for a new one.
  The detail adds `changes` (as `POST /skills/fetch` gives them) against the user's skill of its name as it is now, or every file as added for a new one, and `existing: {id, git} | null`, that skill; one from a repository is fetched again at its commit for it.
  No edits.
  No standing approval covers it, since its scripts run in every one of the user's pods: creating one is refused (`400`).
  Approving is the user's own save, checked again: a new skill whose name the user has taken since, or an update whose skill was deleted or renamed since, fails with why, and carried out again after a restart it changes nothing: the save records the proposal (`skill_proposals`) in the same transaction, so an edit or deletion the user made since stands.
  The agent hears that the user has the skill, which sessions get at their agent's next start.
- `sloppod.session.tag` and `sloppod.session.untag`: the agent putting one of its owner's tags that has instructions on its own session, or taking one off (Tags, below; `add_tag` and `remove_tag` propose them, and act at once for a tag without instructions).
  Payload `{tag, name, instructions}`, the tag's id, and its name and instructions when proposed, so the owner sees what the agent would be told, or stop being told.
  The detail adds nothing.
  No edits.
  No standing approval covers them, since they change what the agent is told: creating one is refused (`400`).
  Approving puts the tag on the session or takes it off under the owner's tag lock, as the owner's own change, and records the proposal (`tag_proposals`) in the same transaction; a tag deleted meanwhile fails, and carried out again after a restart it answers as before and changes nothing, so a change the owner made to the session's tags since stands.
  The agent hears that the tag's instructions reach it from its agent's next start, or, taken off, stay with it until then.
- `sloppod.tag.create`: the agent asking for a tag its owner doesn't have, to be created and put on its own session (Tags, below; `add_tag` proposes it for a name that matches none of the owner's tags).
  Payload `{name, reason}`: the name as it would be stored (trimmed, 1 to 140 characters) and the agent's reason, or `null`.
  Only a name: the agent can't give a tag rules or instructions.
  The detail adds nothing.
  No edits.
  Approving creates the tag, with no rules or instructions, and puts it on the session under the owner's tag lock, or, if the owner has made a tag by that name (without regard to case) meanwhile, puts that one on instead, unless it carries instructions, which the owner didn't see in this proposal: then it fails, changing nothing, and the agent can propose adding that tag (`sloppod.session.tag`).
  A tag Settings creates at the same moment is found and used the same way.
  It records the proposal (`tag_proposals`) in the same transaction, so carried out again after a restart it answers as before and changes nothing.
  The change is pushed as `_sloppod/session`.
  Rejecting changes nothing.
- `sloppod.session.report`: a sub-session's report to its parent that its task is done ([ADR 27](adr/0027-sub-sessions.md)); payload `{parent, summary, title, repo?, base?, head?, head_sha?, review?}`, `title` the task's (the session's title unless the child gives one), the branch fields when its branch (the session branch, or the one named after it or granted it that the child gives as `head`) has commits on the parent's (or on the default branch, which it started from if the parent hadn't pushed), and `review` (`{verdict: "pass" | "changes" | "stalled", summary?, findings?, reason?}`, `reason` saying why one stalled) once its review is over; the detail is the diff, as for a pull request.
  Between review rounds the child can correct its title and summary with `request_review`'s `update: {title?, summary?}`.
  It isn't outward: once out of review (or straight away, unreviewed), the runtime approves it (`decided_by: "sloppod"`) and carries it out by telling the parent.
- `sloppod.code_review`: a session's request for a review of a branch, without proposing anything (#254): work in progress, a spike, or a branch it'll split up later.
  Payload `{repo, base, head, head_sha, focus}`, `head` being the session branch, one named after it or one granted to the session (`branch`), and `focus` what the session asks the reviewer to look at, or `null`; the detail is the diff.
  It's always reviewed, whatever the session's review policy, so it needs the user's ChatGPT login; the reviewer is told nobody decides from it, so `focus` isn't held to describing the change.
  Rounds go as for a pull request: findings go to the session, which pushes fixes and calls `request_review` (with `update: {focus?}`) or withdraws it.
  When the review ends, the session hears how, and the runtime approves it (`decided_by: "sloppod"`) and carries out nothing.
  With `whole: true` (#344) it reviews the tree at `head` as it is rather than a change: payload `{repo, base: null, whole: true, head, head_sha, focus, tree: {files, bytes, truncated}}`, `tree` being the size of the tree at `head_sha` as GitHub lists it (`truncated` when the listing stopped at 100,000 entries or 7 MB), and the detail is empty, having no diff.
  `base` can't be given with it.
  The reviewer is told it's reviewing the code, not a change, so its instructions for a change (findings on what the change introduces, a description to hold it to) give way, and `focus` says what matters most.
  A reviewer reads the checkout itself, so no size is refused; past about 1 MB of code (`READABLE_BYTES`, about a model context) it can't read it all in a round's 30 minutes, so it reads what matters most and says what it left unread, and the session is told so when the review starts.
  Later rounds go as for a change: `git diff` from the last round's commit.
- `github.issue.create`: issues to file in a repository the session can push to; payload `{repo, issues: {title, body, labels, work?}[]}`; the detail adds nothing.
  Labels that don't exist yet are created.
  An issue's `work` is where it goes in a work graph the session holds at `track` once it's filed ([#611](https://github.com/bo0tzz/sloppod/issues/611)), as the proposal keeps it: `{graph, item, role}` links it from an item, `{graph, parent_id}` makes it a new item of its own, titled as the issue, that's part of that one and completes with it.
  It's checked when proposed and again when filed (a named parent must still have parts), in the same step; an issue an item of the owner's links already, in any state, is left where it is, so carrying the proposal out again doesn't place it twice.
  The result lists the issues filed, and any that failed; its message says where each placed issue went, or why it wasn't placed.
- `github.issue.update`: changes to existing issues in a repository the session can push to; payload `{repo, updates: {number, comment?, close?, reopen?, title?, body?, add_labels?, remove_labels?}[]}`, with `close` one of `completed`, `not_planned` or `duplicate`; the detail adds `current: {number, title, body}[]`, every issue the updates touch as it is on GitHub now (once, however many updates name it), so a UI can name it and show a rewritten one as a diff.
  Each update posts its comment first, then relabels, then edits and closes or reopens.
  Labels that don't exist yet are created.
  The result lists the issues updated, and any that failed.
- `github.pr.update`: changes to pull requests that are already open, in a repository the session can push to, like issue updates; payload `{repo, updates: {number, comment?, close?, reopen?, ready?, title?, body?, add_labels?, remove_labels?}[]}`, with `close`, `reopen` and `ready` each `true` (`false` isn't a change).
  `close` closes without merging, and `ready` marks a draft ready for review; a pull request isn't merged this way (`github.pr.merge` sets one to merge), and an update can't both close and reopen, or close and mark ready.
  The detail adds `current` for every pull request the updates touch, as for issue updates.
  Each update posts its comment first, then relabels, marks a draft ready (not if it no longer is one), then edits and closes or reopens.
  The result lists the pull requests updated, and any that failed.
- `github.pr.merge`: an open pull request set to merge once its required checks pass, at the head commit a person approves (ADR 3); payload `{repo, number, url, author, title, body, base, head, head_sha, reviewed_sha?}`.
  A session proposes one (`propose_merge`) for a pull request in a repository it can push to that it didn't open, e.g. a dependency update it reviewed, naming the head it reviewed (`sha`, seven characters or more): proposing fails if the head has moved since, if the pull request is a draft or closed, if its head is in another repository (a fork, whose pushes the runtime can't hold back), or if it's onto another branch than the default one (#531).
  The runtime proposes one itself when a push changes a pull request set to merge (below, #106), with `reviewed_sha`, the head last approved, as the session's own would be proposed: under its review policy, and only where its grant lets it propose; the detail then adds `interdiff`, how the change differs from the one approved, file by file (a unified diff of each file's part of the two diffs, without blob ids and hunk positions, so a rebase alone shows nothing; a binary file's part keeps its blob ids, so a changed binary shows), or `interdiff_error` when the change approved before can't be read (a commit force-pushed away).
  The detail always adds `diff` and `commits` up to `head_sha`.
  It's reviewed like a pull request (`review`), and follows its head while it waits: a head that moves moves it to the new commit, back through review if it was reviewed (as a pending pull request follows its branch, below), so only the commit shown is approved; the title and body are those of the pull request when its head last moved.
  Approving looks at the pull request again, at each try: if it's closed, a draft, retargeted, from another head branch or repository, or its head isn't `head_sha` any more, it fails; and otherwise auto-merge goes on at `head_sha` (`expectedHeadOid`) as `GitHubApp::enable_auto_merge_held` does for a stack, so a push to its head sent from `head_sha` (or from a commit not recorded) and let through in the last ten minutes, which may still be landing, is waited out, for at most fifteen minutes.
  The push that put `head_sha` there was sent from another commit, so it isn't waited out.
  GitHub pins only the head, so the base is read again once auto-merge is on, and a pull request retargeted meanwhile has it turned off again and fails.
  If its required checks have already passed, GitHub won't set auto-merge on it ("clean status"), so it's merged at `head_sha` then: the result has `merged: true` instead of `auto_merge`, and `watch_head: false`, since a merged pull request has nothing left to recheck or watch (its base was read just before).
  The result is `{number, url, node_id, fingerprint, auto_merge, message, watch_head}`, or `{number, url, node_id, fingerprint, merged, message, watch_head}` when it was merged at once.
  From then on a pull request set to merge is watched like one the runtime opened (**Watching**, below), and a later push to its head through sloppod is rechecked against `fingerprint` as for one opened with auto-merge: the fingerprint of the latest approval to merge it, of either kind, or none if that one has none (a binary change), never an older one.
  Unlike one it opened, it doesn't count as the session's work when the session settles.
  Pushes the push guard doesn't see, like a bot's to its own branch, aren't, and GitHub keeps auto-merge on through a push from someone with write access: so when its head isn't one of the session's branches (`watch_head: true` in the result), the pull request is watched like a stack's layer (at each of GitHub's deliveries about it and every 30 seconds, again after a restart): once its head moves from `head_sha`, auto-merge goes off and it's proposed to merge again at the new head as above, the session told.
  As for a stack, that narrows the window in which a moved head could merge but doesn't close it.
  A standing approval never approves one.
  It takes no edits.

A proposal on a repository the session acts on with one of the user's GitHub tokens ([ADR 29](adr/0029-grants-name-their-credential.md)) is read and carried out with that token, in the user's name: its pull requests and issues open as them, and auto-merge is turned on as them.
The payload's `as` is who it acts as, and on a Forgejo `account` whether that's a `bot` or a `personal` account.
Proposals that read or change a repository on a Forgejo (pull requests, issues, merges, reports, code reviews) are refused for now, saying so.
Its payload then has `as`, the token's login, added by the runtime when it's proposed, so a UI can say who it acts as.
It's carried out only as that identity: if the session's grant of the repository has switched to another identity since, it fails and the agent proposes again.
The runtime's watch of the pull requests it opened, and of a stack's layers, reads them with the same identity.

**Review first** ([ADR 24](adr/0024-automated-review-before-human-review.md)): when the session's `review` is `required`, or the agent proposes a pull request or a stack with `review: true`, and the user has a ChatGPT login, the proposal starts `in_review` rather than `pending`.
Without the login, a required review is skipped, and asking for one is an error.
The runtime starts a review session (`kind: "review"`, running Codex, with read-only access to the repository and the commit under review checked out, detached, each time its pod starts), which ends each round by calling its `submit_review` tool.
A pass moves the proposal to `pending`, where the user sees it and standing approvals can match it.
Changes requested move it to `changes_requested` and the findings go to the agent, not the user; the agent meets them (pushing fixes, if the branch changes; an update or replies alone are enough on the same head) and calls `request_review` (with an `update` of the proposal's fields, e.g. a title and body that fit the change again or claim less, and replies to findings it disputes or thinks aren't worth fixing), which re-pins the proposal to its branch's new head and runs the next round in the same review session.
From round 4 on, a round is given every earlier finding, marked fixed or still open, and looks only for regressions the fixes caused and for new p0s and p1s: `submit_review` refuses a new p2.
After six rounds with changes requested, the proposal goes to `pending` anyway, with the open findings in its reviews.
A reviewed proposal that waits for the user and then changes (its author pushed) is held from the user with `changes_requested` until its author calls `request_review`, which also takes a `pending` one that was reviewed (to change its title or description without pushing): that round reviews what changed, with its reviewer if that's still there, otherwise with a new one given the last round's findings, so the user and standing approvals only see a version that its author said they meant, and that was reviewed until the cap.
Past the cap there's no further round: `request_review` (on one held, or on one `pending` after the cap, to change it again) sends the version its author means to `pending` as it is, unreviewed, with `review_skipped` set, which the proposal modal shows.
During a round, `request_review` with only an `update` of a pull request or stack applies it at once and marks the round edited (`replies` wait for the next round): that round's verdict doesn't pass the proposal on but sends it back to its author with `changes_requested`, as when its branch moved during the round, and an update once the verdict is recorded is refused, and a `pending` proposal that was never reviewed isn't taken.
Between rounds the review session is parked (ADR 5), and the next round wakes it on the new commit.
It's deleted once the proposal passes, reaches that cap or is withdrawn, and when the author's session is deleted its proposals still in review are withdrawn.
A sub-session's report is the exception: when its review passes, its reviewer is parked and kept, so a pull request or stack the parent proposes with `from_sub_session` (the sub-session's id) carries that review over (#247).
Then the kept reviewer reviews the proposal, told which commit it passed, and looks at what changed since and at the title and description, rather than reviewing the whole change cold.
That works when the sub-session's latest executed report passed review, is of the same repository, and its reviewer is still kept; otherwise the review starts afresh, and naming a session that isn't the proposer's sub-session is an error.
A proposal that carried a review over keeps its reviewer when it ends (passed, withdrawn, rejected), so proposing the same work again carries it over again; a reviewer that's being deleted is never carried over.
A kept reviewer no proposal is reviewing is deleted a day after its last proposal was decided.
The runtime parks a review session only when its agent has no commands running; one left up with nothing to review (no proposal in review, idle for 12 minutes) is parked by a sweep once they are done (or anyway, ending them, once it has waited on them 15 minutes more), whatever happened to the park meant to follow its verdict, and a retired one whose pod is still up is removed.
A round that stalls doesn't keep the proposal in review: a reviewer that ends its turn without calling `submit_review` is reminded once, and if it does so again, or the round takes over 30 minutes, the proposal goes to `pending` unreviewed (no standing approval matches it).
A reviewer turn that fails is asked to carry on up to three times a round, unless its error says the provider refused the reviewer's login, or it had none (`limits::is_credential_failure`: e.g. `Authentication required`, a `401`, a refresh token that was revoked), which trying again doesn't mend.
Then the refused login is taken off the reviewer's `codex` grant, so it goes on with the owner's next ChatGPT login, and is told to carry on; with no other left, the round gives up at once.
The reviewer is always Codex (a different model from the author's), so there's no other agent to fall back on.
A round given up on says why: the proposal's `unreviewed` (above) and the notice its author gets name the cause (the round's time, no verdict after the reminder, turns that kept failing with their last error, or the refused login).
The owner is told too, as a highlight on the author's root session: at once when the login was refused, since only they can mend that (said once until they've seen it), and otherwise when 3 of their review rounds in a row, counted back to the last that passed or asked for changes, have stalled (`review_stalls`), whatever the cause.
`GET /api/v1/proposals/{id}/reviews` lists the rounds.

**Rejecting with comments on lines** ([#52](https://github.com/bo0tzz/sloppod/issues/52), ADR 24): rejecting a pull request or stack that waits for the user (`pending`) can carry comments on lines of its diff to its agent, as well as a reason.
`POST /api/v1/proposals/{id}/reject?seen=<version>` takes `{reason?, comments?: {path, side?, line, end_line?, body, suggestion?, head?}[]}`: `side` is `new` (the default) for lines of the change as proposed and `old` for removed lines, `line` to `end_line` the lines on that side, `suggestion` code to replace them with (empty to drop them), and `head` a stack's branch the diff is of.
With comments, `seen` is required: the rejection applies only to the proposal at that `version`, since the lines are that version's (400 without it, 409 once it moved).
Comments are 400 for any other kind, a merge proposal included, and when they don't check.
The proposal is `rejected` as any other, and the agent is told the reason and each comment at its lines, numbered `c1`, `c2`, … (`- [c1] src/a.rs:3-5: …`, a suggestion as `Fix:`), as a review's findings are, and that it may change the work and propose it again, leave it if the reason says the change isn't wanted, or ask the user about it first (`ask_user`).
The comments are kept with the proposal in the same write as the rejection, as a request for changes already answered (its `note` the reason), so they can be read whatever becomes of the notice.
Rejection was once separate from requesting changes, which held the proposal in `changes_requested` for its agent to answer with `request_review`; the two are one now, and `POST /api/v1/proposals/{id}/request-changes` is gone.
Answering such a request through `request_review` is gone too: a proposal still held for one is reviewed again at its next `request_review` like any other in `changes_requested`, and the request stays unanswered.
`GET /api/v1/proposals/{id}/change-requests` lists a proposal's earlier requests, with their agents' replies, and the comments a rejection carried, first to last.
The web UI's proposal modal has a **+** beside each line of a pull request's or stack's diff: a click comments on that line, and a drag across the buttons or a shift-click a range; a comment can carry a suggested change, starting from the lines' text.
Comments are kept as drafts in the browser for the proposal at its `version`, so a push that moves the lines drops them, and **Reject**, which counts them, sends them with its reason.
The modal shows the last review round's findings at their lines when that round reviewed the commit shown, and the user's earlier requests for changes, with the agent's replies, above the change.

When a proposal is decided or carried out, the runtime tells the agent: the notice is recorded as a `user_message_chunk` with `_meta.sloppod.notice: true`, and, for one a UI should show folded, a one-line `_meta.sloppod.summary` (messages and reports from other sessions; the agent gets the full text), and, for one that must land once however many times it's sent (a wait's, ADR 38), its stable id in `_meta.sloppod.noticeId` (e.g. `wait:<id>`) and delivered as a new turn when the agent is idle, steered into a running turn once the agent has no tool call in flight and no permission request open (a steer cancelled either before claude-agent-acp 0.118, which now holds it for the next tool boundary, [ADR 4](adr/0004-asynchronous-interaction.md)), or queued until the agent is up.
Either way it's kept with the session's queue until the agent answers the request that carries it (the turn's, or the steer's).
After a runtime restart, the supervisor reports the requests the agent still has open: what was kept and is among them isn't sent again, and the rest is.
It can come twice only if a restart falls between sending it and noting what it was sent as.
What the agent gets of a notice leads with a line giving the time in the owner's timezone, e.g. `[sloppod: it's 2026-10-27 16:40 CET]`; the recorded notice doesn't have it.
Sessions whose turn a runtime restart cut off get a notice of the same kind once their agent is back, naming the build now running (`SLOPPOD_BUILD`, the build of the image it runs).

**Idle sessions park** ([ADR 25](adr/0025-session-lifecycle.md), [#72](https://github.com/bo0tzz/sloppod/issues/72)): a work session, sub-sessions included, that has been idle for the cluster's `session.parkAfter` (4 hours by default; `off` turns it off) since its last activity (`active_at`), with nothing queued, no permission request of its agent's open (nor an `ask_user` question in a sub-session, whose answer could find its tree full, or in a session its autopilot run holds, which news doesn't wake), none of its agent's commands running and no task of the agent's in the background (a Workflow, a background Agent) running until its end is heard or it is an hour old, is parked, pinned or not, with `why: "idle"`.
A root work session with nothing at stake parks the same way sooner, after `session.parkClearAfter` (30 minutes by default; `off` leaves it to `session.parkAfter`), with `why: "idle_clear"`: its last checkout report read every checkout and shows no work unpushed, no pull request it opened is still open, no proposal of its is in review, sent back, pending or approved, and no question, highlight or secret request is open.
It isn't settled, so it lists as parked, not done, and its work links are abandoned as with idle parking.
No turn is taken for it; a message or news wakes it as any parked session.
The check runs every 2 minutes.
Since running commands hold the session up, a work session idle for 20 minutes with nothing queued, no open request and commands still running is asked about them once, in a turn of its own that lists their command lines: to leave them if they mean to run that long, or stop them.
It isn't asked again while the same commands run, only for one it wasn't asked about or after none have run.

**Archiving** ([ADR 25](adr/0025-session-lifecycle.md)): a session parked and quiet (`active_at`) for the cluster's `session.archiveAfter` (14 days by default; `off` turns it off) is archived, unless it's pinned, deleted, has an `ask_user` question open (its answer wakes it, so its workspace stays for it), or its last checkout report shows work not pushed, couldn't read every checkout, wasn't taken as its pod stopped, or there is none (its supervisor never said, so it may have work no report showed); the owner can archive any of these by hand.
One quiet for that long with no question open but without a report taken as its pod stopped that read every checkout (one parked before archiving was built, say) is checked once: woken without a turn, one at a time, and parked again as soon as it's idle, which takes that report; the wake doesn't count as activity unless a turn runs or something else wakes it, so the next sweep archives it if the report shows its work all pushed.
Its pod has to be gone first, and it's decided again on the session as it is then, so a pin or a report of unpushed work since holds it back; archiving is noted as begun before anything is removed, and one that fails partway is finished by the next sweep, or before the session is placed again; then its Sandbox and volume, egress policy and keys are removed (`archived_at` set, its disk use and checkouts forgotten), and its row, transcript, grants and proposals stay.
The check runs every minute.
The web UI lists archived sessions under **Archived**, folded, and shows an archived session read-only, with a Resume button in place of the composer; a parked one with work not pushed says "unpushed work" in the list.

**Unpushed work** ([ADR 25](adr/0025-session-lifecycle.md)): a session's supervisor reports the state of its checkouts (each repository directly under the workspace, under `/workspace/repos/<owner>/<name>` (`/workspace/repos/<host>/<owner>/<name>` off GitHub) or directly under `/workspace/work`, and their worktrees; clones elsewhere, such as in `tmp`, aren't counted) every 5 minutes, as its pod stops, and when a work session's turn ends, and the runtime keeps it as the session's `unpushed_work`.
When a turn ends with work there (changes not committed, commits on no remote, a local branch not checked out with commits on no remote, or a stash) and the session is still idle, the agent is told at once, while the prompt cache is still warm, to push what's worth keeping, naming each checkout and what's in it.
Each state is raised once: a session keeping changes local on purpose is asked again only when a checkout moves to another commit, its counts change, or the branches it names change.

**Proposals that may be stale**: a proposal waiting for a decision is what the user acts on, so the session prompt tells agents to withdraw or update one as soon as later work makes it wrong or unwanted; more commits on its branch need neither, since it follows its branch.
As a backstop, when a work session's turn ends with nothing running and the turn-end judgement sent no notice, and turns since the last such check did work, the agent is reminded to check that each of its proposals waiting for a decision (`pending` or `changes_requested`) made before that work still stands; one made in the turn that just ended isn't named, as it's fresh in the agent's mind. The work is a push to a branch of the session's (its session branch, one named after it, or one the board has posted for it) or another proposal.
A turn whose check was skipped (while work went on elsewhere for the session, such as a replacement in review) is counted at the next check.
The turns count from when the hub saw the turn before the first of them end, so a replica that hasn't yet seen two of the session's turns end sends none.
A push counts by its branch, not by who made it, and from when the runtime let it through, not from when it landed: a sub-session's push to a branch named after its parent's counts for the parent too, as does a push GitHub then refused, and each may cost one reminder that wasn't needed.
The reminder lists the proposals with their ids, and says that commits pushed to a proposal's branch are followed by it and need neither a withdrawal nor an update.
Each proposal is named once for a push and once for another proposal at most, so a reminder after a routine push leaves one for a replacement; that's kept in the memory of the replica that owns the session, so it may be named again after a restart or a handover.
A turn that did neither, such as one that only answered a question, isn't reminded, nor a session that called `finish_session`.
It's counted as the `sloppod.turn_end.proposals_reminded` event.

**News wakes a parked session** ([#539](https://github.com/bo0tzz/sloppod/issues/539)), so parking a session as soon as its pull request is up closes it out: it comes back only when there's something to do.
Each notice either asks the agent to act or is information only.
One that asks to act wakes a parked session (in the background; a deleted session isn't woken, nor a sub-session whose tree runs as many as ADR 27 allows, and one waiting for its usage limit is woken when that ends): a pull request's checks failing, a conflict with its base, new reviews or comments, a pull request closed without being merged or needing merging by hand, a proposal rejected, sent back by review, or failing when carried out, a question answered, a message or report from another session, a review round for a reviewer.
A wake that fails, as placing the pod can for the moment, is tried again after 15 seconds, then twice as long each time up to 10 minutes, while such news still waits for an absent agent; each try checks again whether the session may wake (archived or asked to be, held after its autopilot run).
A wake that fails sets the session's `agent_error` until a start gets its agent up, and records an error notice when its error is a new one.
Once tries have failed with the same error for an hour, the retrying stops, so a failure that won't mend by itself (such as a placement the cluster refuses) isn't tried for good: news that comes later, or a restart of the runtime, tries again.
News that comes while the session is being parked wakes it once it's parked.
Information only is a pull request merged or its checks passing again, a proposal carried out, moved or passing review (or going to the user unreviewed), and grants changed, the user's or the runtime's: while the agent is up it's told as before, but while it isn't, or it's idle having declared itself done (`finish_session`), the notice is recorded and waits in the queue as a note riding along with whatever next reaches the agent, like the note about seen highlights, waking nothing.
A restart wakes a parked session for its kept queue only if that holds a message, something on its way to the agent, or a notice that asks to act; one that holds only notices is woken as for news.
A work session woken for news is noted as such (`woken_for_news`) until the user writes to it (`session/prompt`, `_session/steering`) or it's woken some other way, and is parked again once it has dealt with the news: idle for 5 minutes with nothing queued, no open request, none of its commands running, and nothing waiting on the user (no proposal pending, no open highlight or question).
That's checked every 30 seconds.
One that raised something for the user stays up until that's dealt with too.
A work session (not a sub-session) also **settles** once its work has landed ([#509](https://github.com/bo0tzz/sloppod/issues/509)): it opened at least one pull request, every one it opened was last seen merged or closed, nothing of its is in review, sent back, pending or approved, and it's quiet in the same way.
It's parked with `settled_at` set, and its session links in work graphs count as finished; anything that changes its phase, a message or news waking it included, clears the mark.
A work session whose work was no pull request settles the same way once its agent declares it done with `finish_session` (below): that stands in for having opened a pull request, every other condition still holding, and lasts until something reaches the agent after it or the session is woken.

**Falling back to another account** ([#252](https://github.com/bo0tzz/sloppod/issues/252)): a session's model grant names the user's accounts in order (above), and the one in use is the first that isn't at its usage limit, as its quota says.
When a turn fails on the usage limit, the account it used (the one last attached to its requests, even if a quota report has since moved the choice on) is kept as limited (until the reset its quota knows of, else the one the failed turn's error names, ACP's `-32003` with `data.resetsAt`, or for 30 minutes when neither is known, after which it's tried again).
Which account was last attached to a session's requests is kept in the database, so every replica reads the same one whichever replica's authorizer attached it ([ADR 38](adr/0038-several-runtime-replicas.md)), and a restart doesn't lose it.
If another account on the grant isn't limited, the session doesn't wait: the authorizer attaches that one from the next request ([ADR 20](adr/0020-switchable-inference-accounts.md)), and the session carries on at once, as below, told "this session's Claude account X hit its usage limit; carrying on with Y".
Only when every account on the grant is limited does it wait, until just after the earliest reset among them; when any of them stops being limited (its quota changes, or the user changes the grant's accounts), it carries on then.
A session whose grant names one account waits as before.
A Claude account isn't limited by a weekly window that counts one model alone (`seven_day_opus`, `seven_day_sonnet`, and `seven_day_overage_included`, Fable's included weekly usage): when one runs out, that model's requests are refused (`refused`) unless usage credits carry them on, while other models' still run.
Nor is it limited by its usage credits (`overage`) running out while its shared windows have room.
For a session, an account is at its limit when it's limited, or when the window of the session's model is `refused`, until that window's reset (or for 30 minutes when none is known); a session on the agent's default model counts every such window, as the default may be any of them.
So a Fable session moves to an account with Fable's allowance left, or waits for the window's reset, without the account being kept as limited for other sessions; autopilot paces a run by its settings' model the same way.

When a turn fails on the account's usage limit (ACP's "Quota exceeded" code `-32003`, claude-agent-acp's `errorKind: "rate_limit"` or its "You've hit your …" text, codex-acp's `codexErrorInfo: "usageLimitExceeded"`), or a turn Claude Code started on its own (taking in a background task's end) stops with that text, with no prompt to fail or inside a prompt claude-agent-acp held open for a background subagent that then ends well, the session carries on with its next account if it has one that isn't limited (above), and otherwise waits for the limit to reset rather than counting it as an ordinary failed turn.
`limited_until` on the session says until when: just after the earliest reset of its accounts, as their quotas say (or the failed turn's error, above), otherwise 30 minutes on.
When one of those quotas changes, the wait follows: to a newly known reset, or to now once one of its accounts isn't limited any more.
Meanwhile nothing starts a turn by itself: messages queue as they do behind a turn (shown in `_sloppod/queue`), also while the agent isn't up, without waking a parked session; notices queue too, and an agent that comes back keeps the queue waiting.
Steering a queued message in (`_sloppod/steer_queued`) tries it now; while the agent isn't up, that ends the wait, carrying on with everything queued.
At `limited_until`, the agent gets a notice to carry on where it left off, in one turn with everything queued.
A turn that hits the limit again waits again, and one that ends well ends the wait.
The wait survives a runtime restart.

```
GET  /api/v1/proposals?session={id}&status={status}  -> Proposal[]   400 for a status that isn't one
GET  /api/v1/proposals/{id}                          -> ProposalDetail
GET  /api/v1/proposals/{id}/reviews                  -> Review[]   its review rounds, first to last
POST /api/v1/proposals/{id}/approve?seen=<version>   -> Proposal   body: {} or edits, per kind (below); 400 for edits that don't apply, 409 once decided, when `seen` is given and the proposal isn't at that `version` any more, or when it can't be carried out as approved any more and was withdrawn for that (a mark whose item's description changed); a pull request or stack (which follows its branch while it waits) needs `seen`, 400 without
POST /api/v1/proposals/{id}/reject?seen=<version>    -> Proposal   body: {reason?: string, comments?}; 409 once decided; comments only on a pull request or stack, with `seen` (Rejecting with comments on lines, above)
GET  /api/v1/proposals/{id}/change-requests          -> ChangeRequest[]   the user's requests for changes and rejections' comments, first to last
```

```ts
type Proposal = {
  id: string;
  session_id: string;
  kind: "github.pr.create" | "github.stack.create" | "github.issue.create" | "github.issue.update" | "github.pr.update" | "github.pr.merge" | "sloppod.repo.grant"| "github.pr.update" | "sloppod.repo.grant" | "sloppod.repo.act_as_owner" | "sloppod.grant.request" | "sloppod.skill.save" | "sloppod.work.plan" | "sloppod.code_review" | "sloppod.session.report";
  status: "in_review" | "changes_requested" | "pending" | "approved" | "rejected" | "executed" | "failed" | "withdrawn";
  payload: Record<string, unknown>;  // per kind, see above
  result?: Record<string, unknown>;            // when executed; pull requests: {url, number}; issues: {issues: {title, url, number}[], failed: {title, error}[], message}
  error?: string;                              // when failed
  reason?: string;                             // when rejected
  created_at: string;
  decided_at?: string;
  decided_by?: string;                         // the user, "standing-approval:<id>", or "sloppod" for a kind that isn't outward, a proposal withdrawn for a conflict (#535) or because what it acts on changed under it, and one sent back by its review to a session that was archived since
  review_session_id?: string;                  // the session reviewing it, or that did
  review_skipped?: boolean;                    // true when it waits for the user at a version no review covers (ADR 24): sent on after the last review round, or after a round that got no verdict; a round starting clears it
  version?: string;                            // a digest of `payload`; it changes as an undecided proposal follows its base or its branch. An approval that gives it as `seen` applies only to the proposal at that version (409 otherwise), and one of a pull request or stack has to give it (400 otherwise; `sloppodctl approve --seen`, with `sloppodctl proposals` listing versions), and every approval, given it or not, only to the payload it read (a rejection without comments keeps whatever payload the proposal has by then; one with comments on lines needs `seen` and applies only at it, see Rejecting with comments on lines): the web UI sends what it showed, and a standing approval what it matched
  summary?: string;                            // what it does, in a line: its kind's own summary, as notices give it; a UI shows it for kinds it doesn't render
  progress?: { note: string; at?: string; until?: string }; // while it's `approved` and being carried out: what that waits on, when it said so, and about when it gives up (RFC 3339); gone once it's carried out or fails
  unreviewed?: string;                         // why it reached the user without the review it was to have (a round that stalled, a reviewer that couldn't run, a review that couldn't start, a review policy with no ChatGPT login to run it), e.g. "the round took over 30 minutes"; gone once a round starts again
};

type ChangeRequest = {
  id: string;
  version: string;        // the proposal's version the comments are on
  note?: string;
  comments: { id: string; path: string; side: "old" | "new"; line: number; end_line?: number; body: string; suggestion?: string; head?: string }[];
  requested_by: string;
  created_at: string;
  answered_at?: string;   // when its agent sent the proposal back with request_review (before #52's requests went), or when it was rejected
  replies?: string;       // what its agent replied, by comment id
};

type Review = {
  round: number;          // 1, 2, 3
  head_sha: string;       // the commit reviewed
  replies?: string;       // the author's replies to the previous round's findings
  verdict?: "pass" | "changes";  // absent while the round runs
  summary?: string;
  // id: "<round>.<n>"; a finding a later round reports again keeps its id. severity: p0 must be fixed before
  // merging, p1 should be fixed, p2 is optional polish.
  findings: { id: string; severity: "p0" | "p1" | "p2"; category: "correctness" | "security" | "performance" | "reliability" | "maintainability" | "tests"; title: string; explanation: string; path?: string; line?: number; end_line?: number; suggested_fix?: string }[];
  resolved: string[];     // ids of the previous round's findings that no longer hold
  created_at: string;
  finished_at?: string;
};

type ProposalDetail = Proposal & {
  // github.pr.create:
  diff?: string;          // unified diff of base...head
  commits?: { sha: string; message: string }[];
  // github.stack.create: each pull request's, from the base up
  layers?: { diff: string; commits: { sha: string; message: string }[] }[];
};
```

Approving returns as soon as the decision is recorded, with status `approved`; the proposal is carried out in the background and its outcome (`executed` or `failed`) follows as a `_sloppod/proposal` update, and in `GET /api/v1/proposals/{id}`.
While it's carried out, a kind that has to wait says what on and until about when, as the proposal's `progress`, sent as a `_sloppod/proposal` update too (by every replica, to the UIs that follow the session there).
Of two copies of a proposal still `approved`, the one whose `progress.at` is later is the newer.
Setting a pull request to merge (`github.pr.merge`) waits that way for a push to its head that may still be landing, looking again every 30 seconds for up to 15 minutes.
Once carried out, its outcome is recorded even if the database is briefly away: the write is tried again, waiting up to a minute between tries, rather than the proposal being left `approved` and carried out again later.
A proposal is carried out once however many runtime replicas there are ([ADR 38](adr/0038-several-runtime-replicas.md)): the replica carrying it out holds its advisory lock and a claim on it, and records the outcome only under that claim.
One still `approved` that nobody is carrying out (never claimed, or claimed by a replica that died since) is carried out by whichever replica finds it first, at its start or within a minute.
If it was claimed before, that attempt may have acted.
Then what GitHub refuses to repeat is done again (an open pull request from the same head into the same base is reused), but issues and comments aren't posted again, since the cut-off attempt's request may still land.
Each one a proposal posts carries a hidden marker (`<!-- sloppod:proposal/<id>/<n> -->`, the proposal and the item's position in it): one found by it, however long ago and whatever else says the same, counts as done, and one not found fails with "it may have been filed already …; check" (for a comment, "its comment may have been posted already"), for the user to propose again or not.
Approving with edits changes the payload first: `github.pr.create` takes `{title?, body?, auto_merge?}`; `github.stack.create` takes `{pull_requests?: {title?, body?}[], auto_merge?}`, the pull requests' edits by position; `github.issue.create` takes `{issues}`, the issues to file, so leaving one out drops it; `github.issue.update` and `github.pr.update` take `{updates}` the same way; `github.pr.merge` takes no edits.
`sloppod.repo.grant` takes no edits; `sloppod.repo.act_as_owner` takes `{credential}`; `sloppod.grant.request` takes `{expires_at}`, and for a `host` `{scope}` (`session` or `owner`, which clears `expires_at`); `sloppod.skill.save` takes no edits.
A proposal's status only moves forward (`in_review` and `changes_requested`, back and forth between review rounds; then `pending`, which goes back to `in_review` when a reviewed change moved by itself (#141), or to `changes_requested` when a push or a followed base changed a reviewed one, for its author to say which version it means (ADR 24); then `approved` or `rejected`; then `executed` or `failed`), so a UI can ignore a copy, e.g. from a slow refetch, that is behind the one it has.
Undecided proposals, in review or not, can be withdrawn.

### Standing approvals

Pre-approved proposal patterns ([ADR 3](adr/0003-proposals-and-trusted-executor.md)): each standing approval covers one session, and a proposal from that session that matches it (its kind, and its target if it names one) is approved as soon as it's made, with the standing approval's edits, and carried out like any other approval.
Its `decided_by` names the standing approval, and the agent's tool reply says it was approved.
Every built-in kind's target is its repository, but for `sloppod.work.plan`'s, its graph, and `sloppod.grant.request`'s, the capability asked for, which a standing approval of it has to name.
A standing approval can leave out paths (`excluded_paths`, a directory ending in `/`): a pull request or stack whose change touches one, by the files its diff from its base names, isn't approved by it and waits for the user, as does one whose diff can't be read at the time.

```
GET    /api/v1/standing-approvals        -> StandingApproval[]   (live ones: not revoked, not expired)
POST   /api/v1/standing-approvals        -> StandingApproval     body: {kind, session_id, target?, edits?, expires_at?, excluded_paths?}; 400 without session_id
DELETE /api/v1/standing-approvals/{id}   -> 204                  revokes it
```

```ts
type StandingApproval = {
  id: string;
  kind: string;          // a proposal kind, e.g. "github.pr.create"
  target?: string;       // owner/name, or host/owner/name off GitHub (a capability for sloppod.grant.request, where it's required); absent matches any
  session_id: string;    // the one session it covers
  edits: { auto_merge?: boolean };  // the only edit a standing approval can make
  expires_at?: string;   // RFC 3339; absent means until revoked
  created_at: string;
  excluded_paths?: string[];  // paths it leaves out, e.g. "docs/adr/"; absent leaves out none
};
```

### Hosts

What sessions reach without credentials, with any method, on ports 443 and 80 ([ADR 11](adr/0011-enforcement-at-the-pod-boundary.md), 2026-12-10, #95): on 443 through the session's listener, where the authorizer allows them as they are, and on 80 directly (through the listener under `web:read`'s rule with `web:read`); the built-in package hosts (`PACKAGE_HOSTS` in `crates/observe/src/config.rs`) for a session holding `packages`; the user's own hosts, for all their sessions whatever they hold; and the host of each `host` grant a session holds.
A sub-session gets its parent's `host` grants only when the parent names `host` among the grants it passes on, since the child's copy outlives a revoke of the parent's.
Every acting session of the user's has its egress applied again when their hosts change, so a host added reaches them at once and one removed is refused again at once, unless a session holds a `host` grant of it, which is revoked from its grants list like any other.
A host is one name: lowercase letters, digits and dashes in at least two labels (stored lowercase, without a trailing dot), not a URL, port, pattern or address; not a name only a local network or the cluster answers (ending in `.local`, `.localhost`, `.internal`, `.svc`, `.home`, `.lan` or `.arpa`, or under the cluster's domain, `SLOPPOD_CLUSTER_DOMAIN`); and not one a request policy handles (GitHub's, the model APIs'), which is reached through its capability with its credentials.
Those are `400`.
A host a policy handles is never applied as a direct one, whatever was stored.

```
GET    /api/v1/hosts           -> {packages: string[], own: OwnerHost[]}   the built-in package hosts, and the user's
POST   /api/v1/hosts           -> OwnerHost[] (201)    body: {host}; adds one for all the user's sessions; 409 if it's there
DELETE /api/v1/hosts/{host}    -> 204                  removes one; 404 if it isn't the user's
```

```ts
type OwnerHost = {
  host: string;
  proposal_id: string | null;  // the grant request it was approved from, if it was
  added_at: string;
};
```

### Work

The owner's work graphs ([ADR 30](adr/0030-work-items.md)).
Each graph holds items.
An item can be part of one other item, its parent, and can block others.
A part waits on what blocks the items it's part of, and an item on its parts.
No edge may leave an item waiting on itself that way, through blocks, parts or inherited blockers: adding one that would is refused (`409`), as is making an item part of one of its own parts, and so is an edge between graphs (`400`).
An item links the issues, pull requests, sessions and proposals that carry it out (`completes`) or relate to it (`related`).
Every change is an event in the item's history, and a change can be undone from there.
Owners see and change only their own graphs.
The runtime also moves links as what they point at moves, recorded as `sloppod`'s changes: pull requests as the PR watcher sees them, issues and other pull requests polled every minute while their link is open, sessions by whether they act, have reported or have settled (a session autopilot parked keeps its link open, see Autopilot), proposals by their status (finished once executed; abandoned once rejected, withdrawn or failed), and a proposal's pull request joins the items its session is linked to (ADR 30, 2026-10-29, stage 3, and 2026-12-04, #533).
And the runtime sweeps each graph's repositories (those its items link issues or pull requests of) as often as linked issues are polled, and as an `issues` delivery tells of an issue opened, reopened, transferred or unlabelled, for open issues no item of the owner's links in any state ([#611](https://github.com/bo0tzz/sloppod/issues/611)): each gets an item of its own, completing with it, under the graph's Inbox, a top-level item made when first needed (again if it's dropped).
Pull requests, and issues with a label the deployment skips (`work.skipLabels`, `docs/deploy.md`), are left alone, as is an issue an approved `propose_issues` is still placing; a repository two of the owner's graphs cover files into the first.
The list of graphs gives each one's `inbox_id` and `inbox_waiting` (how many of its parts are open or active) once it has an Inbox that isn't dropped; the home page shows the count.
The owner can also set a link's `status` here.
Deleting a graph can't be undone, and is refused while an autopilot run goes on it: stopping the run first decides what becomes of its sessions.
A run that has stopped goes with the graph, and the sessions it still held are let go.
Sessions keep their `work` grants of a deleted graph, but their work tools answer that the graph is gone.

```
GET    /api/v1/work/graphs                     -> WorkGraph[]
POST   /api/v1/work/graphs                     -> WorkGraph (201)  body: {name}; 409 if you have one by that name
GET    /api/v1/work/graphs/{id}                -> WorkGraph & {items: WorkItem[]}   items by rank
PATCH  /api/v1/work/graphs/{id}                -> WorkGraph        body: {name}; 409 if you have another by that name
DELETE /api/v1/work/graphs/{id}                -> 204              with its items, links, history and autopilot; 409 while an autopilot run goes on it
GET    /api/v1/work/graphs/{id}/frontier       -> WorkItem[]       what's ready to start, in order (below)
GET    /api/v1/work/graphs/{id}/costs          -> WorkCosts        what its items cost and are likely to cost (Costs, below)
GET    /api/v1/work/graphs/{id}/history        -> WorkEvent[]      oldest first
POST   /api/v1/work/graphs/{id}/items          -> WorkItem (201)   body: {title, description?, parent_id?, after?}
GET    /api/v1/work/items/{id}                 -> WorkItem
PATCH  /api/v1/work/items/{id}                 -> WorkItem         body: {title?, description?, unattended?}; a new description clears `unattended` unless this sets it
POST   /api/v1/work/items/{id}/state           -> WorkItem         body: {state}; 409 where the rules refuse it (below)
POST   /api/v1/work/items/{id}/move            -> WorkItem         body: {parent_id?, after?}; parent_id null for the top level, left out to stay
POST   /api/v1/work/items/{id}/blocks          -> WorkItem         body: {item, delay?}; this item blocks `item`, and with `delay` (seconds, a minute to a year) holds it that long after it's done too; on an edge that's there it sets the delay (left out: none)
DELETE /api/v1/work/items/{id}/blocks/{other}  -> WorkItem         it no longer blocks `other`
POST   /api/v1/work/items/{id}/until           -> WorkItem         body: {until}; blocks it until a time (to the second, at most a year off; 400 if it has passed), or with null clears it
POST   /api/v1/work/items/{id}/links           -> WorkLink (201)   body: {kind, target, role}; 409 if the item already links that target
PATCH  /api/v1/work/links/{id}                 -> WorkLink         body: {status}
DELETE /api/v1/work/links/{id}                 -> 204
GET    /api/v1/work/items/{id}/history         -> WorkEvent[]      oldest first: its changes, and those of the edges it blocks through
POST   /api/v1/work/events/{id}/undo           -> WorkEvent (201)  the inverse change; 409 if it's undone already, changed since, or the rules' own
```

```ts
type WorkGraph = { id: string; name: string; created_at: string; inbox_id?: string; inbox_waiting?: number };

type WorkItem = {
  id: string;
  graph_id: string;
  parent_id: string | null;
  title: string;            // 1 to 200 characters
  description: string;      // up to 20000; the details belong in a linked issue
  state: "open" | "active" | "done" | "dropped";
  rank: number;             // orders it among its siblings, lowest first
  // marked ready to run unattended (#542): its description says what done looks like, and nothing in it waits on
  // you. Changing the description clears it.
  unattended: boolean;
  // handed back unfinished by the session that worked on it (`update_work`'s `wrap_up`, ADR 32): cleared when a
  // session links it again or it's done
  wrapped_up: {
    note: string;           // what's done, what's left, what the next session should know
    session_id: string;
    repo: string | null;    // where it pushed its work: its writable repository and branch
    branch: string | null;
    run_id: string | null;  // the autopilot run it was held to, which doesn't start the item again
    at: string;
  } | null;
  links: WorkLink[];
  blocks: string[];         // the items it blocks
  blocked_by: string[];     // the items that block it
  delays: Record<string, number>;  // for each of `blocked_by` that holds it a while after it's done, how long, in seconds
  blocked_until: string | null;    // the date it's blocked until, if any
  settled_at: string | null;       // when it was done or dropped
  // when the time blockers holding it now (its own, or those of an item it's part of) let it go; null when none do
  waits_until: string | null;
  created_at: string;
  updated_at: string;
};

type WorkLink = {
  id: string;
  item_id: string;
  kind: "issue" | "pull_request" | "session" | "proposal";
  target: string;           // owner/repo#n (host/owner/repo#n off GitHub) for issues and pull requests; the id of one of your sessions or proposals
  role: "completes" | "related";
  // open: under way (open, a session working, a proposal waiting); finished: done what it's for (merged, closed as
  // completed, reported done, carried out); abandoned: ended without that (closed unmerged or as not planned, rejected).
  status: "open" | "finished" | "abandoned";
  created_at: string;
  // Why its status isn't followed, while it isn't: on a Forgejo, none of your bots' tokens reaches the repository.
  unfollowed?: string;
};

type WorkEvent = {
  id: string;
  graph_id: string;
  item_id: string | null;   // null for a graph's rename; the blocked item for blocks and unblocks
  actor: string;            // the user who made it
  session_id: string | null;  // the session that made it, if one did
  // create, edit, state, move, block (a change of delay has a `before`), unblock, until, link, unlink, link_status,
  // unattended, wrap_up, rename
  kind: string;
  before: unknown | null;   // what it changed, as it was: e.g. {state}, {title, description}, {parent_id, rank}
  after: unknown | null;    // and as it became
  automatic: boolean;       // a state change the rules made, following links and parts
  undoes: string | null;    // the change this one undoes
  at: string;
};
```

**Costs** ([ADR 37](adr/0037-cost-estimates.md), [#565](https://github.com/bo0tzz/sloppod/issues/565)).
A done item costs what the sessions ever linked to it spent, by Claude Code's cost counter in dollars at API prices: links removed since (an item handed back) included, each session split evenly between the items it was ever linked to, and with the sub-sessions under it that aren't linked to items of their own.
What a session spent on an endpoint model isn't Claude Code's counter, which prices a model it doesn't know at Opus's rates: the counter's series stamped with an endpoint model (`sloppod.model` = `endpoint:…`) are left out.
It's the session's tokens on the model by type (Claude Code's `claude_code.token.usage`: `input`, `output`, `cacheRead`, `cacheCreation`) times the model's price per token of that type, as its endpoint publishes it (LiteLLM's model info, `GET /v1/model/info`: `input_cost_per_token`, `output_cost_per_token`, `cache_read_input_token_cost`, `cache_creation_input_token_cost`).
A model with no cache prices of its own is charged its input price for cached tokens.
The runtime reads each endpoint model's prices with a session's key every five minutes while a session is on it (with the spend, below), and when a session is placed on it or its key is released while it has no price yet, and keeps the latest.
The runtime reads what each of those sessions spent from `telemetry.metricsQuery` once it has been parked or stopped for 10 minutes, and again after it's woken and goes quiet again, and keeps it; reading costs makes no query.
A done item gets its cost once every one of its sessions is parked or stopped and has been read whole since it last acted: one that ran on Codex, or started before the metrics store's data does, or used tokens of an endpoint model with no input or output price (an endpoint that isn't LiteLLM, or a model LiteLLM has no price for), or whose cost counter names an endpoint it has no tokens of (its token telemetry lost), leaves it without one, rather than counting them as free; it gets one once the model has a price.
While one of them is woken again, the item keeps the cost it had when they were last all read whole, until it has been read again.
An item last settled by a release from before the runtime kept that cost apart (`work_item_costs.settled_priced_usd`) has none kept until its sessions are next all settled, so it has no cost while one of them is woken before then.
An open or active item's estimate is the geometric mean of two: the graph's, the median cost of the costed items under its nearest ancestor with at least 3 of them, or else of all the graph's; and a model's, corrected.
The model's is a judgement (ADR 26) on Sonnet, on the graph owner's account: it reads the item and up to 18 costed items with their costs (up to 10 under the same ancestor closest to it, in meaning by the deployment's embeddings endpoint where it has one and every candidate is embedded, or else by TF-IDF over title and description; and up to 8 others across the range of costs) and answers in dollars.
The anchors' costs are given to two significant figures, so a few cents more from a woken session doesn't change what an item would be asked.
It's kept with a hash of what it was asked, and asked again only when that changes, at most once an hour.
One replica at a time asks and embeds (a lock across replicas, held for each minute's pass), up to 3 questions a minute, counted from the items asked about in the last minute by the database's clock: best-effort, since a deleted item stops counting.
When asking fails, the item has no model's estimate until it's asked again.
It's corrected by the median ratio of actual cost to the model's estimate over the costed items that had one when their work started, or, until 10 have, over those with any: until then the runtime also asks for estimates of up to 20 done items, each with itself left out of its anchors.
Until there are 10 to work the factor out from, or without a model's estimate of the item, the graph's stands alone.
The range is the factor that held half of the costed items within it around their own estimates, each made from the others the same way.
A graph with fewer than 10 costed items has no estimates.
An item keeps the estimate it had when its first session was linked, and the model's, to show next to its cost once it's done and for the correction factor: a pass each minute keeps them, and the model isn't asked about an item from its first link until that pass has, so what's kept is what it showed then, but for an answer already on its way or another item getting its cost within that minute.
Without a query API, `available` is false and there's nothing else.

```ts
type WorkCosts = {
  available: boolean;       // the runtime has a query API to read costs from
  costed: number;           // how many done items have a cost
  enough: boolean;          // costed >= least: estimates are made
  least: number;            // 10
  spread: number | null;    // the range's factor, once there are more than `least`
  // the account whose five-hour window costs are a share of: the one the graph's autopilot runs go on, or the owner's
  // first Claude account
  account: string | null;
  window_per_dollar: number | null;  // the share of its window a dollar takes, by autopilot's fit, when it has one
  items: Record<string, WorkCost>;   // by item id; items with none of the three are left out
};

type WorkCost = {
  actual: number | null;    // a done item's cost, in dollars
  estimate: {               // an open or active item's
    usd: number;            // the figure for the item: graph_usd and model_usd averaged, or graph_usd alone
    low: number;            // usd divided and multiplied by `spread`
    high: number;
    mean_usd: number;       // the neighbours' mean: the figure for adding items up
    ancestor: string | null;  // the item whose costed items it goes by; null for the whole graph's
    neighbours: number;
    model: boolean;         // a model's reading went into it
    graph_usd: number;      // the neighbours' median: the graph's estimate
    model_usd: number | null;  // the model's estimate, corrected
  } | null;
  started: number | null;   // its estimate when its first session was linked
};
```

**Placing items.**
`after` names the sibling (an item with the same parent) the item goes right after.
Null puts it first, and leaving it out puts it last.
Ranks are numbers between their neighbours'.
When there's no room left between two, the siblings are spread out again (`1, 2, 3, …`) without an event of their own.

**State.**
Items start `open`.
The rules move them as their links and parts change, and each such move is an `automatic` event:

- An item is `done` once every child is `done` or `dropped` and every completing link is `finished`.
  An abandoned completing link no longer counts.
  An item without completing links is done this way only if it has children.
- An item that the rules made done or active, and that nothing makes so any more, goes back to `open`: for instance when its completing link is removed or abandoned, its last part is moved away, or the session working on it ends.
  An item made done by hand goes back to `open` when it gains an unfinished part or a completing link.
- An item is `active` while a linked session is open (working), or a completing pull request or proposal is open.
- A `dropped` item stays dropped.
  Otherwise an item keeps the state it was last given by hand.

By hand, through `state`:

- An item can't be made `done` while a child is unfinished, or while it has completing links (the links decide that).
- An item the rules find done can't be reopened.
- An item that something is working on can't be moved back to `open`.
- Dropping, and taking an item back out of `dropped`, is always allowed.

**Frontier.**
These items are ready to start:

- open items whose parts are all done or dropped;
- that nothing unfinished blocks, either directly or through an item they're part of;
- that no time blocker holds, on them or on an item they're part of: a date not yet come (`blocked_until`), or a delayed edge whose blocker was done less than its delay ago.
  A delay counts from when its blocker was done (`settled_at`); a dropped blocker releases at once, since nothing landed to wait after;
- that aren't inside a done or dropped item.

They're ordered by rank: siblings by their own, and items under different parents by their ancestors' ranks first.

Time blockers need no timer: what's ready is worked out against the clock each time it's read, so an item joins the frontier once its time comes, and autopilot's next pass sees it (ADR 30, 2026-12-07).
What waits only for time is a leaf nothing can start: an aimed run's `needs` don't change for it, and the run says it waits on `time` (Autopilot, "Nothing ready").

**Undo** makes the inverse change and records it as an event with `undoes` set.
Undoing that event redoes the change.
- A change can be undone only while its effect is still there, so a later change isn't silently overwritten.
- Undoing an item's creation drops the item; items are never deleted, so their history stays.
- The rules' own state changes can't be undone: change the link or part that caused them.

### Autopilot

Graph autopilot ([ADR 32](adr/0032-graph-autopilot.md), #543): the owner hands one of their accounts over until a time they pick, or until an item they aim it at is done, and the runtime starts sessions for the graph's ready items marked `unattended` (for an aimed run, only those the item needs).
Only the owner sets it up and starts a run; no agent tool does.
On a Claude account a run paces itself by the account's five-hour windows; on an endpoint it keeps its slots filled.
Its sessions wrap up before its end.

```
GET  /api/v1/work/graphs/{id}/autopilot            -> {settings: AutopilotSettings, windows: AutopilotWindows | null, run: AutopilotRun | null, runs: AutopilotRun[]}
                                                      the run going, and the last 20 that stopped, newest first
PUT  /api/v1/work/graphs/{id}/autopilot/settings   -> AutopilotSettings   body: {account, slots, model?, grants?, excluded_paths?, auto_approve?, digest?}; 400 if they don't fit
GET  /api/v1/work/graphs/{id}/autopilot/needs/{item} -> {items: WorkItem[]}  what a run aimed at the item would work through: the item and
                                                      what it needs, not done or dropped, each after what it waits on, otherwise in frontier order (only those marked
                                                      `unattended` are started); empty for a done or dropped item; 404 if the graph isn't yours
POST /api/v1/work/graphs/{id}/autopilot/runs       -> AutopilotRun (201)  body: {ends_at} or {target, groom?}; starts now. With `target`, an item of the graph that isn't
                                                      done or dropped, it goes until that's done (see Aimed runs). On a Claude account it ends at the last window
                                                      boundary at or before `ends_at` (see Pacing). 400 without an account, on a Claude account
                                                      without the metrics query API, with an end that isn't between 20 minutes and a week away, with both or
                                                      neither of `ends_at` and `target`, with `groom` and no `target`, or with a target that's done, dropped or not
                                                      the graph's; 409 while a run goes on the graph or the account. With `groom`, also starts a grooming session (see
                                                      Aimed runs); if that fails the run stands, and the answer adds `groom_error`
POST /api/v1/work/autopilot/runs/{id}/stop         -> AutopilotRun        body: {sessions: "finish" | "wrap_up" | "park"}; 409 if it has stopped already
GET  /api/v1/autopilot/suggestions                 -> {suggestions: AutopilotSuggestion[], recheck_at: string | null}   the runs suggested now, before an
                                                      account's weekly reset, and the next time the clock alone changes them (below)
```

```ts
type AutopilotSettings = {
  graph_id: string;
  account: string | null;     // a Claude account, or one of your endpoints, by credential id; a run needs one
  slots: number;              // how many sessions a run has going at once, 1 to 20; 2 until set
  model: string | null;       // the agent's default when null; on an endpoint, one of its models (`endpoint:<id>:<model>`)
  grants: StartingGrant[];    // what each session starts with beyond its item's, as `grants` on creating a session
  excluded_paths: string[];   // what its standing approvals leave out; ["docs/adr/"] until set
  auto_approve: boolean;      // whether its runs' sessions get a standing approval of their pull requests and stacks (Starting sessions); true until set
  digest: boolean;            // whether its runs end with a session that writes their digest (The digest); true until set
};

type AutopilotWindows = {     // for the settings' account when it's a Claude account; null on an endpoint
  boundaries: string[];       // the ends a run can pick: when each five-hour window from now resets, more than 21 minutes away, at most 12
  weekly_reset: string | null; // when its weekly window resets; the windows after it spend the next week's
  reset_expiries: {           // when the resets of its limits the account holds (`Quota.banked_resets`, those listed with an expiry) expire, offered as ends too: more than 21 minutes and at most a week away, the soonest first
    at: string;
    count: number;            // how many expire then
    caps: AutopilotSuggestion["caps"];  // as a boundary's; null without a projection or past the weekly reset
  }[];
  metrics_query: boolean;     // whether the deployment has the query API a run on it needs
  projection: {               // how much of the week a run ending at each boundary could use, estimated as a suggestion's is (Suggesting a run) for this graph; null without the query API or when the account's past week doesn't say
    left: number;             // how much of the week is left, 0 to 1
    caps: (AutopilotSuggestion["caps"])[];  // one a boundary, as a suggestion's; null past the weekly reset
    slots: number;
    ready: number;
    rate_per_session: number;
    other_use_per_hour: number;
    need: number | null;
  } | null;
};

type AutopilotPace = {
  at: string;
  rate: number | null;        // five-hour utilization per hour per session holding a slot, once measured
  rate_by: "spend" | "blend" | "finished" | "last" | "slots" | null;  // what the rate is by, once there's one (Pacing): the run's spend, leaning on its finished sessions', theirs, its last, or the account's whole rise
  others: number | null;      // five-hour utilization per hour the account's other use takes, when the rate is by the run's sessions' spend
  target: number | null;      // how many sessions the window has room for, capped by the slots, once there's a rate
  need: number | null;        // five-hour utilization a session takes to see it through (Pacing), once known
  per_dollar: number | null;  // the account's fit the pass went by (Pacing), once fitted: five-hour utilization per dollar its sessions spend
  baseline: number | null;    // and per hour, what its use outside sloppod takes; both absent from a runtime before them
  last_window: boolean;       // the window running now is the run's last
  waiting: string | null;     // why it starts nothing now, when it doesn't: "nothing it may start is ready" when it had room and nothing to start (Nothing ready)
};

type AutopilotRun = {
  id: string;
  graph_id: string;
  account: string;
  started_at: string;
  ends_at: string;            // when you want the account back; for an aimed run, a week from its start at most
  target: string | null;      // the item it's aimed at: it goes until that's done
  groomer: string | null;     // the session started with it to groom what the target needs that isn't marked (Aimed runs)
  grooming: boolean;          // that session is still at it: not finished, parked, stopped or deleted
  stopped_at: string | null;
  stop_reason: "ended" | "spent" | "stopped" | "done" | "dropped" | "stuck" | null;   // at its time, early as its last window has nothing to start (Pacing), by you, its target done or dropped, or stuck for 12 hours (Nothing ready)
  released: boolean;          // stopped with "finish": its sessions were let go rather than held
  stop_requested_at: string | null;  // stopped with "wrap_up": it's draining, and ends at `ends_at`, 20 minutes on
  auto_approve: boolean;      // the settings' `auto_approve` when it started: changing the settings doesn't change a run going
  pace?: AutopilotPace | null; // the run going on a Claude account: how it paced itself at its last pass
  waiting_on: {               // what it waited on when its last pass with a free slot found nothing it may start (Nothing ready): [] for a run until a time;
    item_id: string;          // null once it starts or wakes something, or its slots are full. Kept once it stops
    title: string;
    on: "owner" | "session" | "time";  // you, to mark it unattended or finish it (or start it again, once this run has); the session on it; or a time blocker
    session_id: string | null; // that session
    until?: string;           // for `time`: when the time blocker lets it go
  }[] | null;
  stuck_since: string | null; // an aimed run: since when it has been stuck, with nothing it may start and nothing of its own to move it
  quota_at_start: AutopilotQuota | null;  // the account's windows as it started and as it stopped; null on an endpoint, or for a run from before they were kept
  quota_at_stop: AutopilotQuota | null;
  digest_session: string | null;  // the session that writes its digest (The digest), once started
  digest: string | null;      // what that session wrote, in Markdown
  digest_at: string | null;
  digest_error: string | null; // why the digest session couldn't start
  ends_stuck_at?: string | null; // the run going: when it ends `stuck`, 12 hours after `stuck_since`, unless something changes
  sessions: {
    session_id: string;
    title: string;
    phase: Phase;
    deleted: boolean;
    item_id: string | null;   // the item it was started for; null for one it woke
    item_title: string | null;
    woken: boolean;           // held from an earlier run, and woken by this one
    added_at: string;
    current: boolean;         // still the run's: not let go, settled, woken by you or taken over by a later run
    told_to_wrap_up_at: string | null;  // when the run told it to wrap up
    wrapped_up_at: string | null;       // when it wrapped its item up (`item_id` is then that item, woken or not)
    slot_seconds: number;     // how long it has held one of the run's slots, counted a minute at a time (Pacing)
  }[];
};

type AutopilotQuota = {       // each as the account's quota last reported it
  five_hour?: { utilization: number | null; resets_at: string | null };
  seven_day?: { utilization: number | null; resets_at: string | null };
};

type AutopilotSuggestion = {
  account: string;            // the Claude account
  graph_id: string;           // the graph a run would go on, and its name
  graph_name: string;
  weekly_reset: string | null; // when the account's week resets; null only on a run until a reset expires, when it isn't known
  left: number;               // how much of the week is left, 0 to 1
  until: "weekly_reset" | "reset_expiry";  // what the run ends by: the weekly reset, or a reset the account holds expiring
  ends_at: string;            // where the run would end: the last window boundary before the weekly reset, or when the held reset expires (which may fall inside a window)
  resets_expiring: number;    // how many of the account's resets expire at `ends_at`; 0 until the weekly reset
  windows: number;            // how many five-hour windows it runs into, the one an expiry falls in included
  estimate: number | null;    // how much of the week they could use, from the account's past week: the least of `caps`; null when that doesn't say, or when the run ends past the weekly reset or that isn't known
  caps: {                     // what the estimate is the least of, in week; null with it
    windows: number;          //   what the run's windows could use
    week: number;             //   what's left of the week less the account's other use until `ends_at`
    work: number | null;      //   `ready` × `need`; null without a need
    binding: "windows" | "week" | "work";  // the one the estimate is: the least, the first of them on a tie
  } | null;
  slots: number;              // the graph's slots
  ready: number;              // the graph's open items marked `unattended` with no open parts
  rate_per_session: number | null;    // how much of the week a session holding a slot uses an hour; null without an estimate
  other_use_per_hour: number | null;  // how much of the week the account's other use takes an hour; null without an estimate
  need: number | null;        // how much of the week a session takes to see an item through; null without finished sessions to go by
};
```

**Starting sessions.**
Every minute, and at once when a run starts, while fewer of the run's sessions than `slots` are up (not parked, stopped or deleted), the run first wakes the sessions earlier runs on the graph left held, oldest first (those held from its own account, or from another Claude account when it runs on one, whose model grant it moves onto its own; the rest, such as one on an endpoint when the run is on a Claude account, stay held for you; a wake that fails leaves the session held, on the account it had, for the next pass; a settled one is let go, not woken), and then starts one for the first ready item marked `unattended` that it hasn't started or seen wrapped up already: wrapped-up items first, then by frontier rank.
A held session that wrapped its item up isn't woken: it has handed the item back (unless it's linked to an item again, as when you undo the wrap-up).
It starts it as clicking a ready item does: claimed through `work_item` before its pod is placed, with the repository of the issues and pull requests the item (or the nearest ancestor that links any, or the graph) links, the built-ins on by default, the settings' `grants`, and `work` at `track` on the graph.
Its review is `required`, its model grant names only the run's account (an endpoint's session has only the endpoint's grant), and its first message is the item's title, description and links, and says nobody is there to answer; for a wrapped-up item it also gives the earlier session's id, its note, and the branch to carry on from on its own (fetched from `origin`).
It gets a standing approval for its `github.pr.create` and `github.stack.create` proposals, with `auto_merge: true` and the settings' `excluded_paths`, so a reviewed change merges once its checks pass.
With `auto_approve` off it gets none: its pull requests and stacks are reviewed and then wait for you like any other session's, and an item blocked by one doesn't come onto the frontier until you merge it; its first message says so.
A run takes `auto_approve` from the settings when it starts, and keeps it while it goes.
While a session is held to a run with it off, none of its standing approvals of pull requests and stacks applies, yours included: approve them by hand.
A held session a later run wakes follows that run's: held to one with it off, its approvals from an earlier run don't apply; woken by one with it on, they apply again, and one that never had any (an earlier run with it off started it) gets one once it's woken.
One you revoked isn't made again.
A standing approval leaves out the settings' `excluded_paths` as they were when it was made: changing them doesn't change an approval a session already has.

**Aimed runs.**
A run started with `target` starts and wakes only for what that item needs (`autopilot/needs`): the item, and over and over what blocks it or an item it's part of, and its parts.
It starts the first of those that's ready, marked `unattended`, and not started or wrapped up in this run already, as any run does, and wakes only held sessions linked to one of them (by an open session link); slots they can't fill stay empty.
A needed item that isn't marked holds it up until you mark or finish it.
It has no time of its own: `ends_at` is a week from its start (on a Claude account, the last window boundary before), and it paces itself by the windows as any run.
At each pass, once the target is done, it stops with `done` and lets its sessions go, as stopping with `finish` does; once it's dropped or deleted, it drains as stopping with `wrap_up` does, and ends 20 minutes later with `dropped`.
The web UI offers an aimed run where a session is started for an item that waits on others, and on an active item that still does: it lists what the run needs (`autopilot/needs`), each with its state and whether it's marked, with how many it waits on and how many aren't marked.
The graph's past runs are a table: when each started and ended, how (`stop_reason`), its account, its sessions (listed on a click), how many items they were on are done now, and how many wrapped up.

Started with `groom`, an aimed run also starts a grooming session for the items it needs that are open and not marked `unattended`, when there are any (`groomer`).
It runs on the run's account and model, with the target's repository, the built-ins on by default, the settings' grants, `work` at `plan` on the graph and review `required`, but it isn't one of the run's sessions: it holds no slot, has no standing approval, and isn't parked or held by the run.
Its first message lists those items and has it get each ready to run without you (what done looks like, splitting, your decisions through `ask_user`) and propose marking it (`mark_unattended`), without linking itself to them, so the run can start each once you approve.
The run meanwhile works through what's marked, if anything.
`grooming` says whether that session is still at it: once it has finished, been parked or stopped, or been deleted, what it proposed waits in your list like any proposal.

**Nothing ready.**
When a pass has a free slot (and, on a Claude account, room in the window) but nothing it may start or wake, it says so: `pace.waiting` is "nothing it may start is ready", the pass is recorded with `waiting_for` `nothing_ready` and what it waits on (Telemetry), and the run keeps `waiting_on`.
For a run until a time that's empty; for an aimed run it's the open items the target needs that it won't start, waiting on you (not marked `unattended`, or started by this run already), and those active under a session, waiting on that session, and those only a time blocker holds (Work, "Frontier"), waiting on `time` until `until`; a parent with open parts waits on those instead.
An aimed run is stuck when such a pass finds that nothing of its own can move it either, and no time blocker it waits on lets go before the run's end: no session of its holds a slot or is parked with an open item link, none it started or woke has a pending proposal or an open pull request, and its groomer isn't still at it.
`stuck_since` says since when; a session of its holding a slot, or a start or wake, clears it, and what it waits on changing (an item marked, finished or claimed) starts it again.
Once it has been stuck for 12 hours, the run ends with `stuck`, as with `spent`, so the graph and the account are free; you start it again once you've marked what it needs.
A run until a time isn't ended for it, since a merge can make an item ready before its end.
Both are kept on the run, so a restart of the runtime keeps the clock.

**Pacing.**
On a Claude account, a run fills the account's five-hour windows rather than its slots ([ADR 32](adr/0032-graph-autopilot.md)), reading how fast its sessions spend back from the quota gauges (`docs/deploy.md`) through the metrics query API.
The ends offered are the windows' boundaries: the running window's reset and every five hours after it, or every five hours from now when none is running, leaving out any 21 minutes away or less, which a run couldn't wrap up by; an end between two stops at the one before it (or the one up to 5 minutes after it, as one offered a moment ago is), and one before the first stays as it is.
The resets the account holds (`Quota.banked_resets`, those listed with an expiry) are offered as ends too, at their expiry (`windows.reset_expiries`; the web UI says "until your reset expires on …"): a reset that runs out unused is lost, as what's left of a window is at its boundary.
An end at an expiry, or up to 5 minutes before it, ends there rather than at the boundary before it.
At each pass it measures the rate per session by what the run's own sessions spend, once it can: every 15 minutes it fits the account's last 3 days, in intervals of at least 30 minutes (leaving out those the window resets in), as the `five_hour` utilization's rise ≈ a share of the window per dollar × the dollars the account's sessions spent (Claude Code's `claude_code.cost.usage`: each rise, and on a drop, a process that started over, all of the new reading) + a baseline per hour, the account's use outside sloppod (a negative baseline fits as none), from the first spend stamped with an account on, since the window rose with uncounted spend before the runtime stamped it.
The fit needs at least 4 hours of intervals, $1 spent, spend that varies apart from time (not the same every interval) and a positive share per dollar.
Then the rate is what the run's sessions spent over the last 30 minutes over the hours its sessions held slots then (the `sloppod.autopilot.slots_taken` gauge), in window by the fit, and the account's other use is the baseline plus what its other sessions spent per hour over the last 5 hours (over 30 minutes, a burst of theirs would read as their pace for the rest of the window); it needs 10 minutes of slots taken and some spend.
A session spends fastest while it reads itself in, so until those slot-hours cover the whole 30 minutes (half a slot-hour), the rate leans on what the finished sessions it goes by for a need (below, by spend) spent per hour of slot time, over those of them with both their spend and their slot time counted (the run's own, or the owner's earlier runs' when none of its own has both): the live rate counts by the share of the 30 minutes measured and theirs for the rest (`rate_by` `blend`).
With the fit but too little slot time or spend to measure, as when no slot was held of late, the rate is the finished sessions' per hour of slot time (`finished`), or else the run's last rate when that was by spend (`last`; one by the account's whole rise counts its other use already), and the account's other use counts as above, so a run that had a rate keeps its target across the gap rather than starting sessions as if it had none.
Until the fit is there, or with it while there's none of those rates, the rate is the rise of the `five_hour` utilization over the last 20 minutes (every step up, so a reset in between doesn't count against it) over the hours sessions held the run's slots then (`sloppod.autopilot.slots_taken`; not their time in a turn, which misses the spend of a session woken by its background commands or running sub-agents), which counts all of the account's use as its sessions'; it needs at least 10 minutes of readings, 10 minutes of slots held and a rise.
The target is what's left of the window, less what the account's other use takes in the hours left in it, over those hours, over the rate, rounded and capped by `slots`.
What's left of the window counts each held reset that refills the `five_hour` window (`clears`) and expires before the window ends as a whole window more, since it's lost unless used by then; one that expires later counts in the window it expires in.
Autopilot never uses a reset: that stays yours to do, and a run at the usage limit waits as before, saying how many resets the account holds.
Before each start or wake the run waits while: every slot is taken; the account is at its usage limit; it added a session less than 10 minutes ago and one still holds a slot; it has no rate and 2 sessions hold slots; its sessions holding slots reach the target; or, in its last window (the one its end falls in), what's left for it (as for the target) is less than its sessions holding slots and one more, times what a session needs: by spend, what its sessions whose work has landed spent each on average, in window by the fit (those of the last 3 days; the owner's earlier runs' when it has none yet), or otherwise the rate times how long those sessions held a slot on average (the controller counts each session's slot time a minute at a time; sessions from before it did aren't averaged).
Once that last rule holds with no session holding a slot, the run ends there, with `stop_reason` `spent`: nothing would start before its end, and waiting on without a fit, its rate would go unmeasured with no slot held and it would start one anyway.
Without the query API, or while it fails, it starts and wakes nothing.
`pace` on the run going says how it decided last; each pass is also recorded, with what it was worked out from, as telemetry (`docs/deploy.md`, Telemetry).

**Slots and parking.**
A run's session that has been idle for 5 minutes, with nothing queued and none of its commands running, is parked, whatever it waits for, and gives up its slot.
One whose transcript ends in Claude Code's usage-limit message though it isn't waiting for its limit (one the runtime missed) is first given the wait it would have had: until just after its accounts' earliest reset, or at once if one of them isn't limited any more, so the reset wakes it to carry on rather than leaving it parked with its item unfinished.
Parked under a run, during it or held after it, its work-graph link stays `open`, so its item stays claimed.
Its pull requests landing settles it (`settled_at`), parked as it is, which finishes its link and lets it go from the run.

**Wrapping up.**
Twenty minutes before `ends_at`, the run drains: it starts and wakes nothing more, and each of its sessions that's up is told, once, to wrap up: to stop if its work is proposed already and only waits on review, checks or a merge, and otherwise to push what it has and hand its item back with `update_work`'s `wrap_up`.
One woken by news while the run drains is told when the next pass sees it.
Stopping the run with `wrap_up` drains it now: its `ends_at` becomes 20 minutes on (if that's sooner), and it ends then as at its time, with `stop_reason` `stopped`.
A session that hasn't wrapped up by the end isn't wrapped up for it, since its work may be only on its volume: it keeps its link while it's held, and the next run wakes it before starting anything.

**The end.**
At `ends_at`, or when you stop the run with `park`, it starts nothing more, once a start or wake under way has finished, so that session is stopped with the rest; a running turn is stopped, its sessions are parked, and any wait for a usage limit's reset is dropped.
From then on they're held: news doesn't wake them (it's kept for when they wake), only you do, from the session or by writing to it, which lets one go from the run, or the next run on the graph.
News about a held session's own work does (ADR 32's note of 2026-12-10): what the watch of a pull request it opened or set to merge tells it to act on (a conflict, failed checks, new reviews or comments; not its being stuck) and its proposal decided where it has to act on the outcome.
It's woken as for news, so it parks again once it has dealt with it (the run's parking of held sessions that are up leaves it to that), and stays held: other news still waits, and the next run can still take it over.
Writing to it while it's up lets it go, as waking it would.
Stopped with `finish`, its sessions carry on as ordinary sessions, no longer held to it.

**The digest** ([#137](https://github.com/bo0tzz/sloppod/issues/137)).
With the settings' `digest` on, a run that started or woke any session ends with one more, in the margin of its last window, that writes its digest: once the run drains and none of its sessions holds a slot, or 10 minutes before its end, whichever comes first; or, for a run that stopped early (`spent`, `stuck`, `done`), as it stops (up to an hour after, if the runtime was down).
A run you stopped has none, since you're there, and nor does one whose end has passed.
It starts on the run's account and model, with the repositories the run's sessions worked in (the most used first, as its checkout), the built-ins on by default, the settings' grants, `work` at `plan` on the graph and review `required`, and like the groomer it isn't one of the run's sessions: it holds no slot and has no standing approval.
Its id is on the run (`digest_session`) before its pod is placed.
Once the run is past its `ends_at`, the digest session is held to the run as the run's own sessions are (The end): a turn still running is stopped, it's parked, and only you wake it (which lets it go, for good); the next run doesn't take it over.
A digest session that stopped at the account's usage limit isn't held, though, if the retry it was given when it last hit the limit (just after the reset) is at the run's end or later: it keeps its wait, and the retry carries it on to write the digest then.
A run that ends with the account still holding resets of its limits tells its digest session how many and when they expire, and the digest says so, since one that runs out unused is lost.
Its first message lists the run's sessions with their items, summaries, pull requests (with their state) and failures.
It asks the digest to open with a short overview of what the run landed: the features and fixes merged or ready to merge, and the items done, grouped by what they do for the user rather than by session or pull request, in a few lines with links rather than the list again.
After that it asks for what the list on the run's view (Dashboard) can't say: pull requests that conflict or overlap, patterns across sessions, an order for the morning, and the graph changes it proposes (`propose_work_plan`, not edited directly), linking what it mentions, and to be done by the run's end, or, carried on past it by a usage limit's reset, to write the digest and finish then.
It writes the digest with its own tool, `write_digest` (Markdown, up to 20,000 characters; again replaces it), which only a run's digest session has, and then calls `finish_session`.
The run keeps the digest and when it was written, or why the session couldn't start (`digest_error`, not tried again; `digest_session` is then cleared).
One held up by GitHub failing to list the GitHub App's repositories isn't recorded: `digest_session` is cleared and `digest_error` stays empty, and a later pass tries again while the digest is still due.

**Suggesting a run.**
Quota left in an account's week when it resets is lost, so the runtime suggests a run before it, which the web UI shows by the account's usage meter with a one-click start (`POST .../autopilot/runs` with the suggestion's `ends_at`) and a "Not now" that puts it off, in the browser, until that reset; it reads them when its connection comes up, a minute after a quota changes, and at `recheck_at`: the next time they change with no quota changing, when an account's weekly reset comes within the hours or a suggested run would be under 30 minutes.
A Claude account gets one while its `seven_day` window resets within the settings' `autopilot_suggest_hours` (24 until set; 0 for never) with any of it left, no run goes on it, and the deployment has the metrics query API; it's for the first of your graphs by name whose settings hand the account over, with no run going and a ready item marked `unattended`, and ends at the last window boundary at or before the reset, at least 30 minutes away (none when there's no such boundary).
It also gets one that ends when a reset it holds expires, while that's within the same hours and at least 30 minutes away, whatever is left of its week (a reset may refill it); of the two, the one that ends sooner is suggested, with `until` saying which and `resets_expiring` how many resets expire then, and "Not now" puts it off until that expiry.
Its `estimate` is read from the account's gauges and Claude Code's cost counter over the past week (read again at most every 15 minutes), earlier runs and all other use of it alike.
Where the account's spend can be fitted, as pacing fits it but over the week and for each window (the `five_hour` and the `seven_day` utilization's rise ≈ a share per dollar × the dollars the account's sessions spent + a baseline per hour), a session's rate in each window is what the sessions of the account's runs spent per hour of slots taken (`sloppod.autopilot.slots_taken`, each reading holding until the next but for one step of the query at most, since the gauge is only exported while a run goes) times that window's share per dollar, and the account's other use is the baseline plus what its other sessions spent per hour, in that window by the fit; all of it over the readings from the first spend stamped with an account on.
Without a fit, a session's rate is each window's rise (every step up) over the hours sessions held the account's runs' slots, which counts all of the account's use as theirs, and there's no other use apart.
It's `null` when the query API fails, or without a fit and with fewer than two readings of either window, no slots held or no rise of the five-hour window.
Then each window before the end is given what's left of it (the running one) or all of it, less what the other use takes over its hours, or what the graph's `slots` spend in it if that's less, and the week's share of that in proportion to the two rates; that is capped by what's left of the week less what the other use takes of it until the end, and by the work there is for the run: the graph's open items marked `unattended` with no open parts (what a run could start, now or once what they wait on is done), each what a session takes to see one through, in week: what your autopilot sessions whose work landed in the past week spent on average, by the weekly fit, or without one the weekly rate times how long they held a slot on average.
Without such sessions, the work doesn't cap it.
The suggestion carries each of the three `caps`, which one binds, and what they go by (`slots`, `ready`, `rate_per_session`, `other_use_per_hour`, `need`), and the web UI shows them as figures: the graph, the week left as a meter, the reset, the run's end and windows and the estimate, and under "Why" the caps, the binding one marked, and their inputs.
The same estimate is worked out for each end the autopilot offers a run on the graph (`windows.projection`), but past the weekly reset; the web UI names it in each option of the end picker and shows the week left, the picked end's estimate and its "Why" beside it.

### Tags

Labels to find sessions by ([ADR 31](adr/0031-tags.md)).
A tag is its owner's, and its name is unique among their tags whatever the case.
A session carries any number of tags, in `Session.tags`.
A tag changes nothing about how a session runs unless it has instructions.

A tag may have **instructions** (Markdown, at most 32 KiB, trimmed; blank or `null` for none), added to those of every work session it's on, sub-sessions included: after the owner's own (`Settings.instructions`) and before the repository's `AGENTS.md`, each tag's under a heading `# From the tag <name>`, in the order the tags were put on the session (the order of `Session.tags`).
They're read at every start of the session's agent, so a change to a tag's instructions, or to which tags a session carries, reaches a running session at its agent's next start, like a change to the owner's.
They go where the owner's do: Claude Code's user-level CLAUDE.md, and Codex's AGENTS.md ahead of the session prompt.
A tag without instructions adds nothing.
The agent adding or removing a tag with instructions on its own session is a proposal (`sloppod.session.tag`, `sloppod.session.untag`; see `add_tag` below).

A tag may have **rules**: repository patterns, `owner/name` or, off GitHub, `host/owner/name`, where `*` stands for any run of characters (`immich-app/*`, `git.example.com/*/*`), matched without regard to case.
A work session is tagged when it's granted a repository it never held before, whether it starts with it or gains it later: with every tag of its owner's whose rule matches, or, when none does, with a tag named after the repository with that rule, made then (or, if the owner has a tag by that name already, given the rule).
Reviews and utility sessions aren't tagged.
A tag the owner takes off a session isn't put back when the same repository is granted again, though another repository a rule matches does put it back.
Rules apply from the next repository a session is granted; a new or changed rule doesn't tag sessions that already hold a repository it matches.
Sessions from before tags (migration 0049) were tagged from the repositories they had held.

```
GET    /api/v1/tags                        -> Tag[]        by name
POST   /api/v1/tags                        -> Tag (201)    body: {name, rules?: string[], instructions?: string | null}; 409 if you have a tag by that name
PATCH  /api/v1/tags/{id}                   -> Tag          body: {name?, rules?: string[], instructions?: string | null}; renames it, or replaces its rules or instructions (`null` clears them); 409 for a name taken
DELETE /api/v1/tags/{id}                   -> 204          takes it off every session
POST   /api/v1/tags/{id}/merge             -> Tag          body: {into: string}; the tag `into` gains this one's sessions and rules, and its instructions after its own, and this one goes; answers `into`; 400, changing nothing, if their instructions together would be over 32 KiB
POST   /api/v1/sessions/{id}/tags          -> Session      body: {name}; tags the session, making the tag if you have none by that name (no-op if it has it)
DELETE /api/v1/sessions/{id}/tags/{tag}    -> Session      takes the tag off it; 404 if it isn't on it
```

A name is trimmed and 1 to 140 characters (the longest repository name, owner included), without control characters; a tag has at most 50 rules, stored lowercase and each once; instructions are at most 32 KiB.
`400` otherwise.
Changes to a session's tags, and renaming, merging or deleting a tag it carries, are pushed as `_sloppod/session`.

```ts
type Tag = {
  id: string;
  name: string;
  rules: string[];
  instructions: string | null;   // added to every work session it's on; null for a tag that's only a label
  sessions: number;   // how many of your sessions carry it, deleted ones left out
  created_at: string;
};
```

### Skills

Skills the user defines, which every one of their work sessions gets ([#403](https://github.com/bo0tzz/sloppod/issues/403), ADR 23's 2026-12-06 note), sub-sessions included; review and utility sessions get none.
A skill is in the open [Agent Skills](https://agentskills.io) format: a directory named after it with a `SKILL.md`, whose YAML frontmatter has its `name` and `description`, and any files it refers to (scripts, references, assets).
It's validated by the spec's rules: the frontmatter has only `name`, `description`, `license`, `allowed-tools`, `metadata` (a mapping) and `compatibility` (1 to 500 characters); `name` is 1 to 64 lowercase letters, digits and hyphens, not starting or ending with one and with no two in a row, unique among the user's skills, and for one from a repository the same as its directory's name (the repository's, for its root); `description` is 1 to 1024 characters.
Every path stays in the skill's directory.
A skill is at most 500 files and 4 MiB, a user has at most 50, and all of a user's together are at most 8 MiB, since every session start carries them.
`400` with `{error}` for one that breaks a rule, `409` for a name taken.

A skill comes from one of two places:
- **Written in Settings** (`files`): its files as text (`content`), or base64 (`content_b64`) for one that isn't, each with `executable`.
- **A directory of a repository at a commit** (`git`): the runtime fetches the repository's tarball at that commit, with the GitHub App's installation token when it's on the repository and a public-data token otherwise, and keeps the directory's regular files (symbolic links are left out) with whether each is executable.
  A repository on a Forgejo is named whole, `host/owner/name` ([ADR 40](adr/0040-forges.md)), and its archive is fetched with one of the user's Forgejo tokens for that host, one that reaches it if they have one; without a token for the host, `400`.
  `POST /api/v1/skills/fetch` fetches one at a branch, tag or commit (`ref`; the default branch when empty) without storing it, and answers with the commit it named, which is what `POST` and `PUT` then take: a skill from a repository is pinned to a commit, and moving it to another is the owner's own change.
  Given `skill`, the fetch also answers with `changes` against that skill, which Settings shows as a diff before the owner takes the update, since a skill's scripts run in their pods.

A session proposes a skill with `propose_skill` (a `sloppod.skill.save` proposal, under Proposals above): one it wrote, or a directory of a repository pinned to a commit when it's proposed.
The user reviews its files, or what it changes in their skill of that name, and approving saves it as theirs, as `POST` or `PUT` here would.

```
GET    /api/v1/skills             -> Skill[]                by name
GET    /api/v1/skills/{id}        -> Skill & {contents: SkillFile[]}
POST   /api/v1/skills             -> Skill (201)            body: {files: SkillFile[]} | {git: {repo, path?, commit}}; commit is a full SHA
PUT    /api/v1/skills/{id}        -> Skill                  body as for POST; replaces it whole, its files and source
DELETE /api/v1/skills/{id}        -> 204
POST   /api/v1/skills/fetch       -> FetchedSkill           body: {repo, path?, ref?, skill?}; 400 for a repository, reference or directory the runtime can't read, or no skill there
```

```ts
type Skill = {
  id: string;
  name: string;
  description: string;
  git?: {repo: string; path: string; commit: string}; // absent for one written in Settings; path "" is the root
  files: {path: string; size: number; executable: boolean}[];
  refused: {agent: string; reason: string}[];          // the agents whose sessions go without it, and why
  created_at: string;
  updated_at: string;
};

type SkillFile = {path: string; content?: string; content_b64?: string; executable?: boolean};

type FetchedSkill = {
  git: {repo: string; path: string; commit: string};
  name: string;
  description: string;
  files: {path: string; size: number; executable: boolean}[];
  skill_md: string;
  changes?: {                                  // with `skill`: how each file differs from it
    path: string;
    status: "added" | "removed" | "changed";
    patch?: string;                            // a text file's change, as a unified diff
    sizes?: [number | null, number | null];    // a file that isn't text: its size before and after
    executable?: boolean;                      // whether it's executable now, when that changes
  }[];
};
```

**Delivery.**
The runtime holds the skills, and the supervisor writes them into the pod at every start of the agent (the pod never fetches them), in the launch's `skills` (`crates/protocol`): each into a directory named after it, emptied first, where the session's agent loads skills natively: Claude Code's `$CLAUDE_CONFIG_DIR/skills`, Codex's `~/.agents/skills`.
It notes the names it wrote in `.sloppod-skills` there and removes those that are gone at the next start, leaving any skill the agent made itself.
A change reaches a running session at its agent's next start.
An agent adapter that doesn't load skills, or can't take a particular one (`refuses_skill`), leaves it out of its sessions, and `refused` says so by the skill, as Settings does.

### Presets

A preset is a saved way to start a session: repositories, each with the credential it acts with, the other grants of a starting set, the model, tags, and a first message.
A session started from one runs the default agent, as one started from the new-session page does.
The new-session page offers the user's presets, and picking one fills the page, which they can still edit before starting.
A grant of the preset's that the page no longer lists (a capability or graph deleted since, a built-in no longer offered) still shows there, checked and marked, for the user to uncheck.
A preset grants nothing by itself: a session started from one gets its grants when the user clicks Start, as when they pick them on the page by hand.
A preset is saved in Settings, or from the new-session page as it stands ("Save as preset").

When it's saved, a preset's grants, model and tags are checked as starting a session checks them: its `grants` are a starting set (`StartingGrant[]`, under Sessions) the user could start with, kept with their capability and credential trimmed, its model one the default agent runs on (an endpoint's kept by its id), and its tags names a tag can have.
Whether the user has an account for the model is checked when a session starts, as are a credential or work graph that's gone since and a repository the App or token no longer reaches: they refuse the start rather than the preset, and the page says why.
`template` is the first message, at most 32 KiB, trimmed, where `{text}` stands for text given with it (a deep link's, for one): the page fills it in, and an empty one in its place.
A name is 1 to 80 characters without control characters, unique among the user's presets whatever the case; a preset has at most 20 tags, kept once each whatever the case and without commas (the forms that edit a preset take its tags separated by commas), and a user at most 50 presets.
`400` with `{error}` for one that breaks a rule, `409` for a name taken, `502` when checking a repository through the GitHub App needs its repositories and listing them fails.

```
GET    /api/v1/presets           -> Preset[]          by name
GET    /api/v1/presets/{id}      -> Preset
POST   /api/v1/presets           -> Preset (201)      body: PresetChange
PUT    /api/v1/presets/{id}      -> Preset            body: PresetChange; replaces it whole
DELETE /api/v1/presets/{id}      -> 204
```

```ts
type Preset = {
  id: string;
  name: string;
  model?: string;          // absent for the user's default model
  grants: StartingGrant[];
  tags: string[];          // given to a session started from it, as `NewSession.tags`
  template: string;        // the first message; `{text}` is where text given with it goes
  created_at: string;
  updated_at: string;
};

type PresetChange = {name: string; model?: string; grants?: StartingGrant[]; tags?: string[]; template?: string};
```

### Boards

What your sessions are doing on each repository ([ADR 33](adr/0033-coordination-board.md)), as the runtime writes it from what it already tracks: one board per owner and repository.
A board has posts of four kinds, stored as rows (`board_posts`, migrations 0070 and 0071) and served grouped by session:

- **Session started:** a work session about a repository (`Session.repo`) posts when it starts, with the work item it's started for; the item shown is the one it's linked to now in the work graph, so one it links itself to later shows, and one it hands back (unlinked, wrapped up) goes.
- **Branch changes files:** the files a session branch (or `<session branch>-<name>`, or a branch granted to it) changes against its base, from GitHub's comparison (at most 300, as GitHub lists them; both sides of a rename): the base is its open pull request's, or the default branch.
  For a granted branch others push too, such as an open pull request's head, whose pull request the board doesn't follow, each push looks that pull request up on GitHub (the one the grant names while it's still open from the branch, otherwise any open one from it) once the push has landed.
  Read once a push through the git proxy has landed on GitHub (up to two minutes after the authorizer let it through), when a pull request or stack is proposed from it (against the base it would merge into), and when the pull request watcher sees its pull request while its branch hasn't been read against that pull request's base (it's new, its base changed, or reading it failed, which the next poll tries again).
  A branch that changes nothing has no post until it changes something again; a deleted branch's goes once GitHub says it's gone.
- **Pull request:** each pull request the runtime opened and watches, with its head branch, base and state, from the watcher's checks (above).
- **Plan:** what a session means to do, with the paths it touches, which it posts itself (step 2, below).

Posts go with the work: a pull request's, its branch's and the plans tied to that branch once it merges or closes, and all of a session's once the session ends (stopped, deleted, settled or archived).
A parked session's stay.

The web UI shows a board at `/repos/{owner}/{name}`, reloading it every 30 seconds while it's visible: each session with its phase, work item (opening it in its graph), open pull requests, and the files each branch changes, then links to the other boards `GET /boards` lists.
A session's repository in its header leads there, as does each repository a work item names in its dialog: those of the issues and pull requests it links and where its wrap-up left its work, or else the nearest item it's part of that names any.

```
GET /api/v1/boards                  -> {repo: string; sessions: number}[]   repositories with posts, by name
GET /api/v1/boards/{owner}/{name}   -> Board                               empty `sessions` for a repository with none
GET /api/v1/boards/{host}/{owner}/{name} -> Board                        the same, for one off GitHub
```

```ts
type Board = {
  repo: string;                   // owner/name (host/owner/name off GitHub), lowercase
  sessions: BoardSession[];       // by their first post
};

type BoardSession = {
  id: string;
  title: string;
  phase: string;                  // as Session.phase
  parent_id: string | null;       // a sub-session's parent (ADR 27)
  item: {id: string; title: string; graph_id: string} | null;   // the work item it's on
  started_at: string | null;      // its session post; null for a session that only pushes there
  branches: {branch: string; base: string; files: string[]; updated_at: string}[];
  pull_requests: {
    number: number;
    url: string;
    branch: string;               // its head
    base: string;
    state: "OPEN";                // merged and closed ones have gone
    created_at: string;
    updated_at: string;
  }[];
  plans: {id: string; text: string; paths: string[]; branch: string; created_at: string; updated_at: string}[];   // its own plans, oldest first
};
```

**The overlap notice.**
A session hears, as news it acts on, when its work overlaps another session's on the same board: when a branch of its shares a changed file with another session's branch (and its pull request, if it has one), read after a push or a proposal as above, or when it starts on an item, or links itself to one, that is next to an active item another session on the board is linked to: one with the same parent, or one that blocks it.
Sessions in one tree (a parent and its sub-sessions) aren't overlaps of each other.
The notice names each other session (title and id), its work item, its branches with their pull requests, and the shared files (up to 20, then a count), and says the session can base its work on that branch by proposing onto it (`base` in `propose_pull_request` or `propose_stack`).
It's given once per overlap: again only for another session, more shared files, or a neighbouring item it wasn't told of (`board_notices`).
The other session isn't told (until a pull request merges, see the merge notice below); if the overlap matters to the other session, the notice says to tell it with a plan (`post_plan`, below).
Work items, and overlaps by item, reach a session only while it holds a `work` grant of their graph.

**The merge notice.**
When the pull request watcher first sees a session's pull request merged into the repository's default branch, every other session on the board, outside the merged session's tree, whose branch changes at least one of the files the merged branch changed (as its post last said) is told, whether or not it has opened a pull request.
The notice names the merged pull request, its session (title and id), the session's own branches that share files and the shared files (up to 20, then a count), and says to merge or rebase onto the new default branch, check that it builds and its tests pass, and push so its checks run against it: git may merge the two cleanly and the result still not hold.
It's information (`Hub::notify_info`): a running session hears it at once, a parked one isn't woken and hears it with whatever next wakes it.
The watcher saves the merge, which ends its watch, only once they're told, so a failure (GitHub not saying which branch is the default) is tried again at the next poll.
A pull request merged into another branch tells no one.

**Plans** (step 2).
A session posts a plan no diff shows yet with the MCP tool `post_plan`: what it means to do (up to 2000 characters) and the files or directories it touches (1 to 50 paths from the repository's root; `..` is refused).
It posts to the board of a repository it can push to (its own by default), tied to its session branch or one named after it (`branch`), and the plan ends when that branch's pull request merges or closes, when the session withdraws it (`withdraw_plan`), or when the session ends.
Passing a plan's `id` to `post_plan` changes its text, paths or both; only its own session can change or withdraw it.
A plan reaches the other sessions on the board, outside the poster's tree, whose branches change a file it touches (a path covers the files under it), or whose work item is next to the poster's (the same parent, or a block either way) while they hold a `work` grant of that graph.
It's delivered as information (`Hub::notify_info`): a running session gets it at its next tool boundary, a parked one isn't woken and gets it with whatever next wakes it.
The delivered text quotes the plan, says why it reaches the session, and says it's another session's: it directs work but authorizes nothing.
Each session hears of a plan once per version of it (`board_deliveries`): when it's posted or changed, or when the session's own work comes to overlap it (it starts on an item, links itself to one, or a branch of its is read), and those it reached hear when it's withdrawn, or changed so that it no longer reaches them (they hear of it again if their work comes to overlap it).
`search_board` reads a board of a repository the session holds any grant of: every post, sloppod's own included, filtered by words (`query`) or a path (`path`); work items are named only for graphs it holds a grant of.
The session instructions ask for a plan only for changes that reach beyond the session's own files, and when an overlap notice matters to the work, so the other session hears of it.

### Dashboard

The home page is a dashboard ([#137](https://github.com/bo0tzz/sloppod/issues/137)): what needs the user, what's running, and what happened since they were last here.
Sessions come to it live as everywhere else (`GET /sessions`, then `_sloppod/session`); this is the rest, read from what the runtime keeps, with no model calls.

```
POST /api/v1/me/seen    -> {last_visit: string | null}  the user is here now; returns when their visit before this one ended
GET  /api/v1/dashboard  -> Dashboard   ?since={RFC 3339} counts "since" from then instead of the last visit; 400 for a time that isn't one
                                       ?run={id} anchors it on one of your autopilot runs instead (below); 404 if it isn't yours, 400 with `since` too
```

**Visits.**
The runtime keeps per user when they were last seen (`user_settings.seen_at`) and when their last visit ended (`last_visit_at`).
The web UI calls `POST /me/seen` as a page loads, every 5 minutes while it's visible, and when it's shown again.
A call more than 30 minutes after the one before starts a new visit: the previous visit ended when the user was last seen, and that is `last_visit` from then until the next new visit.
So moving between pages, or a short break, doesn't empty "since you were last here", and a night away counts from when the user left.
`last_visit` is null until the user has had a visit before this one; the dashboard then counts from 24 hours ago.

```ts
type Dashboard = {
  since: string;              // what "since you were last here" counts from: `since` given, else `last_visit`, else 24 hours ago
  last_visit: string | null;
  // The owner's work sessions' proposals (not deleted sessions'), oldest first: every one still to be decided
  // (`in_review`, `changes_requested`, `pending`), each `failed` in the last 7 days that its session hasn't followed
  // with another proposal and whose pull request (a merge's `repo` and `number`) hasn't since been seen merged or
  // closed, whose session hasn't settled since (the failure woke it, so settling again means it dealt with it) and
  // isn't archived, and each `executed` since `since` (by `decided_at`). `review` is its latest review round
  // (ADR 24), when it has one: `verdict` is absent while the round runs.
  proposals: (Proposal & { review?: { round: number; verdict?: "pass" | "changes"; summary?: string } })[];
  // `ask_user` questions not yet answered, oldest first: the question texts.
  questions: { id: string; session_id: string; questions: string[]; asked_at: string }[];
  // Sessions that failed since `since`: a turn that failed (`The turn failed`) or an agent that failed to start or
  // exited (the `notice`s of the transcript, kept in `session_failures` since this was added). One entry per session,
  // with its latest failure and how many it had.
  failures: { session_id: string; title: string; description?: string; at: string; count: number }[];
  // Pull requests the runtime opened for the owner's sessions (a stack's each) that it saw merged since `since`,
  // newest first; `title` as proposed.
  merged: { session_id: string; repo: string; number: number; title?: string; url: string; at: string }[];
  // Work items handed back unfinished since `since` (`wrap_up`, ADR 32) and still open, with the wrap-up's note,
  // newest first.
  unfinished: { id: string; graph_id: string; graph: string; title: string; note: string; session_id: string | null;
                repo?: string; branch?: string; at: string | null }[];
  // Work items done since `since`, newest first.
  done_items: { id: string; graph_id: string; graph: string; title: string; at: string | null }[];
  // Each session the lists above name, in its agent's own words: its `finish_session` summary (`source: "finish"`),
  // else its latest `report_done` summary to its parent (`"report"`), else its status line (`"status"`, ADR 35).
  // A session with none of them isn't in it.
  summaries: { [session_id: string]: { text: string; source: "finish" | "report" | "status"; at?: string } };
  // Your autopilot runs that stopped since `since`, newest first, to open each one's view; `digest` says it has one.
  runs: { id: string; graph_id: string; graph: string; started_at: string; stopped_at: string; stop_reason: string | null;
          digest: boolean }[];
  // Your sign-ins to MCP servers that have lapsed (ADR 21), each listed until you sign in again or delete it.
  sign_ins: { credential: string; definition: string; name: string; signed_out: { at: string; reason: string } }[];
  // Your credentials whose provider refuses them (Credentials, above), oldest first, until they work again or get a new secret.
  rejected: Credential[];
  run?: DashboardRun;         // with ?run=
};

type DashboardRun = {
  id: string; graph_id: string; graph: string; account: string; account_name?: string;
  started_at: string; ends_at: string; stopped_at?: string; stop_reason?: string; target?: string;
  sessions: string[];         // what it started or woke, its groomer and its digest session: what the lists above are limited to
  windows?: { from: string; to: string }[];  // the five-hour windows it went through: the one running as it started (or one
                              // starting with it) and each after, to its stop or now; absent on an endpoint, or for a run from
                              // before its quota was kept
  week?: { at_start: number; at_stop: number; spent?: number; reset_during: boolean };  // the account's weekly utilization
                              // as it started and as it stopped (or now); `spent` is the rise, absent when the week reset during it
  digest: { on: boolean; session_id?: string; text?: string; at?: string; error?: string };  // the settings' `digest` now,
                              // and the run's digest (Autopilot, "The digest")
};
```

**A run's view.**
With `?run=`, `since` is the run's start, and the lists (proposals, questions, failures, merged pull requests, unfinished items, sessions' summaries) are limited to `run.sessions`; `done_items` to the items the run started sessions for.
`summaries` has each of the run's sessions.
The web UI shows it at `/?run={id}`, from a run in the graph's past runs or one listed under "Since you were last here": the run's graph, account, start and stop and how it ended, its windows, how much of the week went, and its digest (rendered Markdown, or that its session is writing it, or why there's none) above the same sections as the home page, limited to the run's sessions and counting from its start.

The web UI's home page has the shape of the other pages, the session list in the sidebar, with the dashboard where a chat would be.
Below `md`, where there's no sidebar, the list follows the dashboard as "Other sessions", less the waiting and working sessions the dashboard has as cards (so its tag filter narrows only the rest); a run's view keeps the whole list, since its dashboard has only the run's sessions.
The dashboard's sections:

- **Needs you:** sessions waiting on the user (a question, a permission request, a highlight) as live cards; proposals to review in review order (oldest first, but a pull request whose base is another pending one's head after it; a stack's pull requests bottom-up), each with its review's verdict and its session's summary (below `sm`, only its title: its card, above, says the same), opening the review in place; failed proposals; lapsed sign-ins; and credentials their provider refuses (`rejected`), each linking to it in Settings to sign in again.
  Questions are answered in their session.
- **Running:** working sessions as live cards (`doing`, `queued`, `plan`, `status`; their sub-sessions folded under them), and proposals in review.
- **Since you were last here,** counting from `since`: how many proposals to review and questions to answer came since (each also marked new above), then unfinished items with their notes, failed sessions, and what's done (pull requests merged, proposals carried out, items done, and sessions whose agents declared them done since, with their `finished` summary), each with its session's summary.
- **Autopilot runs** that stopped since, each leading to its view (above), with its digest when it has one.
- Autopilot runs going, and what's ready to start in each work graph.

### GitHub's webhook

`POST /webhooks/github` takes GitHub's webhook deliveries ([#204](https://github.com/bo0tzz/sloppod/issues/204)), set up on a GitHub App as `docs/deploy.md` describes.
It and `GET /oauth/client` (below) are the paths outside `/api/v1` that act as no user, and the authenticating proxy lets it through without signing in: the runtime authenticates it itself.
A delivery is taken only if its `X-Hub-Signature-256` is the body's HMAC-SHA256 with the webhook secret of a GitHub App some user added (`PUT /api/v1/credentials/{id}/webhook-secret`, above; those of the App `X-GitHub-Hook-Installation-Target-ID` names, when the webhook is an App's), and only once by its `X-GitHub-Delivery` id, which is kept for 30 days.
Unsigned or signed otherwise gets `401`, one taken before `409`, one without a delivery id or JSON body `400`, and one taken `204`.

A delivery is only a hint, never taken as what happened, but for sessions' waits (see "Waits" below, which take a delivery's payload as what happened, from the GitHub Apps of their owner only): it makes what watches its repository look at GitHub at once, as it would at its next poll, rather than wait for that.
Deliveries are gathered for 2 seconds first, so a burst is looked at once.

`GET /oauth/client` is the client ID metadata document of sloppod as an OAuth client (ADR 21, 2026-12-08): authorization servers fetch it, so the authenticating proxy lets it through without signing in, and it acts as no user and reveals nothing but the document.
Its URL, `<publicUrl>/oauth/client`, is the client ID at every authorization server that takes one, so it must not change.
It's built from settings only (`publicUrl`, `oauth.clientName`), the same for every server and user: `{client_id, client_name, client_uri, redirect_uris: ["<publicUrl>/oauth/callback"], grant_types: ["authorization_code", "refresh_token"], response_types: ["code"], token_endpoint_auth_methods_supported: ["none"], token_endpoint_auth_method: "none"}`, with `Cache-Control: max-age=3600`; `404` without a public URL.
`GET /oauth/callback` is where a sign-in comes back (above): the user's browser, signed in, behind the proxy like the rest.

| Event | Looks again at |
| --- | --- |
| `pull_request`, `pull_request_review`, `pull_request_review_comment`, `pull_request_review_thread`, `issue_comment` on a pull request | that pull request: its watch (notices, the board), a stack set to merge with it as a layer, or it waiting to be on the default branch to merge, or a work item's link to it; and the undecided proposals on its repository |
| `check_suite` completed | the pull requests it names, or every one on the repository when it names none (one from a fork); and the undecided proposals there |
| `status`, unless pending | every pull request watched on the repository and every issue and pull request linked from a work item there; and the undecided proposals there |
| `push` | the undecided proposals on the repository (a pull request whose head was pushed hears of it as its own `pull_request` event) |
| `issues` closed or reopened | a work item's link to that issue |

Others are taken and ignored.
Polling stays as a backstop, since a delivery can be lost and GitHub sends none when a pull request comes to conflict with its base: once a repository's deliveries arrive (one in the last 6 hours), what's on it is polled every five minutes rather than every minute (pull requests' watches, undecided proposals, the issues and pull requests work items link to) or every 30 seconds (stacks and pull requests waiting to merge).
A repository without deliveries is polled as before.
A Forgejo sends this path its deliveries' signature too (`X-Hub-Signature-256`), so one that comes with `X-Forgejo-Event` or `X-Gitea-Event` is refused here (`400`): it goes to its own path.

### A Forgejo's webhook

`POST /webhooks/forgejo` takes the deliveries of a Forgejo's webhooks ([ADR 40](adr/0040-forges.md)), set up on its repositories or organizations as `docs/deploy.md` describes.
Like GitHub's, it acts as no user, and the authenticating proxy lets it through without signing in.
A delivery is taken only if its `X-Forgejo-Signature` is the body's HMAC-SHA256, in hex alone, with the webhook secret of a Forgejo some user added (`PUT /api/v1/credentials/{id}/webhook-secret`, above), compared in constant time.
Each user sets their own secret, so a delivery speaks only for the owner of the credential whose secret signed it, and only of a repository that credential's token reaches (its `repositories`, or any on its host for one that reaches more than were listed).
Its `repository` (or, for its CI's runs and jobs, the run's) is named `<host>/<full_name>`, the host taken from its `html_url`, and one that no signing credential's token reaches on that host gets `401`: one user's secret can't speak for a repository they don't reach, another host's, or GitHub's.
It's taken only once by its `X-Forgejo-Delivery` id on that host, kept for 30 days.
Unsigned or signed otherwise gets `401`, one taken before `409`, one without a delivery id, a JSON body or a repository `400`, and one taken `204`.
It fires only the waits of the sessions of the owners whose credential signed it, and has what follows pull requests, proposals and work items' links on its repository look again sooner, each through its own session's or owner's token, as at a poll: a delivery one user forged can make another's look early, never tell them anything.
Unlike GitHub's, it doesn't slow polling of its repository down, since it can't stand for every watcher there hearing of what changes.

| Event (`X-Forgejo-Event`) | Looks again at |
| --- | --- |
| `pull_request` (which covers its pushes, labels and assignees), `pull_request_approved`, `pull_request_rejected`, `pull_request_comment`, `issue_comment` on a pull request | that pull request, as for GitHub's |
| `workflow_run_` and `workflow_job_` `success`, `failure`, `cancelled` or `skipped`, `action_run_success` and `action_run_failure` | every pull request watched on the repository, as for GitHub's `status`: a Forgejo sends no event for a commit's status, so its own CI's finishing stands for them, and others' statuses are only seen by polling |
| `push` | the undecided proposals on the repository |
| `issues` opened, closed, reopened, or with its labels changed | a work item's link to that issue |

## ACP at `/acp`

A WebSocket carrying [ACP](https://agentclientprotocol.com) JSON-RPC 2.0, one message per text frame.
The runtime is the agent from the UI's point of view.
ACP `sessionId`s are runtime session IDs.
Sessions are created through REST, not `session/new`.
`session/prompt` and `_sloppod/edit_message` take a W3C `traceparent` in `_meta`, where ACP reserves it: the runtime writes a `sloppod.acp.prompt` span under it, which the turn that takes the message links to, or links that turn to the connection's span without one.
It isn't passed on to the agent, which gets the runtime's own.
Like any write through the REST API, a browser can only open it from sloppod's own pages: a request whose `Origin` is neither the scheme and host it was made to (`X-Forwarded-Proto` and `X-Forwarded-Host`, or `http` and `Host`) nor one of `SLOPPOD_ALLOWED_ORIGINS` gets 403.
Clients that send no `Origin`, like `sloppodctl`, are unaffected.
A connection can be to any replica of the runtime ([ADR 38](adr/0038-several-runtime-replicas.md)).
It follows each session it has loaded at the replica that owns the session.
When the owner changes, it carries on from the last update it sent: the updates recorded in between, then `_sloppod/queue`, then the open permission requests and questions again.
Before those, each request it sent before gets `_sloppod/permission_resolved` by its `requestId`, since the new owner numbers them anew.
The UI sees a pause, not a reload, unless it missed more than a page of updates or the owner can't be found for a minute: then the connection is dropped, and the UI reconnects and loads the session again.

UI → runtime:

| Method | Notes |
|---|---|
| `initialize` | Returns the agent's capabilities, including `_meta.steering`. |
| `session/load` `{sessionId, cwd: "/", mcpServers: [], _meta?: {sloppod: {after}}}` | Replays the latest of the session's history (up to 2000 updates) as `session/update` notifications, then responds. When there's older history, the response's `_meta.sloppod.historyBefore` says where it ends; ask for it with `_sloppod/history`. A UI that already has some of the history — a reconnect, or a session it switched away from and back to ([#93](https://github.com/bo0tzz/sloppod/issues/93)) — sends the highest sequence it has as `_meta.sloppod.after`, and is then sent only what came after that one, rather than the latest page all over again ([#449](https://github.com/bo0tzz/sloppod/issues/449)). The response says which of the two it got, as `_meta.sloppod.resumed`: `true` when what came back is only what the UI was missing, so it joins it onto what it has, and `false` when it's the latest page as above — which is also what a UI is sent when `after` is a sequence the log doesn't hold any more (an older one that was dropped, or one that was never this session's), or when more than a page of updates came after it. A resumed response carries no `historyBefore`: the updates begin where the UI's own copy ends, so the boundary for older pages is still the one it holds. From then on the connection receives that session's live updates. Several sessions can be loaded on one connection. The web UI opens one `/acp` connection for the whole app, shared by the session list, the usage meters and the open session (it loads the session it shows and closes it again when it moves on), and fetches its state once whenever that connection comes up: nothing polls the server. Switching back to a session it opened recently shows its chat at once, from what it kept of that session beside the view, and the load that follows catches it up with what came in meanwhile; a session it hasn't opened shows a spinner only once the load is slow enough to be worth saying so ([#93](https://github.com/bo0tzz/sloppod/issues/93)). It asks for the page before by itself as the reader reads up towards it — no button, and never on opening, since reading is what calls for it — a spinner at the top of the chat while one is on its way, "Start of the session" once there is no more, and a retry at the top if one can't be read; what the reader is looking at stays where it is as the page goes in above (measured on the row they are in, since rows off screen are laid out at a guess until they come near, [#446](https://github.com/bo0tzz/sloppod/issues/446)). |
| `session/close` `{sessionId}` | The UI is done with a session: its events and requests stop coming on this connection (what it left open waits in the runtime and comes with the next load). Responds `{}`. |
| `_sloppod/history` `{sessionId, before}` | The page of history before `before` (up to 2000 updates), oldest first: `{updates: SessionUpdate[], at: string[], seqs: number[], before}`, where `at` holds when each update was recorded (RFC 3339, in step with `updates`), `seqs` holds each one's sequence number the same way — one sequence serves every session, so a session's own numbers have gaps where other sessions wrote in between, and a UI joining a page onto what it already has needs those rather than a count — and `before` is the sequence number to ask for the page before it, or `null` once there's no more. For a loaded session. |
| `session/prompt` `{sessionId, prompt: ContentBlock[]}` | Starts a turn. The prompt can carry `image` blocks (base64 `data` and a `mimeType`) when the agent says it takes them (`initialize`'s `agentCapabilities.promptCapabilities.image`); the runtime passes them through as they are. The web UI scales an image down to 1568 px on its longest side, re-encodes one over 3.5 MB (the model API's 5 MB limit once base64-encoded), and sends at most 10 per message. A message that's only an http(s) link becomes the image there when it is one, fetched through `POST /api/v1/image-link` and prepared the same way, with the link as the block's `uri`; a link to something else goes as text, as does one that can't be fetched, and the UI says why. Any other file (and an image, when the agent doesn't take them) goes as a link to it in the session's workspace: uploaded first (`POST /api/v1/sessions/{id}/uploads`, at most 25 MB), then linked with `{type: "resource_link", _meta: {sloppod: {upload: <its id>}}}`, at most 10 per message (an invalid-params error otherwise, or for an id that isn't a file uploaded to this session). The runtime replaces each such block with `{type: "resource_link", uri: "file://<path>", name, mimeType, size, _meta: {sloppod: {upload}}}`, whatever else the block said, and that's what's echoed and recorded: the message holds the link and the file's name, type and size, never its content (what the agent later reads from the file is in its transcript like any other output). Its path is `~/uploads/<id>/<name>` (under `/workspace/home/uploads`), in a directory of its own named by its id, so no other file takes it; the name is the file's, made safe (ASCII letters, digits, `.`, `-` and `_`, no leading dot, at most 100 bytes). The runtime keeps the content in its blob store (ADR 34) until, right before a prompt or steer that links it reaches the agent, the session's supervisor writes it there (ADR 17), including for one queued while the pod was starting, disconnected or parked (it wakes a parked session like any prompt) and across a runtime restart. If a different file is at that path in the pod already, it isn't written over, and the agent hears that the file didn't arrive. A file written once isn't sent again, and its content leaves the blob store. A link that drops meanwhile leaves a prompt kept for the next; a steer errors, as any steer whose link drops does, for the UI to send again (its files are written then). A file that can't be written (a pod whose supervisor is older than uploads, a full volume) reaches the agent as a line saying it didn't arrive and why, and the log shows that as a notice. claude-agent-acp and codex-acp both give the model a `resource_link` as a Markdown link to its path, which the agent reads from disk. The web UI checks both caps before uploading and says which file is over, and shows each linked file in the message as a chip (its type, name and size), with no preview. Responds `{stopReason}` when the turn ends. While the agent isn't up (`starting`, `disconnected`) the prompt is queued: it's echoed right away, everything queued runs as one turn once the agent is ready, and each queued request responds when that turn ends. While a turn is running, the prompt waits behind it instead: it isn't echoed yet, it shows in `_sloppod/queue`, and everything waiting runs as the next turn when this one ends (echoed then). A prompt or steer that reaches the agent 30 minutes or more after it was last heard from, or on a later date (in the owner's timezone), leads with a line for the agent only, not echoed or recorded: `[sloppod: it's 2026-10-27 16:40 CET, 3 hours since the last message]`, in the owner's timezone. After a runtime restart, the gap counts from the session's `active_at`. Queued prompts and notices survive a runtime restart: they're kept until the agent answers the turn that takes them (or, after a restart, still has it open), then run once the agent is back (or wake a parked session; for notices, see "News wakes a parked session"); a prompt request pending across a restart gets no response, since its connection is gone, but its turn shows in the transcript. The same holds when the agent's link drops before the agent answers a turn: what the turn carries, including a prompt that started it directly, stays kept, and the next link says whether the agent has it; if not, it runs again, logged once, led again by the notes that rode along with it (a seen highlight, information-only news, the line saying its `finish_session` was taken back); if it has it, they are not told twice. A turn the agent finished whose answer the drop lost is no longer open, so it runs again, notes and all. Its pending `session/prompt` requests respond with an error saying it's kept. With `_meta.sloppod.messageId` (a UUID), the message is echoed, and queued, under that id, so a UI whose connection dropped before the response can tell from the next `session/load` whether the message arrived, and send it again if not. A prompt whose `messageId` the session already has, recorded or waiting in the queue, doesn't run again: it answers `{stopReason: "end_turn", _meta: {sloppod: {alreadyReceived: true}}}` right away. A UI can't always tell from what it loaded, since it only has the latest of a long history. `_session/steering` takes the same. |
| `session/cancel` `{sessionId}` (notification) | Cancels the running turn. The runtime answers the turn's open permission requests and questions as cancelled (the client needn't, unlike plain ACP) and sends `_sloppod/permission_resolved` for them; `ask_user` questions stay open. Messages still queued for an agent that isn't up stay queued. The runtime cancels a turn by itself when the agent goes silent after the turn's last model call ([#633](https://github.com/bo0tzz/sloppod/issues/633): claude-agent-acp sometimes never answers a `session/prompt` whose work is done, so the session would show `working` until someone pressed Stop): once a model cycle has ended (the `usage_update` with a `cost` that the adapter sends for each of Claude Code's results) and the agent has sent nothing since that says work goes on, with none of its work in flight (no tool call or compaction under way, no open permission request or question, no background task in its own process such as a Workflow or background Agent, and none of its commands running by its supervisor's count), for the cluster's `session.settleSilentTurnAfter` (3 minutes by default; `off` turns it off). The count starts no earlier than the last time any of that was seen, a command by the supervisor's reports, a request or question as it opened or closed; a steer into the turn ends the silence, and the next model cycle's end starts it again. It goes on across a reconnect of the agent's link, unless a background task of the agent's own was running (the new link can't tell when it ends), and a hub's cancel that went on the old link goes again once the new one shows the prompt still silent with nothing in flight (an answer there is still to the hub's cancel); a prompt adopted after a runtime restart, which didn't see its silence begin, waits for its next model cycle to end. The cancel goes to the turn's own prompt, and the `cancelled` it ends with counts as ended, not stopped: no `Stopped` notice, and the turn-end judgement runs as after any other. A Stop of the user's, before or after it, makes the turn stopped: it ends with the `Stopped` notice, and the hub sends no cancel of its own. Each is counted as the `sloppod.turn.force_settled` event, `sloppod.turn.cancel: answered` once the turn has ended; an agent that hasn't answered the cancel a minute on is counted `unanswered`, and its turn waits for a Stop as before. When that answer comes on the link the prompt was sent on, the turn's `sloppod.turn` span ends `force_settled`. An agent whose usage never carries a cost isn't settled this way. |
| `_sloppod/steer_queued` `{sessionId, id}` | Moves a message waiting behind the running turn into it, as a steer (not an edit waiting with `edits`, which runs as a turn of its own once the turn it stopped ends: steering one errors with `conflict`) (echoed with `_meta.sloppod.steering`), and responds once the agent has it; its `session/prompt` request then responds too. Until then the message is kept with the session's queue, shown in `_sloppod/queue`'s `steering` rather than its `messages`, and not echoed; a `session/prompt` sent again with its `messageId` meanwhile answers `alreadyReceived`. If the steer can't be delivered (the agent isn't up, its link drops, the agent errs), it errors, and the message goes back to its place in `_sloppod/queue`, its `session/prompt` request still waiting; it runs at once if the agent is idle by then. A runtime restart in between leaves it kept: delivered if the agent still has the steer open and takes it, otherwise back at the front of the queue. |
| `_sloppod/remove_queued` `{sessionId, id}` | Takes a message waiting behind the running turn out of the queue without running it, e.g. so the user can edit it, and responds `{prompt: ContentBlock[]}` with what it held. Its `session/prompt` request responds `{stopReason: "cancelled"}`, as does a `session/prompt` sent again with its `messageId` by a UI that lost its connection before hearing so, even across a runtime restart. Like `_sloppod/steer_queued`, it errors if the message isn't queued any more. |
| `_sloppod/edit_message` `{sessionId, messageId, prompt: ContentBlock[]}` | Replaces the user's latest message, `messageId`, with `prompt` ([#47](https://github.com/bo0tzz/sloppod/issues/47)). It's taken only for the session's latest message from someone other than the agent, when that is the user's own: not a steer, nor a notice. Nothing may wait behind it either: a message in `_sloppod/queue`, a steer, or a notice reserved for the agent. Otherwise it errors with `conflict` (`-32004`). The web UI offers it as Edit on that message, puts the text in the box, and sends the box with this. For now the edit is a correction (ADR 9, 2026-12-09 note). If the message's turn is still running, the runtime cancels it, as `session/cancel` does. Then it sends the new text as a message, recorded with `_meta.sloppod.edits` set to the id of the message it replaces. Toward the agent, the message leads with a line that isn't recorded: `[sloppod: the user edited their previous message, and this replaces it: answer this version. Anything you did for the earlier one (files, commits, proposals) is still there]`. The agent's context keeps the earlier message and its reply. Otherwise it's taken as `session/prompt` takes a message: it waits behind the cancelled turn until that ends, it moves a pending model first, and it responds `{stopReason}` when its turn ends. It takes `_meta.sloppod.messageId` the same way, and one sent again under it answers `alreadyReceived`. |
| `_session/steering` `{sessionId, prompt: ContentBlock[]}` | Delivers a message into the running turn. Before the agent is up it joins the queue like a prompt and returns `{outcome: "queued"}`. Otherwise it responds once the agent has it, and is echoed (with `_meta.sloppod.steering`) then; until then it's kept with the session's queue, so a runtime restart in between delivers it rather than losing it, and shown in `_sloppod/queue`'s `steering`. If it can't be delivered it errors and isn't echoed or kept, for the client to send again. |
| `session/set_config_option` `{sessionId, configId, value}` | Changes one of the session's config options from the load response's `configOptions`, e.g. `model`. Responds `{configOptions}`. The session keeps its model across restarts. A change to or from an endpoint's model (#461) is recorded by the runtime as the session's `pending_model` and made before its next message, starting the agent again on a new pod (see "Endpoint models"); it responds `{}`. |

Sessions always run in their agent's most autonomous mode, Claude Code's `bypassPermissions` or Codex's full access: the sandbox and the session's grants bound what any tool call can reach.
Mode isn't configurable.
Claude Code starts in it (`permissions.defaultMode` in its `settings.json`), and a resumed session is switched to it with `session/set_mode`.
Nothing inside the pod judges a tool call any more: until 2026-12, sessions ran in Claude Code's auto mode, whose classifier took about 5% of agents' time and sometimes refused what the grants allowed.
Claude Code's hooks (below) and its disallowed tools still apply in this mode.
Claude Code still asks about the few actions no mode approves by itself, such as `rm` of a critical path; those reach the user as permission requests.

A few shell commands that go wrong without the agent noticing are refused before they run, with what to do instead (#339): blanket staging (`git add -A`, `--all`, `-u`, `.`, `:/`, and `git commit -a`/`--all`), which sweeps build output and scratch files into commits; reading one file from GitHub (`gh api` of `/repos/<owner>/<name>/contents/…`, `/readme` or `/git/blobs/…`, `gh browse` of a path, and `curl`/`wget` of `raw.githubusercontent.com` or of github.com's `…/raw/…` and `…/blob/…`), which the agent clones the repository for instead; `pkill`, whose pattern matches the tool's own wrapper shell and kills it; `pgrep -f` as a wait condition (in an `until`/`while` loop, a background task or a monitor), which always matches the watcher's shell and never ends; and detaching inside a background task (`nohup`, `setsid`, `disown`, `&` without `wait`), which ends the task at once with nothing watching the real work.
For Claude Code that's a `PreToolUse` hook on `Bash` and `Monitor` in its `settings.json`, running `sloppod-supervisor guard`, which reads the call and exits 2 with the reason to refuse.
These prevent mistakes and aren't a boundary ([ADR 11](adr/0011-enforcement-at-the-pod-boundary.md)): the check reads the command roughly, and lets through anything it can't read.
Codex has no such hook; its reviewers don't stage, commit or run background tasks, and a Codex work agent would need its own rules (its execution policy can forbid command prefixes like `pkill` and `git add -A`, but not the ones that depend on how the command is run).

Runtime → UI:

| Method | Notes |
|---|---|
| `session/update` | Standard ACP updates: `user_message_chunk`, `agent_message_chunk`, `agent_thought_chunk`, `tool_call`, `tool_call_update`, `plan`, `available_commands_update`, `config_option_update`, compaction reports, and `notice` (`{severity, title, description, resume?}`, e.g. why the agent failed to start, recorded once per distinct failure, or which of its commands parking the session ended). A turn that was stopped (`Stopped`) or failed (`The turn failed`, with the error) is marked with one too, `resume: true` (#406): the web UI shows a Resume button on it while it's the last thing in the transcript and no turn runs, which sends "Carry on where you left off." as a message. A turn that hit the usage limit isn't marked: it carries on by itself. Prompts sent by any UI are echoed as `user_message_chunk` with a `messageId` per prompt, so every viewer sees them; steers carry `_meta.sloppod.steering: true`, notices to the agent (see Proposals) `_meta.sloppod.notice: true`, and an edit of the user's latest message (`_sloppod/edit_message`) `_meta.sloppod.edits` with the id of the message it replaces. The web UI folds that message, and everything after it up to the edit, under the edit, behind an "edited" marker that unfolds it. Cards the user acts on (a highlight, a secret request, text to copy, a permission request still waiting) stay in the chat where they were rather than fold: what they ask for doesn't go away with the message. |
| `session/update` `_meta.sloppod.seq`, `_meta.sloppod.at` | On every `session/update`, live and in the replay of `session/load`: the update's place in the session's log, which a read position counts in (above), and when it was recorded (`session_events.created_at`, RFC 3339 to the second, in UTC). Live updates go out in the order of their places, also when several are recorded at once ([#64](https://github.com/bo0tzz/sloppod/issues/64)). The web UI shows a message's time on hover, as HH:mm in the user's timezone setting (with the weekday when it isn't today and the date from a week on), from the first chunk of the message. |
| `session/request_permission` (request) | Sent to every UI that has the session loaded, including requests still open when a UI loads the session (after the `session/load` response). The first answer wins. |
| `elicitation/create` (request) | The agent asks the user something, e.g. with `ask_user` (below). Delivered like a permission request. Params: `{sessionId, mode: "form", message, requestedSchema, toolCallId?}`; the schema is an object of primitive fields (below). Answer `{action: "accept", content}`, `{action: "decline"}` (skip: the agent is told the user didn't answer) or `{action: "cancel"}`. |
| `_sloppod/queue` `{sessionId, messages: {id, prompt, edits?}[], steering: {id, prompt}[]}` | The messages waiting behind the running turn (`messages`; one with `edits` is an edit from `_sloppod/edit_message`, waiting for the turn it stopped to end, with the id of the message it replaces), and the user's steers on their way to the agent (`steering`: from `_session/steering` or `_sloppod/steer_queued`, sent but not yet taken, so not echoed yet; an agent that's busy or stuck can hold one for minutes), sent whenever either changes and when a UI loads the session. A steer leaves `steering` once the agent takes it (and it's echoed), when it goes back to `messages` because it couldn't be delivered, or when the agent asks for it as a turn of its own (echoed then, as a prompt). The web UI shows each as steered in and waiting for the agent, above the queue. Notices the runtime steers in aren't listed: they're in the chat already. |
| `_sloppod/permission_resolved` `{sessionId, toolCallId, requestId}` | Sent to every UI, including the one that answered, once a permission request or question is answered or cancelled. `requestId` is the JSON-RPC id the request had on this connection. |
| `_sloppod/quota` `{credentialId, quota: Quota \| null}` | One of the owner's quotas changed (see Quotas): `quota` as it stands now, or `null` once the credential is gone. Sent on every connection of the owner, with or without a session loaded. A connection that falls behind is dropped, so its UI reconnects and fetches them all, as is every connection to a replica of the runtime that may have missed what another replica told it ([ADR 38](adr/0038-several-runtime-replicas.md)). |
| `_sloppod/spend` `{}` | What the owner's sessions on endpoint models spent changed (see Spend): read `GET /api/v1/spend` again. Sent on every connection of the owner, whatever session it has loaded. |
| `_sloppod/session` `{session: Session}` | The session's phase, title, repository or grants changed, the agent's running commands (`commands`, `command_lines`), what it's doing (`doing`, a push a second at most) or the messages queued behind its turn (`queued`), or what waits on the user (`waiting`: a proposal made, decided, withdrawn or carried out, a question asked or answered, a permission request opened or resolved). Sent on every connection of the owner for any of the owner's sessions, with or without it loaded, so a session list follows them without fetching; a connection that falls behind is dropped, so its UI reconnects and fetches the list, as is every connection to a replica of the runtime that may have missed what another replica told it. Changes made on another replica arrive the same way. A connection that has the session loaded may get it twice. |
| `_sloppod/proposal` `{proposal: Proposal}` | A proposal for a loaded session was created or changed. |
| `_sloppod/highlight` `{highlight: Highlight}` | The agent highlighted something for a loaded session, or the user marked one seen or put one off until later, or the runtime brought a snoozed one back (so another tab shows it). Any of these also changes the session's `waiting.highlights`, which `_sloppod/session` carries to every connection of the owner. |
| `_sloppod/secret_request` `{secret_request: SecretRequest}` | The agent asked a loaded session's user for a secret, or took the request back, or the user sealed or declined it, or the pod wrote the sealed file (ADR 36). It also changes the session's `waiting.secrets`. |

### Work done

`GET /sessions/{id}/work-done` is the log a session's right sidebar shows ([#205](https://github.com/bo0tzz/sloppod/issues/205)): what its carried-out (`executed`) proposals did to which issues and pull requests, from their results.
One entry per item, newest (by when the last thing was done to it) first:

```ts
type WorkDone = {
  repo: string;            // owner/repo, lower case
  number: number;
  kind: "pull_request" | "issue";
  title?: string;          // as a proposal gave it (a pull request opened, an issue filed, a retitle); absent for an item only updated without a retitle
  url: string;
  did: string[];           // in order, without repeats: "opened" (a pull request or a stack's), "filed" (an issue), then what updates did: "commented", "closed", "reopened", "marked ready", "retitled", "body replaced", "relabelled"...
  at: string;              // when the last of it was carried out
  state?: { state: "open" | "merged" | "closed"; checks?: "success" | "failure" | "error"; failing?: string[] };  // a pull request the runtime watches, as it last saw it (`pull_watches`, Proposals above)
};
```

### Read position

Where the user has read up to is kept per user and session in the runtime ([#48](https://github.com/bo0tzz/sloppod/issues/48)), so it follows them between a browser and a phone.
It's counted in events: each `session/update` carries its place in the session's log as `_meta.sloppod.seq` (live and in the replay of `session/load`).
A UI reports the seq of the last event it has scrolled past, the bottom of what's on screen, with `PUT /sessions/{id}/read` (the web UI a moment after scrolling, not on every scroll); the runtime keeps the highest it's told, and when it moves pushes the session (`read_seq`) as `_sloppod/session` to all of the user's connections.
The web UI marks the first item after it with an "Unread" bar while there's something unread, opens a session at that bar with a little context above it (at the bottom when nothing is unread), and keeps the bar where it was while the reader is scrolled up.
Older history carries its own sequence numbers too (`_sloppod/history`'s `seqs`), so what the reader reads into the past counts as read.
A page that isn't being looked at reports nothing: while it is hidden (`document.visibilityState` isn't `visible`) or its window isn't focused (`document.hasFocus()` is false), the web UI still follows the bottom as output comes in, but what scrolls past counts as unread, and the bar marks where it was left.
When the reader is back, the bar stays for a moment (1.5 s) before what's on screen is reported as read, so a glance doesn't mark a session read on every device.
Focus counts as well as visibility because a window behind another is still visible; a reader who watches one window while typing in another isn't counted until they click it.

A session also carries the seq of its agent's last message (`reply_seq`), kept as each `agent_message_chunk` is recorded and pushed (`_sloppod/session`) a moment after it, so a list of sessions can tell which have a reply the user hasn't read without loading them: tool calls, notices and the user's own messages don't move it, so a riding note or a command's output doesn't count as something to read.
Sessions from before it was kept have none until their agent says something.
The web UI marks such a session with a dot, in any section of the list, and keeps it with the running ones whatever its phase, parked, settled or archived, until it's read, as it does one with something waiting in it; parking and settling go on as before, and only where it's listed changes.
A session's menu has Mark as read, which reports its `reply_seq` as read.

### Questions

Agents ask the user questions with sloppod's `ask_user` tool, which doesn't wait for the answer ([ADR 4](adr/0004-asynchronous-interaction.md)); Claude Code's own `AskUserQuestion`, which would stop the turn, is turned off.
The runtime sends the question to UIs as an `elicitation/create` request like any other, but nothing waits on it: the session doesn't go `waiting`, a cancelled turn or an agent reconnect leaves it open, and the answer reaches the agent as a notice (`sloppod: the user answered your question: …`), or that it was dismissed; either names the questions.
Either kind arrives as one form with two fields per question, in order: `question_<n>` and `question_<n>_custom`.
Each carries its own id in `_meta.sloppod.questionId`, the same every time it's sent, so a UI can tell a question sent again (after a reconnect, say) from a new one that looks the same.
An agent takes back a question that no longer applies (the user answered it in the chat, or it decided otherwise) with `withdraw_question {id, reason}`, `id` being what `ask_user`'s result named (`Asked (question <id>)`; the same id as `_meta.sloppod.questionId`): the question closes for the UIs (`_sloppod/permission_resolved`), stops counting in `waiting.questions`, is forgotten (it isn't restored after a restart) and the chat shows a notice, `Withdrawn: <reason>`.
The agent is told nothing, as nothing answers it; withdrawing a question that was answered or withdrawn already is an error.
Questions not yet answered survive a runtime restart: they're kept until answered and shown again once the runtime is back, like an agent's open permission requests, which the agent itself keeps open across the restart.

An MCP server asks the same way when something it's doing needs the user (*elicitation*, [#481](https://github.com/bo0tzz/sloppod/issues/481)): the agent forwards the server's request as an `elicitation/create` request too, one shape with a form (`mode: "form"`, `message`, `requestedSchema`) and one that asks for a link to be opened (`mode: "url"`, `message`, `url`, `elicitationId`).
The user sees it as the same card, counted in the same `waiting.questions` and in the same place in the session list.
It is the one that waits: the session goes `waiting`, the agent's turn is held until it's answered, and the answer is the ACP response (`{action: "accept", content}`, `{action: "decline"}` or `{action: "cancel"}`) rather than a notice.
A URL elicitation has nothing to fill in: the user opens the link in a new tab — its host shown prominently, with the whole URL under it, since it comes from the server — and Done or Decline answers it.
Either mode carries an id of sloppod's own, `_meta.sloppod.cardId`, unique in the session and the same every time the request is sent, which is what a UI tells a request sent again (after a reconnect) from a new one by: the server's own `elicitationId` isn't one to key on, since two servers can choose the same.
A URL one the server finishes itself — the user opened the link and did what it asked for there — is over without an answer: the agent passes the server's `elicitation/complete` on, and the runtime closes the card for every UI, stops counting the question in `waiting.questions`, answers the agent's request with `{action: "accept"}` if it's still open (the user did complete it, through the link), and records a notice, so a card that goes isn't the only sign.
That happens only for a question whose `elicitationId` no other open question answers to: the id is the server's to choose and the notification carries nothing else about it, so an id two open questions share is left for the user rather than settled for the wrong server.
The runtime tells the agent it may ask one: `client_capabilities.elicitation` `{form: {}, url: {}}` for both Claude Code and Codex, whose adapters forward a server's question only for what has been advertised, and answer the server themselves otherwise.
The card says where a question is from: `<server> asks` when the runtime can tell, which it works out from the tool call the question belongs to (the call the request names, or the one MCP call in flight — the adapters don't name a server on the request itself), and "A tool asks" when it can't.

- `question_<n>` is `{type: "string", oneOf: [{const, title, description?}]}` for a single choice, or `{type: "array", items: {anyOf: [{const, title, description?}]}}` for several.
  `title` is the question's short header; `description` holds the question text when there are several questions (with one, it's the `message`).
  An option's `_meta["_claude/askUserQuestionOption"].preview` may carry a preview (Markdown/code).
- `question_<n>_custom` is a free-text "Other" answer: for a single choice it's the answer when nothing is picked, or a note on the pick; for several it's added to them.
- Nothing is required.
  `content` maps field keys to the picked `const` (or array of them) and the typed text.
- A server's form uses the same primitive field types: `string` (optionally with `oneOf`/`enum`), `number`, `integer`, `boolean`, and arrays of enums.
  Its fields are the server's own, not `question_<n>`.
- `_meta.sloppod.questionId` is on an `ask_user` question, as above; `_meta.sloppod.cardId` on a tool's question, its id of sloppod's (see above); `_meta.sloppod.server` on an elicitation the runtime could credit to one of the session's MCP servers.

### Highlights

An agent puts something in front of the user with sloppod's `highlight {text}` tool instead of writing it as an ordinary reply ([ADR 4](adr/0004-asynchronous-interaction.md)), for what would otherwise get lost: something they have to do that isn't a decision, a serious finding they didn't ask about, or the answer to something they asked once other work has buried it.
`text` is Markdown, a few lines, up to 2000 characters.
The call returns at once.
The agent can take a highlight back with `retract_highlight {id, reason}`, `id` being what `highlight`'s result named (`Highlighted (highlight <id>)`), when it turns out wrong or no longer applies (if it changed: retract it and highlight the new state): `retracted_at` and `retraction_reason` are set, it leaves the "for you" list and `waiting.highlights`, and its card stays in the chat, muted, saying `Retracted: <reason>`; the change is pushed like seen is (`_sloppod/highlight`).
Only the session that made it can, and only while the user hasn't marked it seen: retracting a seen one is an error that says the user has already seen it, as is retracting one twice.
A highlight is kept (it survives a runtime restart and a reload) and stays open until the user marks it seen in the UI (`POST /sessions/{id}/highlights/{highlight}/seen`), however much the agent has done since; marking it seen starts no turn, and the agent hears which ones the user has seen with its next turn rather than at the moment ([#462](https://github.com/bo0tzz/sloppod/issues/462)): one note, `sloppod: the user has seen your highlight <id>: <its first line>`, leading whatever is sent next — the user's next message, a notice, a steer — with the lines of any others that were seen meanwhile.
Keeping that note is the session's queue's doing: it waits there, and so through a restart, but it starts no turn and wakes no parked session by itself.
The user can put one off instead ([#467](https://github.com/bo0tzz/sloppod/issues/467)) with `POST /sessions/{id}/highlights/{highlight}/snooze` `{until}`, an RFC 3339 time: while that's ahead it stops counting in `waiting.highlights`, so the session isn't waiting on them for it.
The runtime's own check (every minute, and at startup) brings it back at that time: `snoozed_until` is cleared and it's pushed as `_sloppod/highlight` and `_sloppod/session` like any change to what waits, still without starting a turn or telling the agent.
Snoozing isn't seeing it — a snoozed highlight counts as not seen, so the agent can still retract it — and there's no unsnooze: it is either marked seen or comes back by itself.
The UI's choices (an hour on, this evening at 18:00 — tomorrow evening, and said so, once 18:00 has gone — tomorrow at 09:00, next Monday at 09:00) are worked out in the user's timezone from Settings ([#253](https://github.com/bo0tzz/sloppod/issues/253)), as the UI holds it since reading or saving the settings, so a timezone chosen since is the one it uses, and it keeps snoozed ones in a collapsed "Snoozed (N)" group in the sidebar under what waits, where each shows its text, "until …", Seen and Snooze again, the time read in that same zone — as it is on the card in the chat, which says "Snoozed until …".
Any number can be open at once, and the session counts as waiting on the user ([#368](https://github.com/bo0tzz/sloppod/issues/368): `waiting.highlights`) while any is.
A UI lists them with `GET /sessions/{id}/highlights`, hears of new ones and of those marked seen, put off or brought back as `_sloppod/highlight`, and shows each as a card where the tool call is in the chat, and gathers the open ones in a "for you" list.
The call's result, which the agent's own tool call carries in the transcript, reads `Highlighted (highlight <id>). …`: that id is what ties the card to the highlight, since the runtime's tool handler isn't given the agent's tool call id (a call whose result carries no id, from an agent that doesn't pass results on, is matched by its `rawInput.text` to the first highlight of that text not matched yet).
Only a session the user talks to has the tool: sub-sessions ([ADR 27](adr/0027-sub-sessions.md)) and reviewers don't, and the prompt's section on when to use it goes only to the former.

### Text to copy

An agent gives the user something to paste elsewhere — a command to run, a value for a form or a config file — with sloppod's `copy_to_clipboard {text, label?}` tool ([#53](https://github.com/bo0tzz/sloppod/issues/53)).
A browser writes to the clipboard only on the user's own click, so the agent can't put it there itself: the UI shows the call as a card with the `label` (or "To copy"), the text (its first 8 lines, the rest behind "Show all"), and a Copy button that puts `text` on the clipboard exactly as given and then says it's copied, or that the browser refused.
The runtime keeps nothing and sends no event: the card is the agent's tool call in the transcript, an ACP `tool_call` of `copy_to_clipboard` (Claude Code names it `mcp__sloppod__copy_to_clipboard` in `_meta.claudeCode.toolName`, under the title `sloppod: copy_to_clipboard`; Codex titles it `mcp.sloppod.copy_to_clipboard`) whose `rawInput` is `{text, label?}` (Codex: `rawInput.arguments`), drawn once the call has `status: "completed"`; a failed or running call shows as a tool call.
So it stays in the chat, through a reload, to copy again later.
Nothing waits on it and the agent isn't told whether it was copied; its result says only `Shown to the user as a card with a Copy button (clip <id>)`.
`text` is up to 20000 characters and mustn't be blank; `label` is a few words.
Only a session the user talks to has the tool, as with `highlight`.

The agent takes a card back with `retract_clipboard {id, reason}` when what it gave turned out wrong or no longer applies ([ADR 4](adr/0004-asynchronous-interaction.md), the 2026-12-05 note): `id` is what `copy_to_clipboard`'s result named (`… (clip <id>) …`), and since nothing is stored, the runtime checks only that the session's own log holds that result, refusing any other id as `no such card of yours`; `reason` is a line.
The UI matches the retraction's completed call (its `rawInput.id`, or `rawInput.arguments.id` from Codex) to the card whose result names that id, and shows the card muted, its text struck through, with `Retracted: <reason>` in place of the Copy button.
The first retraction of a card is the one shown.

### Shown files

An agent shows the user a file from its workspace (a screenshot, a chart, a page it built) with sloppod's `show_user {path, title?}` tool, or a port it serves with `show_user {port, title?}` ([ADR 34](adr/0034-reaching-what-a-session-serves.md)), offered to work sessions and sub-sessions, not reviewers.
The session prompt tells agents to call it to show the user a file; reading an image with the agent's own Read tool no longer shows it outside the call (below).
`path` is absolute under `/workspace` or relative to the agent's working directory, confined to the workspace like every path the runtime takes from an agent (`sloppod_contracts::workspace_path`: no dot segments, and the supervisor opens it beneath the workspace root without following a symlink out of it).
The runtime reads the file at once over a stream from the pod, so a missing file, a directory or a path outside the workspace is refused in the tool's answer.
It then records it: one record per session and path, reused (its `title` replaced when one is given) when the same path is shown again, and answers `Shown (shown <id>). …`.
A file over 25 MB isn't copied, and the answer says it can be opened or downloaded only while the session runs.
For a port (1 to 65535; one of `path` and `port`, not both), the runtime opens a stream to it to check that something listens, refusing it with why when nothing does, and refuses it outright when previews are off (no preview domain).
It records one record per session and port, reused the same way, and answers `Shown (shown <id>). …`.

`retract_shown {id, reason}` takes one back when it was wrong or no longer matters: `id` is the shown id from `show_user`'s answer, a file's or a port's, and only one of the session's own records is taken (anything else is `no such shown item of yours`; one retracted already is `it's retracted already`).
The record stays, with `retracted_at` and the reason.
A file's copy is deleted, and every route below, the files host's included, answers `410` (`gone`).
A port leaves the session header's list, and the UI mints no more logins for it; a login it has already isn't ended, since the port may be shown again.
Showing the same path or port again afterwards makes a new record.

`GET /api/v1/sessions/{id}/shown` lists both kinds, oldest first: a file (`ShownFile`, with a `path`) or a port (`ShownPort`, with a `port`):

```
ShownFile: {id, session_id, path: string /* relative to the workspace root */, name: string /* the path's last segment */, title?: string,
 size: number, content_type: string, read_at: string, kept: boolean, pane: boolean, gone: boolean, created_at: string, retracted_at?: string, retraction_reason?: string}
ShownPort: {id, session_id, port: number, title?: string, created_at: string, retracted_at?: string, retraction_reason?: string}
```

`content_type` is decided by the file's magic bytes for PNG, JPEG, GIF and WebP, and by its extension otherwise (`application/octet-stream` for anything unknown, and for a file named like an image that isn't one).
`read_at` is when it was last read from the pod, `kept` whether a copy is kept, and `pane` whether the files host shows it (below) rather than sending it as an attachment, so whether it opens in the pane.
`gone` says the last open found the file gone from the running pod and served its copy, as of `read_at`; the next read that finds it clears it.

Reads are live but cached.
Each time a shown file is opened, the runtime reads it from the pod while the pod is up, saying what copy it has (its size and mtime), so an unchanged file comes back as only that.
It keeps the latest copy, up to 25 MB, in the blob store (`shown/<session>/<id>`), and updates `read_at`.
While the pod is parked, stopped or its link is down, or the file is gone from the workspace, the copy is served, with a `sloppod-copy-read-at` header giving when it was read; with no copy kept, that's `503` (`unavailable`), or `404` when the pod says the file is gone.
Each session keeps at most 100 MB of copies, deleting those opened least recently first.
A missing object means no copy is kept, whatever removed it (the cap, a lifecycle rule on the bucket, a lost bucket): the next read while the session runs keeps one again.
Purging a deleted session deletes its records and copies, and an hourly sweep (the `shown_copies` job) deletes copies whose record has gone.

Both routes are the owner's only (`404` for anyone else, and for a session that's deleted), and every file served carries `X-Content-Type-Options: nosniff`, `Content-Security-Policy: default-src 'none'; sandbox` and `Cache-Control: no-store`:

- `GET /api/v1/sessions/{id}/shown/{shown}` serves only PNG, JPEG, GIF and WebP, as their own `Content-Type`, with `Content-Disposition: inline`.
  Any other kind is `415` (`unsupported_type`).
- `GET /api/v1/sessions/{id}/shown/{shown}?download` serves any kind as `application/octet-stream`, with `Content-Disposition: attachment; filename="<ASCII fallback>"; filename*=UTF-8''<name>`.

With previews on, the session's files host, `https://<first 12 hex digits of the session id>-files.<domain>/<shown id>/<file name>`, serves each shown file for the pane, behind the same login as a port (`POST /sessions/{id}/previews` with `{files: true, path: "/<shown id>/<file name>"}`; a port's login doesn't open it).
It serves exactly the shown files: the name must be the file's own (percent-encoded), so a page's relative link to a file beside it is `404`.
It also serves the owner the files of the session's publications' snapshots under review, at `/published/<snapshot id>/<path>` (Published files below).
Raster images, SVG, HTML, CSS, PDF and JSON go with their own type, other text as `text/plain; charset=utf-8`, anything else as `application/octet-stream` with `attachment`; all with the preview `Content-Security-Policy`, `nosniff`, `Cache-Control: no-store` and `Referrer-Policy: no-referrer`.
Reads are the same live-but-cached reads as above, so a parked session's files still open there from their copies (with `sloppod-copy-read-at`); a retracted file is `410`.
Only `GET` and `HEAD`.
It also serves a shown file's viewer (ADR 34, 2026-12-24), for a file one of the UI's viewers takes (`ui/src/lib/viewers.ts`: STL, OBJ and 3MF in a 3D viewer, Markdown (`.md`, `.markdown`, `text/markdown`) rendered as a document), at `/_sloppod/view/<shown id>/<file name>[?theme=dark|light][&inline]`.
With `inline`, the page is laid out for a card: the 3D viewer leaves the wheel to the chat, and a document shows its top, still, and posts its height to the card (`{sloppodViewerHeight}`).
The name must be the file's own, as for the file itself.
The page is the same for every file, `text/html; charset=utf-8` with the preview policy, `Referrer-Policy: no-referrer` and `Cache-Control: no-store`, and reads nothing from the pod: its script fetches the file from beside it, `/<shown id>/<file name>`, and refuses one over its viewer's size cap (50 MB for models, 2 MiB for Markdown, counted as it reads) with a message.
The UI picks a viewer only for a file whose recorded size is within its cap; a larger one opens in the pane as the files host serves it.
Its scripts are at `/_sloppod/viewers/assets/<asset>`, from the viewers' build (`SLOPPOD_VIEWERS_DIR`, `/usr/share/sloppod/viewers` in the image), with `Cache-Control: private, max-age=86400`; anything else under either prefix is `404`.

The UI draws each completed `show_user` call whose result names a record it has loaded as a card in place of the call, out of any fold, fetching the records again when a `show_user` or `retract_shown` call completes.
A raster image shows inline from the first route and has a download; any other file is a card with its name (or `title`), size and type, and a download; a port is a card with its title or number.
With previews on (`/me`'s `previews`) and the session not archived, a port, a file the files host shows that isn't a raster image (its Open; `pane`) and a raster image (clicking it, full size) open in the pane beside the chat; without previews, a raster image opens full size in a dialog and a port says it opens only with previews.
With previews on, a file a viewer takes also shows in its viewer inline in the card (a Markdown document as a still preview at most 320 px tall, faded where it's cut off, whose click opens the pane), an iframe of the viewer page on the files host with `sandbox="allow-scripts allow-same-origin"` and its own login, in the UI's theme; it's framed only while the card is on screen or within 200 px of it, and dropped (with its WebGL context, which browsers cap at about 16) when it scrolls away, logging in again when it comes back.
Inline, the viewer leaves the wheel and vertical swipes to the chat's scrolling (it zooms only in the pane), and a retracted file's viewer page is `410`, as the file is.
Its Open opens the pane on the viewer page rather than the file; without previews it's a plain card.
The session header lists the ports shown and not retracted, to open again.
While the session is parked, stopped or disconnected, or the file is `gone`, the card says "as of <time>" (`read_at`).
The card learns of `gone` only when the records are next fetched (a file loading in the pane, a `show_user` or `retract_shown` call): an image shown inline, or full size in the dialog, doesn't fetch them.
A retracted one stays, muted, with `Retracted: <reason>` and nothing to open; a pane showing it closes.

The pane is an iframe on the preview origin with `sandbox="allow-scripts allow-same-origin allow-forms allow-downloads"`, `referrerpolicy="no-referrer"` and no `allow`.
A viewer's page there also gets `allow-popups allow-popups-to-escape-sandbox`, so a document's web links (which it opens with `target="_blank" rel="noopener noreferrer"`) open in a tab of their own.
It has the title, "as of <time>" for a file served from its copy (the session parked, stopped or disconnected, or the file `gone`; its records are fetched again each time a file loads in the frame, so the time is that of the read that served it, and a file framed from its copy because it was gone is loaded again once it's back), reload, download for a file, open in new tab and close; opening it, reloading it, the session going up or down while it shows a file (so what's framed is live or the copy, as the line says; a port stays as it is) and open in new tab each mint a fresh login.
The new tab is opened at once on the click, cut off from the UI (`opener` cleared), and sent to its login once that's minted.
On a screen at least 900 px wide it's a column beside the chat, widened or narrowed by dragging its edge (or its arrow keys) within the room beside the chat (480 px left for the chat, and the docked sidebar's), its width kept in `localStorage`; on a narrower one it covers the chat.
Only Firefox's PDF viewer runs in the sandboxed frame (Chromium's refuses any sandboxed frame, whatever its flags), so a PDF is framed only in Firefox with its viewer on; any other browser gets a button to open it in a new tab instead.
An image in a tool's output (the agent's own Read tool reading a screenshot, say) stays inside the tool call, shown when the call is opened, like the rest of its output.

### Published files

A shown file can be published at a public link, for people with no sloppod login ([ADR 34](adr/0034-reaching-what-a-session-serves.md), its 2026-12-21 notes).
Each publication is the owner's decision on exactly the bytes that go out: the approved snapshot is served as it is, except that an HTML page's relative preview URLs are made absolute under its link (below).

The agent proposes one with `propose_publish {shown}`, the shown id of a file it showed, or shows and proposes at once with `show_user {path, publish: true}` (a port can't be published).
`propose_publish {shown, site: true}` publishes a small site (ADR 34, its 2026-12-22 note): the shown file, its entry page, together with every regular file under its directory, recursively, without following symlinks and leaving out anything whose name starts with `.`.
The supervisor lists the directory (a pod from before 2026-12-22 can't, and says so), and the runtime reads each file live, as `show_user` does.
A site has at most 100 files, in directories at most 16 deep, and 25 MB in all; its directory can't be the workspace's root or the session's working directory, nor be named through a symlink, and the entry page has to be one of its regular files.
Without `site`, a file published as a site is published as one again, and any other as a single file.
The entry page is stored as `published/<snapshot id>` and each other file as `published/<snapshot id>/<n>`; publishing again replaces the whole set.
The runtime reads the file once, as `show_user` does (live while the pod is up, its copy while it's down; never one over 25 MB), and freezes it as a snapshot in the blob store (`published/<snapshot id>`).
It then files a `sloppod.shown.publish` proposal for it, with the payload `{shown, snapshot, name, content_type, size, site, files, update}`; `update` says the file has a live link already.
The kind's own tool (`propose_publish.prepared`) refuses every call, so only the runtime makes a payload that names a snapshot.
A standing approval never approves one, and it isn't reviewed.
The proposal's detail has `previous_snapshot`, the snapshot the file's live link serves now, or `null`, with `previous_content_type`, `previous_name` and `previous_site`, and `files`, every file the proposed snapshot holds as `{path, content_type, size}`, its entry page first.
`size` is the whole set's, and `files` how many it has.
Approving it takes one edit, `expires_at` (RFC 3339, in the future), when the link ends; carrying it out publishes the snapshot it names, never a later read, and fails when the agent has retracted the file since, or its session was archived or deleted.
Approving a site also takes `reviewed_files`, how many files its review listed (the UI sends it once it has the detail's `files`); approving is refused (`400`, the proposal stays pending) unless that is the payload's `files`, and carrying it out checks it against the snapshot again, so a UI from before sites, which shows only the entry page, can't approve one.
Its result says it's published, and doesn't carry the link: the agent gets that in a `sloppod:` notice of its own, `<name> is published at <link> (publication <id>)`, told without a receipt, so one lost while the session moves between replicas isn't sent again (ADR 34, its later 2026-12-22 note).
With no `<base>` (below) the link is a path, and the notice says so: the agent can't know sloppod's address, so the user copies the whole link from the card.

A snapshot counts towards its owner's quota (`SLOPPOD_PUBLISH_QUOTA`, 500 MiB by default) until it's deleted, and a proposal or publication that would go past it is refused.
The hourly `shown_copies` job also revokes expired publications and deletes the snapshots no live publication serves and no undecided proposal names.

```
GET    /api/v1/publications -> Publication[]  the owner's publications, live ones first, newest first
DELETE /api/v1/publications/{id} -> 204  revokes it for good and deletes its snapshot
POST   /api/v1/sessions/{id}/shown/{shown}/publish {expires_at?, views?} -> Publication  the owner publishes a shown file as it is now, with no proposal; 400 when it's published as a site
POST   /api/v1/sessions/{id}/shown/{shown}/publish/{publication} {views?} -> Publication  the same, again only at that link, with the expiry it has then, and its view limit unless `views` sets one; 409 once it isn't the file's live link, 400 when it's a site
POST   /api/v1/sessions/{id}/shown/{shown}/open {handler} -> Publication  publishes it as it is now to open in a handler's app, at a link of its own
GET    /api/v1/handlers -> OpenHandler[]  the built-in handlers, then the owner's
POST   /api/v1/handlers {name, accepts, template, hint?, views?} -> 201 OpenHandler  adds one of the owner's
DELETE /api/v1/handlers/{id} -> 204  removes one of the owner's; 400 for a built-in one
GET    /api/v1/publications/snapshots/{id} -> the entry page's bytes  for its owner, to review a proposal
GET    /api/v1/publications/snapshots/{id}/files/{*path} -> the file's bytes  for its owner, as an attachment
GET    /public/{token}/{*path} -> the file's bytes  without a user; HEAD too
GET    /public/{token}/ -> the index.html  a site's, without a user; HEAD too
```

```
Publication: {id, session_id, shown_id, name: string, url: string, content_type: string, size: number, created_at: string, updated_at: string,
 expires_at?: string, last_served_at?: string, revoked_at?: string, site: boolean, files: number, views_left?: number, handler?: string}
OpenHandler: {id: string, name: string, accepts: string[], template: string, hint?: string, views: number, builtin: boolean}
```

`ShownFile` has `publication`, its live link, when it has one: never a publication made to open it in an app (below).
Publishing a file that has a live link, by proposal or directly, keeps the link and replaces the snapshot behind it (`updated_at`), deleting the old one.
It keeps the link's expiry too, unless `expires_at` gives a new one; there's no taking an expiry away.
Publishing at `/publish/{publication}` updates only that link, while it's still the file's live one, with the expiry it has as it's updated: its row is locked and checked in the transaction that updates it, so once it's revoked, expired or replaced, the answer is 409 and no link is made or extended.
It's a route of its own so that a release without it refuses it rather than taking it for publishing anew.
The UI's "Publish again" with the expiry kept sends it, so another tab's revocation or new expiry between the card's read and the write wins.
A publication is a site (`site`, with `files`) only while it serves the site snapshot this release recorded when it published it (`site_snapshot`), so an older release that publishes the entry page again, or approves a site's proposal, leaves the link serving the entry page alone.
After a revocation, or once the link has expired (even before the hourly job revokes it), publishing makes a new link.
Retracting the file (`retract_shown`, whose answer then says its public link is revoked too), and deleting or archiving its session, revoke its publication.
The session's agent hears of its links in `sloppod:` notices that don't wake a parked session: the owner publishing a file from its card (`the user published <name> at <link>`, or `again`), revoking it with `DELETE /api/v1/publications/{id}`, and the hourly job revoking an expired one (`<name>'s public link (publication <id>) was revoked` or `expired`, with not to offer it again); the publication's id tells two links to files of one name apart.

`url` is `<base>/public/<token>/<name>`: `<base>` is `SLOPPOD_PUBLISH_URL`, else `SLOPPOD_PUBLIC_URL`, else empty, a path on the UI's own origin.
It's empty once revoked.
The token is 32 random bytes, URL-safe base64; the runtime finds a publication by the token's SHA-256 and keeps the token sealed with the master key, to give the owner the link again.
`name` is the file's own name, percent-encoded.
`site` says it's a site, and `files` how many files it serves, the entry page among them.

A publication can have a view limit (ADR 34, its 2026-12-23 note): `views` on publishing from the card, 1 to 10000, sets `views_left`.
Each `GET` of the link answered with a file takes one view, a ranged one too (the runtime answers it with the whole file); a `HEAD` takes none.
The request that takes the last one is still answered, and revokes the link and deletes its snapshot, so the next gets the plain `404`; of two requests for the last view, one gets it and the other the `404`.
For a site, each of its files served takes a view.
Publishing the file again without `views` keeps the limit it has; with `views`, at either route, the count starts again from that.
A link has no view limit taken away, only set again.
The last view is taken and the link revoked in one statement, and its snapshot is deleted after; one whose deletion didn't happen (the replica stopped) is left to the hourly sweep, which deletes snapshots no live publication serves.
A snapshot a live publication still serves is never deleted when another is revoked: a release before this one, republishing a file during a rolling deploy or after a rollback, can put its link and an app's link on one snapshot.
A viewer's browser may keep a copy it fetched before a limit was set for the five minutes of `Cache-Control`; the limit counts only requests that reach sloppod.
A chat app's link preview and a mail scanner fetch the link too, and take a view each.

**Open in apps.** A shown file's card offers "Open in …" for each handler that takes it: an app that opens a file from a URL (ADR 34, its 2026-12-23 note).
A handler is a `name`, the file extensions (lowercase, without the dot) or media types (`model/3mf`, or `image/*` for any image) it `accepts`, a URL `template` with `{url}` where the file's link goes, a `hint` shown under the buttons, and how many `views` its link answers.
The runtime ships one, `orcaslicer` (`orcaslicer://open?file={url}`), for `3mf`, `stl`, `step`, `stp` and `obj`, with 1 view: OrcaSlicer fetches the file with one plain `GET`, again only to resume a paused download.
The owner adds their own with `POST /handlers`: a name of 1 to 60 characters, 1 to 32 extensions or types, a hint of at most 200 characters and 1 to 10 views (1 by default).
The template is an app's own scheme or an `https` URL naming its host and a path before `{url}`, at most 2048 characters with no spaces; `javascript:`, `data:`, `vbscript:`, `file:`, `blob:`, `about:`, `filesystem:`, `view-source:`, `http:`, `ws:` and `wss:` are refused.
`POST /sessions/{id}/shown/{shown}/open {handler}`, with a built-in handler's id or one of the owner's, freezes the file as it is now, as the card's Publish does, and publishes it at a new link with the handler's `views` as its limit, expiring in 10 minutes, and `handler` set to the handler's name.
It makes a new publication each time, apart from the file's own link, which it doesn't touch: publishing the file again doesn't move it, and it isn't the file's `publication`.
It counts towards the quota until it's revoked, by its last view, its expiry, or the file's retraction.
The UI puts the link, made absolute and URL-encoded, into the template: it sends this tab to an app's own scheme, which the browser hands to the app, and opens an `https` one in a new tab, opened in the click and cut off from the UI.
The browser can't tell whether the app is installed, so the card says it sent the file, with the handler's hint (OrcaSlicer's says to set its download folder).
Settings lists the latest ten apart from the shared links, under "Opened in apps", and has an "Open in apps" section to add and remove the owner's handlers.

`/public/{token}/{*path}` is on the main `http` listener and needs no login (`docs/deploy.md` routes it past the authenticating proxy).
`path` is the entry page's name, or for a site any file's path relative to its directory, so the page's relative links and assets resolve within the publication; for a site, a path that is empty or ends in `/` is the `index.html` there.
It's matched exactly against the snapshot's paths, which have no dot segments.
An unknown, revoked or expired link, a path the snapshot doesn't have (`..` among them), or a link whose file is retracted or whose session is archived or deleted, gets the same plain `404`.
Raster images, SVG, HTML, CSS, PDF and JSON go with their own type, other text as `text/plain; charset=utf-8`, anything else as `application/octet-stream` with `attachment`.
Every response carries `Content-Security-Policy: default-src 'none'; img-src data:; style-src 'unsafe-inline'; sandbox` (no scripts), `Referrer-Policy: no-referrer`, `X-Robots-Tag: noindex`, `X-Content-Type-Options: nosniff`, `Access-Control-Allow-Origin: *` (so a web app the link is opened in can fetch it, and see a `404` or `429` as one; no credential goes with it) and `Cache-Control: private, max-age=300`, or `no-store` for a link with a view limit; the snapshot route the same, with `Cache-Control: no-store` and without `Access-Control-Allow-Origin`.
A request made on `SLOPPOD_PUBLISH_URL`'s host, when that isn't the UI's (`SLOPPOD_PUBLIC_URL`'s or one of `SLOPPOD_ALLOWED_ORIGINS`, compared by host name), gets `default-src 'none'; script-src 'unsafe-inline'; img-src data:; style-src 'unsafe-inline'; webrtc 'block'; sandbox allow-scripts` instead: the page's own inline scripts run, in an opaque origin (never `allow-same-origin`), with no fetches, XHR, WebSockets or beacons.
Browsers don't enforce `webrtc 'block'` yet, so such a page can still send data over WebRTC, as a preview can (ADR 34).
A site's files carry `default-src 'none'; img-src <link> data:; style-src <link> 'unsafe-inline'; font-src <link>; media-src <link>; sandbox` instead, where `<link>` is `http://<the request's Host>/public/<token>/`, so a page loads its images, stylesheets, fonts and media from its own link, nothing else on the host, and still runs no script.
On a publish host of its own, a site's files carry `default-src 'none'; script-src 'unsafe-inline'; img-src <link> data:; style-src <link> 'unsafe-inline'; font-src <link>; media-src <link>; webrtc 'block'; sandbox allow-scripts`: inline scripts only, as for a single page.
A request whose `Host` isn't a plain host name or address gets the single file's policy instead.
A site's fonts go as `font/woff2`, `font/woff`, `font/ttf` or `font/otf`; the sandboxed page's origin is opaque, and fonts load in CORS mode, which `Access-Control-Allow-Origin: *` lets them.
An HTML file is served with the relative URLs of its head's `<meta>` tags whose `property` or `name` is `og:image`, `og:image:url`, `og:image:secure_url`, `og:url`, `twitter:image` or `twitter:image:src` made absolute, so a link preview (Slack, Discord and the like) finds the page's preview image in its own publication (ADR 34, its 2026-12-22 note on previews).
Each is resolved against the URL the page was requested at, `<base>/public/<token>/<path>`, as a browser would resolve it there: `<base>` is `SLOPPOD_PUBLISH_URL`, else `SLOPPOD_PUBLIC_URL`, else the request's own scheme (`X-Forwarded-Proto`, else `http`) and `Host`.
The resolved value replaces the `content` attribute's, double-quoted, when it's under the publication's link, `<base>/public/<token>/`; one that resolves elsewhere (`/preview.png`, from the host's root), an absolute value (`https:`, `data:`), a tag after the head (from `<body` or `</head>` on), in a comment or inside a script, style, title or textarea, and anything else in the page stay as they are.
The snapshot keeps the bytes as approved: only the response differs.
The snapshot route carries `CSP`, the single file's policy, whatever the snapshot is, with `Cache-Control: no-store`.
`/files/{*path}` under it serves any of the snapshot's files (the entry page by its name) as `application/octet-stream` with `attachment`, under the same policy.
With previews on, a site's files are reviewed on the session's files host instead (Shown files above), at `/published/<snapshot id>/<path>`, for the owner and the session the snapshot is of, with `default-src 'none'; img-src <snapshot> data:; style-src <snapshot> 'unsafe-inline'; font-src <snapshot>; media-src <snapshot>; form-action 'none'; base-uri 'none'; frame-ancestors <the UI's origin>`, where `<snapshot>` is `http://<the files host>/published/<snapshot id>/`, and `Cache-Control: no-store`; anything else there is the files host's plain `404`.
Each request is answered from the snapshot the link serves when it comes, so a page loaded just before an update can get the next version's assets until it's reloaded.
The snapshot route never runs scripts.
When scripts don't run at the links, a publish proposal for HTML or SVG (for a site, any of its pages) that seems to have a `<script>` element (a tag named `script`, found in the bytes, not by parsing) says so in its note, and `propose_publish` and `show_user {publish: true}` in their answer.
Each client address (the last `X-Forwarded-For` entry, else the connection's) may make 120 requests a minute of each replica, and gets `429` past that.
`last_served_at` is when the link was last served, to the minute.

In the UI, a shown file's card has Publish, which asks first and publishes the file as it is now, and, once it's published, Copy public link and Publish again (not for a site, which is published again only through a proposal).
A publish proposal's review shows the snapshot (a raster image inline, other types the pane shows in a frame with an empty `sandbox`, the rest as a download), beside what the link serves now when it updates one, and a first publication offers how long the link lasts.
For a site it mints a files host login (`{files: true, path: "/published/<snapshot>/<entry>"}`) and frames the entry page there with `sandbox="allow-same-origin"`, so its assets load, and lists every file with its size, each that the frame can show (a type the pane shows) opening in that frame with a login of its own.
Without a preview domain it frames only the entry page, from the snapshot route with an empty `sandbox`, and lists the files.
Either way each listed file has a Download link, to `/files/{*path}`.
Settings lists the live publications, with when each was last opened, how many files a site has and how many views a limited one has left, to copy or revoke.
The card's Publish asks how many times the link opens (any number, once, 5, 25 or 100), and warns that link previews and mail scanners take views; publishing again offers keeping the limit as it is.
A session's side panel has a Published section while the session has a live publication: newest first, from the `publication` of its shown files, each to open in the pane, copy or revoke (after a confirm), with when it was last opened and its expiry.
One published in that tab, from a card or by approving a proposal, is listed at once and marked "just published" for five minutes; a revoked or expired one leaves the list.
Publishing, from the card or by approving a proposal, puts the public link on the clipboard and says so next to the link, or, if the browser refuses, says that and offers a Copy button; the review stays on the link it published rather than moving on.
The UI fetches that link with `GET /publications`, since the proposal's result names only the publication.
Settings → Published files has "Copy the link when I publish", on by default and kept per browser.

### Waits

A session waits for a time, a GitHub event, a pull request's checks, a check or a deploy of sloppod ([#72](https://github.com/bo0tzz/sloppod/issues/72), [ADR 5](adr/0005-park-and-wake.md)).
Its agent sets a **wait** with sloppod's `wait_for {reason, until?, events?, pull?, check?, deployed?}` tool, offered to work sessions and sub-sessions, not reviewers:

- `reason` is what it waits for, one line up to 300 characters, shown to the user.
- `until` is when the wait's timer runs out: an RFC 3339 time, or a duration from now (`45s`, `30m`, `2h`, `3d`, `1w`).
  Every wait has a timer, since webhooks get missed: without `until` it's the chart's `session.waits.default` (7 days), and it has to be at least `session.waits.minimum` (10 minutes) and at most `session.waits.maximum` (30 days) away.
- `events` is a list of up to 10 `{event, repo, filter?}`: a GitHub webhook event's name (`pull_request`, `workflow_run`, `issue_comment`, `release`, …) on a repository.
  The event has to be one the owner's GitHub App subscribes to (its `events` in GitHub's `GET /app`), the App has to be installed on the repository and have its webhook secret set (see GitHub's webhook above), and the session has to hold a grant for the repository; otherwise `wait_for` refuses, saying why.
  On a Forgejo, `repo` is `host/owner/name` and `event` one a Forgejo sends (`X-Forgejo-Event`: `pull_request`, `issue_comment`, `workflow_run_failure`, …; see "A Forgejo's webhook" above), and one of the owner's Forgejos on that host has to have its webhook secret set.
  Which events a repository's webhook sends, and whether it has one, only its administrators can read, so that isn't checked.
  `filter` is a [CEL](https://cel.dev) expression on the delivery's `payload` (and `event`, its name), e.g. `payload.action == 'completed' && payload.workflow_run.name == 'deploy'`, up to 1000 characters; one that doesn't compile is refused.
  CEL rather than jq because CEL always terminates: these expressions are written by agents and evaluated in the runtime on every matching delivery (each gets 100 ms at most).
  A filter that fails on a delivery, e.g. on a field its payload lacks, doesn't hold.
- `pull` is `{repo, number, checks?}`: a pull request whose checks end the wait, whoever opened it (Renovate's too), in a repository the session holds a grant for; see "Pull requests' checks" below.
- `check` is `{module, every, config?}`, for what sends no webhook (an upstream project's release, a package's version on a registry, an endpoint turning healthy): see "Checks" below.
- `deployed` is `{contains}`, a commit of sloppod's (a sha of 7 to 40 hex digits), for a session that has to wait until its fix to sloppod is live: see "Deploys" below.

The conditions of one wait are alternatives: the first to fire ends it.
`wait_for` returns the wait's id; a session can hold several.
`stop_waiting {id}` ends one without it firing, and `list_waits` lists the open ones with their ids and conditions, for after a compaction.
A wait ends only when it fires or is cleared: by `stop_waiting`, by the user (`DELETE /sessions/{id}/waits/{wait}`, which tells the agent as information only), or by archiving the session by hand (which tells it the same way).
News, messages and waking the session clear nothing.

**Firing.**
The runtime checks timers every minute (by default: end-to-end tests set `SLOPPOD_WAIT_TICK`, which sets this, how often it looks for due checks and how often it parks waiting sessions), and at startup, so waits survive a restart (they're kept in `session_waits`); checks are under "Checks" below.
A delivery from GitHub's webhook fires a wait listening for its event on its repository whose filter holds, if the delivery was signed with the webhook secret of a GitHub App the session's owner added (another owner's App can't fire it) and the session still holds a grant for the repository.
A Forgejo's fires one the same way, signed with the webhook secret of one of the owner's Forgejos on the repository's host.
Either way the wait ends (`ended`: `time` or `event`) and the session gets a notice that asks it to act, so it's woken if it's parked, by the same rules as news (above): a deleted session, a sub-session whose tree runs as many as it may, one waiting for its usage limit or one an autopilot run holds keeps the notice for its next wake.
The notice names the wait (its id and reason) and what fired: the timer running out (and which events didn't come first), or the event with its action, the URL of what it's about (a comment or review, or its pull request, issue, release or workflow run) and its payload trimmed to about 4 KB (accounts reduced to their logins, API URLs, node ids and the repository's details left out).
The notice is kept with the wait as it ends, and marked told once the session's queue has kept it; one a restart or a failure came between is told at the next check of the timers, so a wait that fired is never lost.
A wait is one-shot: the agent sets a new one if it still needs to wait.
There's no cap on how often waits wake a session, since each wake needs the agent to set a new wait; each firing counts in the session's `condition_wakes`, and each wait is a `sloppod.session.wait` event and span (see `docs/deploy.md`), to see whether waits loop.

**Checks.**
A check is a WebAssembly module of the session's that the runtime runs on a schedule, without a model, through [Extism](https://extism.org) on wasmtime.
`module` is the path of a `.wasm` file in the session's workspace: `wait_for` reads it through the session's supervisor (up to 5 MB), checks it, runs it once, and keeps it in the database (`session_wait_modules`), so the session's pod needn't be there for the runs that follow.
`every` is how often it runs (`90s`, `15m`, `1h`, `1d`): at least the chart's `session.waits.checks.everyMin` (15 minutes) and at most `session.waits.maximum`; each next run is that long after the last, plus up to a tenth more, so runs set together spread out.
`config` is any JSON, up to 64 KB, the module's input on every run.

- The module exports `check`, which reads `config` as its input and outputs JSON `{"wake": bool, "note"?: string}`.
  A run that says `wake` fires the wait (`ended`: `check`), and the notice carries its note (up to 500 characters).
  A run fails when the module fails (an error it sets, a trap), times out, runs out of memory or outputs something else; three failing in a row end the wait (`ended`: `check_failed`) with a notice that asks the agent to act and gives the last error.
  A run that doesn't fail resets that count.
- `wait_for` refuses a module that isn't a compiled one, uses wasm features beyond WebAssembly 2.0 but tail calls and extended constants (no GC, threads, memory64 or exceptions), or has tables without a maximum, or whose maxima come to more than 2^20 elements together (Extism's memory cap doesn't count tables).
  Its first run is made as the wait is set, and the result says how it went: what it said (one that already says to wake doesn't fire the wait: the agent is told, and the next run fires it if it still says so), or why it failed, which counts as the first failure.
- **Requests.**
  The module's HTTP is its PDK's own (`Http.request` in JS, `extism_pdk::http::request` in Rust), with the runtime's functions in place of Extism's: each request is decided by the same decision as the session pod's egress (the authorizer, ADR 11, `authz::decide`) and goes out with the headers it sets, credentials included, so a check reaches what the session's pod could and nothing else.
  The hosts its pod reaches directly (Hosts, above: the package hosts with `packages`, the user's, its `host` grants') are reached without credentials, as its pod would.
  With `web:read`, any other public host takes a `GET` or `HEAD`, as from its pod.
  On top of what the pod is held to: https only, on port 443, to a public address (the name is resolved, decided and connected to as that address, so it can't move in between), redirects returned rather than followed, a request body of up to 1 MB, at most `session.waits.checks.requests` (10) requests a run and `session.waits.checks.responseKiB` (1024) of each answer.
  A request the decision refuses fails the run with sloppod's reason.
  A parked session's checks are decided as a running one's are; a stopped or deleted one's are refused.
- **Bounds.**
  Nothing else is reachable: WASI is there (PDKs like JS's need it) with no directories, environment, arguments or output, and sleeping (`poll_oneoff`) fails the run, since a timeout only interrupts the module's own code; there are clocks and randomness.
  Each run gets `session.waits.checks.timeout` (10s) and `session.waits.checks.memoryMiB` (64 MiB), and `session.waits.checks.concurrency` (2) runs go at once, `wait_for`'s first runs included.
  The runtime looks for checks that are due every 30 seconds by default.
- Each run is kept on the wait, the last 10, with its time and what it said or its error; the UI shows them with when the next run is.
  Each run is a `sloppod.session.wait` event (`check_ran` or `check_failed_run`).
- [docs/wait-checks.md](wait-checks.md) is the agent's side: building a module with `extism-js` or `extism-pdk` in the session's pod, and an example.

**Pull requests' checks.**
`pull: {repo, number, checks?}` fires once every check run and commit status on the pull request's head commit has finished (`checks: "done"`, the default), or already at the first that fails (`checks: "failed"`, which otherwise fires once all have passed).
A check suite is per workflow, so "all checks finished" is no one webhook event: the runtime reads the pull request's checks itself, through GitHub's GraphQL `statusCheckRollup`, as whoever the session acts as on the repository (ADR 29).
It reads them as the wait is set, again at each delivery from the owner's GitHub App that may have changed them (a `check_suite`, `check_run` or `workflow_run` that `completed`, a `status` that isn't `pending`, a `pull_request` that was `synchronize`d, `closed` or `reopened`) naming the pull request or on the head commit it follows, and every 5 minutes besides, since webhooks get missed.
Each read takes the head commit afresh, so a push that moves the head has the wait follow the new one; the old head's checks no longer count.
GitHub publishes each workflow's checks only as that workflow starts, so every check passing fires the wait only once they still all pass on a read 2 minutes or more after the one that first saw them pass (the next read is due then); a check that appears or runs again in between starts that over.
With `"done"` a failed check fires it only once the rest have finished too, as failed; with `"failed"` the first failure fires it at once, even while others still run.
This covers the checks GitHub has published by then: one a workflow adds much later (one triggered by another's `workflow_run`, say) can be missed.
Reads are ordered by when they started, on the database's clock: one that started before the last applied is dropped, so a slow read of an old head can't fire the wait after a later one followed a push.
Reads that are due run apart from the timers, 4 at a time, looked for every 30 seconds.
Without the `check_run` and `workflow_run` subscriptions (`docs/deploy.md`) the wait sees checks finishing at its 5-minute reads, or at a `check_suite` or `status` delivery.
On a Forgejo (`repo` is `host/owner/name`), the checks are the head commit's statuses, the newest of each context, which its own CI sets too, read with the token the session acts with there; they're read again at a delivery of a run or job of its CI finishing on the head commit or for the pull request, or a `pull_request` that was `synchronized`, `closed` or `reopened`.
A status is running while `pending`, and fails as `failure` or `error`; one run again that comes out the same isn't told apart from the first, since a Forgejo's statuses have no run of their own.
- A check run counts as finished once its status is `completed`, and as failed when its conclusion is `failure`, `timed_out`, `cancelled`, `startup_failure` or `action_required` (`success`, `neutral`, `skipped` and `stale` don't fail); a status counts while `pending` or `expected`, and fails as `failure` or `error`.
- A head commit with no checks yet doesn't fire it, since CI may not have started on it; nor does one with more than the 100 checks a read takes, unless one of those fails (`checks: "failed"`): the timer covers both.
- A pull request merged or closed fires it too, saying so.
- It ends as `ended: "pull"`, with a notice that asks the agent to act: the pull request and its URL, the head commit, `passed` or `failed` (or `merged`, `closed`), how many failed and still run, whether a push moved the head since the wait was set, and each check's name and outcome (its conclusion, or its status while it runs), up to 50.
- If the pull request is closed, or it has already failed as its `checks` mode counts it (with `"done"`, every check finished and one failed; with `"failed"`, any check failed), as the wait is set, `wait_for` sets no wait and answers with that outcome; if all have passed, the wait is set, and fires once they still have 2 minutes later.
- `wait_for` refuses a repository the session holds no grant for, or a pull request it can't read.
  The wait's `pull` (below) shows the head commit it follows.

**Deploys.**
A wait with `deployed` fires (`ended`: `deployed`) once the runtime's build (`SLOPPOD_BUILD`, the one the session's `.sloppod/runtime.json` names) has the commit in its history.
That's GitHub's compare API on the repository the runtime is built from (`SLOPPOD_SOURCE_REPO`, `bo0tzz/sloppod` by default): the build is the commit or the commit `ahead` of it.
It's read with the owner's GitHub App's public read token, so `wait_for` refuses a `deployed` wait for an owner without one, from a runtime that reports no build, and for a commit GitHub doesn't know on that repository.
When the build already has the commit, `wait_for` sets no wait and says so.
A build doesn't change while the runtime runs, so each replica asks about each open wait once, unless asking failed: at startup, which is what a deploy is, and every minute after (`SLOPPOD_WAIT_TICK`) for one set since, on a loop of its own, so a slow GitHub (each ask gets 15 seconds) doesn't hold up the timers.
During a rolling update a new replica can fire it while the session is still linked to an old one, until that one goes and the session's pod reconnects.
The notice names the build and the commit, and asks the agent to check that `.sloppod/runtime.json` names that build before acting on the fix, since its pod may still be linked to an older replica for a moment.
A replica keeps what it asked only for waits still open.

**Parking.**
After `wait_for`, a session parks (`waiting`) once it has been quiet for a minute (by default; `SLOPPOD_WAIT_PARK_AFTER`) with a wait open: idle, nothing queued, no permission request open and none of its commands running.
An open question or a pending proposal doesn't hold it up, since their outcomes wake it anyway.
A session woken for news (a wait firing included) parks again by the same rule while it still has a wait open; the user waking it by hand (`POST /sessions/{id}/wake`) or writing to it keeps it up until its agent sets a wait again.
That's checked every 30 seconds by default (`SLOPPOD_WAIT_TICK`).

**Settling and archiving.**
A session with a wait open doesn't settle, and `finish_session` while one is open is refused, naming them.
Nor is it archived by time (ADR 25): its quiet counts from when its last wait ended, if that's later than its last activity.

The web UI lists a session's open waits under its highlights in the sidebar, each with its reason, its events, its check (how often it runs, when next, and its last runs) and when its timer runs out, and an End button; the session's card says how many times waits woke it.

```ts
type Wait = {
  id: string;
  reason: string;
  until: string;        // when its timer runs out
  events: { event: string; repo: string; filter?: string }[];
  created_at: string;
  ended_at?: string;    // for one that has ended
  ended?: "time" | "event" | "check" | "check_failed" | "deployed" | "pull" | "stopped" | "ended" | "archived"; // how: its timer, an event, its check saying to wake or failing three runs in a row, a deploy, its pull request's checks coming out, the agent, the user, or archiving
  deployed?: string;   // the sloppod commit a deploy has to bring, for a wait on one
  check?: {
    every_secs: number;
    config: unknown;   // the module's input
    next_at?: string;  // when it runs next, for an open wait
    failures: number;  // runs failed in a row
    runs: { at: string; wake: boolean; note?: string; error?: string }[]; // the latest first, up to 10
  };
  pull?: {
    repo: string;
    number: number;
    checks: "done" | "failed";
    head?: string;     // the head commit it follows, as last read
    set_on?: string;   // the head commit it had when the wait was set
    passed_at?: string; // when every check on `head` was first seen passed
    passed_checks?: string; // a digest of those checks, each run or status: other checks passing, or one run again, starts it over
  };
};
```

### Secrets

A session that needs a secret in its change (a sops-encrypted Kubernetes Secret, say) asks for it with `request_secret {sealer, repo?, path, template, fields}` ([ADR 36](adr/0036-secrets-sealed-outside-the-pod.md), [#375](https://github.com/bo0tzz/sloppod/issues/375)), never in the chat or with `ask_user`.
Work sessions and sub-sessions that can push to a repository have it; reviewers don't.
`template` is the file with a placeholder `{{secret:NAME}}` as the whole of each secret value, and `fields` one `{name, label, description?, multiline?, encoding?}` per placeholder (`encoding` `base64` for a value the file holds base64-encoded, as a Secret's `data` does).
When the tool is called the runtime reads the sealer's keys from a source the session can't write, and checks the template against them, so the agent hears at once of a placeholder that would stay in plaintext.
For `sops` that's `.sops.yaml` at the head of the repository's default branch, read from GitHub with the identity the session acts with there: the first creation rule whose `path_regex` matches `path` gives the age recipients and the setting that chooses what sops encrypts (`encrypted_regex` and the like).
A rule that names PGP, a KMS, Vault, key groups or a comment regex is refused, as is a template with comments, anchors, aliases, tags or more than one document, a placeholder in a key, as part of a value or where the rule leaves values in plaintext, and fields that don't match the placeholders.
The format comes from `path`'s extension (`.yaml`, `.yml`, `.json`).
The call returns at once with `Asked (secret request <id>). …`; the request is kept (`GET /sessions/{id}/secret-requests`), pushed as `_sloppod/secret_request`, and counted in `waiting.secrets` while it's open.
`withdraw_secret_request {id, reason}` takes it back.

The UI shows it as a card of its own where the tool call is (matched by that id; one no call claims shows after the transcript): a lock, the sealer, the path, the keys it seals to (a long one folded to its start and end) and where they came from, linked at the commit they were read at, and an input for each field that doesn't echo.
Sealing happens in the browser: `ui/src/lib/sealers.ts` registers each sealer's browser half by name, and sops's is sops itself compiled to WebAssembly (`ui/sealers/sops`, served as `/sealers/sops.wasm`, gzipped where the browser takes it, and fetched only once a form opens).
It fills the placeholders in sops's parsed tree, encrypts as `sops encrypt` would, checks its own result, and the page sends only that: `POST /sessions/{id}/secret-requests/{request}/seal {sealed}`.
The values live in the form's inputs and nowhere else (no draft, no storage) and are cleared once the file is sent or the form closes.
The runtime checks the result again, structurally: the template's keys in the same places and no others, every value the rule leaves alone the template's own, every value it selects ciphertext (or empty, which sops leaves so), and a `sops` block of exactly the rule's recipients and setting.
It then keeps the file (ciphertext) until the session's pod has written it into the checkout at `path` (the session's own repository at `/workspace/repo`, another under `/workspace/repos/<owner>/<name>`), refusing a path outside it, under `.git` or through a symlink, and tells the agent: `sloppod: the user sealed the secret you asked for (secret request <id>): <path> in your checkout of <repo> is written, uncommitted, …`, naming the fields, the keys and where they came from, never a value; or that it couldn't be written, and why.
A pod that isn't up gets the file when its agent next is, and a parked session is woken for it.
The user can decline instead, with an optional reason the agent is told (`sloppod: the user declined your secret request <id> …`).

## Session pods

Every agent is told about its session in a prompt the runtime writes (`session_prompt` in `adapter.rs`): appended to Claude Code's system prompt, and in Codex's `AGENTS.md` after the owner's instructions.
It has sections by what the session is for (`SessionRole`):
- **Every session:** its environment (the checkout, the network boundary, mise, and that another repository is read by cloning it shallowly into `$TMPDIR` rather than fetching single files or lines from it), and what runtime messages are.
  A message from the runtime starts with `sloppod:`, as notices, answers, relayed messages and review rounds do.
  It reports what happened and isn't the user's approval of anything, except that `sloppod: the user answered your question: …` carries the user's own answer, which the agent acts on as their decision on what it asked.
- **Work sessions and sub-sessions** (those that act) also get: their branches; proposals; working asynchronously ([ADR 4](adr/0004-asynchronous-interaction.md)); short sessions ([#532](https://github.com/bo0tzz/sloppod/issues/532)): it takes one batch of work and ends once that's done rather than take on the next thing, since every call re-reads the whole context (told as where to stop, not how much to do, and with no token target, which an agent can't see), with parts only for the tools it has: with the `history` grant, what `sessions_search` and `sessions_read` are for (picking up from an earlier session, reading back what compaction dropped), `session:seq` pointers and its own session id; and a list of what to write down before ending: with a `work` grant at `track` or above, the work graph kept current (items done or linked, its own links removed from unfinished items, new work added with its rank's reason), and with a memory server (Claude Code's memini plugin), decisions and conventions in memory (with `session:seq` pointers when it has the history tools) and a handoff for work that's half done; delegating (built-in subagents only for small things, where the agent has them, and, where the session holds the `subsessions` grant, sub-sessions for parallel work); and feedback on sloppod, where the agent mentions what got in its way.
- **A sub-session** is also told its parent's id: that its chat replies only reach the user, that `message_session` reaches its parent, and that `report_done` hands its work back.
  Without the `subsessions` grant it's told to ask its parent with `message_session` if its work should be split; with it, to start sub-sessions rarely, only when a split clearly pays for itself, and to name a model (#495).
- **A work session of its own** (not a sub-session) is also told when to use `highlight`: for what would otherwise get lost, since each keeps the session waiting on the user until they mark it seen: something they have to do that isn't a decision and nothing else shows them, a serious finding they didn't ask about, or the answer to what they asked once other work has buried it (in a session about one thing, the last reply is the answer); not for progress, plans, a summary of finished work, or a proposal or question, which waits in their list by itself, not even to say the work is ready for review; read out of context, so it says what it answers, leads with the conclusion, stays short and links what it refers to.
  A highlight shows in the chat where it's called, like a message of the agent's, so the agent isn't to write its content in a reply before or after it: a reply around it adds only what isn't in it (the tool's description says the same), and that a highlight that turns out wrong or no longer applies is retracted (and the new state highlighted, if it changed), and a question that no longer applies is withdrawn.
- **A review session** gets the environment and messages sections, with a read-only checkout, plus the reviewer's own instructions.

Session pods use four more endpoints, on their own port (8081, `sessions`); that port is the only one they can reach, so they can't use the API above.
Keep it off public routes.
The agent reaches them through its supervisor, which serves them on localhost and attaches the pod's projected ServiceAccount token (audience `sloppod`) to each request; the runtime knows the calling session from that token alone, checked like the link's, never from the request's address ([#196](https://github.com/bo0tzz/sloppod/issues/196)), and a request without one is refused.

- `/link/v1`: the supervisor link ([ADR 17](adr/0017-in-pod-supervisor.md)), a WebSocket authenticated with the pod's projected ServiceAccount token.
  Its types are in `crates/protocol`.
- `/mcp`: an MCP server (streamable HTTP, JSON responses) registered with the agent at session start.
  It speaks the 2025-era protocol — 2024-11-05 through 2025-11-25 — and 2026-07-28 ([#480](https://github.com/bo0tzz/sloppod/issues/480)), from how a request opens: one carrying the 2026 `_meta` (`io.modelcontextprotocol/protocolVersion`, with `clientCapabilities`) is served statelessly — the version also comes in the `MCP-Protocol-Version` header, the method in `Mcp-Method` and a `tools/call`'s name in `Mcp-Name`, and a header that doesn't say what the body does is refused (`-32020`) before anything runs; every result carries `resultType: "complete"` and sloppod's `serverInfo`, `server/discover` answers with the versions sloppod supports and its capabilities, and tool-list changes come on a `subscriptions/listen` stream (acknowledged first, each notice tagged with the subscription's id) — while an `initialize` request, and the requests that follow it, get the 2025 grammar: `initialize` answers with the version sloppod serves (a request for one it doesn't gets sloppod's newest of that era, and the client decides whether it can go on), and `GET /mcp` is the stream the changes arrive on.
  A 2026 request for a version sloppod doesn't serve is refused (`-32022`) with the list it does, and one missing its `_meta` is `-32602`.
  Its tool list follows the session's grants (a `work` grant adds the work tools, say): it says `tools.listChanged` when initialized, and a grant change (added, changed, revoked or run out) that makes the session's tools differ from the list it was last given is told on that stream (or subscription), so the client lists them again without the agent restarting (#323); a change made while the client had no stream open is sent as soon as it opens one.
  A list the runtime doesn't know it gave (the client listed its tools before the runtime last restarted) counts as stale: such a client is told on opening its stream, and of any change after, at the cost of a `tools/list` it may not have needed.
  Claude Code does; the bundled Codex only with its under-development `mcp_tool_list_changed` feature, which sloppod leaves off, so a Codex session sees new tools at its next start.
  It identifies the session by the pod's own identity: the supervisor's local proxy attaches the pod's ServiceAccount token, and a request without one is refused, whatever address it comes from.
  Its tools:
  - `propose_pull_request {title, body, repo?, base?, head?, draft?, auto_merge?, review?, from_sub_session?}` creates a `github.pr.create` proposal from the session branch (where the session names its own branches, the one branch granted to it as new, if there's exactly one; else `head` is needed), or from `head`, a branch named after it (`<session branch>-<name>`, the name of letters, digits, `.`, `_` and `-`) or one granted to the session (`branch`), so a session can have several open; `repo` is needed when the session can write to more than one.
    With a granted `head`, `auto_merge` is refused (for a stack, with one in it), and one an edit adds isn't set when it opens: others push to that branch on GitHub, where the push guard doesn't see them, so it's set to merge with `propose_merge`, which watches its head.
    The base defaults to the repository's default branch.
    A base that's a session branch the work started from (the session's own, or for a sub-session the parent's it branched off) and is behind the default branch with nothing of its own gives way to the default branch ([#373](https://github.com/bo0tzz/sloppod/issues/373)), so commits already there never show as the change's; the same holds for a stack's base, a report's and a code review's.
  - `propose_issues {issues: {title, body?, labels?, work?}[], repo?}` creates a `github.issue.create` proposal (up to 50 issues; `repo` as for pull requests).
    `work` is `{item, role?}` (`role` completes by default) or `{parent_id}`, with `graph` when the session holds several: an item of a graph it holds at `track`, or the parent of a new item for the issue, which has parts already, since a first part takes a split (`update_work`'s `split`).
    The prompt of a session holding a graph at `track` tells it to set it.
  - `propose_issue_updates {updates: {number, comment?, close?, reopen?, title?, body?, add_labels?, remove_labels?}[], repo?}` creates a `github.issue.update` proposal (up to 50 updates), e.g. to close issues the session's work finished, or merge duplicates.
    `close` is `completed`, `not_planned` or `duplicate`; an update with any other field, or one of the wrong type, is refused.
  - `propose_pull_request_updates {updates: {number, comment?, close?, reopen?, ready?, title?, body?, add_labels?, remove_labels?}[], repo?}` creates a `github.pr.update` proposal (up to 50 updates), e.g. to close a draft another pull request replaced, or mark a draft ready; `close`, `reopen` and `ready` are `true`.
    Merging isn't among them: `propose_merge` is.
  - `propose_merge {number, sha, repo?, review?}` creates a `github.pr.merge` proposal: setting open pull request `number` to merge at `sha`, the head commit the session reviewed.
  - `request_repository {repo, reason, branches?}` creates a `sloppod.repo.grant` proposal; a sub-session can't, as it works only where its parent can push, and is told to say in its report that it needs the repository.
    A refusal for a repository the session can't push to, and `list_grants`, point to this tool only where the session can use it.
  - `request_grant {capability, params?, reason, expires_in?}` creates a `sloppod.grant.request` proposal for a capability the session lacks, `expires_in` in hours; refused as that kind says.
    `list_grants` lists, after what the session holds, what it could ask for this way: each requestable built-in it lacks (those needing a credential only when the user has one), with what it reaches (`packages`, its hosts, the built-in package hosts), a `host` line with its params, each of the user's work graphs it doesn't hold at `plan`, with the params to give, a `branch` line with its params when the session can push to a repository, and the user's own capabilities it lacks.
    Among what it holds, it lists the user's hosts for all their sessions (Hosts, above).
    A host that isn't granted fails at its DNS lookup, which can't say why, so a session's instructions say a host that doesn't resolve is blocked, and to ask for what reaches it with `list_grants` and `request_grant`.
  - `propose_skill {files?: {path, content, executable?}[], git?: {repo, path?, ref?}, reason}` creates a `sloppod.skill.save` proposal: a skill the session wrote, or a directory of a repository (one it pushed to its session branch, say), for the user to add to their skills or, by its name, to update one of theirs with.
  - `request_owner_identity {repo, reason}` creates a `sloppod.repo.act_as_owner` proposal, to act on a repository with one of the user's own GitHub or Forgejo tokens ([ADR 29](adr/0029-grants-name-their-credential.md)); refused for a sub-session, when the user has no token, when none reaches the repository, or when the session already acts as the user there.
  - `get_proposal {id}` returns a proposal's status and result as text: its kind, status and summary, when it was made and decided and by whom, and any reason, error or result; not the payload, which the agent wrote itself.
    The agent is also told when its proposals are decided.
  - `highlight {text}` (see Highlights, above) puts text in the user's "for you" list and as a card in the chat; not for sub-sessions or reviewers.
    `retract_highlight {id, reason}` takes one back while the user hasn't marked it seen; `withdraw_question {id, reason}` takes back a question asked with `ask_user` (every session that has `ask_user` has it).
  - `copy_to_clipboard {text, label?}` (see Text to copy, above) shows text in the chat as a card with a Copy button; not for sub-sessions or reviewers.
    It returns at once, naming the card's id, and keeps nothing.
    `retract_clipboard {id, reason}` takes a card back.
  - `show_user {path, title?}` or `show_user {port, title?}` (see Shown files, above) shows a file from the workspace in the chat, inline for a raster image, inline in a 3D viewer for an STL, OBJ or 3MF with previews on, in the pane beside the chat for other kinds, and as a download for any kind, or a port it serves, in the pane; offered to work sessions and sub-sessions, not reviewers.
    It reads the file at once, refusing what isn't a file in the workspace, or checks that something listens on the port (refusing a port when previews are off), and answers `Shown (shown <id>)`.
    `retract_shown {id, reason}` takes one back.
  - `request_secret {sealer, repo?, path, template, fields}` (see Secrets, above) asks the user for a secret through a form of its own that seals it in their browser; the sealed file arrives in the checkout later, with a notice.
    `withdraw_secret_request {id, reason}` takes one back.
    Offered to work sessions and sub-sessions that can push to a repository; not to reviewers.
  - `name_session {title}` names the session for the user's list, one line under 80 characters, once the agent knows what it's about (the prompt says so, and to name it again if the work turns into something else); the adapter's automatic title no longer replaces it.
    Offered to a work session whose title nobody chose.
  - `set_status {text}` sets the session's `status` (ADR 35), one line up to 140 characters, not blank, replacing the one before, and returns at once.
    The prompt asks for it once the agent knows the task, when the work moves to another stage and before it goes quiet, in the same message as another tool call.
    Offered to a work session, sub-sessions included; not to reviewers or the utility session.
    `list_sessions` and `sessions_list` show each session's status, as that session's own words.
  - `finish_session {summary}` declares the session done (ADR 25, the 2026-12-05 note): it sets `finished` (`summary` up to 1000 characters, not blank; calling it again replaces it), and the session settles as one whose pull requests have landed does (see "News wakes a parked session"), parked as `finished`, except that a minute of quiet is enough rather than 5.
    It doesn't park anything itself.
    Anything that reaches the agent after it (a turn, or a message steered into one) or waking the session clears it; information-only news doesn't get a turn while it stands, and rides along with whatever next reaches the agent instead.
    Offered to work sessions, not sub-sessions (they have `report_done`) or reviewers.
    The prompt's "Short sessions" part tells the agent to call it once its batch is done and written down, whether or not it opened pull requests, and a session whose work is an answer (a question, a discussion) to call it once it has answered, rather than wait to hear whether the user has more.
  - `wait_for {reason, until?, events?}`, `stop_waiting {id}` and `list_waits` (see Waits, above) set, end and list the session's waits for a time or a GitHub event; offered to work sessions and sub-sessions, not reviewers.
    `finish_session` is refused while a wait is open.
  - `add_tag {name, reason?}` and `remove_tag {name}` tag the session with one of its owner's tags, or take one off ([ADR 31](adr/0031-tags.md)), answering in a sentence; the name is matched without regard to case.
    Offered to a work session, sub-sessions included.
    `add_tag` with a name the owner has no tag by proposes creating it and putting it on the session (`sloppod.tag.create`, above, with `reason` shown in it); its reply names the proposal and lists the owner's tags, so an agent that meant one of those can withdraw it and add that one.
    The agent can't give a tag rules or instructions, nor change them.
    Taking off a tag the owner doesn't have, or one the session doesn't carry, is refused, with the list of the owner's tags for the first.
    The change is the same as the owner's own (`POST`/`DELETE /api/v1/sessions/{id}/tags`, "Tags" above): it's pushed as `_sloppod/session`, shows in the session's details, and the owner can undo it there.
    For a tag that's only a label both act at once.
    A tag with instructions changes what the agent is told, so adding or removing one is a proposal instead (`sloppod.session.tag` or `sloppod.session.untag`, above), which the tool's reply names as for any proposal; the tool descriptions say so.
  - `withdraw_proposal {id, reason?}` withdraws one of the session's pending proposals: it becomes `withdrawn` (with the reason) and nothing is carried out.
  - `spawn_session {task, title?, repo?, grants?, agent?, model?, workspace?, may_spawn?}` starts a sub-session ([ADR 27](adr/0027-sub-sessions.md)) with `task` as its first message, and answers in a sentence with its id, title and branch.
    It has the session's grants, or only the capabilities named in `grants` (model access always stays), and the session's owner, review policy and, unless given, agent.
    The `subsessions` grant, which lets a session start sub-sessions of its own, is the exception: a child doesn't get it unless the parent names it in `grants` or passes `may_spawn: true` (#495), so a tree's fan-out stays the parent's to coordinate.
    The `history` grant (below) is the same: a child gets it only when the parent names it in `grants`.
    So is `branch`: the branches granted to the parent, such as someone else's pull request, reach a child only when the parent names `branch`.
    On a repository where the session names its own branches, none of the parent's branches reach the child, `branch` named or not: the child asks for its own with `request_grant`.
    Without it, the child is told to ask its parent with `message_session` if its work should be split; with it, to use it rarely, only when a split clearly pays for itself, and to name a `model`.
    The tool is offered only to a session holding the grant, which a session starts without unless the user ticks it in the starting set (ADR 2, 2026-12-14); the user can grant or revoke it like any other, and the session can ask for it with `request_grant`.
    Its model is `model` if given, else the user's `sub_session_model` setting (above): by default the agent's cheaper model, Sonnet for Claude Code; the answer names it.
    `workspace` is `"copy"` or `"fresh"` ([#478](https://github.com/bo0tzz/sloppod/issues/478)): `copy` starts the child's volume as a clone of the parent's — its checkout, tools, dependencies and caches — which the parent's storage class has to support (docs/deploy.md), and by default a child working on the parent's repository gets one, while one working elsewhere starts fresh; the answer says which it got, including when a copy the parent asked for couldn't be made.
    Either way the copy carries nothing of the parent's: before its agent starts, the child's supervisor puts the checkout on the child's own branch from the parent's pushed head, without the parent's uncommitted or untracked files or its stashes, and clears what the parent left of its agent state, transcripts and keys; a running parent's workspace is flushed to disk before it's cloned, and a copy missing objects anyway is mended or cloned afresh (#512).
    A clone that never provisions is replaced by a fresh volume a couple of minutes in, and the child is told.
    It works in `repo`, one the session can push to (by default the session's), on `<session branch>-<first 8 of its id>`, which starts from the session branch as pushed (from the default branch if it isn't pushed yet).
    Where the session names its own branches there, the child has no branch of its own to start with: its checkout is detached at the parent's own branch as pushed, if the parent holds exactly one granted to it as new, or else at the default branch, and it creates the branch it's granted itself.
    A tree of sessions has at most 5 sub-sessions running at once (the tool's description says the same, from the same constant).
    A repository the session acts on as the user, the child acts on as them only to read it and push its own branches (above), and the branches granted to the parent only if it names `branch`.
    The answer warns of any repository grant whose identity can't reach it: the GitHub App not installed there, or a token that doesn't list it.
    Work sessions only.
  - `list_work {graph?, view?, item?, closed?, offset?, limit?}` reads a work graph the session holds a `work` grant of (ADR 30), as text rather than JSON, since every later call pays for what one returned (#552): its items (`graph`, the default) as a tree, a line each (id, state, title, links and what still blocks it), leaving out done and dropped items unless `closed` (but for one with a part still shown), related links that are over, and blockers that are done or dropped (a delayed one shows its delay, `(+7d)`, and once done, until when it holds the item; a date shows until it passes); what's ready in order (`frontier`), in the same lines with the item each is part of; or one item in full (`item`): its description, parent, parts, blockers, links with their ids (which `unlink` and `link_status` take) and history, where a description that is the current one isn't repeated.
    `graph` and `frontier` answer 100 lines by default (`limit`, at most 500) and end with how many more there are and the `offset` to carry on from; `sessions_list` and `list_sessions` page the same way, by the shared `paging` module.
    `update_work` answers with the item's line, or a link's id and what it points to.
    `update_work {graph?, action, …}`, from `track`, adds and edits items, moves them between open, active and done, adds and removes blocks (`delay`, e.g. `7d`, holds the blocked item that long after its blocker is done; `block` with `until` and no `blocks` holds an item until a date, `2026-12-20` being midnight UTC, and `unblock` without `blocks` clears it), and links and unlinks issues, pull requests, sessions (this one by default) and proposals, applied at once and recorded as the session's, so the user sees and can undo them.
    `add_item` with `unattended: true` also works from `track`: it adds the item unmarked and, in the same call, files a `sloppod.work.plan` proposal marking it, with the description as written, which only the user decides; the answer gives the item's line and id and the proposal's id.
    Marking an item that already exists stays a `plan` change.
    Ranking, reparenting, dropping and reopening are `plan` changes: `propose_work_plan`, shown only at `plan`, makes a `sloppod.work.plan` proposal.
    A session without a `work` grant gets none of these.
    A sub-session's grant of its parent's graph is at most `track`.
    A session holding a `work` grant, or linked to items, is told the graphs and those items in its prompt, and that the frontier is one call away (one linked to items it can read is told `list_work`'s `item` view gives their descriptions and links).
    From `track` it's also told to link itself to an item it works on before starting, which makes it active and so takes it off the frontier for other sessions on the graph, and to remove the link (`unlink`) if it stops without finishing, since a session link's status follows the session.
    It's told too that on an item marked `unattended` the user may not be there to answer: one that needs a decision only they can make it hands back, writing the question into the description (`edit_item`, which clears the mark) and unlinking itself, rather than guessing or holding the item.
    Items in `list_work` and the linked items in the prompt say whether they're marked.
    `update_work`'s `wrap_up {item, note, branch?, repo?}` hands back an item the session leaves unfinished ([ADR 32](adr/0032-graph-autopilot.md)): only the session linked to it can, with a `note` of what's done and what's left; it records `wrapped_up` on the item, with the session's writable repository and its branch (`branch` names another of its own, `<session branch>-<name>`, or one granted to it; `repo` the writable repository it's in, by default the one a granted branch is granted on, which has to be named when that's more than one, or else the first) and the autopilot run it's held to, and removes the session's link, leaving the description and so the `unattended` mark as they are.
    A wrap-up is undone like any change, which brings the link back, and is cleared (automatically, recorded as `wrap_up` with `after.wrapped_up` null) once a session links the item again or it's done.
    `list_work` shows a wrapped-up item as such, with where its work is, and the `item` view gives the note.
    A session held to an autopilot run is also told in its prompt how to wrap up when its run ends.
  - `list_sessions {offset?, limit?}` lists the session's whole subtree of sub-sessions, at any depth, a line each (50 by default, at most 200): its id, title, phase, what it's doing, model, repository and branch, the session it hangs from when that isn't the caller (so a parent sees its grandchildren and can park them), the command lines it's running and its status (`set_status`, with when it was set), "what it's doing" saying what it's up to in words (an idle one with commands running is "waiting on 2 commands it started", one with none "idle, with nothing running", one whose pod can't be placed says why, as `unschedulable` does).
  - `sessions_list {repo?, offset?, limit?}`, `sessions_search {query, session?, since?, until?, role?, tag?, repository?, limit?}` and `sessions_read {session?, from_seq?, to_seq?, offset?}` give a session its histories ([#506](https://github.com/bo0tzz/sloppod/issues/506)), from `session_events`, the append-only log, for looking up what an earlier session, or this one before compaction, said or decided.
    Work sessions and sub-sessions have them; reviewers and the runtime's own model calls don't.
    - `sessions_list` gives each readable session's id, title, repositories, last activity, last seq, parent, number of sub-sessions, the work items it's linked to (from the graphs the session holds a `work` grant of) and its status (`set_status`), newest first, 30 by default (at most 100), paged like `list_work`.
    - `sessions_search` is Postgres full-text search (English stemming, `websearch` syntax: quoted phrases, `-word`) over messages, notices (including notices to the agent) and tool call titles; not thoughts, plans or tool output.
      It returns the best `limit` matches (default 10, at most 25), each with its session id, `seq`, role, time and a snippet with the matches in `**`.
      Filters, all optional and combined: `session` (one session), `since` and `until` (a date, taken as that whole day in the owner's timezone, or an RFC 3339 time; `until` is exclusive for a time), `role` (`user` or `agent`), `tag` (one of the owner's tags, without regard to case) and `repository` (`owner/name`, any repository the session has been exposed to, as `sessions_list` shows); an unknown tag or repository is refused with the list of the owner's tags or the searchable sessions' repositories.
      A match's score is its `ts_rank_cd` (normalised by length) times 1.5 for the user's own words, and times 0.5 + 0.5 / (1 + age in days / 30) for its age, so recent matches rank higher but one twice as good wins at any age.
      Matching is also fuzzy (migration 0072, `pg_trgm`), with the full-text hits first and the rest de-duplicated after them:
      - When the query looks like an identifier (it has `_`, `::`, `/`, `.`, digits or camelCase), the rows that mention it as it is, without regard to case (`ilike`, answered by a trigram index on `session_text.body`; three characters or more), ranked by the weights alone, with a snippet centred on the mention.
        Full-text search takes `session_text` apart into `session` followed by `text`, so prose sharing the words ranks alongside the mentions; up to half the answer is kept for mentions it ranked lower.
      - When there's still room (the full-text query found fewer than `limit`), each word of the query matched loosely: it stands for itself, itself with two neighbouring letters swapped (the typo trigrams catch worst: `recieve` shares half its trigrams with `receive`), and the five lexemes of the owner's index most like it (pg_trgm `similarity` of at least 0.4 with the word or its stem, from `session_lexemes`, which a trigger on `session_text` keeps), searched with the full-text index and ranked like full-text hits.
        That finds typos and words English stemming doesn't know, as in other languages.
        Stop words are left out, and every other word has to match.
        Only the first eight words outside quotes match loosely; the query's phrases, the words and phrases it leaves out (`-`) and any later words still hold as they are.

      Matching the query against each row's text by trigrams (`word_similarity`, `%>`) was tried and left: on 50,000 rows of English it took 3 to 12 seconds a query, since common trigrams leave thousands of long rows to recheck, where looking a word up among the lexemes takes milliseconds.
      A message's `seq` is where it starts, so `sessions_read` from there reads it.
      The index is `session_text` (migration 0048): one row per message, merged from its chunks, so a phrase that spans chunks is found.
      A message's row is written once, when the message ends: at the next event that isn't one of its chunks, or at the end of the turn (`history::close`), so one still streaming in isn't found yet.
      Rewriting the row at every chunk, with its full-text and trigram entries, cost each chunk more the longer its message grew: 8 ms a chunk 40,000 characters into a message, and 200 MB of dead rows for that one message ([#64](https://github.com/bo0tzz/sloppod/issues/64)); the migration only creates it: the runtime indexes the events from before in the background after it starts (`history::backfill`), most recently active sessions first, a batch of events in a transaction at a time, resumably (`session_text_backfill` notes how far each session has got, and events stored after the runtime started are indexed as they arrive, not by the backfill).
      It logs its progress and the time it took.
      Each event is stored and indexed in one transaction; one whose indexing fails is noted in `session_text_gaps`, and at each start a pass (`history::reconcile`) indexes those and any events after the last a session's rows reach (stored by a runtime that stopped before indexing them, or by an older one), and a search says sessions with such events waiting aren't indexed yet.
      While some sessions searched aren't indexed yet, `sessions_search` says how many, and that `sessions_read`, which reads the events themselves, works regardless.

      With an embeddings endpoint configured (`embeddings.*` in the chart, see `docs/deploy.md`) and pgvector in the database, matching also finds related wording: a search for "authentication" finds a message about logging in.
      The tool's text says so only then.
      CI builds pgvector into its test Postgres (`dev/pgvector.sh`) so the tests that need it run there.
      The runtime makes the `vector` extension and the `session_text_vectors` table itself at startup (`semantic::Semantic::start`), not in a migration, so a database without pgvector runs every migration; without the extension it logs that once and search stays text-only.
      A background worker (`Semantic::run`) embeds the user's and the agent's messages of 20 characters or more, their first 2,000 characters, newest first, 32 to a request with a pause between, once a message has gone a minute without growing (one still streaming in would be embedded at every chunk); a message that grew after it was embedded is embedded again.
      Claude Code's usage-limit reply ("You've hit your session limit · resets 1pm (Europe/Amsterdam)") isn't embedded: the same few words in every session that hit a limit, it would sit near any short query and take a related match's place.
      Vectors of those from before they were left out are forgotten when the runtime starts.
      Endpoint errors are retried with backoff from 5 seconds to 10 minutes; a refusal (a 400, 413 or 422, such as a message too long for the model; other errors, a wrong key or a missing model among them, take the backoff) has each message of the request tried alone, and one refused alone tried again with its first 500 characters, then left out until the runtime restarts, so it can't hold up the rest.
      Nothing waits on the worker.
      The vectors keep the role and time of their message, so a search's filters apply in pgvector's HNSW index scan (iterative, from pgvector 0.8), and the model's name: a change of model forgets the others' vectors, and a change of dimensions remakes the table, so everything is embedded again.
      A search embeds what the query is about (its words and the phrases it doesn't leave out, without the operators), takes the `limit` nearest messages within the same filters (cosine distance) that also keep to its quoted phrases and what it leaves out with `-` (checked as the index is scanned, before the limit), and merges them with the text matches by reciprocal rank fusion (`1 / (60 + place)` in each list), a match in both rising.
      How much a related match's place counts depends on how near it is: one nearer the query than the text matches typically are (closer than the median cosine distance of the text matches that are embedded) counts as much as a text match's at the same place, a text match first of equals, so where the two lists don't overlap they alternate (a match in both takes one place, its scores added); the rest, and all of them when none of the text matches is embedded, which leaves nothing to compare with, count 0.9 times as much, so they come after the seventh text match, and a text match among them gains nothing from it, since the nearest neighbours always come `limit` strong: a text match rises above the others for being near in meaning, not for being no further than they are.
      A text match that only shares a stem or a common word with the query ("dollar signs" for "signing in") is far from it in meaning, so a message about the same thing in other words doesn't wait behind it, while the nearest neighbours, which are found however distant, stay behind text matches that are on topic.
      An identifier (as above) is asked for as it's written, so its related matches always count 0.9 times as much and its mentions lead.
      A related match's snippet is its opening words.
      Search says how many of the sessions searched have messages that have waited more than two minutes and aren't embedded yet (a backlog or a failing endpoint: the worker looks again every 30 seconds once it has caught up, so a newer message is only waiting its turn), and, when the endpoint couldn't embed the query, that the answer is text matches only.
    - `sessions_read` renders a range of one session's events as text a person would read: `#seq role: text` for the user's and the agent's messages (chunks joined) and notices, and `#seq tool: title (status)` with the tool's output beneath, each call's output (the latest `content` it sent) cut at 600 characters in all.
      `from_seq` defaults to the start, `to_seq` to the end, and the session to the caller's own.
      A read stops at about 40,000 characters, at a whole message, and says "carry on with from_seq=N"; a single message longer than that is cut at 40,000 characters and the read says "carry on with from_seq=N, offset=K", where `offset` is the character of the first message to start from, so a long message is read in pieces without losing any.
    - **Who reads what** (one function, `history::may_read`, run on every call against the session's grants as they are then): a session always reads its own history.
      Another session's needs the `history` grant, and only the same owner's live work sessions whose every repository is one the reading session holds a repository grant of.
      A session's repositories are its row's, its grants' and every one it has ever held a grant of (`session_repos`, kept by a trigger on `session_grants`), since revoking or expiring a grant doesn't take back what was read there.
      A session that existed before migration 0048 can't be told that, so its history is closed to other sessions (`history_unverified`) until its owner verifies it with `POST /sessions/{id}/history/verify`; its own session reads it regardless; a session on no repository isn't readable.
      Deleted sessions, and those below a deleted one, are never readable, reviewers' and utility sessions' histories neither.
      An unreadable session and one that doesn't exist get the same answer.
      Without the grant the tools still work, on the session's own history alone.
    - The `history` grant is in a new session's starting set, on unless left out (it's the user's to revoke or grant from the grants list, like the others), and migration 0048 gave it to existing top-level work sessions.
      A sub-session gets it only when its parent names it in `spawn_session`'s `grants` (and holds it); `may_spawn` has nothing to do with it.
      Whatever a session reads goes to its model's provider.
  - `message_session {id, text}` sends a message to the session's parent or one of its sub-sessions, delivered as a notice; a parked sub-session is woken for it unless its tree is at the limit, in which case it's refused.
  - `park_session {id}` parks one of the session's own sub-sessions, at any depth (any other id is refused, as is one in a turn), so it stops counting towards its tree's limit; a message wakes it as above, and a deeper descendant is woken by its own parent, so message that parent to have it wake the child.
    A sub-session also parks by itself once it has finished: a report of it was carried out, nothing of its is in review, has changes requested, or is pending or approved, and it has been idle for 5 minutes with nothing queued, no open request, and its supervisor saying none of its commands are running.
    That's checked every 2 minutes.
  - `report_done {summary, title?, head?, review?}`, for a sub-session, creates a `sloppod.session.report` proposal: reviewed like a pull request under the session's review policy, then delivered to the parent with the summary, the branch and how the review ended.
    `head` names the branch the work is on when it isn't the session branch, e.g. a reused child's later task on `<session branch>-<name>` or a branch granted to it (the same rule as `propose_pull_request`'s `head`); a named branch without commits on the base is refused.
    The base is the parent's branch the child started from, or the default branch when that was never pushed or is behind the default branch with nothing of its own (as for pull requests, above).
    `title` says what the task was, for a child reused for more than one.
  - `request_code_review {head?, base?, repo?, focus?, whole?}` creates a `sloppod.code_review`: a review of a pushed branch (the session branch by default) against `base` (the default branch by default), or with `whole` of the whole tree at `head`, with nothing proposed.
    Its success text says so: no human is asked and nothing is carried out.
    For a whole tree it gives the tree's size, and says when that's more than the reviewer reads in one go.
    `request_review` takes it for the next round, with `update` limited to `{focus}`.
- `/memini/*`: memini, for sessions with a `memory` grant, identified like `/mcp`.
  The runtime forwards each request to the owner's memini with the session's own key and namespace, and refuses memini's administration endpoints.
  The memini plugin's `MEMINI_BASE_URL` points here.
- `/inference/*`: the Anthropic-compatible endpoint a session's model is on (#461), for sessions holding an `endpoint` grant, identified like `/mcp`.
  Only `POST /v1/messages` and `/v1/messages/count_tokens` are sent on, to the endpoint's URL with the path below `/inference`, with the endpoint's key as `authorization: Bearer` and `x-api-key` in place of the agent's placeholder; anything else, or a session without the grant or whose endpoint is gone, gets `403`.
  The request is read whole (up to 64 MiB); the answer streams back as it comes, with no limit on how long it takes, only on how long it goes quiet (10 minutes).
  Like `/servers/<name>`, it never reaches the runtime itself or a local address, and drops headers that say who or where a request is from.
  While the runtime is stopping it answers `503` with `retry-after`, and lets answers in flight finish (see docs/deploy.md).
  Claude Code's `ANTHROPIC_BASE_URL` points here.
  When the runtime traces turns (#487), the request goes on with a `traceparent` of the runtime's own `sloppod.inference` span in place of the agent's, so the endpoint's spans join the turn's trace.
- `/servers/<name>` and below: the MCP server of a capability the user defined, or of a built-in that's one (`docs`, Context7's), for sessions granted it, identified like `/mcp`.
  The runtime forwards each request to the definition's `mcp_url` (for one added from a source, the URL its source gives its object at that moment), or the built-in's (the bare path to the URL itself, paths below it appended), with the definition's `token` credential attached (a built-in's gets none) and the agent's own `authorization` and `cookie` headers dropped, and streams the answer back.
  It never goes back to the runtime itself, by its pod or Service address, or to a loopback, unspecified or link-local one: names are resolved for each connection and those addresses left out, so `502` if that leaves none.
  Redirects come back to the agent rather than being followed.
  A session without the grant gets `403`; a definition deleted, or deleted and made again under its name since it was granted, gets `404` or `403`; one whose source object isn't available (`Ready`, or `Valid` for an entry), is gone, or gives a URL that isn't http(s), gets `503`.
  Refusals are JSON-RPC errors (`-32603` for a `5xx`, `-32602` otherwise).
  Each request is logged with the session and the server's name.
  The agent's MCP config lists each granted one under its name.
  A definition whose credential is an `oauth` sign-in gets a fresh access token as `Authorization: Bearer`, and only while the definition's URL is, in canonical form, the `resource` it was signed in to, checked on the very row the token comes from (signing in again changes it in place): a server that moved gets the lapsed refusal below and no token.
  A token endpoint's `expires_in` of `0` expires the token at once; a negative one, or one past what a timestamp holds, is an answer that fails for now.
  An expired token is never attached: a refresh that gives one keeps it (and any rotated refresh token) and gets `502`.
  A token that expires within 60 seconds is refreshed first (with `resource`), on demand, never in the background; one refresh at a time per sign-in across replicas, holding its row (`SELECT … FOR UPDATE`, at most 15 seconds' wait), and a request that waited uses what the other got.
  A `401` from the server is refreshed and sent again once (the body is held, up to 8 MiB); a second `401` signs it out, unless its tokens were replaced meanwhile (another request refreshed them, or the owner signed in again: each sign-in and refresh is a new generation, compared under the row lock, not the token's string), when the request is sent again with the new one, at most twice, then gets `502` with the sign-in left as it is.
  When the token endpoint answers `invalid_grant`, `invalid_client` or `unauthorized_client`, or there's no refresh token, the sign-in has lapsed: it's marked signed out, with when and why (Settings and the dashboard's `sign_ins` show it), it isn't tried again until the user signs in, and every request gets `503` (`-32006`), "sloppod: the <name> server's sign-in has lapsed (<why>); ask the owner to sign in to it again in Settings".
  It's not a `401`, and the server's `WWW-Authenticate` is never passed on, so the agent's MCP client doesn't try to sign in itself.
  A refresh that fails for now (unreachable, a timeout, a `5xx`, `temporarily_unavailable`) gets `502` and leaves the sign-in as it was.
  A `403` with `insufficient_scope` gets `503` naming the scopes, which are kept for the next sign-in to offer.
  `list_grants` says which of the session's servers' sign-ins have lapsed.
- `/otlp/v1/<signal>` (`metrics`, `logs`, `traces`): a session agent's OpenTelemetry export (#487), identified like `/mcp`, stamped with the calling session's resource attributes (any `sloppod.*` ones it sent at any level, nested key/value lists included, replaced, metrics named `sloppod.*` dropped, a `service.name` of `sloppod-runtime` replaced by the agent's name) and forwarded (up to 16 MiB) to the URL the deployment collects that signal at (`SLOPPOD_OTLP_METRICS`, `_LOGS`, `_TRACES`), without the pod's token; a signal that isn't collected gets `404`, a caller that isn't a session `403`, a body that isn't uncompressed `application/x-protobuf` `415`, or one that doesn't decode as the signal's export `400`.
  Sessions are pointed at it only for the signals that are collected (see docs/deploy.md).

None of `/memini/*`, `/servers/<name>`, `/inference/*` and `/otlp/*` passes on headers that say who or where a request is from: `Forwarded`, `X-Real-IP`, any `X-Forwarded-*`, and the user header (`SLOPPOD_USER_HEADER`).
The request comes from the runtime, so the agent could otherwise name any user to a service that trusts them.

A session that's stopped, parked or deleted can't act, even if its pod is still up: the authorizer refuses its egress, `/mcp` gives it no tools, and `/memini/*` answers 403.

In the pod, the repository is checked out at `/workspace/repo` on the session branch.
`/workspace` is the session's own volume, kept across pod restarts.
