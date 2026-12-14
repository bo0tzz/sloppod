-- What a session spent, as `session_spend` keeps it, but leaving out Claude Code's cost counter's series stamped with
-- an endpoint model, which it prices at Anthropic's rates: what a session spent there is what the endpoint recorded for
-- its own keys (`endpoint_spend`). `endpoint_locations` are the endpoints those series named. A table of its own, so
-- the release before, which writes `session_spend` its own way, never adds to it; `session_spend` goes once no
-- release reads it.
create table session_costs (
    session_id uuid primary key references sessions on delete cascade,
    dollars double precision not null,
    read_to timestamptz not null,
    whole boolean not null,
    endpoint_locations text[] not null default '{}'
);
