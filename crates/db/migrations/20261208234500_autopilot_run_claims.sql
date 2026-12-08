-- An autopilot run is claimed for each pass over it (ADR 38): the replica passing over it, and a number that goes up
-- with each claim. A claim lapses with its replica's heartbeat in `runtime_replicas`. `slots_counted_at` is when its
-- sessions' slot time was last counted, so passes on several replicas count each minute once.
alter table autopilot_runs
  add column claimed_by uuid,
  add column claim bigint not null default 0,
  add column slots_counted_at timestamptz;
