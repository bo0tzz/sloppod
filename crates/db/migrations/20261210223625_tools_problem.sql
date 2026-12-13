-- Why the repository's tools weren't installed as the session's pod last started (ADR 12), kept past the agent being
-- ready, unlike agent_status; cleared once a start installs them.
alter table sessions
    add column tools_problem text;
