-- The coordination board (ADR 33): what each session on a repository is doing, as sloppod sees it. `repo` is
-- `owner/name` in lowercase. A `session` post says the session started (`item_id`: the work item it started for, or
-- linked itself to later; the board reads the item it's linked to now from `work_links`); a `branch` post
-- lists the files a branch changes against its base; a `pull_request` post is a pull request the runtime opened, with
-- its head (`branch`) and base. `ended_at`: the work ended (its pull request merged or closed, its branch changes
-- nothing any more). A post whose session has ended (stopped, deleted, settled or archived) has gone too, whatever
-- `ended_at` says; a later push brings a branch's post back.
create table board_posts (
    id uuid primary key,
    owner text not null,
    repo text not null,
    kind text not null check (kind in ('session', 'branch', 'pull_request')),
    session_id uuid not null references sessions on delete cascade,
    item_id uuid,
    branch text,
    base text,
    pull_number bigint,
    pull_state text,
    files text[] not null default '{}',
    created_at timestamptz not null default now(),
    updated_at timestamptz not null default now(),
    ended_at timestamptz
);
create unique index on board_posts (session_id, repo) where kind = 'session';
create unique index on board_posts (repo, branch) where kind = 'branch';
create unique index on board_posts (repo, pull_number) where kind = 'pull_request';
create index on board_posts (owner, repo);

-- What a session was told of its overlap with another (ADR 33): the shared files and whether their items are
-- neighbours, so it's told again only of a new overlap.
create table board_notices (
    session_id uuid not null references sessions on delete cascade,
    other_id uuid not null references sessions on delete cascade,
    files text[] not null default '{}',
    item boolean not null default false,
    updated_at timestamptz not null default now(),
    primary key (session_id, other_id)
);
