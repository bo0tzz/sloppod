use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::TryStreamExt;
use sloppod_contracts::blob::{BlobEntry, BlobKey, BlobStore, Memory};
use sloppod_contracts::{Manifest, Result};
use sloppod_db::test_util::session;
use sloppod_db::transcripts as db;
use sqlx::PgPool;
use uuid::Uuid;

use super::*;

/// Moves only what a test asks for: nothing is due by size or idleness, and dropped segments go at once.
const NOTHING_DUE: Settings = Settings {
    seal_at: i64::MAX,
    idle: Duration::from_secs(86_400),
    segment: 4,
    batch: 10,
    grace: Duration::ZERO,
};

/// Everything is due at once, in segments of 4 bytes.
const ALL_DUE: Settings = Settings {
    seal_at: 1,
    ..NOTHING_DUE
};

fn store() -> Arc<dyn BlobStore> {
    Arc::new(Memory::default())
}

async fn kept(blobs: &dyn BlobStore, session: Uuid) -> Vec<BlobEntry> {
    let prefix = BlobKey::parse(&format!("transcripts/{session}")).unwrap();
    blobs.list(&prefix).await.unwrap()
}

async fn whole(db: &PgPool, blobs: &Arc<dyn BlobStore>, session: Uuid, name: &str) -> Vec<u8> {
    read_all(db, blobs, session, name).await.unwrap().unwrap()
}

/// What a resumed pod fetches: the file streamed as the link serves it.
async fn fetched(db: &PgPool, blobs: &Arc<dyn BlobStore>, session: Uuid, name: &str) -> Vec<u8> {
    let reader = Reader::open(db, blobs, session, name)
        .await
        .unwrap()
        .unwrap();
    let len = reader.len();
    let chunks: Vec<_> = crate::link::transcript_stream(reader)
        .try_collect()
        .await
        .unwrap();
    let bytes = chunks.concat();
    assert_eq!(bytes.len() as i64, len);
    bytes
}

