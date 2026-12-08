-- A wait can also end at a check (#72, ADR 5): a wasm module the session wrote, which the runtime runs every
-- `check_every_secs` and which says whether to wake it. Each run is kept on the wait (`check_runs`, the latest first and
-- only the last few), as is the count of runs that failed in a row; three end the wait.
alter table session_waits add column check_every_secs integer;
alter table session_waits add column check_config jsonb;
alter table session_waits add column check_next_at timestamptz;
alter table session_waits add column check_runs jsonb not null default '[]';
alter table session_waits add column check_failures integer not null default 0;
create index session_waits_checks on session_waits (check_next_at) where ended_at is null and check_next_at is not null;

-- The module apart from the wait's row, which most reads of waits don't need.
create table session_wait_modules (
    wait_id uuid primary key references session_waits (id) on delete cascade,
    module bytea not null
);
