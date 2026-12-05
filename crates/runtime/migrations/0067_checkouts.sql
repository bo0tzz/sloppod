-- The state of a session's checkouts as its supervisor last said (ADR 25), when, and the state of those with work not
-- pushed that its agent was last nudged to push, so the same state isn't nudged twice.
alter table sessions
    add column checkouts jsonb,
    add column checkouts_seen_at timestamptz,
    add column checkouts_nudged text;
