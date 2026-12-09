-- Jobs that must run once in total, across the runtime's replicas (ADR 38, class 3): the replica holding each job's
-- lease, and an epoch that goes up with each claim, which a run checks where it records what it did. A lease lapses
-- with its replica's heartbeat in `runtime_replicas`, or is released (`replica_id` null) by a replica that drains.
create table job_leases (
    name text primary key,
    replica_id uuid,
    epoch bigint not null default 0,
    claimed_at timestamptz not null default now()
);

-- Each credential's next quota resets (ADR 38): a window starting over, or `limit` for the end of a limit. Kept as
-- quotas are stored, so a reset is announced once it passes by whichever replica looks first, even if the window was
-- replaced by its next period meanwhile, or the replica that stored it is gone. `announced_at` says it was.
create table quota_resets (
    credential_id uuid not null references credentials (id) on delete cascade,
    what text not null,
    resets_at timestamptz not null,
    announced_at timestamptz,
    primary key (credential_id, what)
);

-- The resets the quotas kept so far say are next.
insert into quota_resets (credential_id, what, resets_at)
select q.credential_id, w.key, (w.value ->> 'resets_at')::timestamptz
from credential_quotas q, jsonb_each(q.windows) w
where w.value ->> 'resets_at' is not null and exists (select 1 from credentials c where c.id = q.credential_id);
insert into quota_resets (credential_id, what, resets_at)
select q.credential_id, 'limit', q.resets_at from credential_quotas q
where q.limited and q.resets_at is not null and exists (select 1 from credentials c where c.id = q.credential_id);
