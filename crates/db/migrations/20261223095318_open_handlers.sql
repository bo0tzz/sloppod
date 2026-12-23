-- "Open in …" handlers (ADR 34, 2026-12-23). A publication may have a view limit: `views_left` counts down with each
-- GET answered with a file, and the link is revoked at 0; null is no limit. A handler's click publishes the file anew
-- each time, with `handler` naming the app it was opened in; those aren't the file's link, so a shown file can have
-- several live publications, of which at most one has no `handler`.
alter table publications add column views_left integer;
alter table publications add column handler text;

-- contract: not a tightening: it refuses only what publications_live_per_shown, which it replaces, refused, so no write the release before this one (#1031) makes fails.
create unique index publications_link_per_shown on publications (shown_id) where revoked_at is null and handler is null;
drop index publications_live_per_shown;

-- The handlers an owner adds in Settings, beside the built-in ones: a name, the extensions or types of file it takes,
-- and a URL template whose `{url}` is the link, URL-encoded.
create table open_handlers (
    id uuid primary key,
    owner text not null,
    name text not null,
    accepts text[] not null,
    template text not null,
    hint text,
    views integer not null default 1,
    created_at timestamptz not null default now()
);
create index open_handlers_by_owner on open_handlers (owner, created_at);
