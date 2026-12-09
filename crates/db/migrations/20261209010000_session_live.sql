-- What only a session's owner knows live (ADR 38): its open questions and permission requests, its agent's running
-- commands, what the agent did last (`doing`) and the messages queued behind its turn. The owner writes them at most
-- once a second, as it pushes them to UIs, so any replica's reads of the session serve them without its hub. They
-- count only while the replica that wrote them (`replica`) lives; null is a runtime that doesn't say which it is.
-- `version` goes up with each write of that replica's, so it clears only what it wrote, not what it has written since.
create table session_live (
    session_id uuid primary key references sessions on delete cascade,
    replica uuid,
    version bigint not null,
    fields jsonb not null,
    written_at timestamptz not null default now()
);
