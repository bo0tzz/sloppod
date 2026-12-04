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

-- The repositories a session has held a grant of, kept after the grant goes (revoked or run out): what was read there
-- stays in the history, so who may read the history is decided by every repository it was exposed to, not only the
-- ones held now. A trigger records them, so no way of making a grant can miss. The backfill can only see the grants
-- that exist; one revoked before this migration is already gone.
create table session_repos (
    session_id uuid not null references sessions on delete cascade,
    repo text not null,
    primary key (session_id, repo)
);

create function note_session_repo() returns trigger language plpgsql as $$
begin
    insert into session_repos (session_id, repo) values (new.session_id, lower(new.params->>'repo'))
        on conflict do nothing;
    return new;
end $$;

create trigger session_grants_note_repo after insert or update of params on session_grants
    for each row when (new.capability = 'repo' and new.params ? 'repo')
    execute function note_session_repo();

insert into session_repos (session_id, repo)
    select session_id, lower(params->>'repo') from session_grants
    where capability = 'repo' and params ? 'repo'
    on conflict do nothing;

-- Backfill from the events so far, the rows `history::index` writes, by the same rule: a chunk joins the row before
-- it when nothing came between them (the events of a session are numbered, so the next number follows), it has the
-- same role and block, and the row is still under ROW_CAP (100,000 characters). One pass over the table, streamed.
do $$
declare
    r record;
    cur_session uuid;
    cur_seq bigint;
    cur_last bigint;
    cur_n bigint;
    cur_role text;
    cur_block text;
    cur_body text;
begin
    for r in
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
        )
        select * from pieces where role is not null and body is not null and body <> '' order by session_id, seq
    loop
        if cur_session is not null and r.session_id = cur_session and r.block is not null
           and r.role = cur_role and r.block = cur_block and r.n = cur_n + 1 and length(cur_body) < 100000 then
            cur_body := cur_body || case when r.role = 'agent' then '' else E'\n' end || r.body;
            cur_last := r.seq;
            cur_n := r.n;
        else
            if cur_session is not null then
                insert into session_text (session_id, seq, last_seq, role, block, body)
                    values (cur_session, cur_seq, cur_last, cur_role, cur_block, cur_body);
            end if;
            cur_session := r.session_id;
            cur_seq := r.seq;
            cur_last := r.seq;
            cur_n := r.n;
            cur_role := r.role;
            cur_block := r.block;
            cur_body := r.body;
        end if;
    end loop;
    if cur_session is not null then
        insert into session_text (session_id, seq, last_seq, role, block, body)
            values (cur_session, cur_seq, cur_last, cur_role, cur_block, cur_body);
    end if;
end $$;

-- Sessions that existed before this migration may have held repositories whose grants were revoked or ran out before
-- `session_repos` existed, and their histories still hold what was read there. That can't be reconstructed, so such a
-- history is closed to other sessions until its owner verifies its boundary (`POST /sessions/{id}/history/verify`);
-- a session always reads its own. Sessions made after this don't need it: the trigger above sees every grant.
create table history_unverified (
    session_id uuid primary key references sessions on delete cascade
);
insert into history_unverified (session_id) select id from sessions where kind = 'work' on conflict do nothing;
