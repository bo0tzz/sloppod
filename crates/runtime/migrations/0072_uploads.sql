-- Files uploaded to a session for a prompt to link to. `data` is kept until the session's supervisor has written the
-- file to `path` in the pod, then cleared; `path` is then where it was written. `session_id` is null for a file
-- uploaded for the first message of a session not started yet. One no prompt refers to (`referenced_at`) within a day
-- is swept.
create table uploads (
    id uuid primary key,
    owner text not null,
    session_id uuid references sessions on delete cascade,
    name text not null,
    file_name text not null,
    path text not null,
    mime_type text not null,
    size bigint not null,
    data bytea,
    created_at timestamptz not null default now(),
    referenced_at timestamptz,
    written_at timestamptz
);
create index uploads_session on uploads (session_id);
create index uploads_unreferenced on uploads (created_at) where referenced_at is null;
