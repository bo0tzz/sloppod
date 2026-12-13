-- A wait on a pull request's checks (#72, ADR 5): which pull request, whether it fires on the first failure, and the
-- head commit it's following; when the runtime reads its checks next, since webhooks get missed; and when the read it
-- last applied started, so an older read that settles later is dropped.
alter table session_waits add column pull jsonb;
alter table session_waits add column pull_next_at timestamptz;
alter table session_waits add column pull_read_at timestamptz;
create index session_waits_pulls on session_waits (pull_next_at) where ended_at is null and pull_next_at is not null;
