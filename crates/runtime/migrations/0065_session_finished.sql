-- A work session that declared itself done (`finish_session`): it settles once it's quiet with nothing waiting, as
-- one whose pull requests have landed does. Waking it or a new turn clears it.
alter table sessions add column finished_at timestamptz, add column finish_summary text;
