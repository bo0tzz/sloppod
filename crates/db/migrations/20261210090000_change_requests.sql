-- A user's request for changes to a proposal waiting for them (#52): a note and comments on lines of its diff, which go
-- to its author as review findings do (ADR 24).
create table change_requests (
    id uuid primary key,
    proposal_id uuid not null references proposals on delete cascade,
    -- The proposal's version the user commented on: the lines are that version's.
    version text not null,
    note text,
    -- [{path, side: 'old' | 'new', line, end_line?, body, suggestion?, head?}]
    comments jsonb not null default '[]',
    requested_by text not null,
    created_at timestamptz not null default now(),
    -- When its author sent the proposal back with `request_review`, and what they replied.
    answered_at timestamptz,
    replies text
);
create index change_requests_proposal on change_requests (proposal_id, created_at);
