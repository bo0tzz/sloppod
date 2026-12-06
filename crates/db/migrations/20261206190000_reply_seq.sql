-- The seq of the session's last agent message, so a list of sessions can tell which have a reply the user hasn't read
-- (against `session_reads`). Only agent messages count: tool calls, notices and the user's own messages don't. It
-- isn't filled in for what came before it, so sessions don't all turn unread at once.
alter table sessions add column reply_seq bigint;
