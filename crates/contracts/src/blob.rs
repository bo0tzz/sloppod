//! Blob stores (ADR 34): where the runtime keeps large bytes out of Postgres, such as the copies of files sessions show
//! the user (`shown/<session>/<shown id>`) and the agents' raw transcript files (`transcripts/<session>/<segment>`).
//! The core reads and writes them through [`BlobStore`] and never knows which store it has. Whatever removes an object
//! (the runtime, a lifecycle rule on the bucket, losing the bucket), reading it gives "none": a shown file's copy is a
//! cache, and treats that as "no copy kept"; a transcript's segment isn't, and reading the file fails.

use std::fmt;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{Error, Manifest, Result};

/// Where a blob lives in the store: segments joined by `/`. Each segment is letters, digits, `.`, `_` and `-`, and
/// isn't `.` or `..`, so a key means the same in every store (an S3 key, a file path) and can't climb out of a prefix. At
/// most [`MAX_KEY_BYTES`] long.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct BlobKey(String);

impl BlobKey {
    pub fn parse(key: &str) -> Result<Self> {
        if key.len() <= MAX_KEY_BYTES && key.split('/').all(segment) {
            Ok(Self(key.to_owned()))
        } else {
            Err(Error::new(format!("not a blob key: {key:?}")))
        }
    }

    /// The copy of a file a session shows the user (ADR 34).
    pub fn shown(session: Uuid, shown: Uuid) -> Self {
        Self(format!("shown/{session}/{shown}"))
    }

    /// Every copy of a session's shown files, to list or delete them with the session.
    pub fn shown_by(session: Uuid) -> Self {
        Self(format!("shown/{session}"))
    }

    /// The bytes a publication of a shown file froze (ADR 34, 2026-12-21): apart from the session's copies.
    pub fn published(snapshot: Uuid) -> Self {
        Self(format!("published/{snapshot}"))
    }

    /// Another file of a published site's snapshot (ADR 34, 2026-12-22): its entry page is [`Self::published`].
    pub fn published_file(snapshot: Uuid, n: i32) -> Self {
        Self(format!("published/{snapshot}/{n}"))
    }

    /// Every publication's snapshot, to sweep those nothing needs.
    pub fn published_all() -> Self {
        Self("published".to_owned())
    }

    /// A file uploaded to a session, until its supervisor has written it to the pod (ADR 17).
    pub fn upload(upload: Uuid) -> Self {
        Self(format!("uploads/{upload}"))
    }

    /// Every uploaded file kept, to sweep those whose record has gone.
    pub fn uploads() -> Self {
        Self("uploads".to_owned())
    }

    /// The upload a key from [`BlobKey::uploads`] keeps, if it's one.
    pub fn upload_id(&self) -> Option<Uuid> {
        self.0.strip_prefix("uploads/")?.parse().ok()
    }

    /// A segment of one of a session's agent's transcript files (ADR 34, note of 2026-12-10).
    pub fn transcript(session: Uuid, segment: Uuid) -> Self {
        Self(format!("transcripts/{session}/{segment}"))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether this key is below `prefix`, by whole segments: `shown/a` is under `shown`; `shownx` and `shown` itself
    /// aren't, as an S3 listing of `shown/` doesn't have them.
    pub fn is_under(&self, prefix: &BlobKey) -> bool {
        self.0
            .strip_prefix(&prefix.0)
            .is_some_and(|rest| rest.starts_with('/'))
    }
}

/// The longest key S3 takes, in bytes; keys are ASCII, so that's characters, separators included.
pub const MAX_KEY_BYTES: usize = 1024;

fn segment(part: &str) -> bool {
    !part.is_empty()
        && part != "."
        && part != ".."
        && part
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

impl fmt::Display for BlobKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl TryFrom<String> for BlobKey {
    type Error = Error;

    fn try_from(key: String) -> Result<Self> {
        Self::parse(&key)
    }
}

impl From<BlobKey> for String {
    fn from(key: BlobKey) -> Self {
        key.0
    }
}

/// A blob a listing found.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobEntry {
    pub key: BlobKey,
    pub size: u64,
}

/// Stores blobs by key. A write replaces what the key held; reading or deleting a key that holds nothing isn't an
/// error.
#[async_trait]
pub trait BlobStore: Send + Sync {
    fn manifest(&self) -> Manifest;
    async fn put(&self, key: &BlobKey, bytes: Vec<u8>) -> Result<()>;
    /// The blob's bytes, or `None` when the key holds nothing.
    async fn get(&self, key: &BlobKey) -> Result<Option<Vec<u8>>>;
    async fn delete(&self, key: &BlobKey) -> Result<()>;
    /// Every blob below `prefix` (by whole segments, as [`BlobKey::is_under`]; not `prefix` itself), in key order.
    async fn list(&self, prefix: &BlobKey) -> Result<Vec<BlobEntry>>;
}

/// A store in memory, for tests.
#[cfg(any(test, feature = "test-util"))]
#[derive(Default)]
pub struct Memory(std::sync::Mutex<std::collections::BTreeMap<BlobKey, Vec<u8>>>);

#[cfg(any(test, feature = "test-util"))]
#[async_trait]
impl BlobStore for Memory {
    fn manifest(&self) -> Manifest {
        Manifest::builtin("memory")
    }

