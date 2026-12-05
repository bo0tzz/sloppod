-- The session an aimed run started alongside it to groom the items its target needs that aren't marked unattended
-- (ADR 32's note of 2026-12-05). Not a foreign key, as the run's history outlives the session.
alter table autopilot_runs add column groomer uuid;
