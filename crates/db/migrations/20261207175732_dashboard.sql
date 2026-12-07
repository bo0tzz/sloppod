-- The home page's "since you were last here" (#137): when the user was last seen in the web UI, and when their visit
-- before this one ended, which is what the dashboard counts from.
alter table user_settings add column seen_at timestamptz;
alter table user_settings add column last_visit_at timestamptz;

-- Sessions' failures, for the dashboard's failed group: a turn that failed, or an agent that failed to start or exited.
create table session_failures (
    session_id uuid not null references sessions (id) on delete cascade,
    title text not null,
    description text,
    at timestamptz not null default now()
);
create index on session_failures (session_id, at);
