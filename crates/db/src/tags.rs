//! Tags, labels to find sessions by (ADR 31). A tag is its owner's, and may have rules: repository patterns that tag
//! a session when it's granted a repository they match, and instructions, added to those of every work session it's
//! on (`session_instructions`). Applying rules is the database's (`tag_session_repo` in
//! migration 0049), from the trigger that records each repository a session is granted, so no way of granting one can
//! miss it. Their REST API is the runtime's.

use chrono::{DateTime, Utc};
use serde::Serialize;
use sloppod_base::api_error::{ApiError, bad_request, failure_message, not_found};
use sqlx::{FromRow, PgPool};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, FromRow)]
pub struct Tag {
    pub id: Uuid,
    pub name: String,
    pub rules: Vec<String>,
    /// Added to the instructions of every work session it's on; `None` for a tag that's only a label.
    pub instructions: Option<String>,
    /// How many of the owner's sessions carry it, deleted ones left out.
    pub sessions: i64,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug)]
pub enum TagError {
    NotFound,
    Invalid(String),
    Conflict(String),
    Db(sqlx::Error),
}

impl From<sqlx::Error> for TagError {
    fn from(e: sqlx::Error) -> Self {
        TagError::Db(e)
    }
}

impl From<TagError> for ApiError {
    fn from(e: TagError) -> Self {
        match e {
            TagError::NotFound => not_found(),
            TagError::Invalid(message) => bad_request(message),
            TagError::Conflict(message) => ApiError::conflict(message),
            TagError::Db(e) => e.into(),
        }
    }
}

pub type TagResult<T> = Result<T, TagError>;

/// As long as the longest repository name, owner included, since a repository no rule matches names a tag.
const MAX_NAME: usize = 140;
const MAX_RULES: usize = 50;
/// As much as the owner's own instructions take.
pub const MAX_INSTRUCTIONS: usize = 32 * 1024;

/// A tag's name, trimmed: 1 to 140 characters, none of them control characters.
pub fn check_name(name: &str) -> TagResult<&str> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > MAX_NAME || name.chars().any(char::is_control) {
        return Err(TagError::Invalid(format!(
            "a tag's name is 1 to {MAX_NAME} characters, without control characters"
        )));
    }
    Ok(name)
}

/// Whether `rule` is a repository pattern: `owner/name` in the characters GitHub allows, or `host/owner/name` in those
/// other forges do (ADR 40), where `*` stands for any run of characters, e.g. `immich-app/*`.
fn is_rule(rule: &str) -> bool {
    let part = |p: &str, longest: usize, allowed: fn(char) -> bool| {
        (1..=longest).contains(&p.len()) && p.chars().all(|c| c == '*' || allowed(c))
    };
    let in_name = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.');
    let in_owner = |c: char| c.is_ascii_alphanumeric() || c == '-';
    let in_host = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '.');
    match rule.split('/').collect::<Vec<_>>().as_slice() {
        [owner, name] => part(owner, 100, in_owner) && part(name, 100, in_name),
        [host, owner, name] => {
            part(host, 253, in_host) && part(owner, 100, in_name) && part(name, 100, in_name)
        }
        _ => false,
    }
}

/// Rules as they're stored: trimmed, lowercase (repository names are case-insensitive), each once.
fn check_rules(rules: &[String]) -> TagResult<Vec<String>> {
    if rules.len() > MAX_RULES {
        return Err(TagError::Invalid(format!(
            "a tag has at most {MAX_RULES} rules"
        )));
    }
    let mut checked: Vec<String> = Vec::new();
    for rule in rules {
        let rule = rule.trim().to_ascii_lowercase();
        if !is_rule(&rule) {
            return Err(TagError::Invalid(format!(
                "{rule:?} isn't a repository pattern: owner/name, with * for any run of characters"
            )));
        }
        if !checked.contains(&rule) {
            checked.push(rule);
        }
    }
    Ok(checked)
}

