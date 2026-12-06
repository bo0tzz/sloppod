# 34. The user reaches what a session serves through a preview origin

- Status: Proposed
- Date: 2026-12-06

## Context and Problem Statement

Agents serve things and make files the user wants to see: a dev server on a port, a built site, a chart, an SVG, an HTML page, a PDF. Nothing lets the user open a port a session serves or get a file out of its workspace. [ADR 13](0013-container-workloads.md) covers running workloads, not reaching them. The only way so far is a stopgap from [#597](https://github.com/bo0tzz/sloppod/pull/597): when the agent reads an image with its Read tool, the image shows below the tool call, outside the fold, and the session prompt tells agents to show pictures that way. That works only for the formats the model reads (PNG, JPEG, GIF, WebP). It costs the model the image's tokens, and it gives no full size, no download, and nothing for SVG, HTML, PDF or a whole site.

What a session serves is hostile: the agent wrote it and chose what it does. If it shares the UI's origin, it gets the user's cookies and the API. If it can make requests anywhere, it is a way around the pod's default-deny egress, since the user's browser makes those requests ([ADR 11](0011-enforcement-at-the-pod-boundary.md), its 2026-12-04 note).

How does the user open a session's ports and the files it shows, from the chat and beside it, without giving served content the UI's origin or a channel out?

bo0tzz settled three things before this ADR (session 80b178f5, 2026-12-06):

- **A wildcard preview domain.** Ports and rendered files are served from hosts under a domain the deployer configures, one origin per port, serving from `/`. The runtime logs the owner in on those hosts itself, with a short-lived one-time token it mints for the UI, so the auth proxy doesn't cover that domain.
- **Shown files are "live but cached".** The runtime reads a shown file from the pod while the pod is up, and keeps the latest copy (up to 25 MB). While the pod is parked or unreachable, it serves that copy and says how old it is.
- **The stopgap goes.** Images in tool output fold back into the tool call, and the prompt line points at the new tool.

## Considered Options

How bytes reach the pod:

- **The runtime connects to the pod's IP**, with a network policy that lets the runtime in on any port.
- **The runtime asks the Kubernetes API for a port-forward.**
- **A tunnel through the supervisor:** multiplexed over the link, or one connection back per stream.

## Decision Outcome

**Chosen: preview hosts under a configured domain, served by the runtime on a port of their own. The owner logs in there with a one-time token and gets a host-only cookie. Bytes reach the pod through connections the supervisor dials back to the runtime, one per stream. An MCP tool, `show_user`, shows a file or a port.** Raster images render inline in the chat from the UI origin. Everything else renders in a sandboxed pane beside the chat, from the preview domain. Every kind can be downloaded.

### Hosts

- **The preview domain is a chart value, `previews.domain`** (e.g. `preview.sloppod.example`; `SLOPPOD_PREVIEW_DOMAIN`). Previews are off when it's unset. Inline images and downloads still work then, since they're served from the UI origin. Ports, and the pane for other files, don't: `show_user` tells the agent so for a port. For a file, the card offers only the download.
- **A port's host is `<session>-<port>.<domain>`, and the session's files host is `<session>-files.<domain>`.** Here `<session>` is the first 12 hex digits of the session's id, e.g. `705ea9ba665f-5173.preview.sloppod.example`. That starts with the 8 digits the UI shows, so a user recognises it. Session ids are random (UUIDv4), so 48 bits make collisions negligible. A guessed name gains nothing anyway: the login cookie names the full session id, and a host whose label isn't that id's prefix is refused.
- **The domain must be same-site with the UI,** under the same registrable domain (UI `sloppod.example`, previews `*.preview.sloppod.example`). Cookies set in the pane's iframe are then first-party. Under another registrable domain they'd be third-party, and browsers that block or partition those (Safari, Firefox) would drop the login. Same-site isn't same-origin: preview pages still can't read the UI or write through its API, because the API's Origin check compares the full origin ([ADR 23](0023-users-and-ownership.md), `docs/deploy.md`). The gateway's cookies must stay host-only (no cookie domain covering the preview domain), or browsers would send them to preview hosts, and on to the served app.
- **Routing:** the runtime serves preview hosts on a port of their own, `previews` (8082), which the chart adds to the Service and the network policy (from `networkPolicy.httpFrom`, like `http`) when the domain is set. The API and UI are never served there, and preview content is never served on 8080, whatever `Host` a request names. The runtime also refuses a request on 8082 whose host isn't under the domain.
- **What the deployer adds** (`docs/deploy.md`, written with the build): a wildcard DNS record `*.<domain>` pointing at the gateway, a wildcard certificate for it, and an HTTPRoute (or Ingress) for `*.<domain>` to the Service's `previews` port, with WebSockets allowed and **without** the OIDC `SecurityPolicy` the UI's route has. The runtime authenticates those hosts itself.

### Logging in on a preview host

- **The UI asks for a token on its own origin:** `POST /api/v1/sessions/{id}/previews` with `{port}` or `{files: true}`, and an optional `path` to land on. This goes through the existing Origin check and ownership check. The runtime answers `{url}`, which is `https://<host>/_sloppod/auth?token=<token>`. The token is 32 random bytes, valid for 30 seconds and usable once. It is stored hashed in Postgres with the owner, the session, the host, the landing path and the origin of the request that minted it (its own scheme and host, as the Origin check reads them), which is the UI's origin. The landing path is kept with the token rather than put in the URL, so `/_sloppod/auth` is no open redirect.
- **`GET /_sloppod/auth?token=…` on the preview host** consumes the token: it must be unexpired, unused and minted for this host. It then sets the login cookie and answers `303` to the landing path, with `Referrer-Policy: no-referrer` and `Cache-Control: no-store`. A bad or used token gets a page saying to open the preview from sloppod again.
- **The cookie is `__Host-sloppod-preview`:** a random id, HttpOnly, Secure, SameSite=Lax, `Path=/`, no `Domain`, `Max-Age` 12 hours. The `__Host-` prefix makes it host-only, and stops a sibling preview host from planting one with the same name for the parent domain. The id names a login row (hashed in Postgres) with the owner, the session, the host, the UI origin and the expiry. A cookie for one port's host doesn't open another port's, or the files host.
- **Every request** checks four things: the cookie's login exists and hasn't expired; it's for this host; the session still exists; and the login's owner still owns it. A non-navigation request must also come from the same origin, by `Sec-Fetch-Site`. SameSite is about site, not origin, so this is what stops one preview host from making requests to another with the user's cookie. Browsers that don't send `Sec-Fetch-*` are let through. On failure, the runtime answers with a page saying to open the preview from the session in sloppod.
- **The proxy strips the login cookie** before passing a request on, and drops any `Set-Cookie` for its name from the response. The served app never sees the user's login, and can't overwrite it. The gateway's cookies never reach preview hosts while they're host-only, which `docs/deploy.md` will require.
- **Expiry and logout:** a login lasts 12 hours from its token, with no sliding. The UI mints a fresh token every time it opens a port or a file, so expiry shows only in a tab left open that long. The runtime doesn't see the gateway's logout, so logging out of sloppod doesn't end preview logins. They're bounded by their 12 hours. Settings has an action to end all of a user's preview logins (`DELETE /api/v1/previews/logins`).
- **Deleting a session** deletes its tokens and logins (the rows cascade). Archiving it does too, since nothing in the cluster is left to serve. Parking and stopping don't: the parked page below needs the login.

### How bytes reach the pod

**Chosen: the supervisor dials back one connection per stream.** When the runtime needs a stream to a session's port (or a shown file's bytes, below), it sends `OpenStream {id, port}` over the link ([ADR 17](0017-in-pod-supervisor.md)). The supervisor connects to the port on `127.0.0.1`, then `[::1]`. It opens a WebSocket back to the runtime's sessions port, `/link/v1/stream/{id}`, authenticated with the pod's token like the link. Then it copies bytes both ways as binary frames until either side closes. The runtime matches the stream to the request by its id and the pod's identity. A stream not claimed within 10 seconds is dropped. If nothing listens on the port, the supervisor answers `StreamFailed {id, reason}`, and the user gets a page saying nothing is listening on that port in the session.

