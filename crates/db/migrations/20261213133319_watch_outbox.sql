-- What a watch is about to tell its session, kept from before it acts on GitHub until the session's queue has it (ADR
-- 38): a worker that dies, or fails to queue it, between acting and telling leaves it for the one that takes the watch
-- over, which finds GitHub already changed and would otherwise tell nothing. One per watch, by its claim's kind and key
-- (`row_claims`); `pending` is what the watch needs to tell it (the merge watches' terminal action, or the pull watcher's
-- notice with the observation it was told from).
create table watch_outbox (
    kind text not null,
    key text not null,
    session_id uuid not null references sessions (id) on delete cascade,
    pending jsonb not null,
    created_at timestamptz not null default now(),
    primary key (kind, key)
);
