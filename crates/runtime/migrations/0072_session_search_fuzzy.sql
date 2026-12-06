-- `sessions_search` also matches what English stemming misses: identifiers, typos and words of other languages. Both
-- use pg_trgm, a trusted extension (PG 13 and later), so the database's owner can create it without being a superuser;
-- where the runtime's user can't, an admin creates it first (docs/deploy.md).
create extension if not exists pg_trgm;

-- An identifier is found where it's mentioned as it is (`body ilike '%session\_text%'`), which this index answers.
create index session_text_by_trigrams on session_text using gin (body gin_trgm_ops);

-- Every lexeme of the full-text index, for the words of a query to be matched loosely against (`history::similar`): the
-- lexemes most like a misspelled or foreign word stand in for it in a full-text query. Comparing a word with short
-- lexemes is cheap, where comparing it with every row's text (`word_similarity`) takes seconds on tens of thousands of
-- rows. A trigger adds a row's new lexemes as it's written. A lexeme is added only if it isn't there yet, without a
-- unique key, so storing an event never waits on another transaction adding the same lexeme; a race that adds one
-- twice costs a duplicate row, nothing more. Kept per owner, so one user's words never stand in for another's.
create table session_lexemes (owner text not null, lexeme text not null);
create index session_lexemes_by_lexeme on session_lexemes (owner, lexeme);
create index session_lexemes_by_trigrams on session_lexemes using gin (lexeme gin_trgm_ops);

create function note_session_lexemes() returns trigger language plpgsql as $$
declare
    fresh text[];
    lexeme_owner text;
begin
    select owner into lexeme_owner from sessions where id = new.session_id;
    if tg_op = 'UPDATE' then
        fresh := array(select unnest(tsvector_to_array(new.tsv)) except select unnest(tsvector_to_array(old.tsv)));
    else
        fresh := tsvector_to_array(new.tsv);
    end if;
    insert into session_lexemes (owner, lexeme)
        select distinct lexeme_owner, l from unnest(fresh) l
        where not exists (select 1 from session_lexemes x where x.owner = lexeme_owner and x.lexeme = l);
    return null;
end $$;

create trigger session_text_note_lexemes after insert or update of body on session_text
    for each row execute function note_session_lexemes();

insert into session_lexemes (owner, lexeme)
    select distinct s.owner, l from session_text t join sessions s on s.id = t.session_id, unnest(tsvector_to_array(t.tsv)) l;
