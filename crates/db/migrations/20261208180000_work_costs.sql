-- What work items cost (ADR 37). Which sessions were ever linked to which items: a session link's row goes when it's
-- removed (handing an item back), but the spend it put into the item stays the item's. Kept by a trigger, so every way
-- a link is made (by hand, by an agent, by the rules, by undo) adds its row.
create table work_session_items (
    item_id uuid not null references work_items on delete cascade,
    session_id uuid not null references sessions on delete cascade,
    linked_at timestamptz not null default now(),
    primary key (item_id, session_id)
);
create index on work_session_items (session_id);

create function note_session_linked() returns trigger language plpgsql as $$
begin
    insert into work_session_items (item_id, session_id, linked_at)
        select new.item_id, s.id, new.created_at from sessions s where s.id::text = new.target
        on conflict do nothing;
    return null;
end $$;

create trigger session_linked after insert on work_links
    for each row when (new.kind = 'session') execute function note_session_linked();

-- The links there are now, and those removed since, from their history.
insert into work_session_items (item_id, session_id, linked_at)
    select l.item_id, s.id, l.created_at from work_links l join sessions s on s.id::text = l.target
    where l.kind = 'session'
    on conflict do nothing;
insert into work_session_items (item_id, session_id, linked_at)
    select e.item_id, s.id, e.at from work_events e join sessions s on s.id::text = e.after->>'target'
    join work_items i on i.id = e.item_id
    where e.kind = 'link' and e.after->>'kind' = 'session'
    on conflict do nothing;

-- What a session spent, by Claude Code's cost counter in dollars, as read from the metrics store up to `read_to`, a
-- piece each time it goes quiet. `whole` says the store had all of it: a session that started before the store's data
-- does, or that isn't Claude Code's (no dollar figure), isn't, and leaves its items uncosted.
create table session_spend (
    session_id uuid primary key references sessions on delete cascade,
    dollars double precision not null,
    read_to timestamptz not null,
    whole boolean not null
);

-- The estimate an item had when its first session was linked, shown next to its actual cost once it's done.
create table work_item_costs (
    item_id uuid primary key references work_items on delete cascade,
    started_usd double precision,
    started_at timestamptz not null default now()
);
