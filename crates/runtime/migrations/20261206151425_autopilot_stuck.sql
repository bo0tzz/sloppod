-- What a run waited on when its last pass with a free slot found nothing it may start (`waiting_on`, a list of items
-- and who each waits on; null once it starts or wakes something, or its slots are full), and since when an aimed run
-- has been stuck that way with nothing of its own to move it (`stuck_since`), which ends it with `stuck` after a while
-- (ADR 32). On the row, so a restart of the runtime keeps the clock.
alter table autopilot_runs
    add column waiting_on jsonb,
    add column stuck_since timestamptz;
