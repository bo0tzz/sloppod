-- When the runtime suggests an autopilot run before an account's weekly reset (ADR 32, step 4): the reset within this
-- many hours (0 for never), with at least this much of the week left, 0 to 1.
alter table user_settings add column autopilot_suggest_hours integer not null default 24;
alter table user_settings add column autopilot_suggest_left double precision not null default 0.3;
