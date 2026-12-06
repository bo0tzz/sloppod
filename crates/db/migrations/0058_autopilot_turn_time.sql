-- How long each of a run's sessions was in a turn while the run had it, counted a minute at a time by the controller:
-- the last window's pacing needs how long a session takes (ADR 32, step 3).
alter table autopilot_run_sessions add column turn_seconds integer not null default 0;
