-- How long each of a run's sessions held one of its slots, counted a minute at a time by the controller, replacing
-- its time in a turn: the fallback rate is per slot-hour, so what a session needs is that rate times its time holding
-- a slot (ADR 32). A session counted before has none, and isn't averaged.
alter table autopilot_run_sessions add column slot_seconds integer not null default 0;
alter table autopilot_run_sessions drop column turn_seconds;
