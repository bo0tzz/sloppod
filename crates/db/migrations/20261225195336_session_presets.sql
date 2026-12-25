-- Session presets: an owner's saved ways to start a session. `grants` is a starting set (`StartingGrant[]`), `tags`
-- the names of tags a session started from it is given, and `template` its first message, where `{text}` stands for
-- what a deep link fills in.
create table session_presets (
    id uuid primary key,
    owner text not null,
    name text not null,
    agent text,
    model text,
    grants jsonb not null default '[]',
    tags text[] not null default '{}',
    template text not null default '',
    created_at timestamptz not null default now(),
    updated_at timestamptz not null default now()
);
create unique index session_presets_by_name on session_presets (owner, lower(name));
