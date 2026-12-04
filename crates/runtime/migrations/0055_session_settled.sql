-- When a work session settled (#509): it was parked because every pull request it opened had merged or closed and it
-- had gone quiet. Only meaningful while it's parked; any other phase clears it.
alter table sessions add column settled_at timestamptz;
