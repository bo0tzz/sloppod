# 21. Credentials live in the runtime

- Status: Accepted
- Date: 2026-10-27

## Context and Problem Statement

The authorizer attaches credentials on a session's behalf ([ADR 11](0011-enforcement-at-the-pod-boundary.md)): a Claude account, a GitHub App, memory keys. There will be several of each: switchable inference accounts ([ADR 20](0020-switchable-inference-accounts.md)), more than one GitHub identity, more than one user ([ADR 23](0023-users-and-ownership.md)). Config already lives in the runtime's database, not in git ([ADR 6](0006-self-reference.md)).

## Considered Options

- Deployment-level secrets (Helm values pointing at Kubernetes Secrets), one per credential
- Kubernetes Secrets the runtime creates and manages, referenced from the database
- Rows in the database, encrypted with a master key

## Decision Outcome

Chosen option: **rows in the database, encrypted with a master key**.

- A credential has an owner, a kind (`claude`, `github-app`, `memini`), a name, non-secret config (an app ID, a URL) and a secret. The first of a kind is the owner's default; grants can name another later.
- Secrets are sealed with XChaCha20-Poly1305 under one master key. The master key and the database URI are the only deployment-level secrets.
- Credentials are added, made default and deleted through the API and UI. The API never returns a secret. There's no import from the environment.

### Consequences

- Good: accounts are runtime config like everything else; adding one is a form, not a redeploy.
- Good: database backups only ever hold ciphertext.
- Bad: losing the master key makes every stored credential unreadable; rotating it needs a re-encryption pass, which doesn't exist yet.
- Bad: the runtime can read every credential, which it needs to anyway to attach them.

## More Information

2026-10-28: a fourth kind, `chatgpt`, holds a Codex login (the `auth.json` of a `codex login`) for review sessions ([ADR 24](0024-automated-review-before-human-review.md)). The runtime refreshes its tokens itself and stores them sealed again. A memini credential's URL may not carry a username or password: the config is returned by the API, and only the secret is write-only.

2026-10-28: [ADR 29](0029-grants-name-their-credential.md) is the "grants can name another later" above: every grant names its credential, filled in from the default when the grant is made, so the default only decides what new grants get.

2026-11-07: another kind, `endpoint`: an Anthropic-compatible endpoint's base URL and the models it serves as config, its key as the secret ([#461](https://github.com/bo0tzz/sloppod/issues/461)). The runtime attaches the key to sessions' requests to it on its `/inference` route; the pod gets a placeholder.

2026-12-08: another kind, `oauth`: the owner's sign-in to an MCP server that only takes OAuth, with the runtime as the OAuth client ([#579](https://github.com/bo0tzz/sloppod/issues/579); the direction is [ADR 2](0002-capabilities.md)'s of 2026-12-05). The owner signs in once from Settings. The runtime keeps the refresh token, and attaches a fresh access token to each request a session makes to `/servers/<name>`, so no token enters the pod. This follows MCP's authorization spec as of its 2026-07-28 revision and the Client ID Metadata Document draft (`draft-ietf-oauth-client-id-metadata-document`, as of November 2026). Nothing of it is built yet; this is the design.

**The credential.** An `oauth` credential belongs to one owner's definition, and is made only by signing in, never by `POST /credentials`: the tokens come from the flow, not from a form. Its config is what the owner may see: the server it's for (`resource`), the authorization server (`issuer`), the client it signed in as (`client_id`, and `registration`: how that client came about), the scopes, when it was signed in, and, once a sign-in has lapsed, when and why. Its sealed secret is the refresh token, the current access token with its expiry, and a client secret if the client has one. The access token is stored too, not only kept in memory: with several replicas ([ADR 38](0038-several-runtime-replicas.md)) and restarts, a token kept in one process would be minted again by every other, and each refresh can rotate the refresh token. Signing in again replaces the secret of the same credential, so the definition and its grants don't change. Deleting it revokes the refresh token at the authorization server where it says how (RFC 7009 `revocation_endpoint`), best effort.

