-- A wait can end once the runtime's build has a commit in its history (`wait_for`'s `deployed`): the commit, for one
-- that waits on it. Each replica checks the open ones against its own build.
alter table session_waits add column deployed text;
create index session_waits_deployed on session_waits (created_at) where ended_at is null and deployed is not null;
