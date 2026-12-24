# syntax=docker/dockerfile:1@sha256:572cebbc2b15e6f84c077742952674889cb63cd5e9b80abdffcbe587b6f19183
# Two images from one build: `--target runtime` and `--target session`.

FROM rust:1.100.1-trixie@sha256:df62ac7989cb1de3fe91497ed50fdb5148534baafcb75bdabef0a5f7b965f7a2 AS chef
ARG CARGO_CHEF_VERSION=0.1.78
RUN cargo install cargo-chef --locked --version ${CARGO_CHEF_VERSION}
WORKDIR /src

FROM chef AS plan
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY crates crates
RUN cargo chef prepare --recipe-path recipe.json

# Dependencies build in their own layer, which only changes with the manifests and lockfile, so CI's layer cache
# keeps it across commits. The crates are all the build reads, so a change elsewhere (the UI, the chart) reuses the
# build too.
FROM chef AS build
ARG CARGO_BUILD_JOBS=4
COPY --from=plan /src/recipe.json recipe.json
RUN cargo chef cook --release --locked --recipe-path recipe.json
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY crates crates
RUN cargo build --release --locked -p sloppod-runtime -p sloppod-supervisor -p sloppod-cli \
    && mkdir /out && cp target/release/sloppod target/release/sloppod-supervisor target/release/sloppodctl /out/

# sloppodctl alone, for dev/e2e.sh in CI (`--target cli --output type=local,dest=<dir>`).
FROM scratch AS cli
COPY --from=build /out/sloppodctl /sloppodctl

# The sealers' browser halves (ADR 36): sops compiled to WebAssembly, served with the UI.
FROM golang:1.27.4-trixie@sha256:0265811751813d84b20ece57dc7af6c2f9832595c5e8dc3d138f05aca9f9bf28 AS sealers
WORKDIR /src
COPY ui/sealers ui/sealers
RUN ui/sealers/sops/build.sh /out

FROM node:26.15.1-trixie-slim@sha256:a74d637856659a6f5bb7e8e815a0c9c0be1901711ae0d0279c1e8a53e8d0c27e AS ui
WORKDIR /ui
COPY ui/package.json ui/package-lock.json ./
RUN npm ci
COPY ui/ ./
COPY --from=sealers /out static/sealers
# What this image was built from: publish.yml passes the commit on main and the tag on a release. The UI is baked with
# it and the runtime carries it (below), so a page can tell when the runtime it reaches has been redeployed since
# (#448), and the two can't name different builds, whatever a chart or a deployment says.
ARG SLOPPOD_BUILD=
RUN SLOPPOD_BUILD="$SLOPPOD_BUILD" npm run build

FROM debian:trixie-slim@sha256:353279db7fe205451ab3aaf24621c31ce51c344b72fc8a1e9e8003dc03833747 AS runtime-headless
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*
COPY --from=build /out/sloppod /usr/local/bin/sloppod
# The runtime reports this as its build; `SLOPPOD_BUILD=` — the value without a build arg — is no name at all, which
# the runtime reads as not knowing one.
ARG SLOPPOD_BUILD=
ENV SLOPPOD_BUILD=${SLOPPOD_BUILD}
USER 65532:65532
ENTRYPOINT ["sloppod"]

FROM runtime-headless AS runtime
COPY --from=ui /ui/build /usr/share/sloppod/ui
COPY --from=ui /ui/build-viewers /usr/share/sloppod/viewers

FROM debian:trixie-slim@sha256:353279db7fe205451ab3aaf24621c31ce51c344b72fc8a1e9e8003dc03833747 AS memini
ARG MEMINI_VERSION=v0.7.47
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates git \
    && git clone --depth 1 --branch ${MEMINI_VERSION} https://github.com/eleboucher/memini /memini

FROM node:26.15.1-trixie-slim@sha256:a74d637856659a6f5bb7e8e815a0c9c0be1901711ae0d0279c1e8a53e8d0c27e AS session
ARG MISE_VERSION=v2026.12.14
ARG MISE_SHA256=84f22ab67d913ff12e98d6275c0a5aa4d11bcfa6cd2e55deda364982575c336a
ARG ADAPTER_VERSION=0.118.1
ARG CODEX_ADAPTER_VERSION=2.13.0
RUN apt-get update && apt-get install -y --no-install-recommends \
        ca-certificates curl git gh jq less procps ripgrep tini unzip xz-utils zstd \
        build-essential pkg-config \
        # Shared libraries a headless Chromium links against, so sessions can install one (e.g. Playwright's) and
        # run it. The browser itself is a session's own tool.
        libasound2t64 libatk-bridge2.0-0t64 libatk1.0-0t64 libatspi2.0-0t64 libcairo2 libcups2t64 libdbus-1-3 \
        libdrm2 libgbm1 libglib2.0-0t64 libnspr4 libnss3 libpango-1.0-0 libx11-6 libxcb1 libxcomposite1 \
        libxdamage1 libxext6 libxfixes3 libxkbcommon0 libxrandr2 libfontconfig1 libfreetype6 fonts-liberation \
    && rm -rf /var/lib/apt/lists/*
RUN curl -fsSL -o /usr/local/bin/mise \
        https://github.com/jdx/mise/releases/download/${MISE_VERSION}/mise-${MISE_VERSION}-linux-x64 \
    && echo "${MISE_SHA256}  /usr/local/bin/mise" | sha256sum -c - \
    && chmod +x /usr/local/bin/mise
ARG GH_STACK_VERSION=v0.3.0
ARG GH_STACK_SHA256=957e822cfa7e435cd84a297cd96c419b58e51e3ac58be249762c24bd9e45099b
# gh stack (github/gh-stack), for stacked pull requests; the supervisor links it as a gh extension.
RUN curl -fsSL -o /usr/local/bin/gh-stack \
        https://github.com/github/gh-stack/releases/download/${GH_STACK_VERSION}/linux-amd64 \
    && echo "${GH_STACK_SHA256}  /usr/local/bin/gh-stack" | sha256sum -c - \
    && chmod +x /usr/local/bin/gh-stack
RUN npm install -g @agentclientprotocol/claude-agent-acp@${ADAPTER_VERSION} \
        @agentclientprotocol/codex-acp@${CODEX_ADAPTER_VERSION} \
    && npm cache clean --force
# The adapter's Claude Code, as `claude`: the runtime's judgements run it one-shot (ADR 26).
RUN test -x /usr/local/lib/node_modules/@agentclientprotocol/claude-agent-acp/node_modules/@anthropic-ai/claude-agent-sdk-linux-x64/claude \
    && ln -s /usr/local/lib/node_modules/@agentclientprotocol/claude-agent-acp/node_modules/@anthropic-ai/claude-agent-sdk-linux-x64/claude \
        /usr/local/bin/claude
COPY --from=memini /memini/plugin /opt/sloppod/plugins/memini
COPY plugins/web-search /opt/sloppod/plugins/web-search
COPY --from=build /out/sloppod-supervisor /usr/local/bin/sloppod-supervisor
# The node image's `node` user is uid 1000, which session pods run as.
USER 1000:1000
WORKDIR /workspace
# tini reaps the orphaned processes agents leave behind, which the supervisor as PID 1 wouldn't.
ENTRYPOINT ["tini", "--", "sloppod-supervisor"]
