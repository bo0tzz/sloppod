-- Shown files published at a public link (ADR 34, 2026-12-21). A snapshot is the bytes one publication or proposal of
-- it froze, in the blob store as `published/<id>`; it's kept while a live publication serves it or an undecided
-- proposal would, and counts towards its owner's quota until the sweep deletes it.
create table publication_snapshots (
    id uuid primary key,
    owner text not null,
    session_id uuid not null references sessions on delete cascade,
    shown_id uuid not null references shown_files on delete cascade,
    name text not null,
    content_type text not null,
    size bigint not null,
    created_at timestamptz not null default now()
);
create index publication_snapshots_by_owner on publication_snapshots (owner);

-- A public link to a shown file: `/public/<token>/<name>`. The token's SHA-256 finds it; the token itself is kept
-- sealed with the master key, so the owner can copy the link again. Publishing the file again moves `snapshot_id`;
-- revoking ends the link for good.
create table publications (
    id uuid primary key,
    owner text not null,
    session_id uuid not null references sessions on delete cascade,
    shown_id uuid not null references shown_files on delete cascade,
    name text not null,
    token_hash bytea not null unique,
    sealed_token bytea not null,
    snapshot_id uuid not null,
    content_type text not null,
    size bigint not null,
    created_at timestamptz not null default now(),
    updated_at timestamptz not null default now(),
    expires_at timestamptz,
    last_served_at timestamptz,
    revoked_at timestamptz
);
create index publications_by_owner on publications (owner, created_at);
create index publications_by_session on publications (session_id);
create unique index publications_live_per_shown on publications (shown_id) where revoked_at is null;
