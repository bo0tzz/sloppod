-- Whether a run's sessions get a standing approval of their pull requests and stacks (ADR 32's note of 2026-12-22):
-- set per graph, and taken by a run when it starts.
alter table autopilot_settings add column auto_approve boolean not null default true;
alter table autopilot_runs add column auto_approve boolean not null default true;

-- Standing approvals a run made for its sessions, which a later run that wakes one changes to its own setting.
alter table standing_approvals add column by_autopilot boolean not null default false;
update standing_approvals a set by_autopilot = true
where a.session_id is not null and a.target is null
  and a.kind in ('github.pr.create', 'github.stack.create')
  and a.edits = '{"auto_merge": true}'::jsonb
  and exists (select 1 from autopilot_run_sessions r where r.session_id = a.session_id and not r.woken);
