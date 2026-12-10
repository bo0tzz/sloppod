//! The agents' raw transcript files (ADR 1) as the database keeps them. A file's bytes before `sealed` are on the blob
//! store in segments (ADR 34), and its row keeps only the tail after them; moving a tail onto the store, and reading a
//! file across both, is `sloppod_lifecycle::transcripts`.

use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

/// Replaces a transcript file with `content`, all of it in the tail. The file's segments are dropped, and a move under
/// way from its old tail won't be recorded.
pub async fn replace(db: &PgPool, session: Uuid, name: &str, content: &[u8]) -> sqlx::Result<()> {
    let mut tx = db.begin().await?;
    sqlx::query(
        "insert into transcripts (session_id, name, content) values ($1, $2, $3) \
         on conflict (session_id, name) do update set content = excluded.content, sealed = 0, \
         generation = transcripts.generation + 1, updated_at = now()",
    )
    .bind(session)
    .bind(name)
    .bind(content)
    .execute(&mut *tx)
    .await?;
    drop_segments(&mut tx, session, name).await?;
    tx.commit().await
}

async fn drop_segments(tx: &mut PgConnection, session: Uuid, name: &str) -> sqlx::Result<()> {
    sqlx::query(
        "update transcript_segments set live = false, updated_at = now() \
         where session_id = $1 and name = $2 and live",
    )
    .bind(session)
    .bind(name)
    .execute(tx)
    .await
    .map(|_| ())
}

/// Appends `content` to a transcript file if the file is `offset` bytes long; says whether it was.
pub async fn append(
    db: &PgPool,
    session: Uuid,
    name: &str,
    offset: u64,
    content: &[u8],
) -> sqlx::Result<bool> {
    let result = sqlx::query(
        "update transcripts set content = content || $4, updated_at = now() \
         where session_id = $1 and name = $2 and sealed + octet_length(content) = $3",
    )
    .bind(session)
    .bind(name)
    .bind(offset as i64)
    .bind(content)
    .execute(db)
    .await?;
    Ok(result.rows_affected() == 1)
}

/// Where a replacement of a transcript file is put together until all of it is in. It isn't a transcript file name,
/// so it's never restored to a pod, nor moved onto the blob store.
pub fn staged(name: &str) -> String {
    format!("{name}.staged")
}

/// Makes a staged replacement the transcript file, in one step.
pub async fn promote(db: &PgPool, session: Uuid, name: &str) -> sqlx::Result<()> {
    let mut tx = db.begin().await?;
    let generation: Option<i64> = sqlx::query_scalar(
        "delete from transcripts where session_id = $1 and name = $2 returning generation",
    )
    .bind(session)
    .bind(name)
    .fetch_optional(&mut *tx)
    .await?;
    drop_segments(&mut tx, session, name).await?;
    // A generation past the old file's, so a move under way from the old tail can't cut this one.
    sqlx::query(
        "update transcripts set name = $2, sealed = 0, generation = $4, updated_at = now() \
         where session_id = $1 and name = $3",
    )
    .bind(session)
    .bind(name)
    .bind(staged(name))
    .bind(generation.map_or(0, |g| g + 1))
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}

/// The session's transcript files and how long each is.
pub async fn lens(db: &PgPool, session: Uuid) -> sqlx::Result<Vec<(String, i64)>> {
    sqlx::query_as(
        "select name, sealed + octet_length(content)::bigint from transcripts \
         where session_id = $1 and name like '%.jsonl' order by name",
    )
    .bind(session)
    .fetch_all(db)
    .await
}

/// How long a transcript file is and which generation of it that is, if the session has it: what a [`at`] reading
/// the whole file is held to.
pub async fn head(db: &PgPool, session: Uuid, name: &str) -> sqlx::Result<Option<(i64, i64)>> {
    sqlx::query_as(
        "select sealed + octet_length(content)::bigint, generation from transcripts \
         where session_id = $1 and name = $2",
    )
    .bind(session)
    .bind(name)
    .fetch_optional(db)
    .await
}

/// A segment of a transcript file on the blob store: bytes `start` to `start + len`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::FromRow)]
pub struct Segment {
    pub id: Uuid,
    pub start: i64,
    pub len: i64,
}

/// Where the bytes of a transcript file from an offset on are.
#[derive(Debug, PartialEq, Eq)]
pub enum At {
    /// In the tail: up to the length asked for, empty at or past the end.
    Tail(Vec<u8>),
    /// In a segment on the blob store.
    Segment(Segment),
    /// The session has no such file.
    Missing,
    /// The file isn't the generation asked for any more: it was replaced.
    Gone,
}

/// Where the bytes of generation `generation` of a transcript file from `offset` on are: up to `max` of them if in
/// the tail. Each answer is read in one statement, so it's of that generation or [`At::Gone`].
pub async fn at(
    db: &PgPool,
    session: Uuid,
    name: &str,
    generation: i64,
    offset: i64,
    max: i64,
) -> sqlx::Result<At> {
    let row: Option<(i64, Option<Vec<u8>>)> = sqlx::query_as(
        "select generation, case when $3 >= sealed \
             then substring(content from ($3 - sealed + 1)::int for $4::int) end \
         from transcripts where session_id = $1 and name = $2",
    )
    .bind(session)
    .bind(name)
    .bind(offset)
    .bind(max)
    .fetch_optional(db)
    .await?;
    match row {
        None => Ok(At::Missing),
        Some((current, _)) if current != generation => Ok(At::Gone),
        Some((_, Some(tail))) => Ok(At::Tail(tail)),
        // A file's live segments are its current generation's: a replacement drops them in the step that replaces it.
        Some((_, None)) => Ok(sqlx::query_as(
            "select s.id, s.start, s.len from transcript_segments s \
             join transcripts t on t.session_id = s.session_id and t.name = s.name \
             where s.session_id = $1 and s.name = $2 and s.live and t.generation = $4 \
               and s.start <= $3 and s.start + s.len > $3",
        )
        .bind(session)
        .bind(name)
        .bind(offset)
        .bind(generation)
        .fetch_optional(db)
        .await?
        .map_or(At::Gone, At::Segment)),
    }
}