/// Instructions as they're stored: trimmed, `None` for none.
fn check_instructions(instructions: Option<&str>) -> TagResult<Option<&str>> {
    let instructions = instructions.map(str::trim).filter(|i| !i.is_empty());
    if instructions.is_some_and(|i| i.len() > MAX_INSTRUCTIONS) {
        return Err(TagError::Invalid(format!(
            "a tag's instructions are at most {} KiB",
            MAX_INSTRUCTIONS / 1024
        )));
    }
    Ok(instructions)
}

fn name_taken(name: &str) -> TagError {
    TagError::Conflict(format!("you have a tag called {name} already"))
}

/// Whether `e` is the owner's tag names' uniqueness refusing a second one.
fn is_name_taken(e: &sqlx::Error) -> bool {
    e.as_database_error()
        .and_then(|e| e.constraint())
        .is_some_and(|c| c == "tags_by_name")
}

const TAG_COLUMNS: &str = "t.id, t.name, t.rules, t.instructions, t.created_at, \
     (select count(*) from session_tags st join sessions s on s.id = st.session_id \
      where st.tag_id = t.id and s.deleted_at is null) as sessions";

/// The owner's tags, by name.
pub async fn list(db: &PgPool, owner: &str) -> sqlx::Result<Vec<Tag>> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select {TAG_COLUMNS} from tags t where t.owner = $1 order by lower(t.name)"
    )))
    .bind(owner)
    .fetch_all(db)
    .await
}

pub async fn owned(db: &PgPool, owner: &str, id: Uuid) -> sqlx::Result<Option<Tag>> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select {TAG_COLUMNS} from tags t where t.id = $1 and t.owner = $2"
    )))
    .bind(id)
    .bind(owner)
    .fetch_optional(db)
    .await
}

/// The owner's tag called `name`, without regard to case.
async fn named(
    db: impl sqlx::PgExecutor<'_>,
    owner: &str,
    name: &str,
) -> sqlx::Result<Option<Tag>> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select {TAG_COLUMNS} from tags t where t.owner = $1 and lower(t.name) = lower($2)"
    )))
    .bind(owner)
    .bind(name.trim())
    .fetch_optional(db)
    .await
}

/// The owner's tags, as the agent's tag tools list them: the ones it can choose among.
pub async fn choices(db: &PgPool, owner: &str) -> String {
    let tags: Vec<String> = match list(db, owner).await {
        Ok(tags) => tags.into_iter().map(|t| t.name).collect(),
        Err(e) => return failure_message(e),
    };
    if tags.is_empty() {
        "the owner has no tags".to_owned()
    } else {
        format!("the owner's tags are: {}", tags.join(", "))
    }
}

/// What the agent's tag tools say when `name` isn't one of the owner's tags.
async fn unknown(db: &PgPool, owner: &str, name: &str) -> String {
    format!(
        "{:?} isn't one of the owner's tags; {}",
        name.trim(),
        choices(db, owner).await
    )
}

/// A name the agent proposes for a new tag, as it would be stored.
pub fn agent_new_name(name: &str) -> Result<&str, String> {
    check_name(name).map_err(|e| match e {
        TagError::Invalid(message) => message,
        e => format!("{e:?}"),
    })
}

/// What the agent's `add_tag` or `remove_tag` did.
#[derive(Debug)]
pub enum AgentTagging {
    /// Done, with what to tell the agent.
    Done(String),
    /// Nothing yet: the tag carries instructions, so putting it on the session or taking it off is a proposal the
    /// owner decides (ADR 31), and `set_on_session` carries it out once approved.
    Instructed(Tag),
    /// Nothing yet: the owner has no tag by this name (as it would be stored), so creating one and putting it on the
    /// session is a proposal the owner decides (ADR 31), and `create_on_session` carries it out once approved.
    New(String),
}

/// The agent tags its own session with one of its owner's tags (`add_tag`), or proposes a new one.
pub async fn agent_add(
    db: &PgPool,
    owner: &str,
    session: Uuid,
    name: &str,
) -> Result<AgentTagging, String> {
    agent_tag(db, owner, session, name, true).await
}

