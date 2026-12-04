-- How full the session's context is, in tokens, as its agent last said in a `usage_update` (#508), so a parked session
-- still shows it.
alter table sessions add column context_used bigint;
alter table sessions add column context_size bigint;
-- When the report kept came in: one that came in before it, kept after it, changes nothing.
alter table sessions add column context_seen_at timestamptz;
