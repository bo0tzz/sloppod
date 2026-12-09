-- What the authorizer admits of pushes, kept here so every replica's authorizer and loops share it (ADR 38).

-- When a push to each branch was last let through, for work that needs branches to hold still.
create table branch_pushes (
    repo text not null,
    branch text not null,
    admitted_at timestamptz not null,
    primary key (repo, branch)
);

-- Pushes to heads of pull requests set to merge themselves (#106): each branch's latest admission, and its pull
-- requests waiting to have auto-merge turned back on, each with the fingerprint of the change that was reviewed, and
-- the replica whose recheck turns it back on for them. A recheck dies with its replica, so a push admitted after that
-- inherits none of what it waited on. A branch's row is locked while a push to it is admitted and while auto-merge
-- goes back on.
create sequence push_admissions;
create table push_rechecks (
    repo text not null,
    branch text not null,
    latest bigint not null,
    pulls jsonb not null default '{}',
    recheck_by uuid,
    primary key (repo, branch)
);
