-- What a session's agent says it's working on (`set_status`, ADR 35), and when it said so; cleared when it settles,
-- declares itself done or is archived.
alter table sessions add column status text, add column status_at timestamptz;
-- How far along its agent's latest plan is (ADR 35): `{done, total, current?}`, kept while it's parked.
alter table sessions add column plan jsonb;
