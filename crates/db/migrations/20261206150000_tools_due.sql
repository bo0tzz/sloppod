-- MCP servers the session's agent was restarted for and hasn't had yet: it's told once a start brings them.
alter table sessions add column tools_due text[] not null default '{}';
