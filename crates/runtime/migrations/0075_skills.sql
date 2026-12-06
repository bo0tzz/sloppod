-- Skills an owner defines, which every one of their work sessions gets (#403): each in the Agent Skills format, a
-- directory of files with a SKILL.md among them, named after the skill. One written in Settings has no repository;
-- one from a Git repository records the directory and the commit it was fetched at, and changes only when its owner
-- updates it to another.
create table skills (
    id uuid primary key,
    owner text not null,
    name text not null,
    description text not null,
    repo text,
    path text,
    commit_sha text,
    created_at timestamptz not null default now(),
    updated_at timestamptz not null default now(),
    check ((repo is null) = (commit_sha is null) and (repo is null) = (path is null))
);
create unique index skills_by_name on skills (owner, name);

create table skill_files (
    skill_id uuid not null references skills on delete cascade,
    path text not null,
    content bytea not null,
    executable boolean not null default false,
    primary key (skill_id, path)
);