/// The agent takes one of its owner's tags off its own session (`remove_tag`).
pub async fn agent_remove(
    db: &PgPool,
    owner: &str,
    session: Uuid,
    name: &str,
) -> Result<AgentTagging, String> {
    agent_tag(db, owner, session, name, false).await
}

async fn agent_tag(
    db: &PgPool,
    owner: &str,
    session: Uuid,
    name: &str,
    on: bool,
) -> Result<AgentTagging, String> {
    // Under the owner's lock, like every change that races a merge or delete of the tag.
    let mut tx = db.begin().await.map_err(failure_message)?;
    lock(&mut tx, owner).await.map_err(failure_message)?;
    let Some(tag) = named(&mut *tx, owner, name)
        .await
        .map_err(failure_message)?
    else {
        drop(tx);
        if on {
            return Ok(AgentTagging::New(agent_new_name(name)?.to_owned()));
        }
        return Err(unknown(db, owner, name).await);
    };
    let has = carries(&mut *tx, session, tag.id)
        .await
        .map_err(failure_message)?;
    match (on, has) {
        (true, true) => {
            return Ok(AgentTagging::Done(format!(
                "The session already has the tag {}.",
                tag.name
            )));
        }
        (false, false) => return Err(format!("The session doesn't have the tag {}.", tag.name)),
        _ if tag.instructions.is_some() => return Ok(AgentTagging::Instructed(tag)),
        _ => {}
    }
    set(&mut tx, session, tag.id, on)
        .await
        .map_err(failure_message)?;
    tx.commit().await.map_err(failure_message)?;
    Ok(AgentTagging::Done(tagged_message(&tag.name, on)))
}

fn tagged_message(name: &str, on: bool) -> String {
    if on {
        format!("The session is tagged {name}.")
    } else {
        format!("The tag {name} is off the session.")
    }
}

async fn carries(db: impl sqlx::PgExecutor<'_>, session: Uuid, tag: Uuid) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "select exists(select 1 from session_tags where session_id = $1 and tag_id = $2)",
    )
    .bind(session)
    .bind(tag)
    .fetch_one(db)
    .await
}

/// Puts a tag on a session or takes it off; says whether that changed anything.
async fn set(
    tx: &mut sqlx::PgConnection,
    session: Uuid,
    tag: Uuid,
    on: bool,
) -> sqlx::Result<bool> {
    let query = if on {
        "insert into session_tags (session_id, tag_id) values ($1, $2) on conflict do nothing"
    } else {
        "delete from session_tags where session_id = $1 and tag_id = $2"
    };
    Ok(sqlx::query(query)
        .bind(session)
        .bind(tag)
        .execute(tx)
        .await?
        .rows_affected()
        > 0)
}

/// Carries out an approved proposal of the agent's to put one of its owner's tags on its session or take it off,
/// answering with what to tell it. The tag may have been renamed since; one deleted since is refused. The change is
/// recorded with the proposal (`tag_proposals`) in the same transaction, so carried out again (a restart before its
/// outcome was recorded) it answers as before and changes nothing: a change the owner made since stands.
pub async fn set_on_session(
    db: &PgPool,
    owner: &str,
    session: Uuid,
    tag: Uuid,
    on: bool,
    proposal: Uuid,
) -> Result<String, String> {
    let fail = |e: sqlx::Error| failure_message(e);
    let mut tx = db.begin().await.map_err(fail)?;
    lock(&mut tx, owner).await.map_err(fail)?;
    let done: Option<String> =
        sqlx::query_scalar("select message from tag_proposals where proposal = $1")
            .bind(proposal)
            .fetch_optional(&mut *tx)
            .await
            .map_err(fail)?;
    if let Some(message) = done {
        return Ok(message);
    }
    let name: Option<String> =
        sqlx::query_scalar("select name from tags where id = $1 and owner = $2")
            .bind(tag)
            .bind(owner)
            .fetch_optional(&mut *tx)
            .await
            .map_err(fail)?;
    let name = name.ok_or("the tag was deleted meanwhile")?;
    set(&mut tx, session, tag, on).await.map_err(fail)?;
    let message = tagged_message(&name, on);
    sqlx::query("insert into tag_proposals (proposal, message) values ($1, $2)")
        .bind(proposal)
        .bind(&message)
        .execute(&mut *tx)
        .await
        .map_err(fail)?;
    tx.commit().await.map_err(fail)?;
    Ok(message)
}

