-- What a push's recheck needs, kept with its branch's row so another replica can resume it if the one rechecking it is
-- gone (ADR 38): the admission they belong to (only while it's the branch's latest are they the ones to resume), the
-- session that pushed, its owner, the credential it pushed with, the commit it set the branch to, and the replica
-- rechecking it. Null for a row from before, which only the branch's next push rechecks, as then.
alter table push_rechecks
    add column recheck_admission bigint,
    add column session_id uuid,
    add column owner text,
    add column credential text,
    add column sha text,
    add column rechecked_by uuid;
