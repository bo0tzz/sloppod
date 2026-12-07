-- A tag may carry instructions, added to those of every work session it's on (ADR 31).
alter table tags add column instructions text;

-- The agent's tag proposals carried out (`sloppod.session.tag`, `sloppod.session.untag`), each with what the agent was
-- told, written in the same transaction as the change: one carried out again after a restart finds its receipt and
-- changes nothing, so a change the owner made to the session's tags since stands.
create table tag_proposals (
    proposal uuid primary key,
    message text not null,
    carried_out_at timestamptz not null default now()
);
