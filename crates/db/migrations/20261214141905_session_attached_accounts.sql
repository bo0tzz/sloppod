-- The account last attached to each session's requests, by kind (#252): written by whichever replica's authorizer
-- Envoy picked, and read by the session's owner for its quota reports, a usage-limit fallback and telemetry. Written
-- only when it changes. `session_id` is the session as the authorizer names it.
create table session_attached_accounts (
    session_id text not null,
    kind text not null,
    credential_id uuid not null references credentials on delete cascade,
    attached_at timestamptz not null default now(),
    primary key (session_id, kind)
);
