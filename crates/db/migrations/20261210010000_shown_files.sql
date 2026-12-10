-- Files sessions show the user (ADR 34): a record per session and path, while it isn't retracted. The bytes are a cache
-- in the blob store (`shown/<session>/<id>`), kept when `kept`; the record says what was last read and when.
create table shown_files (
    id uuid primary key,
    session_id uuid not null references sessions (id) on delete cascade,
    -- Relative to the workspace root, as `sloppod_contracts::workspace_path` yields it.
    path text not null,
    title text,
    size bigint not null,
    -- Nanoseconds since the epoch, as the supervisor reads it.
    mtime bigint not null,
    content_type text not null,
    read_at timestamptz not null,
    -- Whether a copy is in the blob store; a missing object counts as none whatever this says.
    kept boolean not null default false,
    -- When it was last opened (shown, served): a session's copies past its cap go least recently opened first.
    opened_at timestamptz not null default now(),
    created_at timestamptz not null default now(),
    retracted_at timestamptz,
    retraction_reason text
);

create unique index shown_files_current on shown_files (session_id, path) where retracted_at is null;
create index shown_files_session on shown_files (session_id, created_at);
