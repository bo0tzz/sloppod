-- The commit each push was sent from, by branch: git applies a push only while its branch is still at that commit, so
-- once a branch is at a commit, only pushes sent from it can still land there. Setting a pull request to merge waits
-- out only those, rather than every push of the last few minutes. An admission in `branch_pushes` with no row here at
-- the same time (one an older replica let through) is from an unknown commit, and is waited out; when a later push
-- replaces it there, it's kept here with an empty `from_sha`, which counts as any commit.
create table branch_push_sources (
    repo text not null,
    branch text not null,
    from_sha text not null,
    admitted_at timestamptz not null,
    primary key (repo, branch, from_sha)
);

-- Sources older than a day are dropped on each admission, across every branch.
create index branch_push_sources_admitted_at on branch_push_sources (admitted_at);
