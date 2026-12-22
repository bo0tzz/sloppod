-- What each endpoint model costs per token, in dollars, as its endpoint publishes it (LiteLLM's model info), keyed by
-- the model's id (`endpoint:<location>:<model>`). A price it doesn't publish is null; a model with no input or output
-- price is unpriced.
create table endpoint_prices (
    model text primary key,
    input double precision,
    output double precision,
    cache_read double precision,
    cache_creation double precision,
    fetched_at timestamptz not null
);

-- The tokens a session used on endpoint models, by Claude Code's token counter, by model id and token type, which its
-- cost on them is worked out from with `endpoint_prices`. `session_costs.tokens_to` is how far they were read.
create table session_tokens (
    session_id uuid not null references sessions on delete cascade,
    model text not null,
    type text not null,
    tokens double precision not null,
    primary key (session_id, model, type)
);

alter table session_costs add column tokens_to timestamptz;
