//! Pushes to heads of pull requests set to merge themselves, admitted one at a time per branch and waiting to be
//! rechecked (#106), and when the authorizer let pushes through; the rechecks themselves stay in the runtime. Both are
//! rows in Postgres, so whichever replica's authorizer admits a push, every replica's rechecks and proposals see it
//! (ADR 38). A recheck runs on the replica that admitted its push, and on another once that one is gone (`resume`).

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use sloppod_db::db;
pub use sloppod_db::pushes::Pusher;
use sloppod_db::pushes::{self, Waiting};
use sqlx::{PgPool, Postgres, Transaction};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};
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
    pub admission: i64,
}

/// Pushes the authorizer admitted to heads of pull requests set to merge themselves, and the rechecks they wait on.
/// Everything about one branch happens holding its row: admitting a push, and turning auto-merge back on.
pub struct Rechecks {
    db: PgPool,
    tx: mpsc::UnboundedSender<Recheck>,
    /// Each branch held, or waited for, holds a connection: these keep them from taking the whole pool.
    holding: Arc<Semaphore>,
    /// This replica (ADR 38), whose rechecks the others resume once it's gone.
    replica: Uuid,
}

/// How many branches this replica may hold, or wait to hold, at once.
const HOLDING: usize = 4;

/// A push being admitted to a branch, holding the branch's row until it's decided. Dropped undecided, as when the
/// push is refused for an error, it's as if it was never admitted.
pub struct Admission {
    tx: Transaction<'static, Postgres>,
    _holding: OwnedSemaphorePermit,
    repo: String,
    branch: String,
    waiting: Waiting,
    replica: Uuid,
    pub number: i64,
}

impl Admission {
    /// The pull requests still waiting on the branch from earlier pushes.
    pub fn waiting(&self) -> Vec<u64> {
        self.waiting.keys().copied().collect()
    }

    /// The fingerprints of the change each of `pulls` was reviewed with; `None` if any has none, so it can't be
    /// rechecked. Read on the admission's own connection.
    pub async fn reviewed(&mut self, pulls: &[u64]) -> anyhow::Result<Option<Vec<(u64, String)>>> {
        let mut reviewed = Vec::new();
        for &pull in pulls {
            match db::pull_fingerprint(&mut *self.tx, &self.repo, pull).await? {
                Some(fingerprint) => reviewed.push((pull, fingerprint)),
                None => return Ok(None),
            }
        }
        Ok(Some(reviewed))
    }

    /// Has the push `pusher` made recheck `pulls` and those already waiting once it lands, on this replica or, if it's
    /// gone first, on another; returns the recheck to send.
    pub async fn recheck(
        mut self,
        pulls: Vec<(u64, String)>,
        pusher: Pusher,
    ) -> anyhow::Result<Recheck> {
        self.waiting.extend(pulls);
        pushes::set_recheck(
            &mut self.tx,
            &self.repo,
            &self.branch,
            &self.waiting,
            self.number,
            &pusher,
            self.replica,
        )
        .await?;
        self.tx.commit().await?;
        Ok(Recheck {
            owner: pusher.owner,
            credential: pusher.credential,
            session: pusher.session,
            repo: self.repo,
            branch: self.branch,
            pulls: self.waiting.into_iter().collect(),
            sha: pusher.sha,
            admission: self.number,
        })
    }

    /// Leaves the branch's pull requests to be merged by hand: the push couldn't be rechecked.
    pub async fn forget(mut self) -> anyhow::Result<()> {
        pushes::set_waiting(&mut self.tx, &self.repo, &self.branch, &Waiting::new()).await?;
        Ok(self.tx.commit().await?)
    }

    /// Admits the push with nothing to recheck.
    pub async fn pass(self) -> anyhow::Result<()> {
        Ok(self.tx.commit().await?)
    }
}

/// A branch held while auto-merge goes back on after a push, so no push to it is admitted meanwhile.
pub struct Held {
    tx: Transaction<'static, Postgres>,
    _holding: OwnedSemaphorePermit,
    repo: String,
    branch: String,
    /// The branch's latest admission.
    pub latest: i64,
    waiting: Waiting,
}

impl Held {
    /// Whether `pull` is still waiting to be rechecked: not once another replica's recheck of the same push, which took
    /// it over while this one paused, cleared it.
    pub fn waits_on(&self, pull: u64) -> bool {
        self.waiting.contains_key(&pull)
    }

