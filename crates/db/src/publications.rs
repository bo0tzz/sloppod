//! Shown files published at public links (ADR 34, 2026-12-21): the snapshots their bytes are frozen in, and the
//! publications that serve one. The snapshots' bytes are the runtime's `published`, in the blob store.

use chrono::{DateTime, Utc};
use sqlx::PgPool;
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct Snapshot {
    pub id: Uuid,
    pub owner: String,
    pub session_id: Uuid,
    pub shown_id: Uuid,
    pub name: String,
    pub content_type: String,
    pub size: i64,
    pub created_at: DateTime<Utc>,
    /// A site: the shown file is its entry page, and its directory's other files are [`SnapshotFile`]s.
    pub site: bool,
    /// How many files it has, the entry page among them.
    pub files: i32,
}

const SNAPSHOT_COLUMNS: &str =
    "id, owner, session_id, shown_id, name, content_type, size, created_at, site, files";

/// A site's file other than its entry page (ADR 34, 2026-12-22), stored as `published/<snapshot>/<n>`.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct SnapshotFile {
    pub snapshot_id: Uuid,
    pub n: i32,
    /// Relative to the site's directory, `/`-separated, with no dot segments.
    pub path: String,
    pub content_type: String,
    pub size: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct Publication {
    pub id: Uuid,
    pub owner: String,
    pub session_id: Uuid,
    pub shown_id: Uuid,
    pub name: String,
    pub token_hash: Vec<u8>,
    pub sealed_token: Vec<u8>,
    pub snapshot_id: Uuid,
    pub content_type: String,
    pub size: i64,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub expires_at: Option<DateTime<Utc>>,
    pub last_served_at: Option<DateTime<Utc>>,
    pub revoked_at: Option<DateTime<Utc>>,
    pub site: bool,
    pub files: i32,
    /// How many more GETs it answers with a file before it's revoked; none: no limit.
    pub views_left: Option<i32>,
    /// The app it was published to open in ("Open in …"): not the file's link, but a publication of its own each time.
    pub handler: Option<String>,
}

const COLUMNS: &str = "id, owner, session_id, shown_id, name, token_hash, sealed_token, snapshot_id, content_type, \
    size, created_at, updated_at, expires_at, last_served_at, revoked_at, views_left, handler, \
    coalesce(site_snapshot = snapshot_id, false) as site, \
    case when site_snapshot = snapshot_id \
      then coalesce((select s.files from publication_snapshots s where s.id = snapshot_id), 1) else 1 end as files";

/// Records a snapshot whose bytes are about to be stored, if the owner's snapshots stay within `quota` bytes with it;
/// whether it did. One owner's snapshots are recorded one at a time, so two at once can't both take the last room.
pub async fn add_snapshot(db: &PgPool, snapshot: &Snapshot, quota: u64) -> sqlx::Result<bool> {
    let mut tx = db.begin().await?;
    sqlx::query(
        "select pg_advisory_xact_lock(hashtextextended('sloppod.publication_quota:' || $1, 0))",
    )
    .bind(&snapshot.owner)
    .execute(&mut *tx)
    .await?;
    let (held,): (Option<i64>,) =
        sqlx::query_as("select sum(size)::bigint from publication_snapshots where owner = $1")
            .bind(&snapshot.owner)
            .fetch_one(&mut *tx)
            .await?;
    if held.unwrap_or(0).max(0) as u64 + snapshot.size.max(0) as u64 > quota {
        return Ok(false);
    }
    sqlx::query(
        "insert into publication_snapshots \
             (id, owner, session_id, shown_id, name, content_type, size, created_at, site, files) \
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
    )
    .bind(snapshot.id)
    .bind(&snapshot.owner)
    .bind(snapshot.session_id)
    .bind(snapshot.shown_id)
    .bind(&snapshot.name)
    .bind(&snapshot.content_type)
    .bind(snapshot.size)
    .bind(snapshot.created_at)
    .bind(snapshot.site)
    .bind(snapshot.files)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(true)
}

