-- When the session's pod last came up from a start or a wake, and why, until it parks or stops: that stretch is then
-- written as a span (#487). Kept here rather than held open, as a stretch can outlast the runtime.
alter table sessions add column stretch_started_at timestamptz, add column stretch_why text;
