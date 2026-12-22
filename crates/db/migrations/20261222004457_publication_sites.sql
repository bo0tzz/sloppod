-- Publications of several files, a small site (ADR 34, 2026-12-22). A site's entry page is its snapshot's own bytes,
-- `published/<id>`, as a single file's are; each other file is `published/<id>/<n>`, recorded here with its path
-- relative to the site's directory. A snapshot's `size` is the whole set's. A publication's `site` and `files` are read
-- from the snapshot it serves, so a release without sites that publishes the entry page again leaves nothing stale.
create table publication_snapshot_files (
    snapshot_id uuid not null references publication_snapshots on delete cascade,
    n integer not null,
    path text not null,
    content_type text not null,
    size bigint not null,
    primary key (snapshot_id, path)
);

alter table publication_snapshots add column site boolean not null default false;
alter table publication_snapshots add column files integer not null default 1;