/// Records a site's other files, before their bytes are stored.
pub async fn add_snapshot_files(db: &PgPool, files: &[SnapshotFile]) -> sqlx::Result<()> {
    let mut tx = db.begin().await?;
    for file in files {
        sqlx::query(
            "insert into publication_snapshot_files (snapshot_id, n, path, content_type, size) \
             values ($1, $2, $3, $4, $5)",
        )
        .bind(file.snapshot_id)
        .bind(file.n)
        .bind(&file.path)
        .bind(&file.content_type)
        .bind(file.size)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await
}

/// A site's files other than its entry page, by path.
pub async fn snapshot_files(db: &PgPool, snapshot: Uuid) -> sqlx::Result<Vec<SnapshotFile>> {
    sqlx::query_as(
        "select snapshot_id, n, path, content_type, size from publication_snapshot_files \
         where snapshot_id = $1 order by path",
    )
    .bind(snapshot)
    .fetch_all(db)
    .await
}

/// A site's file at `path`, other than its entry page.
pub async fn snapshot_file(
    db: &PgPool,
    snapshot: Uuid,
    path: &str,
) -> sqlx::Result<Option<SnapshotFile>> {
    sqlx::query_as(
        "select snapshot_id, n, path, content_type, size from publication_snapshot_files \
         where snapshot_id = $1 and path = $2",
    )
    .bind(snapshot)
    .bind(path)
    .fetch_optional(db)
    .await
}

pub async fn snapshot(db: &PgPool, id: Uuid) -> sqlx::Result<Option<Snapshot>> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select {SNAPSHOT_COLUMNS} from publication_snapshots where id = $1"
    )))
    .bind(id)
    .fetch_optional(db)
    .await
}

pub async fn delete_snapshot(db: &PgPool, id: Uuid) -> sqlx::Result<()> {
    sqlx::query("delete from publication_snapshots where id = $1")
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}

/// The snapshots nothing needs any more: not the one a live publication serves, not one an undecided proposal would
/// publish, and older than `grace` (a snapshot is recorded just before the proposal that names it).
pub async fn unneeded_snapshots(db: &PgPool, grace: chrono::Duration) -> sqlx::Result<Vec<Uuid>> {
    let rows: Vec<(Uuid,)> = sqlx::query_as(
        "select s.id from publication_snapshots s \
         where s.created_at < now() - $1 \
           and not exists (select 1 from publications p where p.snapshot_id = s.id and p.revoked_at is null) \
           and not exists (select 1 from proposals r where r.payload->>'snapshot' = s.id::text \
                           and r.status in ('in_review', 'changes_requested', 'pending', 'approved'))",
    )
    .bind(grace)
    .fetch_all(db)
    .await?;
    Ok(rows.into_iter().map(|(id,)| id).collect())
}

/// Of `ids`, the snapshots that are recorded.
pub async fn recorded_snapshots(db: &PgPool, ids: &[Uuid]) -> sqlx::Result<Vec<Uuid>> {
    let rows: Vec<(Uuid,)> =
        sqlx::query_as("select id from publication_snapshots where id = any($1)")
            .bind(ids)
            .fetch_all(db)
            .await?;
    Ok(rows.into_iter().map(|(id,)| id).collect())
}

/// What a new publication is made of.
pub struct New<'a> {
    pub id: Uuid,
    pub token_hash: &'a [u8],
    pub sealed_token: &'a [u8],
    pub expires_at: Option<DateTime<Utc>>,
    /// The owner's own publishing of a single file: refused while the link is a live site, whose updates are reviewed.
    pub not_over_site: bool,
    /// Publishes again only at this publication while it's still the live one, keeping the expiry it has then
    /// (`expires_at` is ignored); never makes a new link.
    pub keep: Option<Uuid>,
    /// A view limit: set on a new link, and on the live one it publishes again at, `keep` too; none leaves a live
    /// link's as it is and gives a new one none.
    pub views: Option<i32>,
    /// Publishes it to open in this app: always a new publication, apart from the file's link, which it doesn't touch.
    pub handler: Option<&'a str>,
}

/// What publishing came to.
pub enum Published {
    /// The publication, whether it was already live, and the links past their expiry it revoked.
    Done(Box<Publication>, bool, Vec<Publication>),
    /// The shown file is retracted, or its session archived or deleted.
    Gone,
    /// The link is a live site, and `not_over_site` was set.
    Site,
    /// The publication `keep` named isn't live any more: revoked, expired, or replaced by another link.
    Ended,
}