/// Carries out an approved proposal of the agent's to create a tag that's only a label (a name, no rules or
/// instructions) and put it on its session. A tag the owner made by that name meanwhile is used instead, unless it
/// carries instructions, which the owner hasn't seen in this proposal: that fails, and changes nothing. Recorded like
/// `set_on_session`'s, so carried out again it answers as before and changes nothing.
pub async fn create_on_session(
    db: &PgPool,
    owner: &str,
    session: Uuid,
    name: &str,
    proposal: Uuid,
) -> Result<String, String> {
    let fail = |e: sqlx::Error| failure_message(e);
    let name = agent_new_name(name)?;
    let mut tx = db.begin().await.map_err(fail)?;
    lock(&mut tx, owner).await.map_err(fail)?;
    let done: Option<String> =
        sqlx::query_scalar("select message from tag_proposals where proposal = $1")
            .bind(proposal)
            .fetch_optional(&mut *tx)
            .await
            .map_err(fail)?;
    if let Some(message) = done {
        return Ok(message);
    }
    // A tag Settings makes meanwhile doesn't take this lock: the insert waits for it, then finds it.
    let id = Uuid::now_v7();
    let created = sqlx::query(
        "insert into tags (id, owner, name) values ($1, $2, $3) on conflict do nothing",
    )
    .bind(id)
    .bind(owner)
    .bind(name)
    .execute(&mut *tx)
    .await
    .map_err(fail)?
    .rows_affected()
        > 0;
    let message = if created {
        set(&mut tx, session, id, true).await.map_err(fail)?;
        format!("The tag {name} is created, and the session is tagged with it.")
    } else {
        let tag = named(&mut *tx, owner, name)
            .await
            .map_err(fail)?
            .ok_or("the tag couldn't be created")?;
        // The owner approved a name, not instructions: those are a proposal of their own, which shows them.
        if tag.instructions.is_some() {
            return Err(format!(
                "The owner made a tag {} meanwhile, and it carries instructions, so it isn't added with this \
                 proposal; call add_tag {} again to propose adding it.",
                tag.name, tag.name
            ));
        }
        set(&mut tx, session, tag.id, true).await.map_err(fail)?;
        format!(
            "The owner made a tag {} meanwhile; the session is tagged with it.",
            tag.name
        )
    };
    sqlx::query("insert into tag_proposals (proposal, message) values ($1, $2)")
        .bind(proposal)
        .bind(&message)
        .execute(&mut *tx)
        .await
        .map_err(fail)?;
    tx.commit().await.map_err(fail)?;
    Ok(message)
}

/// The owner's tag called `name`, for an agent naming it: what the tag tools refuse an unknown name with otherwise.
pub async fn agent_named(db: &PgPool, owner: &str, name: &str) -> Result<Tag, String> {
    match named(db, owner, name).await.map_err(failure_message)? {
        Some(tag) => Ok(tag),
        None => Err(unknown(db, owner, name).await),
    }
}

/// A work session's instructions as its agent starts: the owner's, then those of each tag on it that has some, in
/// the order they were put on it (ADR 31). Read at every start, so a change to them, or to the session's tags,
/// reaches the agent at its next.
pub async fn session_instructions(
    db: &PgPool,
    owner: &str,
    session: Uuid,
) -> sqlx::Result<Option<String>> {
    let own = crate::db::user_instructions(db, owner).await?;
    let tagged: Vec<(String, String)> = sqlx::query_as(
        "select t.name, t.instructions from session_tags st join tags t on t.id = st.tag_id \
         where st.session_id = $1 and t.instructions is not null order by st.added_at, t.name",
    )
    .bind(session)
    .fetch_all(db)
    .await?;
    let parts: Vec<String> = own
        .into_iter()
        .chain(
            tagged
                .into_iter()
                .map(|(name, text)| format!("# From the tag {name}\n\n{text}")),
        )
        .collect();
    Ok((!parts.is_empty()).then(|| parts.join("\n\n")))
}

