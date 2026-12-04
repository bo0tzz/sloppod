-- Each credential's usage reports (#543), with the sessions in a turn on it when each came. One that says what the
-- report before it said is dropped once a late report can no longer arrive between them.
create table quota_history (
    id bigint generated always as identity primary key,
    credential_id uuid not null references credentials (id) on delete cascade,
    observed_at timestamptz not null,
    limited boolean not null,
    resets_at timestamptz,
    -- By window name, as reported: {utilization, resets_at, status}.
    windows jsonb not null,
    sessions uuid[] not null
);
create index quota_history_credential on quota_history (credential_id, observed_at);
create index quota_history_observed on quota_history (observed_at);
