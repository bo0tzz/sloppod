-- A run aimed at one item (ADR 32's note of 2026-12-05): it starts only what that item needs, and ends once it's done.
-- Not a foreign key, so a run's history outlives its target.
alter table autopilot_runs add column target uuid;
