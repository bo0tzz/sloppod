-- Sessions wait for a time or a GitHub event (#72, ADR 5): `wait_for` sets a wait, and the first of its conditions to
-- fire ends it. Every wait has a timer (`until`); `events` are the webhook events that also end it, each
-- `{event, repo, filter?}`. An ended wait is kept, with how it ended, for the count of condition wakes and for
-- archiving, which counts a session's quiet from when its last wait ended.
create table session_waits (
    id uuid primary key,
    session_id uuid not null references sessions (id) on delete cascade,
    reason text not null,
    until timestamptz not null,
    events jsonb not null default '[]',
    created_at timestamptz not null default now(),
    ended_at timestamptz,
    -- `time`, `event`, `stopped` (the agent), `ended` (the user) or `archived`.
    ended_how text,
    -- For `event`: which condition fired, the event's name and action, and its object's URL.
    fired jsonb,
    -- For one that fired: the notice its session is told, kept with the ending so a restart before it's told doesn't lose
    -- it, and when the session's queue took it.
    notice text,
    notified_at timestamptz
);
create index session_waits_session on session_waits (session_id);
create index session_waits_open on session_waits (until) where ended_at is null;
create index session_waits_untold on session_waits (ended_at) where notice is not null and notified_at is null;

-- How many times a wait firing asked the session to act: shown in the UI, to see whether waits loop.
alter table sessions add column condition_wakes integer not null default 0;
-- Whether the session parks once it's quiet for a minute while it has open waits: set by `wait_for` and by a wake for
-- news, cleared when the user wakes it by hand or writes to it.
alter table sessions add column parks_for_waits boolean not null default false;
