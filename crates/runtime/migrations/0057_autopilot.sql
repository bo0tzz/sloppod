-- Graph autopilot (ADR 32, #543): per graph, the account a run hands over, how many sessions it runs at once, their
-- model and the grants each starts with beyond its item's, and the paths its standing approvals leave out.
create table autopilot_settings (
    graph_id uuid primary key references work_graphs on delete cascade,
    account uuid references credentials on delete set null,
    slots integer not null default 2 check (slots between 1 and 20),
    model text,
    -- A starting set, as `grants` on creating a session takes it: [{capability, params?, credential?}].
    grants jsonb not null default '[]',
    excluded_paths text[] not null default '{docs/adr/}',
    updated_at timestamptz not null default now()
);

-- A run: the owner's start, until the time they want the account back. One goes per graph and per account at a time.
create table autopilot_runs (
    id uuid primary key,
    graph_id uuid not null references work_graphs on delete cascade,
    owner text not null,
    account uuid not null,
    started_at timestamptz not null default now(),
    ends_at timestamptz not null,
    -- When and why it stopped: `ended` at its time, `stopped` by the owner.
    stopped_at timestamptz,
    stop_reason text,
    -- Whether its sessions were let go to finish as ordinary sessions when the owner stopped it, rather than held.
    released boolean not null default false
);
create unique index autopilot_runs_one_per_graph on autopilot_runs (graph_id) where stopped_at is null;
create unique index autopilot_runs_one_per_account on autopilot_runs (account) where stopped_at is null;

-- What each run started or woke, for its history; a session's current run is on the session.
create table autopilot_run_sessions (
    run_id uuid not null references autopilot_runs on delete cascade,
    session_id uuid not null references sessions on delete cascade,
    item_id uuid,
    woken boolean not null default false,
    added_at timestamptz not null default now(),
    primary key (run_id, session_id)
);

-- The run a session is held to: while it goes, the session holds one of its slots unless parked; once it has stopped,
-- the session is held, woken only by the owner or the next run on the graph. Null once it's let go.
alter table sessions add column autopilot_run uuid references autopilot_runs on delete set null;
create index sessions_by_autopilot_run on sessions (autopilot_run) where autopilot_run is not null;

-- Paths a standing approval leaves out: a change touching one waits for the owner (ADR 3, 2026-12-04).
alter table standing_approvals add column excluded_paths text[] not null default '{}';
