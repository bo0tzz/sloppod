-- Each credential's usage reports (#543), as runs of reports that said the same: from when the first of a run came
-- (observed_at) to when the last did, with the sessions in a turn on the credential when the first came.
create table quota_history (
    id bigint generated always as identity primary key,
    credential_id uuid not null references credentials (id) on delete cascade,
    observed_at timestamptz not null,
    last_observed_at timestamptz not null,
    limited boolean not null,
    resets_at timestamptz,
    -- By window name, as reported: {utilization, resets_at, status}.
    windows jsonb not null,
    sessions uuid[] not null
);
create index quota_history_credential on quota_history (credential_id, observed_at);
create index quota_history_last_observed on quota_history (last_observed_at);