**The runtime's public URL.** The authorization server fetches the client's metadata, and sends the owner's browser back to the runtime, so both need an address outside the cluster. A new setting gives it, `publicUrl` in the chart (`SLOPPOD_PUBLIC_URL`), which must be `https`. It isn't taken from the request: the CIMD draft forbids deriving the document from request headers, and a `Host` header is what an attacker controls. Without it, signing in is off, and Settings says why: every way of getting a client needs a registered redirect URI, and that has to be stable.

**Where it's served.**
- The client ID is `<publicUrl>/oauth/client`, and the runtime serves its metadata document there. That URL is the client's identity at every authorization server, so it must not change: a new URL is a new client to them, and every owner signs in again. It is the second path, after GitHub's webhook, that reaches the runtime without signing in, because the authorization server fetches it. It acts as no user and reveals nothing but the document. `docs/deploy.md` will say to route it past the authenticating proxy, as it does for `/webhooks/github`.
- The callback is `<publicUrl>/oauth/callback`. It stays behind the authenticating proxy: the owner's browser comes back to it signed in, since it's a top-level navigation, so `SameSite=Lax` cookies are sent. The runtime checks that the signed-in user is the one who started the sign-in.

**The document** is the same for every authorization server and every owner. It is built from settings only:

```json
{
  "client_id": "https://sloppod.example.com/oauth/client",
  "client_name": "sloppod",
  "client_uri": "https://sloppod.example.com",
  "redirect_uris": ["https://sloppod.example.com/oauth/callback"],
  "grant_types": ["authorization_code", "refresh_token"],
  "response_types": ["code"],
  "token_endpoint_auth_methods_supported": ["none"],
  "token_endpoint_auth_method": "none"
}
```

`client_name` is a setting (`oauth.clientName`, default `sloppod`); it's what the consent screen names. `refresh_token` is in `grant_types` because the spec says a client that wants refresh tokens should list it. The client is public (`none`). The draft forbids a client secret in a public document, and the alternative, `private_key_jwt`, needs a key pair and a `jwks_uri`. That can come later without changing the client ID: list `private_key_jwt` first and publish the keys. Until then the refresh token is the only secret. It stays sealed in the runtime, and authorization servers must rotate a public client's refresh tokens, which the refresh below handles. The singular `token_endpoint_auth_method` is deprecated by the draft, but it's allowed beside the plural one. It is there for authorization servers built against the draft's `-00`, which MCP cites. The response has `Cache-Control: max-age=3600`.

**Discovery**, each time the owner signs in, and not when refreshing:
1. The runtime sends the server an unauthenticated MCP request (`initialize`). From a `401`, it takes the `resource_metadata` URL and any `scope` in the `WWW-Authenticate` header. Without a `resource_metadata` URL, it tries the RFC 9728 well-known URIs, as the spec orders them: first with the server's path (`/.well-known/oauth-protected-resource/<path>`), then at the root.
2. The protected resource metadata's `resource` must equal the definition's URL in canonical form (RFC 9728 §3.3). Canonical form lowercases the scheme and host, drops a default port and any fragment, and otherwise keeps the path as it is, including a trailing slash: `/mcp` and `/mcp/` are different resources to a server that tells them apart, and the spec allows a trailing slash where it means something. If they differ, the server is describing some other resource, and the sign-in stops.
3. If `authorization_servers` lists more than one server, the runtime takes the first one. If an earlier sign-in used one of them, it takes that one, which keeps its client.
4. The runtime fetches that server's metadata from the endpoints the spec lists, in its order. For an issuer with a path, that's RFC 8414 with the path inserted, then OpenID Connect Discovery with the path inserted, then with the path appended. For an issuer without a path, it's RFC 8414, then OpenID Connect Discovery. The document's `issuer` must be identical to the one the runtime asked for, or it isn't used.
5. The metadata must list `S256` in `code_challenge_methods_supported`. If it doesn't, the runtime refuses to go on, as the spec requires.

