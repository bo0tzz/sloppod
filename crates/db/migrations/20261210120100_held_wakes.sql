-- How many times news about its own work has woken a session held after this run (ADR 32's note of 2026-12-10).
alter table autopilot_run_sessions add column held_wakes integer not null default 0;
