-- A grant that runs out a while after it was last used rather than at a fixed time (ADR 11, `web:read`): each use moves
-- `expires_at` to this long after it. Null for a fixed expiry, or none; setting an expiry by hand clears it.
alter table session_grants add column idle_for interval;
