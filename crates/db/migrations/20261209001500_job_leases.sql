-- Jobs that must run once in total, across the runtime's replicas (ADR 38, class 3): the replica holding each job's
-- lease, and an epoch that goes up with each claim, which a run checks where it records what it did. A lease lapses
-- with its replica's heartbeat in `runtime_replicas`, or is released (`replica_id` null) by a replica that drains.
create table job_leases (
    name text primary key,
    replica_id uuid,
    epoch bigint not null default 0,
    claimed_at timestamptz not null default now()
);

-- Credentials' quota resets (ADR 38): a window starting over, or `limit` for the end of a limit. Kept as quotas are
-- stored, one row per reset, so a reset is announced once it passes by whichever replica looks first, even if the
-- window was replaced by its next period meanwhile, or the replica that stored it is gone; `announced_at` says it
-- was. A row stays for two days after its reset, so replicas can tell their own UIs of it, and is then dropped.
create table quota_resets (
    credential_id uuid not null references credentials (id) on delete cascade,
    what text not null,
    resets_at timestamptz not null,
    announced_at timestamptz,
    -- False for a reset not to announce: one that only moves one that passed already a little later (its quota is told
    -- to the UIs then), or one that passed before this table was.
    announce boolean not null default true,
    primary key (credential_id, what, resets_at)
);

-- The resets the quotas kept so far say, a limit whose end nobody said ending when it's tried again (`PROBE_AFTER`).
-- Those still to come are announced once they pass. Those that passed in the two days before (how long a reset is kept)
-- were announced by the runtime before, or, if it was down at the time, are left unannounced rather than announced
-- twice; they're kept so a later report that still says them doesn't make them new.
insert into quota_resets (credential_id, what, resets_at, announce)
select r.credential_id, r.what, r.resets_at, r.resets_at > now()
from (
    select q.credential_id, w.key as what, (w.value ->> 'resets_at')::timestamptz as resets_at
    from credential_quotas q, jsonb_each(q.windows) w
    union all
    select q.credential_id, 'limit', coalesce(q.resets_at, q.observed_at + interval '30 minutes')
    from credential_quotas q
    where q.limited
) r
where r.resets_at > now() - interval '2 days'
on conflict do nothing;
