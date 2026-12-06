-- A pinned session is never archived by itself (ADR 25); the UI lists it first.
alter table sessions add column pinned boolean not null default false;
