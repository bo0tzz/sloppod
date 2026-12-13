-- The agents' raw transcript files move onto the blob store (ADR 34, note of 2026-12-10). A row of `transcripts` keeps
-- only the file's tail not yet moved: `content` holds its bytes from `sealed` on, and the bytes before `sealed` are in
-- the segments below, one blob each. `generation` goes up whenever the file is replaced, so a move that read the file
-- before a replacement can't cut the new one.
alter table transcripts
    add column sealed bigint not null default 0,
    add column generation bigint not null default 0;

-- A piece of a transcript file on the blob store (`transcripts/<session>/<id>`): bytes `start` to `start + len`. It's
-- live once the move that wrote it cut those bytes from the tail, in the same transaction. One that isn't live is a
-- move under way, one cut off midway, or a piece of a file since replaced; its blob is deleted after a while, then the
-- row.
create table transcript_segments (
    id uuid primary key,
    session_id uuid not null references sessions on delete cascade,
    name text not null,
    start bigint not null,
    len bigint not null,
    live boolean not null default false,
    updated_at timestamptz not null default now()
);
create index transcript_segments_by_file on transcript_segments (session_id, name, start) where live;
create index transcript_segments_dropped on transcript_segments (updated_at) where not live;