async fn fetch(db: &PgPool, owner: &str, id: Uuid) -> TagResult<Tag> {
    owned(db, owner, id).await?.ok_or(TagError::NotFound)
}

pub async fn create(
    db: &PgPool,
    owner: &str,
    name: &str,
    rules: &[String],
    instructions: Option<&str>,
) -> TagResult<Tag> {
    let name = check_name(name)?;
    let rules = check_rules(rules)?;
    let instructions = check_instructions(instructions)?;
    let id = Uuid::now_v7();
    sqlx::query(
        "insert into tags (id, owner, name, rules, instructions) values ($1, $2, $3, $4, $5)",
    )
    .bind(id)
    .bind(owner)
    .bind(name)
    .bind(&rules)
    .bind(instructions)
    .execute(db)
    .await
    .map_err(|e| {
        if is_name_taken(&e) {
            name_taken(name)
        } else {
            e.into()
        }
    })?;
    fetch(db, owner, id).await
}

/// The sessions a tag is on, whose tags change with it.
/// Takes the owner's tag lock until the transaction ends (`lock_tags`, migration 0049). Every change that puts tags on
/// sessions or takes tags away holds it, the database's own tagging included, so a merge or delete can't run between
/// another change's reading a tag and its tagging a session with it.
async fn lock(tx: &mut sqlx::PgConnection, owner: &str) -> sqlx::Result<()> {
    sqlx::query("select lock_tags($1)")
        .bind(owner)
        .execute(tx)
        .await
        .map(|_| ())
}

async fn tagged(db: impl sqlx::PgExecutor<'_>, id: Uuid) -> sqlx::Result<Vec<Uuid>> {
    sqlx::query_scalar("select session_id from session_tags where tag_id = $1")
        .bind(id)
        .fetch_all(db)
        .await
}

/// Renames a tag, replaces its rules or its instructions (`Some(None)` clears them); returns it with the sessions it's
/// on. New rules apply from the next repository a session is granted: they don't tag sessions that hold a matching
/// one already. New instructions reach a session's agent at its next start.
pub async fn edit(
    db: &PgPool,
    owner: &str,
    id: Uuid,
    name: Option<&str>,
    rules: Option<&[String]>,
    instructions: Option<Option<&str>>,
) -> TagResult<(Tag, Vec<Uuid>)> {
    let name = name.map(check_name).transpose()?;
    let rules = rules.map(check_rules).transpose()?;
    let instructions = instructions.map(check_instructions).transpose()?;
    let mut tx = db.begin().await?;
    lock(&mut tx, owner).await?;
    let updated = sqlx::query(
        "update tags set name = coalesce($3, name), rules = coalesce($4, rules), \
         instructions = case when $5 then $6 else instructions end where id = $1 and owner = $2",
    )
    .bind(id)
    .bind(owner)
    .bind(name)
    .bind(rules)
    .bind(instructions.is_some())
    .bind(instructions.flatten())
    .execute(&mut *tx)
    .await
    .map_err(|e| match name {
        Some(name) if is_name_taken(&e) => name_taken(name),
        _ => e.into(),
    })?;
    if updated.rows_affected() == 0 {
        return Err(TagError::NotFound);
    }
    let sessions = tagged(&mut *tx, id).await?;
    tx.commit().await?;
    Ok((fetch(db, owner, id).await?, sessions))
}

