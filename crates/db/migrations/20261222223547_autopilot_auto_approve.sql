-- Whether a run's sessions' pull requests and stacks are approved once their review passes (ADR 32's note of
-- 2026-12-22): set per graph, and taken by a run when it starts.
alter table autopilot_settings add column auto_approve boolean not null default true;
alter table autopilot_runs add column auto_approve boolean not null default true;
