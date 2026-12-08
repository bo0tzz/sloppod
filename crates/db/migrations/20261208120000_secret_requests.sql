-- Secrets an agent asked for with `request_secret` (ADR 36), kept until the user seals or declines them or the agent
-- takes them back, so a restart loses none. Nothing here is a secret: the template and the fields are the agent's
-- own text, the keys are public, and `sealed` is ciphertext, kept only until the session's pod has written it.
create table secret_requests (
    id uuid primary key,
    session_id uuid not null references sessions on delete cascade,
    sealer text not null,
    repo text not null,
    path text not null,
    format text not null,
    template text not null,
    fields jsonb not null,
    -- What the sealer's `keys` found when the agent asked: the recipients, where they came from, the rule.
    keys jsonb not null,
    -- `open`, `sealed`, `declined` or `withdrawn`.
    state text not null default 'open',
    reason text,
    created_at timestamptz not null default now(),
    closed_at timestamptz,
    sealed text,
    -- When the pod wrote the sealed file into the checkout, or why it couldn't.
    delivered_at timestamptz,
    delivery_error text,
    replaced boolean
);
create index secret_requests_by_session on secret_requests (session_id, created_at);
create index secret_requests_undelivered on secret_requests (session_id) where sealed is not null;
