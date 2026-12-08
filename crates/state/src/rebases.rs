//! Pushes to heads of pull requests set to merge themselves, admitted one at a time per branch and waiting to be
//! rechecked (#106); the rechecks themselves stay in the runtime.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use sloppod_db::db;
use sqlx::PgPool;
use tokio::sync::mpsc;
use uuid::Uuid;

/// A push the authorizer let through to the head of pull requests whose auto-merge it turned off.
#[derive(Debug, Clone)]
pub struct Recheck {
    pub owner: String,
    /// The owner's GitHub token the session pushed with, by id, or none for the GitHub App (ADR 29); the recheck acts
    /// with the same identity.
    pub credential: Option<String>,
    pub session: Uuid,
    pub repo: String,
    pub branch: String,
    /// The pull requests, each with the fingerprint of the change that was reviewed.
    pub pulls: Vec<(u64, String)>,
    /// The commit the push sets the branch to.
    pub sha: String,
    /// The push's admission; only the latest to its branch restores auto-merge.
    pub admission: u64,
}

/// A branch's latest admitted push, and its pull requests waiting to have auto-merge restored.
#[derive(Default)]
pub struct Branch {
    pub latest: u64,
    pub pulls: BTreeMap<u64, String>,
}

/// A branch, shared by the guard admitting pushes to it and the rechecks restoring auto-merge on it.
pub type Shared = Arc<tokio::sync::Mutex<Branch>>;

/// Pushes the authorizer admitted to heads of pull requests set to merge themselves, and the rechecks they wait on.
/// Everything about one branch happens under its lock: admitting a push, and turning auto-merge back on.
pub struct Rechecks {
    db: PgPool,
    tx: mpsc::UnboundedSender<Recheck>,
    branches: Mutex<HashMap<(String, String), Shared>>,
    /// Admissions are numbered across branches, so a number is never reused.
    admissions: AtomicU64,
}

/// A push being admitted to a branch, holding the branch until it's decided.
pub struct Admission {
    branch: tokio::sync::OwnedMutexGuard<Branch>,
    pub number: u64,
}

impl Admission {
    /// The pull requests still waiting on the branch from earlier pushes.
    pub fn waiting(&self) -> Vec<u64> {
        self.branch.pulls.keys().copied().collect()
    }

    /// Has the push recheck `pulls` and those already waiting once it lands; returns them all.
    pub fn recheck(mut self, pulls: Vec<(u64, String)>) -> Vec<(u64, String)> {
        self.branch.pulls.extend(pulls);
        self.branch
            .pulls
            .iter()
            .map(|(n, f)| (*n, f.clone()))
            .collect()
    }

    /// Leaves the branch's pull requests to be merged by hand: the push couldn't be rechecked.
    pub fn forget(mut self) {
        self.branch.pulls.clear();
    }
}

impl Rechecks {
    pub fn new(db: PgPool) -> (Arc<Self>, mpsc::UnboundedReceiver<Recheck>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let rechecks = Self {
            db,
            tx,
            branches: Mutex::default(),
            admissions: AtomicU64::new(0),
        };
        (Arc::new(rechecks), rx)
    }

    pub fn branch(&self, repo: &str, branch: &str) -> Shared {
        self.branches
            .lock()
            .unwrap()
            .entry((repo.to_lowercase(), branch.to_owned()))
            .or_default()
            .clone()
    }

    /// Admits a push to `branch`: from now on no recheck of an earlier push restores auto-merge. The branch is held
    /// until the admission is decided, so pushes to it are admitted one at a time, in order.
    pub async fn admit(&self, repo: &str, branch: &str) -> Admission {
        let mut branch = self.branch(repo, branch).lock_owned().await;
        let number = self.admissions.fetch_add(1, Ordering::SeqCst) + 1;
        branch.latest = number;
        Admission { branch, number }
    }

    /// The fingerprints of the change each of `pulls` was reviewed with; `None` if any has none, so it can't be
    /// rechecked.
    pub async fn reviewed(
        &self,
        repo: &str,
        pulls: &[u64],
    ) -> anyhow::Result<Option<Vec<(u64, String)>>> {
        let mut reviewed = Vec::new();
        for &pull in pulls {
            match db::pull_fingerprint(&self.db, repo, pull).await? {
                Some(fingerprint) => reviewed.push((pull, fingerprint)),
                None => return Ok(None),
            }
        }
        Ok(Some(reviewed))
    }

    pub fn send(&self, recheck: Recheck) {
        let _ = self.tx.send(recheck);
    }

    pub async fn is_latest(&self, recheck: &Recheck) -> bool {
        self.branch(&recheck.repo, &recheck.branch)
            .lock()
            .await
            .latest
            == recheck.admission
    }
}
