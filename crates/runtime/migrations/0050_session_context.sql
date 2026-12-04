-- How full the session's context is, in tokens, as its agent last said in a `usage_update` (#508), so a parked session
-- still shows it.
alter table sessions add column context_used bigint;
alter table sessions add column context_size bigint;