    async fn put(&self, key: &BlobKey, bytes: Vec<u8>) -> Result<()> {
        self.0.lock().unwrap().insert(key.clone(), bytes);
        Ok(())
    }

    async fn get(&self, key: &BlobKey) -> Result<Option<Vec<u8>>> {
        Ok(self.0.lock().unwrap().get(key).cloned())
    }

    async fn delete(&self, key: &BlobKey) -> Result<()> {
        self.0.lock().unwrap().remove(key);
        Ok(())
    }

    async fn list(&self, prefix: &BlobKey) -> Result<Vec<BlobEntry>> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .iter()
            .filter(|(key, _)| key.is_under(prefix))
            .map(|(key, bytes)| BlobEntry {
                key: key.clone(),
                size: bytes.len() as u64,
            })
            .collect())
    }
}

/// What every [`BlobStore`] has to do, for each implementation's tests to run against it. It writes under `shown/`
/// only, with session ids of its own, so a store that already holds other blobs can be checked too.
#[cfg(any(test, feature = "test-util"))]
pub async fn conformance(store: &dyn BlobStore) {
    let (session, other) = (Uuid::new_v4(), Uuid::new_v4());
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    let key = BlobKey::shown(session, a);

    assert_eq!(
        store.get(&key).await.unwrap(),
        None,
        "missing reads as none"
    );
    store.delete(&key).await.expect("deleting what's missing");

    store.put(&key, b"first".to_vec()).await.unwrap();
    assert_eq!(
        store.get(&key).await.unwrap().as_deref(),
        Some(&b"first"[..])
    );
    store.put(&key, b"second".to_vec()).await.unwrap();
    assert_eq!(
        store.get(&key).await.unwrap().as_deref(),
        Some(&b"second"[..]),
        "a write replaces"
    );
    store.put(&key, Vec::new()).await.unwrap();
    assert_eq!(
        store.get(&key).await.unwrap().as_deref(),
        Some(&[][..]),
        "empty isn't missing"
    );

    store
        .put(&BlobKey::shown(session, b), vec![0; 3])
        .await
        .unwrap();
    store
        .put(&BlobKey::shown(other, a), b"x".to_vec())
        .await
        .unwrap();
    let mut expected = vec![
        BlobEntry {
            key: BlobKey::shown(session, a),
            size: 0,
        },
        BlobEntry {
            key: BlobKey::shown(session, b),
            size: 3,
        },
    ];
    expected.sort_by(|x, y| x.key.cmp(&y.key));
    assert_eq!(
        store.list(&BlobKey::shown_by(session)).await.unwrap(),
        expected,
        "a listing has what's under its prefix, in key order"
    );
    let prefix = BlobKey::parse(&format!("shown/{}", &session.to_string()[..8])).unwrap();
    assert_eq!(
        store.list(&prefix).await.unwrap(),
        [],
        "a prefix matches whole segments"
    );
    assert_eq!(
        store.list(&BlobKey::shown(session, a)).await.unwrap(),
        [],
        "a listing has what's below its prefix, not a blob at the prefix itself"
    );

    for entry in expected {
        store.delete(&entry.key).await.unwrap();
    }
    assert_eq!(
        store.get(&key).await.unwrap(),
        None,
        "deleted reads as none"
    );
    assert_eq!(store.list(&BlobKey::shown_by(session)).await.unwrap(), []);
    assert_eq!(
        store.list(&BlobKey::shown_by(other)).await.unwrap().len(),
        1
    );
    store.delete(&BlobKey::shown(other, a)).await.unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_memory_store_keeps_the_contract() {
        conformance(&Memory::default()).await;
    }

    #[test]
    fn keys_are_plain_segments() {
        for good in ["shown", "shown/a/b", "health/0f3-x_y.z"] {
            assert_eq!(BlobKey::parse(good).unwrap().as_str(), good);
        }
        for bad in [
            "", "/shown", "shown/", "shown//a", "shown/..", "./a", "a b", "a\\b", "ä", "a?b",
            "a%2f",
        ] {
            assert!(BlobKey::parse(bad).is_err(), "{bad:?}");
        }
        assert!(serde_json::from_str::<BlobKey>(r#""shown/../x""#).is_err());
        let longest = format!("{}/{}", "a".repeat(500), "b".repeat(MAX_KEY_BYTES - 501));
        assert_eq!(longest.len(), MAX_KEY_BYTES);
        assert!(BlobKey::parse(&longest).is_ok());
        assert!(
            BlobKey::parse(&format!("{longest}c")).is_err(),
            "longer than S3 takes"
        );
        let session = Uuid::new_v4();
        let shown = BlobKey::shown(session, Uuid::new_v4());
        assert!(BlobKey::parse(shown.as_str()).is_ok());
        assert!(shown.is_under(&BlobKey::shown_by(session)));
        assert!(!shown.is_under(&shown), "a key isn't under itself");
        assert!(!BlobKey::shown_by(session).is_under(&shown));
    }
}
