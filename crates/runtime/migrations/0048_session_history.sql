-- Sessions search and read earlier histories (#506): the `history` grant, and a full-text index over what a person
-- reads in a transcript.

-- Reading the user's other sessions' histories is a grant of its own: every top-level session has it, in the shape a
-- new session's starting set writes it. Sub-sessions, reviewers and utility sessions don't (a sub-session gets it only
-- when its parent passes it on), and deleted sessions are left alone.
insert into session_grants (session_id, capability)
    select s.id, 'history' from sessions s
    where s.parent_id is null and s.kind = 'work' and s.deleted_at is null
      and not exists (select 1 from session_grants g
                      where g.session_id = s.id and g.capability = 'history');

-- The text of a session's history, one row per message, notice or tool call title, in the order of `session_events`,
-- which stays the source of truth. A message arrives as many chunks, each its own event, so the runtime merges chunks
-- that follow one another into a row as it stores them (`history::index`); a search over single chunks would miss
-- any phrase that spans two. `seq` is the first event of the row, `last_seq` the last.
--   role   user | agent | notice | tool
--   block  what chunks must share to merge: a user message's id; empty for the agent's; null never merges
create table session_text (
    session_id uuid not null references sessions on delete cascade,
    seq bigint not null,
    last_seq bigint not null,
    role text not null,
    block text,
    body text not null,
    -- Capped so one enormous message can't exceed tsvector's size limit.
    tsv tsvector generated always as (to_tsvector('english', left(body, 200000))) stored,
    primary key (session_id, seq)
);
create index session_text_by_last on session_text (session_id, last_seq);
create index session_text_by_words on session_text using gin (tsv);

-- Backfill from the events so far, the same rows `history::index` writes: the events of a session are numbered, and
-- chunks that share a role and block and are neighbours in that numbering (so nothing sits between them) are one run.
-- One pass over the table; it needs no more than a scan and a sort, which is a matter of seconds per million events.
insert into session_text (session_id, seq, last_seq, role, block, body)
with numbered as (
    select session_id, seq, row_number() over (partition by session_id order by seq) as n
    from session_events
),
pieces as (
    select e.session_id, e.seq, n.n,
        case e.payload->>'sessionUpdate'
            when 'user_message_chunk' then
                case when e.payload#>>'{_meta,sloppod,notice}' = 'true' then 'notice' else 'user' end
            when 'agent_message_chunk' then 'agent'
            when 'notice' then 'notice'
            when 'tool_call' then 'tool'
        end as role,
        case e.payload->>'sessionUpdate'
            when 'user_message_chunk' then coalesce(e.payload->>'messageId', '')
            when 'agent_message_chunk' then ''
        end as block,
        case e.payload->>'sessionUpdate'
            when 'notice' then concat_ws(': ', nullif(e.payload->>'title', ''), nullif(e.payload->>'description', ''))
            when 'tool_call' then e.payload->>'title'
            else e.payload#>>'{content,text}'
        end as body
    from numbered n join session_events e on e.seq = n.seq
),
runs as (
    select *, case when block is null then seq
                   else n - row_number() over (partition by session_id, role, block order by seq) end as run
    from pieces
    where role is not null and body is not null and body <> ''
)
select session_id, min(seq), max(seq), role, block,
       string_agg(body, case when role = 'agent' then '' else E'\n' end order by seq)
from runs
group by session_id, role, block, run;
