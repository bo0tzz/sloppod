-- When a run's sessions' slot time was last counted, as the minute it was counted in (ADR 38): passes on several
-- replicas count each minute once.
alter table autopilot_runs add column slots_counted_at timestamptz;
