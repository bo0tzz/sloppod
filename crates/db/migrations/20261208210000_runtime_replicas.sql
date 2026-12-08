-- The runtime's processes (ADR 38): each registers on start, under an id of its own, and writes its heartbeat every
-- few seconds; one whose heartbeat is old is dead. A clean shutdown deletes its row. Times are the database's, so
-- replicas' clocks don't have to agree.
create table runtime_replicas (
    id uuid primary key,
    address text,
    started_at timestamptz not null default now(),
    heartbeat_at timestamptz not null default now(),
    draining boolean not null default false
);
