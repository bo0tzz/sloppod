-- Why a proposal reached its owner without the review it was to have (a round that stalled, a reviewer that couldn't
-- run, a review that couldn't start), for its card; cleared when a round starts again.
alter table proposals add column unreviewed text;

-- Review rounds that ended without a verdict, with why: a run of them alerts the owner even when the cause isn't known.
create table review_stalls (
    proposal_id uuid not null references proposals on delete cascade,
    round int not null,
    owner text not null,
    reason text not null,
    created_at timestamptz not null default now(),
    primary key (proposal_id, round)
);
create index review_stalls_owner on review_stalls (owner, created_at);
