-- What only a session's owner knows live (ADR 38): its open questions and permission requests, its agent's running
-- commands, what the agent did last (`doing`) and the messages queued behind its turn. The owner writes them at most
-- once a second, as it pushes them to UIs, so any replica's reads of the session serve them without its hub. They
-- count only while the replica that wrote them (`replica`) lives; null is a runtime that doesn't say which it is.
create table session_live (
    session_id uuid primary key references sessions on delete cascade,
    replica uuid,
    fields jsonb not null,
    written_at timestamptz not null default now()
);
