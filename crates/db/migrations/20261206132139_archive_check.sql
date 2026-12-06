-- A parked session that would be archived by time but has no final checkout report (ADR 25), from before the report was
-- taken as its pod stops, is woken once, without a turn, and parked again, which takes one. `archive_checked_at`: when
-- it was woken for that, so it's woken for it only once. `archive_quiet_at`: when it went quiet before that wake, which
-- archiving by time counts from while nothing but the check has happened; a turn or any other wake clears it.
alter table sessions
    add column archive_checked_at timestamptz,
    add column archive_quiet_at timestamptz;
