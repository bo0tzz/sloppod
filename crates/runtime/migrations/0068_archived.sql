-- When a parked session was archived (ADR 25): its pod, volume, keys and egress policy are gone, and its row,
-- transcript, grants and proposals stay. `archive_requested_at`: the owner asked for it, and it's archived once its pod
-- has gone. `archive_started_at`: archiving has begun removing what it holds, so it's finished, by the next sweep or
-- before the session is placed again, even if a step failed. Waking it, which resumes it on a fresh volume, clears all
-- three.
alter table sessions
    add column archived_at timestamptz,
    add column archive_requested_at timestamptz,
    add column archive_started_at timestamptz;
