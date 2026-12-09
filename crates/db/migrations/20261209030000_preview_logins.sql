-- Logging in on a preview host (ADR 34): the one-time tokens the UI mints, and the logins they become. Both are kept
-- by the SHA-256 of their secret, hex, and go with their session when it's deleted (and when it's archived, which the
-- runtime does itself).
create table preview_tokens (
    token_hash text primary key,
    owner text not null,
    session_id uuid not null references sessions (id) on delete cascade,
    -- The preview host it's for, e.g. 705ea9ba665f-5173.preview.sloppod.example.
    host text not null,
    -- Where the login lands, kept here rather than in the URL so the login is no open redirect.
    path text not null,
    -- The origin of the request that minted it, the UI's: the only one that may frame the preview.
    ui_origin text not null,
    expires_at timestamptz not null
);

create index preview_tokens_expires_at on preview_tokens (expires_at);
create index preview_tokens_session_id on preview_tokens (session_id);

create table preview_logins (
    -- The SHA-256 of the login cookie's value, hex.
    id_hash text primary key,
    owner text not null,
    session_id uuid not null references sessions (id) on delete cascade,
    host text not null,
    ui_origin text not null,
    expires_at timestamptz not null
);

create index preview_logins_expires_at on preview_logins (expires_at);
create index preview_logins_session_id on preview_logins (session_id);
create index preview_logins_owner on preview_logins (owner);
