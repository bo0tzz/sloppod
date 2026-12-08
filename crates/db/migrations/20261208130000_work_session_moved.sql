-- A session's work links follow it as it moves (ADR 30): whatever writes its phase, settling, deletion or the
-- autopilot run holding it, the runtime hears of it here (`work::follow::SESSION_MOVED`) and follows its links at
-- once, rather than at a poll.
create function note_session_moved() returns trigger language plpgsql as $$
begin
    perform pg_notify('work_session_moved', new.id::text);
    return null;
end $$;

create trigger session_moved after update of phase, settled_at, deleted_at, autopilot_run on sessions
    for each row when (old.phase is distinct from new.phase or old.settled_at is distinct from new.settled_at
        or old.deleted_at is distinct from new.deleted_at or old.autopilot_run is distinct from new.autopilot_run)
    execute function note_session_moved();
