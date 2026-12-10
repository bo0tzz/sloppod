-- When the digest session of an autopilot run first stopped at its account's usage limit: such a digest isn't held at
-- the run's end, so the limit's reset carries it on to write the digest (ADR 32, 2026-12-10).
alter table autopilot_runs add column digest_limited_at timestamptz;
