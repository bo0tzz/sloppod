-- A model's estimate of each item's cost (ADR 37), as it answered, before the correction factor. Kept with a hash of
-- what it was asked, so it's asked again only when that changes, and no more than once an hour (`asked_at`, set when
-- a replica takes the item on, before it asks). `done` says the item was done when it was asked: an estimate made for
-- the correction factor (a backfill), with the item left out of its anchors.
create table work_item_estimates (
    item_id uuid primary key references work_items on delete cascade,
    usd double precision,
    hash text,
    done boolean not null default false,
    asked_at timestamptz not null
);

-- The model's estimate, as it answered, that an item had when its work started: what the correction factor compares
-- its cost with once it's done.
alter table work_item_costs add column started_model_usd double precision;
