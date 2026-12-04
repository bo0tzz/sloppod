-- Sessions carry tags, labels to find them by (ADR 31). A tag is its owner's, named uniquely among their tags whatever
-- the case, and may have rules: repository patterns, `owner/name` with `*` for any run of characters, matched without
-- regard to case.
create table tags (
    id uuid primary key,
    owner text not null,
    name text not null,
    rules text[] not null default '{}',
    created_at timestamptz not null default now()
);
create unique index tags_by_name on tags (owner, lower(name));

create table session_tags (
    session_id uuid not null references sessions on delete cascade,
    tag_id uuid not null references tags on delete cascade,
    added_at timestamptz not null default now(),
    primary key (session_id, tag_id)
);
create index session_tags_by_tag on session_tags (tag_id);

create function tag_rule_matches(pattern text, repo text) returns boolean language sql immutable as $$
    select lower(repo) like replace(replace(replace(replace(lower(pattern), '\', '\\'), '%', '\%'), '_', '\_'), '*', '%')
$$;

-- Serialises an owner's tag changes until the transaction ends: whatever puts tags on sessions or takes tags away
-- (tagging here, and the runtime's merges, deletes, renames and tagging by hand) takes it first, so a merge can't copy a
-- tag's sessions and delete it while another transaction tags a session with it, and a tag isn't deleted between
-- its being matched and a session being tagged with it.
create function lock_tags(tag_owner text) returns void language sql as $$
    select pg_advisory_xact_lock(hashtextextended('sloppod.tags:' || tag_owner, 0))
$$;

-- Tags a work session for a repository it has just been granted for the first time: with every tag of its owner's
-- whose rule matches it, or, when none does, with one named after the repository (made with that rule, or given the
-- rule if the owner has a tag of that name already). It runs once per session and repository, from the trigger that
-- records `session_repos`, so a tag the owner removed isn't put back when the same repository is granted again.
create function tag_session_repo(session uuid, repo text) returns void language plpgsql as $$
declare
    session_owner text;
    matched uuid[];
    named uuid;
begin
    select owner into session_owner from sessions where id = session and kind = 'work';
    if not found then
        return;
    end if;
    perform lock_tags(session_owner);
    select array_agg(t.id) into matched from tags t
        where t.owner = session_owner and exists (select 1 from unnest(t.rules) r where tag_rule_matches(r, repo));
    if matched is not null then
        insert into session_tags (session_id, tag_id) select session, unnest(matched) on conflict do nothing;
        return;
    end if;
    insert into tags (id, owner, name, rules) values (gen_random_uuid(), session_owner, repo, array[lower(repo)])
        on conflict (owner, lower(name)) do update set rules = array_append(tags.rules, lower(repo))
        returning id into named;
    insert into session_tags (session_id, tag_id) values (session, named) on conflict do nothing;
end $$;

create or replace function note_session_repo() returns trigger language plpgsql as $$
begin
    insert into session_repos (session_id, repo) values (new.session_id, lower(new.params->>'repo'))
        on conflict do nothing;
    if found then
        perform tag_session_repo(new.session_id, new.params->>'repo');
    end if;
    return new;
end $$;

-- Existing sessions are tagged from the repositories they've held, oldest session first.
select tag_session_repo(r.session_id, r.repo) from session_repos r
    join sessions s on s.id = r.session_id
    order by s.created_at, r.repo;
