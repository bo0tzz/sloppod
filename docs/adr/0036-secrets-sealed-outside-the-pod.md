# 36. Secrets a session needs are sealed outside the pod, in the browser where it can

- Status: Accepted
- Date: 2026-12-07

## Context and Problem Statement

A session working on a Kubernetes deployment needed SOPS-encrypted secrets in its pull request ([#375](https://github.com/bo0tzz/sloppod/issues/375)). sloppod had no way to do that, so the user checked the PR out and encrypted them by hand. Today the only way to give a session a value is to type it into the chat, which sends it to the model provider, keeps it in the transcript, and puts it in a pod the agent controls.

The agent never needs the plaintext. It needs something sealed so that only the secret's destination can open it: a sops file only the cluster's age key decrypts, a `SealedSecret` only the controller opens, a GitHub Actions secret only the runner reads. So the user can supply the value in a form of its own, something outside the pod can seal it, and the agent only ever gets the sealed result. That is safe because the pod never holds anything that could unseal it, not because the agent behaves.

Decided with bo0tzz on 2026-12-04 (in [#375](https://github.com/bo0tzz/sloppod/issues/375)):

- **The hard line:** a secret's plaintext never goes near a model. It never reaches the pod, the agent, a transcript, a prompt or a reviewer ([ADR 24](0024-automated-review-before-human-review.md)).
- **Sealing runs in the browser where it can.** The runtime is acceptable only for a sealer the browser can't run.
- **sops with age comes first.**

How does a session ask for a secret, who seals it to which key, how is the result checked, and how does it reach the session?

## Considered Options

Where sealing runs:

- **In the user's browser,** from a form the runtime serves, with keys the runtime looked up.
- **In the runtime,** which receives the values over TLS, seals them in memory and drops them.
- **In the pod,** the agent running `sops` on values the user hands it.
- **By hand,** as now: the user checks out the branch and encrypts.

How the agent asks:

- **A request kind of its own,** a tool and a card that are only for secrets.
- **`ask_user` with a secret field.**

## Decision Outcome

**Chosen: a secret request, a tool and form of its own, sealed in the browser by a sealer that takes its keys from a source the agent can't write, checked twice, and delivered by the runtime.** Sealing in the pod breaks the hard line. Sealing by hand works but is what #375 asks to replace. Runtime sealing stays, for sealers the browser can't run.

### The request

- **A tool, `request_secret`,** with:
  - `sealer`: which sealer, e.g. `sops`;
  - `repo` and `path`: the repository and where the sealed file goes in it, for sealers that make a file;
  - `template`: the file's content, with a placeholder `{{secret:NAME}}` as the whole of each value that's a secret;
  - `fields`: one per placeholder name, with a label and a description the form shows ("The OAuth client secret from the provider's console"), whether it takes several lines (a certificate, a key, a kubeconfig), and its encoding: `plain`, or `base64` where the file holds values base64-encoded, as a Kubernetes Secret's `data` does.

  The values go into the parsed file, never into its text: a placeholder is replaced by the value as a string (base64-encoded first where its field says so), and the file is written out again, so a value with newlines or quotes can't change the file's structure.

  A Kubernetes Secret, the case #375 came from, is such a template: `metadata` as the agent writes it, and each value under `stringData` (or base64-encoded under `data`) a placeholder, sealed under the usual rule `encrypted_regex: '^(data|stringData)$'`, and read by whatever decrypts sops files in the cluster (Flux, KSOPS) as any other. One Secret per file at first, since a template has one document.

  Like `ask_user` ([ADR 4](0004-asynchronous-interaction.md)) it returns at once, with the request's id, and the answer comes later as a notice. `withdraw_secret_request {id, reason}` takes it back.
- **Not `ask_user`.** An answer to a question goes to the agent as text. A question with a field marked secret would be one bug, or one misread card, away from sending the value to the model. The user's rule is simpler: secrets go only into the secret form, and nothing typed there goes to the agent. The card looks like nothing else in the chat: a lock, the sealer, the destination and the keys it seals to, and inputs that don't echo.
- **Who has it:** work sessions and sub-sessions, with the repository granted. The form goes to the session's owner, like their questions and proposals. Reviewers and the utility session don't have it.
- **Checked when asked.** The runtime looks up the sealer's keys and checks the template against them (below) when the tool is called, so an agent that put a placeholder where it would stay plaintext hears so at once, and the user never sees a request that couldn't be sealed safely.
- **Kept like a question.** The request is stored until it's sealed, declined or withdrawn, survives restarts, and the session is `waiting` while it's open. It holds no secret: the template and the labels are the agent's own text.

### The sealer extension point

A sealer is a new extension point ([ADR 7](0007-extension-points.md)). It has two halves, because the part that sees the values runs in the browser:

- **In the runtime** (a `Sealer` trait in `sloppod-contracts`):
  - a manifest: name, version, the formats it takes, where it seals (`browser` or `runtime`) and how its result is delivered (`file` or `action`);
  - `keys(request)`: the keys to seal to, read from the sealer's key source (below), with where they came from, for the form to show;
  - `check(template, keys)`: whether every placeholder sits where the sealer will encrypt it, and the form's fields if so;
  - `verify(sealed, template, keys)`: whether a sealed result is what the template and keys promised (below), run by the browser's module too;
  - `seal(values, template, keys)`: only for a sealer that seals in the runtime.
- **In the browser:** a module the UI registers under the sealer's name, which takes the template, the keys and the values typed into the form, seals them, and checks its own result the way `verify` does before sending it.

The core dispatches by name and by the manifest's delivery kind, never by which sealer it is. A sealer is the first extension point that brings code to the UI; for built-ins that's a module in `ui/`, and a plugin that adds one later has to ship its browser half too.

### Keys come from a source the agent can't write

If the agent chose the keys, it would seal to a key of its own and open the result. So each sealer names where its keys come from, and it's never the session's checkout or anything the pod sends:

- **sops:** the repository's `.sops.yaml` at the head of its default branch, read by the runtime (from GitHub's API until the mirrors of [ADR 19](0019-repositories-from-runtime-mirrors.md) exist). The first `creation_rules` entry whose `path_regex` matches the target path gives the age recipients and the rule's encryption settings. A change to `.sops.yaml` reaches the default branch only through a reviewed pull request, so a session that needs new recipients proposes that first.
- Later sealers: the cluster controller's certificate (kubeseal), GitHub's repository public key (Actions secrets).

**The form shows the keys:** the age recipients, the `.sops.yaml` and commit they came from, linked, and the rule that matched. Recent `age-keygen` makes post-quantum recipients (`age1pq1…`, about two thousand characters), so the form shows each one's start and end with the rest folded away. It doesn't show a fingerprint of its own making. The user is the last check that these are the keys they meant.

### Checks on the output

Two checks, one on the template before sealing and one on the result after. Both are structural: they compare parsed files, and neither searches the text for the values. A search would refuse good results whenever a value also appears by chance in a public part of the file: a username `admin` next to `namespace: admin`, an empty value, a short one that turns up in ciphertext. And the structural check already proves what the search was for.

1. **Placeholders only where values get encrypted** (`check`). sops leaves keys in plaintext. Under a rule's `encrypted_regex`, `unencrypted_suffix` or comment regex it leaves some values and comments in plaintext too: sealing a Kubernetes Secret under `encrypted_regex: '^(data|stringData)$'` leaves `metadata`, its annotations and their comments as written. A placeholder in an annotation would put the secret in the file in plaintext. `check` applies the matched rule's settings to the parsed template and refuses a placeholder anywhere sops wouldn't encrypt it: in a key, in a comment, or in a value the rule leaves alone. It also refuses YAML anchors, aliases and tags, and more than one document, which would make that harder to be sure of. The runtime runs it when the tool is called; the browser's module runs it again before sealing.
2. **The result is the template, with everything the rule selects encrypted** (`verify`). sops encrypts every value the rule selects, not only the placeholders: `stringData.USERNAME: admin` next to `stringData.PASSWORD: '{{secret:PASSWORD}}'` comes out with both encrypted. `verify` parses the result and checks four things:
   - it has the template's structure: the same keys in the same places, and no others, apart from the `sops` block;
   - every value the rule leaves in plaintext is the template's own;
   - every value the rule selects, each placeholder's among them, is an `ENC[AES256_GCM,...]` value;
   - the `sops` block holds only what sops writes there: an `age` entry (`recipient` and `enc`) for exactly each of the rule's recipients, the rule's settings (e.g. `encrypted_regex`), `lastmodified`, `mac` and `version`.

   The template held no values, so a result whose plaintext parts are all the template's own and whose other parts are all ciphertext has no plaintext value in it. The browser's module runs `verify` before sending the result, and the runtime runs it again when the result arrives. Neither can check that an ordinary value it finds encrypted is the template's, since that would take a private key; the tests hold the module to that. The runtime's run catches a bug in the browser's module, not a malicious browser: the browser is the user's own.

What sealing can't hide: an encrypted value reveals the length of its plaintext and its type (sops writes `type:str`, `type:int` and so on into each value).

**The file is sealed as a whole.** sops's `mac` covers every value, including the ones it leaves in plaintext (unless the rule sets `mac_only_encrypted`). The agent can't change even the public parts afterwards, such as renaming the Secret or moving its namespace: tools that decrypt the file (Flux, KSOPS) refuse one whose MAC doesn't match. A change to anything in the file is a new request. The tool's description says so, so the agent gets the public parts right in the template.

### Sealing in the browser

- **sops with age seals in the browser, and it's sops itself:** sops's own Go packages and age's, compiled to WebAssembly, behind a small Go entry point that links only the age key source, fills the placeholders in sops's own parsed tree and encrypts it as `sops encrypt` would. sloppod never writes its own implementation of the sops format, age or any other sealer's cryptography (bo0tzz, 2026-12-07): a format written again drifts from the real one, and a mistake there is a secret leaked or a file nobody can open. The module is loaded only when the form opens, since it's several megabytes. Its tests decrypt its output with the real `sops` and an age key, and compare it with the template filled in. They use classic X25519 recipients and post-quantum ones, and cover:
  - each of the rule's encryption settings;
  - templates that mix ordinary values and placeholders under keys the rule encrypts, where sops encrypts both;
  - a value that also appears in a public part of the file (`admin` as both a username and a namespace);
  - empty, short and multi-line values;
  - `verify` refusing a result with a value moved to a plaintext position, a key added, or a recipient added or missing.
- **Only the sealed result leaves the browser.** The values live in the form's inputs and the sealing call, and nowhere else: no draft is saved, nothing goes to `localStorage`, the composer or the runtime, and the inputs are cleared once the result is sent or the form is closed. The request the browser makes to the runtime carries only the sealed file.
- **First formats:** YAML and JSON, with age recipients only. A rule that also names PGP, a KMS, Vault or key groups is refused for now, rather than sealed to only some of its keys, which would make a file the others can't open.
- **A whole file, not a value added to one.** Adding a value to an existing sops file needs its data key, which only a private key opens; the browser doesn't have one. A request makes or replaces a whole file, so the user enters all its values, and a session that needs to change one value of many asks for the file again (or splits it into files of their own).

### Runtime sealing, for sealers the browser can't run

A sealer whose manifest says `runtime` gets the values in one request from the form, over TLS, seals them in memory and drops them. They're never stored, logged, traced or put in an event, and the form says the runtime seals this one. That still keeps them away from any model; it's the fallback, not the default.

### Delivery and telling the agent

- **A file (sops, kubeseal):** once `verify` passes, the runtime stores the sealed file with the request, sends it to the session's supervisor ([ADR 17](0017-in-pod-supervisor.md)), which writes it into the checkout at `path`, and queues a notice for the agent: the request's id, the path, the sealer, the fields it holds and the recipients, and that the file is uncommitted, for the agent to commit and push like any other change. The notice holds no value. A path is checked with the same shared helper that checks paths elsewhere (relative, inside the repository, not under `.git`), and the supervisor refuses to write through a symlink. A file that exists is replaced, and the notice says so.
- **A parked session** is woken by the notice; a pod that isn't running gets the file when its supervisor next links, before the notice reaches the agent. The stored copy is ciphertext, so keeping it is no risk; it's dropped once the supervisor confirms the write.
- **An action (GitHub Actions secrets, later):** the runtime carries it out itself with the sealed value, like an approved proposal ([ADR 3](0003-proposals-and-trusted-executor.md)): the user filling in and sending the form is the approval. The notice tells the agent it's set.
- **Declined:** the user can decline, with a reason, which the notice carries.

### Consequences

- Good: a session can ship encrypted secrets in its pull request without the user leaving sloppod, and nothing a model sees ever held the plaintext: not the pod, the transcript, the reviewer, nor the runtime for a sealer that seals in the browser.
- Good: safety doesn't depend on the agent. It chooses where values go and what they're called, but not the keys, and a template that would leave a value in plaintext is refused twice.
- Good: one form and one request serve every sealer to come; a new one is a sealer, not a new flow.
- Bad: a sealer brings browser code, which no other extension point does, and for sops a WebAssembly build of several megabytes, kept in step with sops's releases.
- Bad: a repository needs `.sops.yaml` on its default branch before a session can seal to it, so a new repository takes a pull request first.
- Bad: changing one value means re-entering the whole file.
- Bad: nothing stops a user pasting a secret into the chat anyway; the form only gives them somewhere better to put it.

## More Information

Later sealers, each through the same request and form:

| Sealer | Sealed with | Where | The agent gets |
|---|---|---|---|
| sops / age | recipients from `.sops.yaml` on the default branch | browser | the encrypted file, in its checkout |
| Sealed Secrets (`kubeseal`) | the controller's public certificate, fetched by the runtime from the cluster a grant names | browser (kubeseal's own Go code, in WebAssembly) | a `SealedSecret` manifest, in its checkout |
| GitHub Actions secret | the repository's or environment's public key, from GitHub's API | browser (a sealed box from libsodium's own WebAssembly build, libsodium.js) | nothing: the runtime sets it, and the notice says so |
| A sloppod secret bound to a grant ([ADR 11](0011-enforcement-at-the-pod-boundary.md): "secrets a human wants a session to use") | the runtime's master key ([ADR 21](0021-credentials-live-in-the-runtime.md)) | runtime: it has to attach the value to requests, so it has to hold it | a placeholder, as for credentials today |

Also left for later: sops with PGP, KMS or Vault keys and key groups; dotenv, INI and binary files; the user giving recipients in the form for a repository without `.sops.yaml`; and a warning in the chat's composer when what's typed there looks like a secret.

Considered and not chosen:

- **`ask_user` with a secret field.** Less to build, but a secret would then travel the path answers take to the agent, guarded by a flag.
- **The session branch's `.sops.yaml`.** It's what `sops` in the checkout would use, and the agent writes it.
