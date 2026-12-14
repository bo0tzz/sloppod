-- What sessions on endpoint models spent was read from Claude Code's cost counter, which prices them at Anthropic's
-- rates. The runtime now leaves those series out and counts what the endpoint recorded instead, so these sessions are
-- read again from the start: what the store still has of them.
delete from session_spend
where session_id in (select session_id from endpoint_spend where session_id is not null)
   or session_id in (select id from sessions where model like 'endpoint:%');
