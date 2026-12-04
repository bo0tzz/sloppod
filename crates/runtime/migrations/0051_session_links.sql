-- Links the user sent a session (#507): for a while after, its egress may fetch exactly them.
create table session_links (
    session_id uuid not null references sessions (id) on delete cascade,
    host text not null,
    -- The path and query, as the listener sees them.
    target text not null,
    expires_at timestamptz not null,
    primary key (session_id, host, target)
);
