-- A session pod moving to a node with room for the memory it needs (ADR 39): asked for by its agent when its node
-- couldn't fit the growth in place. Kept in the database so whichever replica owns the session carries it on.
create table memory_moves (
    session_id uuid primary key references sessions (id) on delete cascade,
    -- The memory, in bytes, the new pod is placed with.
    size bigint not null,
    -- What the pod had when the move was asked for, put back if the moved pod finds no room.
    from_size bigint not null,
    asked_at timestamptz not null default now(),
    -- When the move began, as the session was quiet for it: the Sandbox about to be given `size` and `from_pod`
    -- deleted. None until then.
    moved_at timestamptz,
    -- The UID of the pod the move replaces, recorded before anything changes: the pod after it is any other.
    from_pod text
);