/// The start of a transcript file's tail, read to move it onto the blob store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unsealed {
    pub generation: i64,
    /// Where the tail starts in the file.
    pub sealed: i64,
    pub bytes: Vec<u8>,
}

/// Up to `max` bytes from the start of a transcript file's tail; none if the tail is empty or there's no such file.
pub async fn unsealed(
    db: &PgPool,
    session: Uuid,
    name: &str,
    max: i64,
) -> sqlx::Result<Option<Unsealed>> {
    let row: Option<(i64, i64, Vec<u8>)> = sqlx::query_as(
        "select generation, sealed, substring(content from 1 for $3::int) from transcripts \
         where session_id = $1 and name = $2 and octet_length(content) > 0",
    )
    .bind(session)
    .bind(name)
    .bind(max)
    .fetch_optional(db)
    .await?;
    Ok(row.map(|(generation, sealed, bytes)| Unsealed {
        generation,
        sealed,
        bytes,
    }))
}

/// Records a segment about to be written from `piece`, not live yet: if the move is cut off before
/// [`finish_seal`], it's found among the [`dropped`] ones and its blob deleted.
pub async fn begin_seal(
    db: &PgPool,
    session: Uuid,
    name: &str,
    piece: &Unsealed,
) -> sqlx::Result<Uuid> {
    let id = Uuid::now_v7();
    sqlx::query(
        "insert into transcript_segments (id, session_id, name, start, len) values ($1, $2, $3, $4, $5)",
    )
    .bind(id)
    .bind(session)
    .bind(name)
    .bind(piece.sealed)
    .bind(piece.bytes.len() as i64)
    .execute(db)
    .await?;
    Ok(id)
}

/// Once segment `id`'s blob holds `piece`: makes the segment live and cuts its bytes from the tail, in one step. Says
/// whether it did: not if the file was replaced or another move took those bytes meanwhile, or the segment was
/// swept as cut off, or the job's `lease` was lost; the segment is then left for the sweep.
pub async fn finish_seal(
    db: &PgPool,
    session: Uuid,
    name: &str,
    id: Uuid,
    piece: &Unsealed,
    lease: Option<&crate::jobs::Lease>,
) -> sqlx::Result<bool> {
    let len = piece.bytes.len() as i64;
    let mut tx = db.begin().await?;
    if let Some(lease) = lease
        && !lease.fence(&mut tx).await?
    {
        return Ok(false);
    }
    let cut = sqlx::query(
        "update transcripts set content = substring(content from $5::int + 1), sealed = sealed + $5 \
         where session_id = $1 and name = $2 and generation = $3 and sealed = $4 and octet_length(content) >= $5",
    )
    .bind(session)
    .bind(name)
    .bind(piece.generation)
    .bind(piece.sealed)
    .bind(len)
    .execute(&mut *tx)
    .await?;
    if cut.rows_affected() != 1 {
        return Ok(false);
    }
    let live = sqlx::query(
        "update transcript_segments set live = true, updated_at = now() where id = $1 and not live",
    )
    .bind(id)
    .execute(&mut *tx)
    .await?;
    if live.rows_affected() != 1 {
        return Ok(false);
    }
    tx.commit().await?;
    Ok(true)
}

/// Transcript files whose tail is due to move onto the blob store: at least `at_least` bytes of it, or any of it once
/// the file hasn't changed for `idle` (its session parked, settled or stopped).
pub async fn due(
    db: &PgPool,
    at_least: i64,
    idle: std::time::Duration,
    limit: i64,
) -> sqlx::Result<Vec<(Uuid, String)>> {
    sqlx::query_as(
        "select session_id, name from transcripts \
         where name like '%.jsonl' and octet_length(content) > 0 \
           and (octet_length(content) >= $1 or updated_at < now() - make_interval(secs => $2)) \
         order by updated_at limit $3",
    )
    .bind(at_least)
    .bind(idle.as_secs_f64())
    .bind(limit)
    .fetch_all(db)
    .await
}

/// Segments that aren't live and haven't changed for `grace`, as `(session, id)`: moves cut off midway, and pieces of
/// files since replaced. Their blobs are to delete.
pub async fn dropped(
    db: &PgPool,
    grace: std::time::Duration,
    limit: i64,
) -> sqlx::Result<Vec<(Uuid, Uuid)>> {
    sqlx::query_as(
        "select session_id, id from transcript_segments \
         where not live and updated_at < now() - make_interval(secs => $1) order by updated_at limit $2",
    )
    .bind(grace.as_secs_f64())
    .bind(limit)
    .fetch_all(db)
    .await
}

/// Within a transaction that deletes a dropped segment's blob: holds the segment, if it's still not live, so a move
/// finishing meanwhile can't make it live; then [`forget`] removes it.
pub async fn hold_dropped(tx: &mut PgConnection, id: Uuid) -> sqlx::Result<bool> {
    let held: Option<i32> = sqlx::query_scalar(
        "select 1 from transcript_segments where id = $1 and not live for update",
    )
    .bind(id)
    .fetch_optional(tx)
    .await?;
    Ok(held.is_some())
}

pub async fn forget(tx: &mut PgConnection, id: Uuid) -> sqlx::Result<()> {
    sqlx::query("delete from transcript_segments where id = $1")
        .bind(id)
        .execute(tx)
        .await
        .map(|_| ())
}
