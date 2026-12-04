-- The agent named its session with `name_session`: the adapter's automatic title no longer replaces it.
alter table sessions add column agent_named boolean not null default false;