- **The runtime is the HTTP proxy at the edge.** It reads each request on the preview port, checks the login, rewrites `Host` to `localhost:<port>` (so dev servers' DNS-rebinding checks, such as Vite's `allowedHosts`, let it through), and sets `X-Forwarded-Host` and `X-Forwarded-Proto: https`. It sends the request over a stream as HTTP/1.1. Streams are kept alive and pooled per session and port, so a page's many requests don't each cost a round trip to the pod. A WebSocket upgrade (dev servers' hot reload) is passed through. After the `101`, the stream carries the WebSocket's bytes both ways.
- **The supervisor refuses its own ports** (`LOCAL_PROXY`). Those add the pod's token to requests for the runtime's session endpoints, and must not be reachable from a browser.
- **Why not the pod's IP:** it adds the first ingress to session pods. ADR 17 has none ("outbound-only … fits default-deny policies"), and every session's CiliumNetworkPolicy would need a rule letting the runtime in on any port. It also misses the common case: dev servers bind to localhost by default (Vite, Next.js in dev, `python -m http.server --bind 127.0.0.1`), and the pod's IP doesn't reach them, so every agent would have to remember `--host 0.0.0.0`. Through the supervisor, what the agent can reach is what the user can open.
- **Why not multiplexing over the link:** the link carries JSON text frames, ACP and transcript sync among them. Bytes would go as base64, and a large download would hold up the session's ACP traffic behind it, with flow control to build. One connection per stream needs no protocol of its own, and the link stays a control channel.
- **Why not port-forward:** the runtime would need `pods/portforward`, close to the exec access ADR 17 keeps it out of. Every byte would also pass through the API server.
- **The boundary is unchanged.** Streams are connections from the pod to the runtime's sessions port, which session pods already reach, so no policy changes. They carry nothing of the runtime's toward the pod but the user's requests to the agent's own server: no credential, no identity header (the login cookie is stripped). A stream reaches only `localhost` in the pod. The runtime is a single replica (the Deployment is `Recreate`), so a stream always comes back to the runtime that asked for it. Running several replicas would need the stream routed to the one holding the request, which is noted here for that day.

**What preview responses may do.** Served content runs in the user's browser, so the runtime adds a `Content-Security-Policy` to every response from a preview host. It keeps a page's requests on its own host: `default-src 'self' data: blob: 'unsafe-inline' 'unsafe-eval'`, `connect-src 'self'` (WebSockets to the same host included), `form-action 'self'`, `base-uri 'self'`, and `frame-ancestors` the login's UI origin. Dev servers need inline scripts and `eval` for hot reload, and those are harmless on an origin that holds nothing. Browsers enforce every policy a response carries, so the served app's own policy can only narrow this one. A page that loads from a CDN breaks until its assets are bundled or vendored, as they would have to be for the pod anyway. The trade is deliberate: without it, a session could send out whatever it read, whenever the user opened its preview. Allowing the hosts the session's own grants reach is a possible later widening.

**A parked session's port** (or a stopped one's) answers with a page from the runtime, not a wake. The page says the session is parked and has a Wake button, a form `POST /_sloppod/wake` on the same host. That needs the login, an `Origin` equal to the host's own origin, and the owner's ownership. It wakes the session as the session menu does ([ADR 5](0005-park-and-wake.md)). The page then reloads every few seconds (a meta refresh; the page has no scripts, `default-src 'none'`) until the port answers. Opening a port never wakes a session by itself: a preview left open in a tab would otherwise keep a session up. A running session whose link is down gets a page saying the session can't be reached right now. Preview traffic counts as the user's activity for the lifecycle: it touches the session's `active_at` (at most once a minute), so a session isn't idle-parked or parked to make room while the user is using what it serves ([ADR 25](0025-session-lifecycle.md)).

