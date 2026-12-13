-- A wait on a pull request's checks (#72, ADR 5): which pull request, whether it fires on the first failure, and the
-- head commit it's following; and when the runtime reads its checks next, since webhooks get missed.
alter table session_waits add column pull jsonb;
alter table session_waits add column pull_next_at timestamptz;
create index session_waits_pulls on session_waits (pull_next_at) where ended_at is null and pull_next_at is not null;
