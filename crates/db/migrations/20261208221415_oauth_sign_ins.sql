-- Sign-ins to MCP servers that only take OAuth, started and not yet come back (ADR 21, 2026-12-08). Kept here rather
-- than in memory, since the callback may reach another replica. A row is taken and deleted in one statement, so a
-- `state` is used at most once.
create table oauth_sign_ins (
    -- The SHA-256 of the `state` sent to the authorization server, hex.
    state_hash text primary key,
    owner text not null,
    definition_id uuid not null references capability_definitions (id) on delete cascade,
    -- The PKCE verifier, sealed with the master key.
    verifier bytea not null,
    -- What the sign-in found and chose: issuer, resource, endpoints, client and scopes.
    flow jsonb not null,
    -- The client secret of a confidential client, sealed; none for a public one.
    client_secret bytea,
    expires_at timestamptz not null
);

create index oauth_sign_ins_expires_at on oauth_sign_ins (expires_at);
