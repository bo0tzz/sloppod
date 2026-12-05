-- Plans sessions post to their repository's board (ADR 33, step 2): `text` says what the session means to do, `files`
-- the files or directories it touches, and `branch` the session branch whose pull request ends it when it merges or
-- closes. `ended_at` is also set when the session withdraws it.
alter table board_posts drop constraint board_posts_kind_check;
alter table board_posts add constraint board_posts_kind_check
    check (kind in ('session', 'branch', 'pull_request', 'plan'));
alter table board_posts add column text text;

-- Which plans each session was told of, and as of which edit, so a plan reaches a session once per version of it.
create table board_deliveries (
    post_id uuid not null references board_posts on delete cascade,
    session_id uuid not null references sessions on delete cascade,
    version timestamptz not null,
    primary key (post_id, session_id)
);