Paths under `/_sloppod/` on preview hosts are the runtime's, and a served app doesn't get them.

### Shown files and ports

- **`show_user {path}` or `show_user {port}`, with an optional `title`,** is a tool on sloppod's MCP server, for work sessions and sub-sessions. It's how an agent puts something in front of the user, so the prompt line from #597 now points at it: "To show the user a file (a screenshot, a chart, a page you built) or a port you serve, call `show_user`".
  - For a path, the runtime reads the file at once (below), so a path that doesn't exist, is outside the workspace or is a directory is refused in the answer. It records a shown row (a shown id per session and path, reused when the same path is shown again) and answers `Shown (shown <id>)`.
  - For a port, it opens a stream to check that something listens, and says so if nothing does. It refuses when previews are off.
  - Like `copy_to_clipboard`, the card is the tool call in the transcript. The UI matches the result's shown id to the runtime's record and draws a card with the title (or the file's name or the port), the kind, and when the copy was read. The records come from `GET /api/v1/sessions/{id}/shown`: each one's id, path or port, title, kind, size, `read_at`, and whether a copy is kept.
- **Paths are confined to the workspace volume.** A path is absolute under the workspace (`/workspace/…`) or relative to the agent's working directory. Either way it is read once, by one shared helper in `sloppod_contracts`, next to and built on `path_segments`. The helper refuses dot segments rather than resolving them and yields the path relative to the workspace root. The runtime uses it when the tool is called and the supervisor when it reads. The supervisor opens the file with `openat2` and `RESOLVE_BENEATH | RESOLVE_NO_MAGICLINKS` from the workspace root, so a symlink can't lead outside the workspace (to the pod's ServiceAccount token, say).
- **Reads are live but cached.** On showing, and whenever the file is opened, the runtime asks the supervisor for the file over a stream (`OpenStream {id, file: {path, unless: {size, mtime}}}`). The supervisor answers with the file's size and mtime, then its bytes, or with just "unchanged" when they match the cached copy's. When the pod is parked, stopped or its link is down, the runtime serves the cached copy, and the API says when it was read (`read_at`) and that it's a copy. The UI shows "as of <time>" on the card and above the pane. A file gone from the workspace is served from the copy, saying so.
  - **Size:** a file over 25 MB isn't cached. It's served live while the pod is up, and otherwise the card says it can't be shown until the session runs. A session keeps at most 100 MB of copies. Past that, the copies opened least recently are dropped (the shown row stays, without content).
  - **Where:** in Postgres ([ADR 15](0015-postgres.md)), a `shown_files` table of rows keyed by session and path (id, path, title, size, mtime, content type, `read_at`, content `bytea` or none). Deleting the session deletes them. They outlive parking and archiving, as the transcript does, since they're part of what the chat shows.
- **Where each kind renders.** The kind is decided by content for raster images (their magic bytes) and by extension otherwise.
  - **Raster images (PNG, JPEG, GIF, WebP):** inline in the chat, from the UI origin: `GET /api/v1/sessions/{id}/shown/{shown}`. That route serves only those four types, as their own `Content-Type`, with `X-Content-Type-Options: nosniff`, `Content-Security-Policy: default-src 'none'; sandbox` and `Content-Disposition: inline`. A shown file of any other kind gets `415` there. The UI's `img-src 'self'` already allows it. The 2026-12-04 rule that a Markdown image renders as a link, even on the runtime's origin, stands. This route isn't something an author's Markdown names: the UI builds it from the shown record for the card, and Markdown images stay links. Clicking the image opens it full size in the pane.
  - **SVG, HTML, PDF, text and everything else:** in the pane, from the files host, `https://<session>-files.<domain>/<shown>/<file name>`, behind the same login as a port. Each is served with its type (`image/svg+xml`, `text/html`, `application/pdf`, `text/plain; charset=utf-8` for text, anything unknown as `application/octet-stream` with attachment) and the preview CSP above. The files host serves exactly the shown files, not their neighbours: an HTML page that needs its stylesheet and scripts next to it should be self-contained, or served on a port (`python -m http.server`), which the tool's description says.
  - **Every kind:** a download, `GET /api/v1/sessions/{id}/shown/{shown}?download`, from the UI origin, as `application/octet-stream` with `Content-Disposition: attachment; filename*=…`, `nosniff` and the same sandbox CSP. Nothing served there renders, so it needs no preview origin.

### The pane

- **A sandboxed iframe beside the chat,** on wide screens a resizable column, on narrow ones over the chat with a close button. It shows a port or a shown file, with its title, the "as of" line for a copy, reload, download for a file, and **open in new tab**. Opening and "open in new tab" each mint a fresh token, and the new tab opens with `noopener`. The session header lists the ports shown in the session, to reopen them.
- **Sandbox flags:** `allow-scripts allow-same-origin allow-forms allow-downloads`. `allow-same-origin` together with `allow-scripts` would let a frame on the UI origin remove its own sandbox. Here the frame is always on a preview origin, so `allow-same-origin` keeps it that origin rather than giving it the UI's. It needs that origin: without it the frame's origin is opaque, its requests to its own host are cross-site, and the SameSite=Lax login cookie isn't sent with them. No `allow-top-navigation` (it can't navigate the UI away), no `allow-popups` (links that open windows don't, and "open in new tab" is the UI's own button), and no `allow-modals`. The iframe also gets `referrerpolicy="no-referrer"`, and no `allow` attribute, so no permission-gated features (camera, microphone, geolocation, clipboard).
- Inline raster images in the chat are plain `<img>` elements, not frames.
- A browser whose PDF viewer won't run in a sandboxed frame gets a link in the pane to open the PDF in a new tab instead. Part 4 checks Chromium and Firefox.

### The UI's CSP

Only `frame-src` changes, and only when previews are on: `frame-src 'self' https://*.<domain>`. `'self'` is for the Mermaid frame, which `default-src 'self'` covered until now. Everything else stays: inline images and downloads come from `'self'`, and the UI never fetches a preview host, only frames it and opens it in a tab. Preview responses set `frame-ancestors` to the UI origin, so other sites can't frame them.

### The stopgap goes

When `show_user` is built (the second part), in the same change:

- Images in a tool's output fold back into the tool call like other output: `toolImages` stops lifting them out in `ToolCallView`, and `TranscriptView`'s fold rule no longer keeps a call with images out of its fold.
- The session prompt's line about reading an image to show it is replaced by the `show_user` line above (`adapter.rs`, "Working asynchronously"), and `docs/api.md` follows.

### Built in parts

1. This ADR.
2. `show_user`, the shown-file record and cache, the file reads over streams (`OpenStream` for files, the shared path helper), inline raster images, downloads, and the stopgap's removal. This needs no preview domain.
3. The preview origin: `previews.domain`, the `previews` port, token login, the port proxy over streams, the preview CSP, the parked page, the UI's `frame-src`, and `docs/deploy.md`'s section.
4. The pane: ports and the files host's kinds in the sandboxed iframe, and open in new tab.

### Consequences

- Good: a dev server works from `/` on its own origin, hot reload included, with nothing in the session's network policy changed and no ingress to pods. A server bound to localhost works as it is.
- Good: served content never shares the UI's origin, and can't make requests off its own host behind the user's back. Raster images and downloads work without any preview domain.
- Good: shown files survive parking, so the chat still shows what was shown after the pod has gone.
- Bad: the deployer adds a wildcard DNS record, a wildcard certificate and a route, under the UI's registrable domain.
- Bad: every preview byte passes through the runtime, one stream per connection, so it's on the path of something a user may load heavily. A big download or busy dev server costs the runtime bandwidth and file descriptors.
- Bad: shown-file copies sit in Postgres, up to 100 MB a session, in its backups too.
- Bad: pages that load from CDNs break in previews until their assets are local.

### Limits

- **Navigation still leaks.** The CSP stops a page's background requests, not navigations. A preview can navigate its own frame, or a tab opened with "open in new tab", to any URL, carrying data in it. That's visible to the user, unlike a beacon, and like the query-string leak of `web:read` ([ADR 11](0011-enforcement-at-the-pod-boundary.md), Limits), it isn't closed.
- **Same-site siblings.** Preview hosts are same-site with the UI and with each other. `Sec-Fetch-Site` stops cross-origin requests between them in current browsers, and the API's Origin check stops writes to the UI. A browser that sends neither header falls back on SameSite alone, which doesn't separate siblings.
- **The gateway's logout doesn't reach preview logins;** their 12 hours bound them.

## More Information

Prior art: GitHub Codespaces and Gitpod forward ports to per-port subdomains with an auth cookie set through a redirect. claude.ai renders artifacts in a sandboxed iframe on a separate origin (`claudeusercontent.com`). Jupyter's `jupyter-server-proxy` proxies ports by path, which breaks apps that expect to serve from `/`, the reason for one origin per port here.

For [ADR 13](0013-container-workloads.md)'s workloads: a server in the session's own namespace or its podman stack is reachable through the pod (a port published to `localhost`, or a forward the agent runs), so the same stream reaches it. A direct route to a namespace's Services is left until that namespace exists.
