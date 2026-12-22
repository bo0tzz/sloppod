-- Each autopilot run's last pace, which its API and gauges show from whichever replica answers, and when it was last
-- passed over, so a run is passed over once a minute across replicas rather than once by each (ADR 38).
alter table autopilot_runs
    add column pace jsonb,
    add column passed_at timestamptz;
