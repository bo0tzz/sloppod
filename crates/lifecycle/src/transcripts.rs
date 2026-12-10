//! The agents' raw transcript files (ADR 1) across the database and the blob store (ADR 34, note of 2026-12-10). The
//! supervisor's syncs append to a file's tail in Postgres (`sloppod_db::transcripts`); a job moves tails onto the blob
//! store, a segment at a time, once they're large or the file has been idle a while. A file reads the same either way.
//!
//! A move writes the segment's blob first, then, in one transaction, makes the segment live and cuts its bytes from the
//! tail, checking the tail is still where it was read from. Bytes are in the tail until that commits, and in a live
//! segment from then on, so a move cut off anywhere loses none: it leaves at most a blob whose segment never went live,
//! which the job deletes later.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use sloppod_contracts::blob::{BlobKey, BlobStore};
use sloppod_db::jobs::Lease;
use sloppod_db::transcripts::{self, At, Segment};
use sqlx::PgPool;
use uuid::Uuid;

/// When and how tails move onto the blob store.
#[derive(Debug, Clone, Copy)]
pub struct Settings {
    /// A tail this large moves while the file is still growing.
    pub seal_at: i64,
    /// A file unchanged this long has its whole tail moved: its session parked, settled or stopped.
    pub idle: Duration,
    /// The most one segment holds.
    pub segment: i64,
    /// How many files, and dropped segments, one pass takes.
    pub batch: i64,
    /// How long a segment that never went live, or was dropped, stays before its blob is deleted: longer than any move
    /// takes or a pod takes to fetch the file it was part of, and long enough that a database restored from a backup up to
    /// this old still finds every segment it counts as live (`docs/deploy.md`).
    pub grace: Duration,
}

pub const SETTINGS: Settings = Settings {
    seal_at: 4 << 20,
    idle: Duration::from_secs(10 * 60),
    segment: 16 << 20,
    batch: 50,
    grace: Duration::from_secs(7 * 86_400),
};

/// Reads one generation of a transcript file a piece at a time, wherever its bytes are: a read after the file was
/// replaced fails rather than mixing the two.
pub struct Reader {
    db: PgPool,
    blobs: Arc<dyn BlobStore>,
    session: Uuid,
    name: String,
    generation: i64,
    len: i64,
    /// The last segment read, as one read of a segment is one blob and a pod's fetch reads it in smaller pieces.
    cached: Option<(Segment, Arc<Vec<u8>>)>,
}

impl Reader {
    /// A reader of the file as it is now; none if the session has no such file.
    pub async fn open(
        db: &PgPool,
        blobs: &Arc<dyn BlobStore>,
        session: Uuid,
        name: &str,
    ) -> sqlx::Result<Option<Self>> {
        Ok(transcripts::head(db, session, name)
            .await?
            .map(|(len, generation)| Self {
                db: db.clone(),
                blobs: blobs.clone(),
                session,
                name: name.to_owned(),
                generation,
                len,
                cached: None,
            }))
    }

    /// How long the file was when the reader was opened: all it reads.
    pub fn len(&self) -> i64 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Up to `max` bytes of the file from `offset` on; empty at its end. Fails if the file was replaced since the reader
    /// was opened, or ends early.
    pub async fn read(&mut self, offset: i64, max: i64) -> anyhow::Result<Vec<u8>> {
        let max = max.min(self.len - offset);
        if max <= 0 {
            return Ok(Vec::new());
        }
        if let Some(bytes) = self.cached_piece(offset, max) {
            return Ok(bytes);
        }
        let at = transcripts::at(
            &self.db,
            self.session,
            &self.name,
            self.generation,
            offset,
            max,
        )
        .await?;
        let segment = match at {
            At::Tail(bytes) if !bytes.is_empty() => return Ok(bytes),
            At::Tail(_) => anyhow::bail!("the transcript file {} ended early", self.name),
            At::Missing | At::Gone => anyhow::bail!(
                "the transcript file {} was replaced while being read",
                self.name
            ),
            At::Segment(segment) => segment,
        };
        let key = BlobKey::transcript(self.session, segment.id);
        let bytes = self
            .blobs
            .get(&key)
            .await
            .with_context(|| format!("reading {key}"))?
            .with_context(|| {
                format!(
                    "the blob store has lost {key}, a segment of the transcript file {}",
                    self.name
                )
            })?;
        anyhow::ensure!(
            bytes.len() as i64 == segment.len,
            "{key} holds {} bytes, not the segment's {}",
            bytes.len(),
            segment.len
        );
        self.cached = Some((segment, Arc::new(bytes)));
        Ok(self.cached_piece(offset, max).unwrap_or_default())
    }

    fn cached_piece(&self, offset: i64, max: i64) -> Option<Vec<u8>> {
        let (segment, bytes) = self.cached.as_ref()?;
        let from = offset.checked_sub(segment.start)?;
        (0..segment.len).contains(&from).then(|| {
            let to = (from + max).min(segment.len);
            bytes[from as usize..to as usize].to_vec()
        })
    }
}

