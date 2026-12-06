-- The skill proposals carried out (`sloppod.skill.save`), each with the skill it saved, written in the same
-- transaction as the skill: a proposal carried out again after a restart finds its receipt and changes nothing, so an
-- edit or a deletion the owner made since stands. The skill may be gone since, so it isn't a reference.
create table skill_proposals (
    proposal uuid primary key,
    skill_id uuid not null,
    saved_at timestamptz not null default now()
);
