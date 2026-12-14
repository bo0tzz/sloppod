-- A graph's Inbox (#611): the item the sweep files open issues no item links under, made when it's first needed.
alter table work_graphs add column inbox_id uuid references work_items on delete set null;
