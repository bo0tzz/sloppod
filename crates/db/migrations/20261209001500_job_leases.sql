-- Jobs that must run once in total, across the runtime's replicas (ADR 38, class 3): the replica holding each job's
-- lease, and an epoch that goes up with each claim, which a run checks where it records what it did. A lease lapses
-- with its replica's heartbeat in `runtime_replicas`, or is released (`replica_id` null) by a replica that drains.
create table job_leases (
    name text primary key,
    replica_id uuid,
    epoch bigint not null default 0,
    claimed_at timestamptz not null default now()
);

-- Each quota reset announced (ADR 38): every replica plans the resets and wakes for them, and the first to record one
-- here announces it, so it's announced once however many replicas saw it pass, and by whichever is alive. `what` is
-- the window, or `limit` for the end of a limit.
create table quota_resets_announced (
    credential_id uuid not null,
    what text not null,
    resets_at timestamptz not null,
    primary key (credential_id, what, resets_at)
);
