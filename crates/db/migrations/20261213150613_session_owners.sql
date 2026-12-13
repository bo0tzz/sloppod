-- Which replica owns each session (ADR 38): the one whose hub holds its live state and writes its queue, its event log
-- and its phase. A lease lapses with its replica's heartbeat in `runtime_replicas`, or is released (`replica_id` null)
-- once the session is quiet. `epoch` goes up with each claim, and the owner's writes of the session's state carry the
-- epoch they hold, so a replica that lost the lease without knowing writes nothing.
create table session_owners (
    session_id uuid primary key references sessions (id) on delete cascade,
    replica_id uuid,
    epoch bigint not null,
    claimed_at timestamptz not null default now()
);

create index session_owners_replica on session_owners (replica_id);
