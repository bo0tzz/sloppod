-- What a done item last cost while every one of its sessions was settled and read whole: kept while one of them is
-- woken again, so the item keeps its cost (and its place among other items' anchors) until it's read again.
alter table work_item_costs add column settled_usd double precision;
