-- When the digest session of an autopilot run last stopped at its account's usage limit, until when it waits for the
-- reset: one that waits until the run's end or later isn't held at the end, so the reset carries it on to write the
-- digest (ADR 32, 2026-12-10).
alter table autopilot_runs add column digest_limited_until timestamptz;