/// Publishes `snapshot` at the live link its shown file has, or at a new one; the publication, and whether it was
/// already live. With `keep`, only at that publication while it's live, under the same locks. `Gone` once the shown file is retracted or its session archived or deleted: the row and the session's
/// lock are held until the publication is in, so a retraction, archive or deletion meanwhile waits and revokes it.
pub async fn publish(db: &PgPool, snapshot: &Snapshot, new: New<'_>) -> sqlx::Result<Published> {
    let mut tx = db.begin().await?;
    crate::db::lock_session_previews(&mut tx, snapshot.session_id).await?;
    let session: Option<(Uuid,)> = sqlx::query_as(
        "select id from sessions where id = $1 and deleted_at is null and archived_at is null",
    )
    .bind(snapshot.session_id)
    .fetch_optional(&mut *tx)
    .await?;
    if session.is_none() {
        return Ok(Published::Gone);
    }
    // A link past its expiry the sweep hasn't revoked yet ends here: publishing again makes a new link rather than
    // bringing that one back. Expired by the clock now, after waiting for the locks, not when the transaction began.
    let ended: Vec<Publication> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "update publications set revoked_at = expires_at \
         where shown_id = $1 and revoked_at is null and expires_at <= clock_timestamp() returning {COLUMNS}"
    )))
    .bind(snapshot.shown_id)
    .fetch_all(&mut *tx)
    .await?;
    let shown: Option<(Uuid,)> = sqlx::query_as(
        "select id from shown_files where id = $1 and retracted_at is null for share",
    )
    .bind(snapshot.shown_id)
    .fetch_optional(&mut *tx)
    .await?;
    if shown.is_none() {
        return Ok(Published::Gone);
    }
    if let Some(handler) = new.handler {
        let publication = insert(&mut tx, snapshot, &new, Some(handler)).await?;
        tx.commit().await?;
        return Ok(Published::Done(Box::new(publication), false, ended));
    }
    // Before the site check: a kept link that a site replaced has ended, whatever replaced it.
    if let Some(keep) = new.keep {
        let live: Option<(Uuid,)> = sqlx::query_as(
            "select id from publications where id = $1 and shown_id = $2 and revoked_at is null and handler is null \
               and (expires_at is null or expires_at > clock_timestamp()) for update",
        )
        .bind(keep)
        .bind(snapshot.shown_id)
        .fetch_optional(&mut *tx)
        .await?;
        if live.is_none() {
            return Ok(Published::Ended);
        }
    }
    if new.not_over_site {
        let (site,): (bool,) = sqlx::query_as(
            "select exists (select 1 from publications where shown_id = $1 and revoked_at is null \
               and handler is null and site_snapshot = snapshot_id)",
        )
        .bind(snapshot.shown_id)
        .fetch_one(&mut *tx)
        .await?;
        if site {
            return Ok(Published::Site);
        }
    }
    let updated: Option<Publication> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "update publications set snapshot_id = $2, name = $3, content_type = $4, size = $5, updated_at = now(), \
             expires_at = coalesce($6, expires_at), site_snapshot = $7, views_left = coalesce($9, views_left) \
         where shown_id = $1 and revoked_at is null and handler is null and ($8::uuid is null or id = $8) \
         returning {COLUMNS}"
    )))
    .bind(snapshot.shown_id)
    .bind(snapshot.id)
    .bind(&snapshot.name)
    .bind(&snapshot.content_type)
    .bind(snapshot.size)
    .bind(new.expires_at.filter(|_| new.keep.is_none()))
    .bind(snapshot.site.then_some(snapshot.id))
    .bind(new.keep)
    .bind(new.views)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some(publication) = updated {
        tx.commit().await?;
        return Ok(Published::Done(Box::new(publication), true, ended));
    }
    if new.keep.is_some() {
        return Ok(Published::Ended);
    }
    let publication = insert(&mut tx, snapshot, &new, None).await?;
    tx.commit().await?;
    Ok(Published::Done(Box::new(publication), false, ended))
}

async fn insert(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    snapshot: &Snapshot,
    new: &New<'_>,
    handler: Option<&str>,
) -> sqlx::Result<Publication> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "insert into publications (id, owner, session_id, shown_id, name, token_hash, sealed_token, snapshot_id, \
             content_type, size, expires_at, site_snapshot, views_left, handler) \
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14) returning {COLUMNS}"
    )))
    .bind(new.id)
    .bind(&snapshot.owner)
    .bind(snapshot.session_id)
    .bind(snapshot.shown_id)
    .bind(&snapshot.name)
    .bind(new.token_hash)
    .bind(new.sealed_token)
    .bind(snapshot.id)
    .bind(&snapshot.content_type)
    .bind(snapshot.size)
    .bind(new.expires_at)
    .bind(snapshot.site.then_some(snapshot.id))
    .bind(new.views)
    .bind(handler)
    .fetch_one(&mut **tx)
    .await
}

/// The live link of a shown file, if it has one: not a publication it was opened in an app with.
pub async fn live_of_shown(db: &PgPool, shown: Uuid) -> sqlx::Result<Option<Publication>> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select {COLUMNS} from publications where shown_id = $1 and revoked_at is null and handler is null"
    )))
    .bind(shown)
    .fetch_optional(db)
    .await
}

