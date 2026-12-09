-- A model's estimate of each item's cost (ADR 37), as it answered, before the correction factor. Kept with a hash of
-- what it was asked, so it's asked again only when that changes, and no more than once an hour (`asked_at`, set when
-- a replica takes the item on, before it asks). `done` says the item was done when it was asked: an estimate made for
-- the correction factor (a backfill), with the item left out of its anchors.
create table work_item_estimates (
    item_id uuid primary key references work_items on delete cascade,
    usd double precision,
    hash text,
    done boolean not null default false,
    asked_at timestamptz not null,
    -- When the model was last sent the question, which the rate of asking across replicas is counted by.
    sent_at timestamptz
);

-- Every answer the model gave about an item, with when it came back: the estimate an item's work started with is the
-- last that came back before its first session was linked, whatever came since.
create table work_item_estimate_answers (
    item_id uuid not null references work_items on delete cascade,
    usd double precision not null,
    answered_at timestamptz not null default now()
);
create index on work_item_estimate_answers (item_id, answered_at);

-- The model's estimate, as it answered, that an item had when its work started: what the correction factor compares
-- its cost with once it's done.
alter table work_item_costs add column started_model_usd double precision;

-- Each item's title and description as a vector, from the deployment's embeddings endpoint, when it has one: the
-- anchors closest in meaning to an item are chosen by them. `hash` is of the model, its dimensions and the text
-- embedded, so an item is embedded again when any of them changes; an empty vector is a text the endpoint refused.
-- Plain arrays, so this needs no pgvector. A refused text is tried again a day after `embedded_at`.
create table work_item_embeddings (
    item_id uuid primary key references work_items on delete cascade,
    hash text not null,
    vector real[] not null,
    embedded_at timestamptz not null default now()
);

-- What was sent to the embeddings endpoint, as a count of texts, refused calls included: what any replica may still
-- send within the minute is counted from it. Rows older than that are cleared as it goes.
create table work_embedding_sends (
    at timestamptz not null,
    texts integer not null
);