/// The whole of a transcript file, one generation of it, if the session has it.
pub async fn read_all(
    db: &PgPool,
    blobs: &Arc<dyn BlobStore>,
    session: Uuid,
    name: &str,
) -> anyhow::Result<Option<Vec<u8>>> {
    let Some(mut reader) = Reader::open(db, blobs, session, name).await? else {
        return Ok(None);
    };
    let mut content = Vec::with_capacity(reader.len() as usize);
    while (content.len() as i64) < reader.len() {
        let piece = reader.read(content.len() as i64, SETTINGS.segment).await?;
        content.extend(piece);
    }
    Ok(Some(content))
}

/// Every transcript file of the session, whole.
pub async fn files(
    db: &PgPool,
    blobs: &Arc<dyn BlobStore>,
    session: Uuid,
) -> anyhow::Result<Vec<(String, Vec<u8>)>> {
    let mut files = Vec::new();
    for (name, _) in transcripts::lens(db, session).await? {
        if let Some(content) = read_all(db, blobs, session, &name).await? {
            files.push((name, content));
        }
    }
    Ok(files)
}

/// Moves up to `max` bytes from the start of a file's tail onto the blob store, as one segment; says how many it
/// moved: none if the tail is empty, the file changed under the move, or the job lost `lease` (fenced where the move is
/// recorded, ADR 38).
pub async fn seal(
    db: &PgPool,
    blobs: &dyn BlobStore,
    session: Uuid,
    name: &str,
    max: i64,
    lease: Option<&Lease>,
) -> anyhow::Result<i64> {
    let Some(piece) = transcripts::unsealed(db, session, name, max).await? else {
        return Ok(0);
    };
    let id = transcripts::begin_seal(db, session, name, &piece).await?;
    blobs
        .put(&BlobKey::transcript(session, id), piece.bytes.clone())
        .await
        .context("writing a transcript segment")?;
    if transcripts::finish_seal(db, session, name, id, &piece, lease).await? {
        return Ok(piece.bytes.len() as i64);
    }
    // Replaced, another replica moved it first, or the lease was lost: this one's segment goes now rather than after
    // the grace.
    if let Err(e) = discard(db, blobs, session, id).await {
        tracing::warn!(%session, file = name, error = %format!("{e:#}"), "deleting a transcript segment that lost its race");
    }
    Ok(0)
}

/// Moves the whole of a file's tail onto the blob store, a segment at a time.
async fn seal_file(
    db: &PgPool,
    blobs: &dyn BlobStore,
    session: Uuid,
    name: &str,
    settings: &Settings,
    lease: Option<&Lease>,
) -> anyhow::Result<()> {
    while seal(db, blobs, session, name, settings.segment, lease).await? == settings.segment {}
    Ok(())
}

/// Deletes a segment that isn't live, and its blob; one that went live meanwhile stays.
pub async fn discard(
    db: &PgPool,
    blobs: &dyn BlobStore,
    session: Uuid,
    id: Uuid,
) -> anyhow::Result<()> {
    let mut tx = db.begin().await?;
    if !transcripts::hold_dropped(&mut tx, id).await? {
        return Ok(());
    }
    blobs.delete(&BlobKey::transcript(session, id)).await?;
    transcripts::forget(&mut tx, id).await?;
    tx.commit().await?;
    Ok(())
}

/// What one pass of the job did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Pass {
    pub sealed: usize,
    pub discarded: usize,
    pub failed: usize,
}

/// One pass of the job: moves the tails of a batch of files that are due, and deletes a batch of dropped segments.
pub async fn pass(
    db: &PgPool,
    blobs: &dyn BlobStore,
    settings: &Settings,
    lease: Option<&Lease>,
) -> anyhow::Result<Pass> {
    let mut done = Pass::default();
    for (session, name) in
        transcripts::due(db, settings.seal_at, settings.idle, settings.batch).await?
    {
        if let Some(lease) = lease
            && !lease.current().await
        {
            return Ok(done);
        }
        match seal_file(db, blobs, session, &name, settings, lease).await {
            Ok(()) => done.sealed += 1,
            Err(e) => {
                tracing::warn!(%session, file = name, error = %format!("{e:#}"), "moving a transcript onto the blob store");
                done.failed += 1;
            }
        }
    }
    for (session, id) in transcripts::dropped(db, settings.grace, settings.batch).await? {
        match discard(db, blobs, session, id).await {
            Ok(()) => done.discarded += 1,
            Err(e) => {
                tracing::warn!(%session, segment = %id, error = %format!("{e:#}"), "deleting a dropped transcript segment");
                done.failed += 1;
            }
        }
    }
    Ok(done)
}

/// The job, under its lease: passes until there's nothing left to do. That moves the rows kept whole before
/// transcripts moved onto the blob store too, a batch at a time. Says whether it got through.
pub async fn sweep(db: &PgPool, blobs: &dyn BlobStore, lease: &Lease) -> bool {
    loop {
        if !lease.current().await {
            return true;
        }
        match pass(db, blobs, &SETTINGS, Some(lease)).await {
            Ok(done) if done.failed > 0 => return false,
            Ok(done) if done.sealed == 0 && done.discarded == 0 => return true,
            Ok(_) => {}
            Err(e) => {
                tracing::warn!(error = %format!("{e:#}"), "moving transcripts onto the blob store");
                return false;
            }
        }
    }
}

#[cfg(test)]
#[path = "transcripts_tests.rs"]
mod tests;
