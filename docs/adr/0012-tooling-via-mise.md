# 12. Tools come from mise via a trusted installer

- Status: Accepted
- Date: 2026-10-26

## Context and Problem Statement

Sessions need CLI tools: some from the project, some from their capabilities, such as `kubectl` for a cluster capability. Baking tools into the image makes it specific to its user and stale. A shared, writable tool cache shared between sessions can be poisoned by any one of them.

## Decision Outcome

Tools are first-class [mise](https://mise.jdx.dev) tools.

- **Tools are not access.** A binary can't do anything without egress and credentials, so tools are not capabilities, and there's no capability per tool. A session's tool set is:
  - a base set of dev tools
  - the project's `mise.toml`
  - the project's defaults ([ADR 1](0001-sessions-decoupled-from-directories.md))
  - anything the agent asks for, auto-approved by default

  A capability may *suggest* tools as a convenience (a cluster capability brings its CLI), but never gates on them.
- **Image:** the base image is minimal: OS, mise, and the agent adapter.
- **Installs:** a **trusted installer** in the runtime is the only writer to a **read-only tool store**. It installs only locked versions, verified against checksums and provenance (`MISE_LOCKED=1`, `MISE_LOCKED_VERIFY_PROVENANCE=1`; `mise.lock` records per-platform URLs, checksums and SLSA/cosign/attestations). It locks the requested versions itself, from mise's registry and upstream, and refuses a tool whose entry in the session's `mise.lock` disagrees: a session's agent can edit its lock, and installing from it would let one session poison a version for every other (amended 2026-12-10, see More Information).
- **In sessions:** sessions mount the store read-only. When a session needs a missing tool or version, the installer installs it; the session never writes to the store.
- **Downloads:** the installer keeps a private central download cache, so tools need no pull-through cache.
- **Project dependencies** are a separate concern: npm/pnpm, Go modules, PyPI and container images are still installed per session and would otherwise be re-downloaded every time. They use pull-through caches for now. Later they could follow the same pattern: the runtime prefetches from lockfiles into a read-only store. Lockfile integrity hashes make a poisoned cache detectable either way.

### Consequences

- Good: no tool-specific images, and a session can't affect another session's tools.
- Bad: tools without a lock entry or checksum need the installer to compute and pin them first.

## More Information

Spike, 2026-10-26, mise 2026.10.18:

- **Read-only store:** a session with the store mounted read-only ran the locked tool.
- **Unlocked versions:** requesting a version not in the lockfile failed without installing anything.
- **Poisoned cache:** after a cached download was replaced with a fake script, a fresh install detected the mismatch (the download cache is content-addressed with blake3), downloaded again, and installed a binary matching the lockfile checksum.

2026-12-04: what's built ([#74](https://github.com/bo0tzz/sloppod/issues/74)). At session start the supervisor runs `mise install` from the repository's `mise.toml` into the session's own volume, only when it has a `mise.lock`, with `MISE_LOCKED` and `MISE_LOCKED_VERIFY_PROVENANCE` set. The session image has mise and the agents, and the agent installs further tools itself, through the `packages` grant. The trusted installer, the read-only tool store, its download cache and the base dev tool set aren't built.

Spike, 2026-12-10, mise 2026.12.4, for building the store (in a session pod, with the store made read-only by `chmod`):

- **Storage:** the user's cluster has a CephFS StorageClass, `ceph-filesystem`, that session pods can mount ReadWriteMany. The chart should take the store's StorageClass as a value (it has none yet), with `ceph-filesystem` as the example.
- **Shared installs:** after `mise install --shared <store>`, a session with `MISE_SHARED_INSTALL_DIRS=<store>` (read-only) and its own data dir runs `mise install` (also with `MISE_LOCKED`) as "already installed" and writes nothing; `mise ls` shows the versions as `(shared)`, and `mise exec`, `mise which` and tasks run them from the store. A version not in the store installs into the session's own data dir as before.
  - **Shims need a fix:** `--shared` doesn't write the `.mise.backend.toml` a plain install puts in each tool's directory, so `mise reshim` in a session makes no shims for tools whose directory name isn't a registry name (`github:cli/cli` is `github-cli-cli`); `mise exec` and tasks don't need it, but sessions find tools through the shims on their `PATH`. Rather than `--shared`, the installer runs a plain `mise install` with the store mounted as `<MISE_DATA_DIR>/installs`: mise writes its own metadata (each tool's `.mise.backend.toml`, the store-wide `.mise-installs.toml` and the alias links `2`, `2.62`, `latest`), and a session's `reshim` then makes shims for every tool. Since every install rewrites that one `.mise-installs.toml`, the installer holds a single lock for the whole store while it installs, not one per tool and version; installs into the store are rare (once per tool and version for every session), so running them one at a time costs little. Fixing `--shared` upstream to write `.mise.backend.toml` would allow per-tool locks again.
  - The `ubi` backend is gone from mise (`github:` replaces it).
- **Locked installs:** `MISE_LOCKED=1` and `MISE_LOCKED_VERIFY_PROVENANCE=1` work for installs into the store (aqua `jq`, core `node`, `github:cli/cli` with GitHub attestations, `github:BurntSushi/ripgrep`). Re-verifying provenance adds nothing for a lock entry that records none.
- **Rust:** mise's rust backend installs the toolchain with rustup into `RUSTUP_HOME`, puts rustup's proxies (`cargo`, `rustc`, ...) in `CARGO_HOME/bin`, and makes the store's `rust/<version>` a symlink to that `CARGO_HOME/bin`. In a session it treats the version as installed only when that symlink points into the session's own `CARGO_HOME/bin`, and it runs tools from `CARGO_HOME/bin`, with `RUSTUP_TOOLCHAIN` set to the version.
  - A read-only `RUSTUP_HOME` (with a private `CARGO_HOME` holding the proxies) builds, runs clippy and fmt, and keeps cargo's registry and `cargo install` private. But a session's `mise install` of rust fails (rustup's `toolchain install` writes a temp file under `RUSTUP_HOME` even for a toolchain it has), and so does a `rust-toolchain.toml` asking for a version, component (`rust-src`) or target (`wasm32-unknown-unknown`) the store lacks.
  - What works: the store holds the installer's `RUSTUP_HOME`; the installer runs with `CARGO_HOME` at the same path every session uses for its own, so the `rust/<version>` symlinks point where mise looks; each session has a private `RUSTUP_HOME` whose `toolchains/<name>` entries are symlinks to the store's toolchains (plus rustup's `settings.toml`), and a private `CARGO_HOME` whose `bin` holds links to the store's rustup proxies. Then `mise install` sees rust as installed, builds use the store's toolchain, and a version the store lacks installs into the session's own `RUSTUP_HOME`. A component or target missing from a store toolchain still fails (rustup can't write into the read-only toolchain), so the installer installs the ones the session's `rust-toolchain.toml` asks for.
  - Rust's lock entry is only a version: rustup verifies its downloads against the channel manifest it fetches from static.rust-lang.org, so there are no URLs or checksums to compare.
- **Lock trust** (decided by the user on 2026-12-10: the installer installs from its own resolution, never from a session's lock): `mise lock` keeps an entry already in the lockfile, so it can't check a session's lock: with a session's URL and checksum changed, `mise lock --dry-run` reports every entry unchanged. The installer instead writes its own `mise.toml` in a private directory with only the requested `tool = "version"` pairs and no lockfile, runs `mise lock --platform <session's platform>` (e.g. `linux-x64`), compares each entry's backend, version, `url`, `checksum` and `options` with the session's lock (ignoring `url_api`, `checksum_source` and `provenance`), and runs `mise install` into the store with `MISE_LOCKED` and `MISE_LOCKED_VERIFY_PROVENANCE` from its own lock.
  - aqua, `github:` and core tools such as node lock a URL and checksum, with provenance where the tool publishes it (GitHub attestations for `cli/cli`). For a release with no published checksum mise takes one from its versions host (`checksum_source = "mise-versions"`); with `MISE_USE_VERSIONS_HOST=0` it downloads the asset and hashes it (the same value for ripgrep and kopium), so the installer's own download is the trusted one. The installer sets that.
  - `npm:` tools lock a digest of a per-tool lockfile under `.mise/locks/`, which the comparison would need too; `npm:`, `cargo:`, `go:` and `pipx:` weren't tried with `--shared`.
  - A version already in the store is "installed" to mise whatever bytes it holds, so if upstream replaces an asset under the same version and locks refresh, the store would keep serving the old one. The installer records the URL and checksum it installed each store entry from, next to the entry, and before reusing an entry checks them against its fresh lock; on a mismatch it refuses the tool and says so rather than serving the stale build.
  - Tool options (`asset_pattern`, `bin`, ...) change what's installed but not where: `github:BurntSushi/ripgrep` 14.1.1 with an `asset_pattern` for the i686 build installs to the same `github-burnt-sushi-ripgrep/14.1.1` as the default x86_64 build. The lock records them (`options`), so the comparison catches a session asking for them, but the store can hold only one build per tool and version. The installer must also ignore the session's `[settings]` (e.g. `url_replacements`) and tools whose source is a URL the session gives (`http:`).

2026-12-10: what's built (the store; [#835](https://github.com/bo0tzz/sloppod/pull/835) and its follow-up). With the chart's `toolStore` on (a ReadWriteMany claim, e.g. on `ceph-filesystem`), the trusted installer and the read-only store work as the spike above found:

- **Installer:** the runtime runs `sloppod-supervisor install-tools` as a Job, the only pod that mounts the store read-write (as mise's `installs`), one at a time across replicas under one ADR 38 lock. It locks the requested versions itself and refuses a tool whose entry in the session's lock disagrees, one with tool options, a backend other than aqua, `github:` and core (`npm:`, `cargo:`, `go:`, `pipx:`, `http:`), and a store entry whose recorded URL or checksum upstream has since replaced. It installs rust into the store's `RUSTUP_HOME` with the components and targets the session's `rust-toolchain.toml` lists, and keeps the rustup binary in the store.
- **Sessions:** session pods mount the store read-only, and the supervisor sets `MISE_SHARED_INSTALL_DIRS` to the session's view of it: links to every store entry but the ones the installer refused as replaced upstream, which mise then doesn't see. At start, for a repository with a `mise.lock`, the supervisor sends the repository's tools (the `[tools]` of every `mise.toml` it has and its `.tool-versions`, merged as mise reads them), `mise.lock`, platform and `rust-toolchain.toml` to the installer over the supervisor link instead of running `mise install` into the session's volume, then makes shims. A tool the installer refuses, or an install that fails, isn't installed into the session's volume instead (most failures would fail there too, and a broken store should show rather than quietly bring back per-volume copies): the session starts without it, and its status says why, per tool. Tools the agent adds later install into its own volume.
- **Rust in sessions:** each session has its own `RUSTUP_HOME` on its volume, with `toolchains/<name>` links to the store's toolchains and a copy of the store's rustup `settings.toml`, and its own `CARGO_HOME` at the path the installer used, whose `bin` holds rustup's proxies linked to the store's rustup. The links are made again on every start, as toolchains land in the store while sessions run. A version the store lacks installs into the session's own `RUSTUP_HOME`.
- Without `toolStore`, sessions still install their locked tools into their own volume as before. Not built: the base dev tool set, the agent asking the installer for tools, and `npm:`, `cargo:`, `go:` and `pipx:` tools or tool options in the store.
