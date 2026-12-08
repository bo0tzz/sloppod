-- Proposals are carried out under a claim (ADR 38): the replica carrying one out, and a number that goes up with each
-- claim, which its outcome is recorded under. A claim lapses with its replica's heartbeat in `runtime_replicas`.
alter table proposals add column claimed_by uuid, add column claim bigint not null default 0;

-- One still approved now was being carried out by the runtime before this one, which may have acted before it
-- stopped: claimed by a replica that never lives, so the next attempt reconciles rather than creating again.
update proposals set claimed_by = '00000000-0000-0000-0000-000000000000', claim = 1 where status = 'approved';
