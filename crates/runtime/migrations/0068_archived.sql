-- When a parked session was archived (ADR 25): its pod, volume, keys and egress policy are gone, and its row,
-- transcript, grants and proposals stay. `archive_requested_at`: the owner asked for it, and it's archived once its pod
-- has gone. Waking it, which resumes it on a fresh volume, clears both.
alter table sessions
    add column archived_at timestamptz,
    add column archive_requested_at timestamptz;
