-- What a run on an account with windows spent, measured once it has stopped (ADR 32, step 4): the rises of the
-- five-hour and weekly utilization over it, and its sessions' time in a turn. Suggesting a run before the weekly reset
-- estimates from them. `measured_at` is null until it has been measured.
alter table autopilot_runs add column five_hour_rise double precision;
alter table autopilot_runs add column seven_day_rise double precision;
alter table autopilot_runs add column turn_hours double precision;
alter table autopilot_runs add column measured_at timestamptz;

-- When the runtime suggests a run: the weekly reset within this many hours (0 for never), with at least this much of
-- the week left, 0 to 1.
alter table user_settings add column autopilot_suggest_hours integer not null default 24;
alter table user_settings add column autopilot_suggest_left double precision not null default 0.3;