Every one of these fetches is the runtime's own request to an address a server chose. So each goes through the same checks a definition's URL does ([#349](https://github.com/bo0tzz/sloppod/issues/349): not the runtime, loopback, unspecified or link-local, checked on every connection), follows no redirects, and takes at most 64 KiB and 10 seconds. The authorization server's endpoints must be `https`, as the spec requires. The MCP server itself may be plain `http` inside the cluster, like any definition. The token endpoint and issuer found at sign-in are kept on the credential, and refreshing uses them. If the server later names another authorization server, that's seen at the next sign-in, not during a refresh. The spec has a client keep each client per issuer and never present one to another server, and the credential does that.

**Which client**, in the spec's order of preference:
1. **A pre-registered client**, if the owner gives one: a client ID, and a secret if it's confidential. They give it on the sign-in form, for a server whose authorization server knows neither of the ways below, or one that only lets in clients registered by hand. It is kept on the credential (its secret sealed), tied to the issuer it was given for. Signing in again offers it again for the same issuer. If the issuer changed, it's refused with a message: a client belongs to the server that issued it.
2. **CIMD**, if the metadata has `client_id_metadata_document_supported: true`. The client ID is the document's URL. Nothing is registered, and it works the same with every authorization server that supports it, which is why MCP made it the default.
3. **Dynamic client registration** (RFC 7591), if the metadata has a `registration_endpoint`. The runtime registers the document's metadata with `application_type: "web"`, as the spec asks, and keeps the client it gets back on the credential, tied to the issuer. Signing in again to the same issuer reuses that client. DCR is deprecated as of 2026-07-28, but many authorization servers support only it so far.
4. **None works.** This happens when the owner gave no client, the authorization server advertises neither CIMD nor DCR, or registration is refused. Then the sign-in doesn't start. Settings says why, and shows what to do: register a client with that authorization server, with the redirect URI `<publicUrl>/oauth/callback`, and give its ID (and secret) on the sign-in form. That's the spec's last step ("prompt the user to enter the client information").

The runtime follows what the metadata advertises. It doesn't try CIMD with an authorization server that doesn't say it supports it, because the owner would land on an error page at the authorization server. The draft added the flag for exactly that reason.

**The authorization request.**
- **PKCE** is always `S256`, with a fresh 32-byte verifier for each sign-in.
- **`state`** is 32 random bytes, used once. The runtime keeps a pending sign-in under its hash in the database: the owner, the definition, the verifier (sealed), the issuer, the resource, the client and the scopes. It expires after 10 minutes. It's in the database, not in memory, because the callback may reach another replica. The callback takes the pending sign-in and deletes it in one statement. A `state` that is unknown, expired, already used or another user's is refused, before anything else in the response is read.
- **`iss`**: the callback checks it against the recorded issuer, as RFC 9207 and the spec's table say. A present `iss` must match exactly. An absent one is refused when the metadata has `authorization_response_iss_parameter_supported: true`. On a mismatch, the response's `error` isn't shown either.
- **`resource`** (RFC 8707) is the `resource` the protected resource metadata gave, exactly as it gave it, once step 2 has found it equal to the definition's URL. It's kept on the credential, and that one string is what every later check compares with. It goes in the authorization request, the token request and every refresh, whether or not the authorization server says it supports it, as the spec requires. The runtime attaches the token only to a definition whose URL, in the same canonical form, is still equal to it, so a move between `/mcp` and `/mcp/` counts as a move. If a definition's URL changes (the owner edits it, or its source's object moves), its credential is for another server. Requests then get the sign-in error below, and no token goes to the new address. The spec forbids sending a token to a server it wasn't issued for, and a moved URL is the easy way to do that by accident.

**Scopes.** By default the runtime asks for the `scope` of the server's `401` challenge. If there was none, it asks for the protected resource metadata's `scopes_supported`. If that is missing too, it sends no `scope`, and the authorization server decides. That is the spec's order. It adds `offline_access` when the authorization server's `scopes_supported` lists it, since without a refresh token the owner has to sign in again each time an access token expires. The sign-in form shows this list before the owner signs in, and they can edit it: add a scope the default leaves out, or drop one they won't give sessions. The scopes asked for are kept on the credential, and the form starts from them the next time. The runtime never steps up scopes by itself: that needs the owner's browser. If a server answers `403` with `insufficient_scope`, the session gets the error below, naming the scopes. The runtime also records them on the credential, so the next sign-in offers what was asked for before plus those, as the spec's step-up flow does.

**Refreshing**, on demand only:
- **When.** The runtime refreshes when a request needs a token and the stored one expires within 60 seconds. It also refreshes when the server answers `401` to a token the runtime thought was good. In that case the request is sent again once with the new token. The body is already read into memory (up to 8 MiB) before it's forwarded, so it can be sent again. An access token with no `expires_in` is used until a `401`.
- **Not in the background.** A server no session uses costs nothing. If its refresh token lapses from disuse, that shows the next time a session needs it, as below.
- **One refresh at a time per credential, across replicas.** The refresh runs in a transaction that holds the credential's row (`SELECT … FOR UPDATE`) while it calls the token endpoint. When the lock is free, it reads the row again. If another request refreshed the token meanwhile, it uses that token and doesn't refresh. A rotated refresh token can be used only once. Two replicas refreshing at the same time would spend it twice, and the authorization server may then revoke the whole grant. The ChatGPT login's refresh has the same problem with a lock in one process ([ADR 38](0038-several-runtime-replicas.md)), and it can move to this one.
- **Bounds.** A refresh gets 10 seconds, and a request waits at most 15 seconds for the lock. The request it serves is waiting meanwhile.
- **Storing.** The new tokens are stored before the access token is used. If storing fails after a rotation, the old refresh token is already spent, so the credential is marked as needing sign-in. Losing it silently would be worse.

**When a refresh fails.** It depends on why:
- **Lapsed.** The token endpoint answers `invalid_grant`, `invalid_client` or `unauthorized_client`, or a refresh would be needed but there's no refresh token. The sign-in has lapsed. The credential is marked signed out, with when and why, and it isn't tried again until the owner signs in. Every request to a server that uses it gets the same refusal: a JSON-RPC error with `503`, which the API codes as unavailable (#480). It says: `sloppod: the <name> server's sign-in has lapsed (<why>); ask the owner to sign in to it again in Settings`. The status is not `401`. The agent's MCP client would take a `401` as its cue to run its own OAuth flow, which can't work from the pod: it has no browser and no egress to the authorization server, and it shouldn't hold the token anyway. For the same reason, a `401` the server still gives after the one retry becomes this refusal, and the server's `WWW-Authenticate` is never passed on. The owner hears of it without a session telling them. The credential shows as signed out in Settings, with a Sign in button. The dashboard's Needs you lists it until they sign in again or delete it. That's the notice. A lapse starts no turn anywhere.
- **Transient.** The token endpoint can't be reached, times out, answers `5xx` or `temporarily_unavailable`. The request gets the `502` it gets today for a server that can't be reached. The credential is unchanged, and the next request tries again.

**What it extends.**
- `sloppod_base::credential_kinds` gets `OAUTH`.
- `sloppod_accounts::credentials` gets minting an `oauth` credential's access token, with the refresh and its lock, beside the ChatGPT login's.
- `crates/provisions/src/definitions.rs`: `token_header` takes an `oauth` credential as well as a `token` one. `forward` checks the resource, retries once after a `401`, and turns a server's `401`, and a `403` with `insufficient_scope`, into the refusals above. A definition's `credential_id` may name either kind.
- A new `crates/runtime/src/oauth.rs`: discovery, the registrations, starting a sign-in, the callback and the document. Its fetches go through `Reach` with the #349 checks.
- A migration for pending sign-ins.
- `crates/observe`'s config gets `public_url` and `oauth_client_name`.
- The dashboard gets the lapsed sign-ins.
- The agent's `list_grants` shows a server whose sign-in has lapsed as such.

**The API**, as a sketch for `docs/api.md`. It goes into that file with the build:

```
GET  /oauth/client                          the client ID metadata document; no user, outside /api/v1; 404 without publicUrl
GET  /oauth/callback?code&state&iss          the owner's browser, signed in; finishes a sign-in and redirects to Settings
                                             (?oauth=<definition id>&result=signed-in, or &error=<why>)
GET  /api/v1/capabilities/{id}/oauth  -> OAuthDiscovery   discovers now; 404 for a definition not theirs; 409 without publicUrl
POST /api/v1/capabilities/{id}/oauth  -> {authorize_url}  body: {scopes?: string[], client?: {client_id, client_secret?}};
                                             the UI sends the browser there; 400 when discovery fails or no client works
                                             (saying why); 409 without publicUrl
```

```ts
type OAuthDiscovery = {
  resource: string;            // the protected resource metadata's, as it gave it (equal to the definition's URL in canonical form)
  issuer: string;              // the authorization server it would sign in at
  registration: "pre-registered" | "cimd" | "dcr" | "none"; // which client it would use; "none": give one (client in the POST)
  scopes: string[];            // what it would ask for: the credential's last scopes plus any challenged since, else the default above
  redirect_uri: string;        // to register a client by hand
  signed_in?: string;          // the definition's oauth credential, if it has one
  why?: string;                // for "none", or discovery that stopped: what went wrong
};

// CredentialKind gains:
//   | "oauth"  // made only by signing in (POST /credentials refuses it); config: {definition, resource, issuer,
//            //   client_id, registration, scopes, signed_in_at, signed_out?: {at, reason}}; secret: the tokens (never returned)
```

The dashboard's Needs you gets `sign_ins: {credential, definition, name, signed_out: {at, reason}}[]`.

2026-12-08, built ([#579](https://github.com/bo0tzz/sloppod/issues/579)): as designed above, with these refinements, which `docs/api.md` describes:
- **A second `401` signs the server out.** If the server refuses a token that was just refreshed, the credential is marked signed out ("the server refused a token just refreshed"), and the request gets the lapsed refusal. The design said only that such a request gets the refusal. But Settings would then show a sign-in as fine while sessions are told to ask the owner to sign in again. Marking it also stops every later request from spending a refresh on a server that won't take the token. It applies only while that token's generation (new with each sign-in and refresh) is still the credential's: a `401` to one another request or a new sign-in replaced meanwhile sends the request again with the new one.
- **Only the listed errors lapse a sign-in.** A refresh refused with another OAuth error (`invalid_scope`, `invalid_request`) counts as transient: `502`, with the credential unchanged.
- **The credential keeps more in its config:** the authorization and revocation endpoints, how the client authenticates at the token endpoint (`token_auth`: `none` for CIMD and the runtime's registrations, `client_secret_basic` or `client_secret_post` for a confidential client given by hand, as the server lists them), and the scopes asked for with `insufficient_scope` since the last sign-in (`challenged`).
- **Deleting a definition deletes its sign-in**, revoking it first: the sign-in is for that server alone. A sign-in finishing holds the definition's row while it keeps and attaches its credential, and deleting it holds the same row, so the two take turns.
- **A client given by hand names its issuer** (`client.issuer`, as Settings showed it), and the sign-in is refused if discovery now finds another, so its secret goes only to the authorization server it was registered with.
- **`OAuthDiscovery`'s `resource` and `issuer` are absent** when discovery stopped before finding them. `why` says where it stopped.
- **End-to-end tests run a plain-`http` authorization server.** A hidden setting, `SLOPPOD_OAUTH_INSECURE_HTTP`, lets its endpoints be `http` (dev/e2e.sh, `dev/mock-oauth.js`). It isn't in the chart, and a real deployment never sets it.
- The ChatGPT login's refresh still uses its in-process lock. Moving it to the row lock is left for later.
