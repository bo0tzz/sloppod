-- Every usage report that changed something, per credential, with the sessions in a turn on it when it came (#543).
create table quota_history (
    credential_id uuid not null references credentials (id) on delete cascade,
    observed_at timestamptz not null,
    limited boolean not null,
    resets_at timestamptz,
    -- By window name, as the report gave them: {utilization, resets_at, status}.
    windows jsonb not null,
    sessions uuid[] not null
);
create index quota_history_credential on quota_history (credential_id, observed_at);
create index quota_history_observed on quota_history (observed_at);
