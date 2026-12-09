-- Jobs that must run once in total, across the runtime's replicas (ADR 38, class 3): the replica holding each job's
-- lease, and an epoch that goes up with each claim, which a run checks where it records what it did. A lease lapses
-- with its replica's heartbeat in `runtime_replicas`, or is released (`replica_id` null) by a replica that drains.
create table job_leases (
    name text primary key,
    replica_id uuid,
    epoch bigint not null default 0,
    claimed_at timestamptz not null default now()
);
