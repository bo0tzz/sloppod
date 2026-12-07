-- Time blockers (ADR 30, 2026-12-07): an item can wait until a date, and a `blocks` edge can hold the blocked item
-- for a while after its blocker is done. The delay counts from when the blocker was done, which `settled_at` keeps.
alter table work_items add column blocked_until timestamptz;
alter table work_items add column settled_at timestamptz;
alter table work_edges add column delay_seconds bigint check (delay_seconds > 0);

-- Items done or dropped before this was kept: when the last change moved them there, or failing that, when they last
-- changed.
update work_items i set settled_at = coalesce(
    (select max(e.at) from work_events e
     where e.item_id = i.id and e.kind = 'state' and e.after->>'state' = i.state),
    i.updated_at)
where i.state in ('done', 'dropped');
