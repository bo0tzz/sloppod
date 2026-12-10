-- Ports sessions show the user (ADR 34): a record per session and port while it isn't retracted. The UI lists them in
-- the session's header to open on the preview domain. Its ids share `show_user`'s answers with `shown_files`.
create table shown_ports (
    id uuid primary key,
    session_id uuid not null references sessions (id) on delete cascade,
    port integer not null check (port between 1 and 65535),
    title text,
    created_at timestamptz not null default now(),
    retracted_at timestamptz,
    retraction_reason text
);

create unique index shown_ports_current on shown_ports (session_id, port) where retracted_at is null;
create index shown_ports_session on shown_ports (session_id, created_at);