async fn tail(db: &PgPool, session: Uuid, name: &str) -> Vec<u8> {
    db::unsealed(db, session, name, 1 << 20)
        .await
        .unwrap()
        .map(|u| u.bytes)
        .unwrap_or_default()
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_resumed_pod_gets_a_transcript_moved_onto_the_store(db: PgPool) {
    let (s, blobs) = (session(&db, "dev").await, store());
    db::replace(&db, s, "t.jsonl", b"0123456789").await.unwrap();
    assert!(db::append(&db, s, "t.jsonl", 10, b"abc").await.unwrap());
    db::replace(&db, s, "other.jsonl", b"x").await.unwrap();

    let done = pass(&db, blobs.as_ref(), &ALL_DUE, None).await.unwrap();
    assert_eq!((done.sealed, done.failed), (2, 0));
    assert_eq!(
        tail(&db, s, "t.jsonl").await,
        b"",
        "Postgres keeps nothing of it"
    );
    assert_eq!(
        kept(blobs.as_ref(), s)
            .await
            .iter()
            .map(|e| e.size)
            .sum::<u64>(),
        14
    );
    assert_eq!(fetched(&db, &blobs, s, "t.jsonl").await, b"0123456789abc");
    assert_eq!(
        db::lens(&db, s).await.unwrap(),
        [("other.jsonl".to_owned(), 1), ("t.jsonl".to_owned(), 13)]
    );
    assert_eq!(
        files(&db, &blobs, s).await.unwrap(),
        [
            ("other.jsonl".to_owned(), b"x".to_vec()),
            ("t.jsonl".to_owned(), b"0123456789abc".to_vec())
        ]
    );

    // The pod carries on appending where the file ends; a piece out of step is refused.
    assert!(!db::append(&db, s, "t.jsonl", 3, b"!").await.unwrap());
    assert!(db::append(&db, s, "t.jsonl", 13, b"def").await.unwrap());
    assert_eq!(tail(&db, s, "t.jsonl").await, b"def");
    assert_eq!(
        fetched(&db, &blobs, s, "t.jsonl").await,
        b"0123456789abcdef"
    );
    assert_eq!(whole(&db, &blobs, s, "t.jsonl").await, b"0123456789abcdef");

    // A pass with nothing due does nothing.
    assert_eq!(
        pass(&db, blobs.as_ref(), &NOTHING_DUE, None).await.unwrap(),
        Pass::default()
    );
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn only_tails_that_are_large_or_idle_move(db: PgPool) {
    let (s, blobs) = (session(&db, "dev").await, store());
    db::replace(&db, s, "small.jsonl", b"ab").await.unwrap();
    db::replace(&db, s, "large.jsonl", b"0123456789")
        .await
        .unwrap();
    // A replacement being staged isn't a transcript file yet.
    db::replace(&db, s, &db::staged("large.jsonl"), b"0123456789")
        .await
        .unwrap();
    let by_size = Settings {
        seal_at: 5,
        ..NOTHING_DUE
    };
    assert_eq!(
        pass(&db, blobs.as_ref(), &by_size, None)
            .await
            .unwrap()
            .sealed,
        1
    );
    assert_eq!(tail(&db, s, "large.jsonl").await, b"");
    assert_eq!(tail(&db, s, "small.jsonl").await, b"ab");
    assert_eq!(
        tail(&db, s, &db::staged("large.jsonl")).await,
        b"0123456789"
    );

    sqlx::query("update transcripts set updated_at = now() - interval '1 hour'")
        .execute(&db)
        .await
        .unwrap();
    let by_idleness = Settings {
        idle: Duration::from_secs(60),
        ..NOTHING_DUE
    };
    assert_eq!(
        pass(&db, blobs.as_ref(), &by_idleness, None)
            .await
            .unwrap()
            .sealed,
        1
    );
    assert_eq!(tail(&db, s, "small.jsonl").await, b"");
    assert_eq!(whole(&db, &blobs, s, "small.jsonl").await, b"ab");
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_move_cut_off_midway_loses_nothing(db: PgPool) {
    let (s, blobs) = (session(&db, "dev").await, store());
    db::replace(&db, s, "t.jsonl", b"0123456789").await.unwrap();

    // Cut off after the segment's blob is written, before it went live: the bytes are still in the tail.
    let piece = db::unsealed(&db, s, "t.jsonl", 4).await.unwrap().unwrap();
    let id = db::begin_seal(&db, s, "t.jsonl", &piece).await.unwrap();
    blobs
        .put(&BlobKey::transcript(s, id), piece.bytes.clone())
        .await
        .unwrap();
    // And one cut off before its blob was written.
    db::begin_seal(&db, s, "t.jsonl", &piece).await.unwrap();
    assert_eq!(fetched(&db, &blobs, s, "t.jsonl").await, b"0123456789");
    assert!(db::append(&db, s, "t.jsonl", 10, b"ab").await.unwrap());

    // The sweep deletes what they left, and a move after them takes the whole file.
    let done = pass(&db, blobs.as_ref(), &NOTHING_DUE, None).await.unwrap();
    assert_eq!((done.discarded, done.failed), (2, 0));
    assert_eq!(kept(blobs.as_ref(), s).await, []);
    assert_eq!(
        pass(&db, blobs.as_ref(), &ALL_DUE, None)
            .await
            .unwrap()
            .sealed,
        1
    );
    assert_eq!(fetched(&db, &blobs, s, "t.jsonl").await, b"0123456789ab");
    assert_eq!(tail(&db, s, "t.jsonl").await, b"");

    // A segment the sweep took for cut off can't go live after it.
    db::replace(&db, s, "u.jsonl", b"xyz").await.unwrap();
    let piece = db::unsealed(&db, s, "u.jsonl", 4).await.unwrap().unwrap();
    let id = db::begin_seal(&db, s, "u.jsonl", &piece).await.unwrap();
    pass(&db, blobs.as_ref(), &NOTHING_DUE, None).await.unwrap();
    assert!(
        !db::finish_seal(&db, s, "u.jsonl", id, &piece, None)
            .await
            .unwrap()
    );
    assert_eq!(tail(&db, s, "u.jsonl").await, b"xyz");
}

/// A store that takes no writes, as a bucket that's down.
struct Down(Memory);

#[async_trait]
impl BlobStore for Down {
    fn manifest(&self) -> Manifest {
        self.0.manifest()
    }
    async fn put(&self, _: &BlobKey, _: Vec<u8>) -> Result<()> {
        Err(sloppod_contracts::Error::new("down"))
    }
    async fn get(&self, key: &BlobKey) -> Result<Option<Vec<u8>>> {
        self.0.get(key).await
    }
    async fn delete(&self, key: &BlobKey) -> Result<()> {
        self.0.delete(key).await
    }
    async fn list(&self, prefix: &BlobKey) -> Result<Vec<BlobEntry>> {
        self.0.list(prefix).await
    }
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_store_that_is_down_leaves_the_tail_whole(db: PgPool) {
    let s = session(&db, "dev").await;
    let down: Arc<dyn BlobStore> = Arc::new(Down(Memory::default()));
    db::replace(&db, s, "t.jsonl", b"0123456789").await.unwrap();
    let done = pass(&db, down.as_ref(), &ALL_DUE, None).await.unwrap();
    assert_eq!((done.sealed, done.failed), (0, 1));
    assert_eq!(tail(&db, s, "t.jsonl").await, b"0123456789");
    assert_eq!(fetched(&db, &down, s, "t.jsonl").await, b"0123456789");
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_replacement_wins_over_a_move_and_drops_the_old_segments(db: PgPool) {
    let (s, blobs) = (session(&db, "dev").await, store());
    db::replace(&db, s, "t.jsonl", b"old copy").await.unwrap();
    pass(&db, blobs.as_ref(), &ALL_DUE, None).await.unwrap();
    assert_eq!(kept(blobs.as_ref(), s).await.len(), 2);

    // A move reads the tail, the file is replaced, and the move ends: it cuts nothing from the new file.
    assert!(db::append(&db, s, "t.jsonl", 8, b"!").await.unwrap());
    let piece = db::unsealed(&db, s, "t.jsonl", 4).await.unwrap().unwrap();
    let id = db::begin_seal(&db, s, "t.jsonl", &piece).await.unwrap();
    db::replace(&db, s, "t.jsonl", b"a new copy").await.unwrap();
    assert!(
        !db::finish_seal(&db, s, "t.jsonl", id, &piece, None)
            .await
            .unwrap()
    );
    assert_eq!(fetched(&db, &blobs, s, "t.jsonl").await, b"a new copy");

    // The same through a staged replacement.
    pass(&db, blobs.as_ref(), &ALL_DUE, None).await.unwrap();
    db::replace(&db, s, &db::staged("t.jsonl"), b"newest")
        .await
        .unwrap();
    db::promote(&db, s, "t.jsonl").await.unwrap();
    assert_eq!(fetched(&db, &blobs, s, "t.jsonl").await, b"newest");

    // What the old copies had on the store goes.
    pass(&db, blobs.as_ref(), &NOTHING_DUE, None).await.unwrap();
    assert_eq!(kept(blobs.as_ref(), s).await, []);
    pass(&db, blobs.as_ref(), &ALL_DUE, None).await.unwrap();
    assert_eq!(whole(&db, &blobs, s, "t.jsonl").await, b"newest");
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn two_moves_of_the_same_bytes_record_one(db: PgPool) {
    let (s, blobs) = (session(&db, "dev").await, store());
    db::replace(&db, s, "t.jsonl", b"0123").await.unwrap();
    let piece = db::unsealed(&db, s, "t.jsonl", 4).await.unwrap().unwrap();
    let late = db::begin_seal(&db, s, "t.jsonl", &piece).await.unwrap();
    assert_eq!(
        seal(&db, blobs.as_ref(), s, "t.jsonl", 4, None)
            .await
            .unwrap(),
        4
    );
    assert!(
        !db::finish_seal(&db, s, "t.jsonl", late, &piece, None)
            .await
            .unwrap()
    );
    assert_eq!(fetched(&db, &blobs, s, "t.jsonl").await, b"0123");
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_lost_segment_fails_the_read(db: PgPool) {
    let (s, blobs) = (session(&db, "dev").await, store());
    db::replace(&db, s, "t.jsonl", b"0123").await.unwrap();
    pass(&db, blobs.as_ref(), &ALL_DUE, None).await.unwrap();
    for entry in kept(blobs.as_ref(), s).await {
        blobs.delete(&entry.key).await.unwrap();
    }
    assert!(read_all(&db, &blobs, s, "t.jsonl").await.is_err());
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_read_across_a_replacement_fails_rather_than_mixing_them(db: PgPool) {
    let (s, blobs) = (session(&db, "dev").await, store());
    db::replace(&db, s, "t.jsonl", b"0123456789").await.unwrap();
    pass(&db, blobs.as_ref(), &ALL_DUE, None).await.unwrap();
    let mut reader = Reader::open(&db, &blobs, s, "t.jsonl")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reader.read(0, 4).await.unwrap(), b"0123");
    db::replace(&db, s, "t.jsonl", b"abcdefghijkl")
        .await
        .unwrap();
    assert!(
        reader.read(4, 4).await.is_err(),
        "a segment of the new file"
    );
    assert!(reader.read(8, 4).await.is_err(), "the new file's tail");

    // A shorter replacement doesn't read as the old file ending early.
    let mut reader = Reader::open(&db, &blobs, s, "t.jsonl")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reader.read(0, 4).await.unwrap(), b"abcd");
    db::replace(&db, s, "t.jsonl", b"ab").await.unwrap();
    assert!(reader.read(4, 4).await.is_err());
    assert_eq!(whole(&db, &blobs, s, "t.jsonl").await, b"ab");
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_read_can_go_back_to_an_earlier_segment(db: PgPool) {
    let (s, blobs) = (session(&db, "dev").await, store());
    db::replace(&db, s, "t.jsonl", b"0123456789").await.unwrap();
    pass(&db, blobs.as_ref(), &ALL_DUE, None).await.unwrap();
    let mut reader = Reader::open(&db, &blobs, s, "t.jsonl")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reader.read(4, 4).await.unwrap(), b"4567");
    assert_eq!(reader.read(1, 2).await.unwrap(), b"12");
}
