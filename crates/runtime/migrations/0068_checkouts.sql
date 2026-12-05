-- The state of a session's checkouts as its supervisor last said (ADR 25): the checkouts, whether every one could be
-- read, whether it was taken as the pod stopped (cleared when a pod runs again, from when on, in
-- `checkouts_running_since`, no report taken earlier counts as final), and when it was taken (a
-- report taken earlier never replaces it); and the state of those with work
-- not pushed that its agent was last nudged to push, so the same state isn't nudged twice.
alter table sessions
    add column checkouts jsonb,
    add column checkouts_complete boolean not null default false,
    add column checkouts_final boolean not null default false,
    add column checkouts_running_since timestamptz,
    add column checkouts_seen_at timestamptz,
    add column checkouts_nudged text;
