# sloppod

A runtime for coding-agent sessions on Kubernetes. The design lives in the ADRs (`docs/adr`, indexed in `README.md`), and the order of work in sloppod's work graph (`docs/practice.md`). Read the ADRs that cover what you're changing before changing it; if the change contradicts one, say so instead of silently diverging.

## Layout

Each crate's `lib.rs` says which modules it holds; `docs/development.md` has the full map. Test helpers are behind each crate's `test-util` feature, which the runtime's dev-dependency turns on.

- `crates/contracts`: extension-point traits ([ADR 7](docs/adr/0007-extension-points.md)); the core never branches on which implementation it has.
- `crates/protocol`: wire types for the runtime API and the supervisor link.
- `crates/accounts`: credentials used on users' behalf (ADR 21) and their usage limits.
- `crates/base`: runtime modules that need nothing of it: session proxy, vault, pods and placement, locks across replicas (ADR 38), `kube` grant rules, the API's error type.
- `crates/db`: queries, migrations (`MIGRATOR`), session store, histories and their search, tags, waits.
- `crates/enforcer`: Cilium as the enforcer ([ADR 11](docs/adr/0011-enforcement-at-the-pod-boundary.md)) and the certificate authority.
- `crates/github`: the GitHub App client and how sloppod names things there (branches, `may_push`).
- `crates/observe`: config, events, traces, the texts' versions, telemetry.
- `crates/session`: the session hub, its agent link and background tasks, usage limits, `SessionHandle` across replicas.
- `crates/state`: `AppState` and the registries and small state structs it holds; the runtime re-exports them at their old paths.
- `crates/work`: work graphs ([ADR 30](docs/adr/0030-work-items.md)) and their costs (ADR 37); HTTP handlers stay in the runtime.
- `crates/provisions`: what a session is given: agents and their prompts (`adapter`), MCP servers, grants, skills, quota, spend.
- `crates/board`: the coordination board ([ADR 33](docs/adr/0033-coordination-board.md)), pull requests, rebases and the egress policies.
- `crates/lifecycle`: starting, parking, waking and archiving sessions, sub-sessions, the supervisor link, endpoints, storage, transcripts (ADR 34).
- `crates/proposals`: proposals of outward actions and their code reviews.
- `crates/autopilot`: the graph autopilot ([ADR 32](docs/adr/0032-graph-autopilot.md)).
- `crates/runtime`: the `sloppod` binary: API, ACP proxy, authorizer, the peer link between replicas.
- `crates/supervisor`: the session pod's entrypoint ([ADR 17](docs/adr/0017-in-pod-supervisor.md)). `crates/cli`: `sloppodctl`, a test client.
- `ui`: the web UI (SvelteKit SPA with @immich/ui); `ui/mock` is a mock runtime for its tests; `ui/sealers/sops` is the sops sealer's browser half (ADR 36).
- `charts/sloppod`: the Helm chart. `Containerfile` builds both images (`--target runtime`, `--target session`).
- `docs/api.md` is the contract between the runtime and UIs; `docs/deploy.md` covers deploying; `docs/practice.md` is how we work with sloppod: read it before taking on work.

## Working here

- Tools come from `mise.toml`. `mise run check` runs the format check, clippy and tests, the same as CI; run it before you push. Database tests use `#[sqlx::test]` against a throwaway Postgres (`dev/with-db.sh`).
- UI: `cd ui && npm ci`, then `npm run check`, `npm run test:unit` and `npm run test:e2e` (Playwright, after `npx playwright install chromium`); `mise run ui:check` runs them all.
- Inside a sloppod session there's no container runtime: the kind cluster, `dev/e2e.sh` and `dev/rollback.sh` run in CI. `docs/development.md` says how to run them on a machine with docker, and when CI runs them.
- Migrations (`crates/db/migrations`) only add, never drop, rename or tighten (expand, then contract: ADR 38), and are never edited once merged. A new one is named `YYYYMMDDHHMMSS_name.sql` from `date -u`, later than `crates/db/latest-migration`, and its name goes into that file. `docs/development.md` has the details; tests next to `MIGRATOR` check them.
- Keep the docs in step with the code: a PR that changes behaviour described in an ADR, `docs/*.md` or this file updates them in the same PR. If a change contradicts an ADR, amend the ADR in the same PR (with a dated note under More Information) or say in the PR why it doesn't need to.
- Write one sentence per line in Markdown docs under `docs/` (not the ADRs). A list item's further sentences are indented to its text; code blocks and tables stay as they are.
- ADRs are MADR style. Numbers are permanent and append-only; add new ones to the README index under the right group.
- Logic that more than one place needs is shared, not repeated, above all where it decides security: parsing request paths, building URLs from branch or repository names, minting and attaching credentials, identifying a session.
- A new pinned version (a Containerfile `ARG`, a tool in a script) needs a matching `customManagers` entry in `renovate.json`.
- What every session is given each turn has a size budget (#447): a test in `crates/runtime/src/texts.rs` pins it. A change that grows it raises the figure in the same change; one that shrinks it lowers it.
- A change to what agents are told (the session prompt in `adapter.rs`, a tool's description, the judge's prompt in `inference.rs`, the reviewer's texts in `reviewer.rs` and `reviews.rs`) runs `mise run evals`, puts its report in the PR and saves the baseline (`dev/evals/README.md`).
- Only comment code for intent a reader couldn't infer.