    /// Done with the pull requests that were waiting.
    pub async fn clear(mut self) -> anyhow::Result<()> {
        pushes::set_waiting(&mut self.tx, &self.repo, &self.branch, &Waiting::new()).await?;
        Ok(self.tx.commit().await?)
    }
}

impl Rechecks {
    pub fn new(db: PgPool, replica: Uuid) -> (Arc<Self>, mpsc::UnboundedReceiver<Recheck>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let rechecks = Self {
            db,
            tx,
            holding: Arc::new(Semaphore::new(HOLDING)),
            replica,
        };
        (Arc::new(rechecks), rx)
    }

    /// Admits a push to `branch`: from now on no recheck of an earlier push restores auto-merge. The branch is held
    /// until the admission is decided, so pushes to it are admitted one at a time, in order, on whichever replica.
    pub async fn admit(&self, repo: &str, branch: &str) -> anyhow::Result<Admission> {
        let holding = self.holding.clone().acquire_owned().await?;
        let mut tx = self.db.begin().await?;
        let (number, waiting) = pushes::admit_recheck(&mut tx, repo, branch).await?;
        Ok(Admission {
            tx,
            _holding: holding,
            repo: repo.to_owned(),
            branch: branch.to_owned(),
            waiting,
            replica: self.replica,
            number,
        })
    }

    /// Holds `branch` until what it gives is done or dropped: no push to it is admitted meanwhile.
    pub async fn hold(&self, repo: &str, branch: &str) -> anyhow::Result<Held> {
        let holding = self.holding.clone().acquire_owned().await?;
        let mut tx = self.db.begin().await?;
        let (latest, waiting) = pushes::lock_rechecks(&mut tx, repo, branch).await?;
        Ok(Held {
            tx,
            _holding: holding,
            repo: repo.to_owned(),
            branch: branch.to_owned(),
            latest,
            waiting,
        })
    }

    /// Takes over the rechecks of pushes whose replica is gone, for this replica to run.
    pub async fn resume(&self) -> anyhow::Result<Vec<Recheck>> {
        Ok(pushes::resume_rechecks(&self.db, self.replica)
            .await?
            .into_iter()
            .map(|r| Recheck {
                owner: r.pusher.owner,
                credential: r.pusher.credential,
                session: r.pusher.session,
                repo: r.repo,
                branch: r.branch,
                pulls: r.pulls.into_iter().collect(),
                sha: r.pusher.sha,
                admission: r.admission,
            })
            .collect())
    }

    /// Gives up `recheck`, which couldn't run, leaving its pull requests waiting for the branch's next push; says
    /// whether this call gave it up, so its session is told once ([`pushes::give_up_recheck`]).
    pub async fn give_up(&self, recheck: &Recheck) -> anyhow::Result<bool> {
        Ok(
            pushes::give_up_recheck(&self.db, &recheck.repo, &recheck.branch, recheck.admission)
                .await?,
        )
    }

    /// Has this replica recheck a push once it lands.
    pub fn send(&self, recheck: Recheck) {
        let _ = self.tx.send(recheck);
    }

    /// Whether no later push to the recheck's branch has been admitted. One still being admitted isn't seen until it
    /// is, but [`Rechecks::hold`] waits for it.
    pub async fn is_latest(&self, recheck: &Recheck) -> anyhow::Result<bool> {
        Ok(
            pushes::latest_admission(&self.db, &recheck.repo, &recheck.branch).await?
                == recheck.admission,
        )
    }
}

/// When the authorizer let pushes through, in Postgres (ADR 38).
pub struct PushLog(pub PgPool);

#[async_trait::async_trait]
impl sloppod_github::PushLog for PushLog {
    async fn admit(&self, repo: &str, branch: &str, from: &str) -> anyhow::Result<()> {
        Ok(pushes::admit_push(&self.0, repo, branch, from).await?)
    }

    async fn mark(&self) -> anyhow::Result<DateTime<Utc>> {
        Ok(pushes::now(&self.0).await?)
    }

    async fn pushed_since(
        &self,
        repo: &str,
        branches: &[&str],
        since: DateTime<Utc>,
        settle: Duration,
    ) -> anyhow::Result<Option<String>> {
        Ok(pushes::pushed_since(&self.0, repo, branches, since, settle).await?)
    }

    async fn pushed_from(
        &self,
        repo: &str,
        layers: &[(&str, &str)],
        since: DateTime<Utc>,
        settle: Duration,
    ) -> anyhow::Result<Option<String>> {
        Ok(pushes::pushed_from(&self.0, repo, layers, since, settle).await?)
    }
}