/// Deletes a tag, taking it off every session; returns the sessions it was on.
pub async fn remove(db: &PgPool, owner: &str, id: Uuid) -> TagResult<Vec<Uuid>> {
    let mut tx = db.begin().await?;
    lock(&mut tx, owner).await?;
    let sessions = tagged(&mut *tx, id).await?;
    let deleted = sqlx::query("delete from tags where id = $1 and owner = $2")
        .bind(id)
        .bind(owner)
        .execute(&mut *tx)
        .await?;
    if deleted.rows_affected() == 0 {
        return Err(TagError::NotFound);
    }
    tx.commit().await?;
    Ok(sessions)
}

/// Merges tag `from` into `into`: `into` gains its sessions and rules, and its instructions after its own, and `from`
/// goes. Returns `into` and the sessions `from` was on.
pub async fn merge(
    db: &PgPool,
    owner: &str,
    from: Uuid,
    into: Uuid,
) -> TagResult<(Tag, Vec<Uuid>)> {
    if from == into {
        return Err(TagError::Invalid(
            "a tag can't be merged into itself".into(),
        ));
    }
    let mut tx = db.begin().await?;
    lock(&mut tx, owner).await?;
    let owned: i64 =
        sqlx::query_scalar("select count(*) from tags where id = any($1) and owner = $2")
            .bind([from, into])
            .bind(owner)
            .fetch_one(&mut *tx)
            .await?;
    if owned != 2 {
        return Err(TagError::NotFound);
    }
    let instructions = |id: Uuid| {
        sqlx::query_scalar::<_, Option<String>>("select instructions from tags where id = $1")
            .bind(id)
    };
    let kept = instructions(into).fetch_one(&mut *tx).await?;
    let gained = instructions(from).fetch_one(&mut *tx).await?;
    let merged: Vec<String> = kept.into_iter().chain(gained).collect();
    let merged = (!merged.is_empty()).then(|| merged.join("\n\n"));
    if merged.as_ref().is_some_and(|m| m.len() > MAX_INSTRUCTIONS) {
        return Err(TagError::Invalid(format!(
            "together their instructions are over {} KiB; shorten one first",
            MAX_INSTRUCTIONS / 1024
        )));
    }
    let sessions = tagged(&mut *tx, from).await?;
    sqlx::query(
        "insert into session_tags (session_id, tag_id, added_at) \
         select session_id, $2, added_at from session_tags where tag_id = $1 on conflict do nothing",
    )
    .bind(from)
    .bind(into)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "update tags set rules = array(select distinct unnest(rules || (select rules from tags where id = $1)) order by 1), \
         instructions = $3 where id = $2",
    )
    .bind(from)
    .bind(into)
    .bind(merged)
    .execute(&mut *tx)
    .await?;
    sqlx::query("delete from tags where id = $1")
        .bind(from)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok((fetch(db, owner, into).await?, sessions))
}

/// Puts the owner's tag called `name` on one of their sessions, making the tag if they have none by that name. A no-op
/// if the session has it.
pub async fn add_to_session(db: &PgPool, owner: &str, session: Uuid, name: &str) -> TagResult<Tag> {
    let name = check_name(name)?;
    let mut tx = db.begin().await?;
    lock(&mut tx, owner).await?;
    let id: Uuid = sqlx::query_scalar(
        "insert into tags (id, owner, name) values ($1, $2, $3) \
         on conflict (owner, lower(name)) do update set name = tags.name returning id",
    )
    .bind(Uuid::now_v7())
    .bind(owner)
    .bind(name)
    .fetch_one(&mut *tx)
    .await?;
    sqlx::query(
        "insert into session_tags (session_id, tag_id) values ($1, $2) on conflict do nothing",
    )
    .bind(session)
    .bind(id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    fetch(db, owner, id).await
}

/// Takes a tag off a session; says whether it was on it. A rule that put it there doesn't put it back for the same
/// repository.
pub async fn remove_from_session(db: &PgPool, session: Uuid, tag: Uuid) -> sqlx::Result<bool> {
    Ok(
        sqlx::query("delete from session_tags where session_id = $1 and tag_id = $2")
            .bind(session)
            .bind(tag)
            .execute(db)
            .await?
            .rows_affected()
            > 0,
    )
}

#[cfg(test)]
mod tests;
