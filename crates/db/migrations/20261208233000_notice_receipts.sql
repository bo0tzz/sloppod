-- Notices to sessions are delivered once (ADR 38). A fired wait's notice is told under a claim: the replica telling it,
-- and a number that goes up with each claim, which the notice is checked against as it's queued and the wait is marked
-- told under. A claim lapses with its replica's heartbeat in `runtime_replicas`.
alter table session_waits add column claimed_by uuid, add column claim bigint not null default 0;

-- The notices a session's queue has taken, by their stable id (their producer's row and kind, such as `wait:<id>`),
-- queued in the same transaction as the receipt: a second copy, sent under a newer claim after the first was queued
-- but before its producer was marked done, is dropped. Deleted as the producer's row is finished, after which the check
-- against the producer drops every later copy.
create table notice_receipts (
    session_id uuid not null references sessions (id) on delete cascade,
    notice_id text not null,
    created_at timestamptz not null default now(),
    primary key (session_id, notice_id)
);
