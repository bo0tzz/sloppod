-- The dashboard's view of an autopilot run and its digest (#137). Whether a graph's runs end with a digest session.
alter table autopilot_settings add column digest boolean not null default true;

-- The account's five-hour and weekly windows as a run started and as it stopped ({five_hour, seven_day}, each
-- {utilization, resets_at}), for how many windows it filled and how much of the week went; the session that writes its
-- digest (not a foreign key, as the run's history outlives it), what it wrote and when, or why it couldn't start.
alter table autopilot_runs
    add column quota_at_start jsonb,
    add column quota_at_stop jsonb,
    add column digest_session uuid,
    add column digest text,
    add column digest_at timestamptz,
    add column digest_error text;
create index autopilot_runs_by_digest_session on autopilot_runs (digest_session) where digest_session is not null;

-- When the digest session was held to its run at the run's end, as the run's own sessions are, so it's held once and
-- one the owner wakes after isn't held again.
alter table autopilot_runs add column digest_held_at timestamptz;
