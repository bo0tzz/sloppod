-- An item a session wrapped up (ADR 32, #543): its note of what's done and what's left, the session, where it pushed
-- and the run it was held to, as {note, session_id, repo, branch, run_id, at}. Cleared when a session links the item
-- again or it's done.
alter table work_items add column wrapped_up jsonb;

-- When a run told one of its sessions to wrap up, and when it did.
alter table autopilot_run_sessions add column told_to_wrap_up_at timestamptz, add column wrapped_up_at timestamptz;

-- A run the owner stopped to wrap its sessions up keeps going until they've had their notice; this is when they asked.
alter table autopilot_runs add column stop_requested_at timestamptz;
