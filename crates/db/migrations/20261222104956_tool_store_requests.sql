-- The tools sessions asked the tool store for (ADR 12), one row per backend, version and platform: when last, by whom
-- (whose GitHub App's token the installer's calls carry) and the session's lock entry for it. The runtime renews the
-- installer's kept lock of each tool asked for lately before it ages, so no session waits on the installer for that.
create table tool_store_requests (
    backend text not null,
    version text not null,
    platform text not null,
    wanted jsonb not null,
    owner text not null,
    requested_at timestamptz not null default now(),
    primary key (backend, version, platform)
);