/// The live links of a session's shown files: not publications they were opened in apps with.
pub async fn live_of_session(db: &PgPool, session: Uuid) -> sqlx::Result<Vec<Publication>> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select {COLUMNS} from publications where session_id = $1 and revoked_at is null and handler is null \
         order by created_at, id"
    )))
    .bind(session)
    .fetch_all(db)
    .await
}

/// The publication a public link's token finds, while it's live and unexpired, and its shown file and session are
/// still there: a release without publications that retracts, archives or deletes them leaves the row live.
pub async fn by_token(db: &PgPool, token_hash: &[u8]) -> sqlx::Result<Option<Publication>> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select {COLUMNS} from publications p where token_hash = $1 and revoked_at is null \
         and (expires_at is null or expires_at > now()) and (views_left is null or views_left > 0) \
         and exists (select 1 from sessions s where s.id = p.session_id \
           and s.deleted_at is null and s.archived_at is null) \
         and exists (select 1 from shown_files f where f.id = p.shown_id and f.retracted_at is null)"
    )))
    .bind(token_hash)
    .fetch_optional(db)
    .await
}

/// Notes a publication served, at most once a minute.
pub async fn served(db: &PgPool, id: Uuid) -> sqlx::Result<()> {
    sqlx::query(
        "update publications set last_served_at = now() where id = $1 \
         and (last_served_at is null or last_served_at < now() - interval '1 minute')",
    )
    .bind(id)
    .execute(db)
    .await?;
    Ok(())
}

/// What counting a view came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    /// Views are left after this one.
    Taken,
    /// This was the last: the link is revoked in the same statement, and its snapshot is for the caller to delete.
    Last(Uuid),
    /// It had none left, ended, or serves another snapshot now, so the request isn't answered with what it read.
    None,
}

/// Counts a view of a publication with a view limit, revoking it at its last: only while it still serves `snapshot`,
/// the one the request read.
pub async fn take_view(db: &PgPool, id: Uuid, snapshot: Uuid) -> sqlx::Result<View> {
    let left: Option<(i32, Uuid)> = sqlx::query_as(
        "update publications set views_left = views_left - 1, \
             revoked_at = case when views_left = 1 then now() else revoked_at end \
         where id = $1 and snapshot_id = $2 and revoked_at is null and views_left > 0 \
           and (expires_at is null or expires_at > now()) returning views_left, snapshot_id",
    )
    .bind(id)
    .bind(snapshot)
    .fetch_optional(db)
    .await?;
    Ok(match left {
        Some((0, snapshot)) => View::Last(snapshot),
        Some(_) => View::Taken,
        None => View::None,
    })
}

/// Whether a live publication still serves a snapshot.
pub async fn snapshot_served(db: &PgPool, snapshot: Uuid) -> sqlx::Result<bool> {
    let (served,): (bool,) = sqlx::query_as(
        "select exists (select 1 from publications where snapshot_id = $1 and revoked_at is null)",
    )
    .bind(snapshot)
    .fetch_one(db)
    .await?;
    Ok(served)
}

/// The owner's publications, live ones first, newest first.
pub async fn list(db: &PgPool, owner: &str) -> sqlx::Result<Vec<Publication>> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select {COLUMNS} from publications where owner = $1 \
         order by revoked_at is not null, created_at desc, id"
    )))
    .bind(owner)
    .fetch_all(db)
    .await
}

pub async fn get(db: &PgPool, owner: &str, id: Uuid) -> sqlx::Result<Option<Publication>> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select {COLUMNS} from publications where owner = $1 and id = $2"
    )))
    .bind(owner)
    .bind(id)
    .fetch_optional(db)
    .await
}

/// Revokes the publications `which` picks that are live; the ones it revoked.
pub async fn revoke(db: &PgPool, which: Which) -> sqlx::Result<Vec<Publication>> {
    let (filter, id) = match which {
        Which::One(id) => ("id = $1", id),
        Which::OfShown(id) => ("shown_id = $1", id),
        Which::OfSession(id) => ("session_id = $1", id),
    };
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "update publications set revoked_at = now() where {filter} and revoked_at is null returning {COLUMNS}"
    )))
    .bind(id)
    .fetch_all(db)
    .await
}

/// Revokes the publications whose expiry has passed; the ones it revoked.
pub async fn revoke_expired(db: &PgPool) -> sqlx::Result<Vec<Publication>> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "update publications set revoked_at = expires_at where expires_at <= now() and revoked_at is null \
         returning {COLUMNS}"
    )))
    .fetch_all(db)
    .await
}

/// Which publications to revoke.
#[derive(Debug, Clone, Copy)]
pub enum Which {
    One(Uuid),
    OfShown(Uuid),
    OfSession(Uuid),
}
