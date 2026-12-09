-- Claims on the rows background loops act on (ADR 38, class 2), for loops whose rows have no claim columns of their
-- own or that act on one table's rows in more than one way: which replica holds a row for which loop, under a number
-- that goes up with each claim. A claim lapses with its replica's heartbeat in `runtime_replicas`, and is deleted when
-- its loop is done with the row. The numbers come from one sequence, so a row claimed again after its claim was
-- deleted never gets an old number back, and a stale worker's number never matches.
create sequence row_claim_numbers;

create table row_claims (
    -- The loop, such as `purge` or `pull_watch`.
    kind text not null,
    -- The row, as the loop names it: a session's id, a pull request's `owner/repo#number`.
    key text not null,
    claimed_by uuid not null,
    claim bigint not null default nextval('row_claim_numbers'),
    claimed_at timestamptz not null default now(),
    primary key (kind, key)
);
