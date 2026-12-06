-- A run is suggested before an account's weekly reset whenever any of its week is left (ADR 32, step 4), so the
-- least share of it that had to be left goes.
alter table user_settings drop column autopilot_suggest_left;
