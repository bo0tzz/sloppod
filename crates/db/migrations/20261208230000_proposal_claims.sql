-- Proposals are carried out under a claim (ADR 38): the replica carrying one out, and a number that goes up with each
-- claim, which its outcome is recorded under. A claim lapses with its replica's heartbeat in `runtime_replicas`.
alter table proposals add column claimed_by uuid, add column claim bigint not null default 0;
