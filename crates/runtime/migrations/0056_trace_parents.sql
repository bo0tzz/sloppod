-- The span a session was started from, as a W3C traceparent (#487): a sub-session's spawn, a reviewer's proposal. Its
-- turns' traces link to it.
alter table sessions add column trace_parent text;
-- The span a proposal was made in, which its review rounds' spans go under.
alter table proposals add column trace_parent text;
