-- The tools sessions asked the tool store for (ADR 12), one row per backend, version and platform: the tool's name,
-- when it was last asked for and by whom (whose GitHub App's token the installer's calls carry). The runtime renews
-- the installer's kept lock of each tool asked for lately before it ages, so no session waits on the installer for
-- that. Nothing of the session's lock entry is kept: a renewal goes by the installer's own kept lock.
create table tool_store_requests (
    backend text not null,
    version text not null,
    platform text not null,
    tool text not null,
    owner text not null,
    requested_at timestamptz not null default now(),
    primary key (backend, version, platform)
);
