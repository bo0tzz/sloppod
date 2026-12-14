//! Claims on the rows background loops act on (ADR 38, class 2), kept in `row_claims` for the loops whose rows have
//! no claim columns of their own: every replica runs the loop, and acts only on the rows it claimed. A claim lapses
//! with its replica's heartbeat, so a dead replica's rows are taken by another, and is deleted when its loop is done
//! with the row. Its number is checked where an outcome is recorded that a stale worker could set back ([`holds`]).

use std::collections::HashMap;

use sqlx::pool::PoolConnection;
use sqlx::{AssertSqlSafe, PgConnection, PgPool, Postgres};
use uuid::Uuid;

use crate::replicas::{DEAD_AFTER, FORGET_AFTER, lapsed};

/// The loops that claim rows here, each its own `kind`, so one row is claimed by each separately.
pub mod kinds {
    /// Purging a session: deleted (`lifecycle::purge_deleted`), or stopped and its volume not kept
    /// (`storage::purge_stopped`); by session.
    pub const PURGE: &str = "purge";
    /// Archiving a parked session (`lifecycle::archive_parked`), by session.
    pub const ARCHIVE: &str = "archive";
    /// Choosing and waking the next session to check for archiving, of which one runs at a time: one key.
    pub const ARCHIVE_CHECK: &str = "archive_check";
    /// Releasing a parked or stopped session's pod-side objects (`storage::release_unused`), by session.
    pub const RELEASE: &str = "release";
    /// Giving up on a copied workspace and placing its session fresh (`lifecycle::sweep_copied_workspaces`), by
    /// session.
    pub const COPIED_WORKSPACE: &str = "copied_workspace";
    /// Checking a pull request the runtime opened and telling its session what changed (`pulls`), by `repo#number`.
    pub const PULL_WATCH: &str = "pull_watch";
    /// Embedding a message for semantic search (`semantic`), by `session_id:seq`.
    pub const EMBED: &str = "embed";
    /// Watching a stack set to merge itself (`proposals::watch_stack`), held for the watch's life
    /// ([`Watches`](super::Watches)), by proposal.
    pub const STACK_WATCH: &str = "stack_watch";
    /// Watching a pull request waiting to be on the default branch to merge (`proposals::watch_landing`), held for the
    /// watch's life ([`Watches`](super::Watches)), by proposal.
    pub const LANDING_WATCH: &str = "landing_watch";
}

/// Claims for `replica` those of `keys` that no live replica holds under `kind`, and gives back each one it got with
/// its claim's number. A replica takes its own claim again, numbered anew: a loop's passes on one replica run one at
/// a time, so one it holds is left from a pass that couldn't let it go. A key given more than once is claimed once.
pub async fn take(
    db: &PgPool,
    kind: &str,
    keys: &[String],
    replica: Uuid,
) -> sqlx::Result<HashMap<String, i64>> {
    take_unless_held(db, kind, keys, replica, None).await
}

/// Claims for `replica`, as [`take`] does, those of `keys` that no live replica has held under `kind` for less than
/// `expire`: for work whose claim needn't stop another replica doing it too, and mustn't hold it back for long.
pub async fn take_expiring(
    db: &PgPool,
    kind: &str,
    keys: &[String],
    replica: Uuid,
    expire: std::time::Duration,
) -> sqlx::Result<HashMap<String, i64>> {
    take_unless_held(db, kind, keys, replica, Some(expire)).await
}

async fn take_unless_held(
    db: &PgPool,
    kind: &str,
    keys: &[String],
    replica: Uuid,
    expire: Option<std::time::Duration>,
) -> sqlx::Result<HashMap<String, i64>> {
    if keys.is_empty() || stopping(replica) {
        return Ok(HashMap::new());
    }
    let rows: Vec<(String, i64)> = sqlx::query_as(AssertSqlSafe(format!(
        "insert into row_claims (kind, key, claimed_by) select distinct $1, key, $2 from unnest($3::text[]) key \
         on conflict (kind, key) do update set claimed_by = excluded.claimed_by, \
           claim = nextval('row_claim_numbers'), claimed_at = now() \
         where row_claims.claimed_by = excluded.claimed_by or {} \
           or row_claims.claimed_at < now() - make_interval(secs => $5::float8) \
         returning key, claim",
        lapsed("row_claims.claimed_by", "$4")
    )))
    .bind(kind)
    .bind(replica)
    .bind(keys)
    .bind(DEAD_AFTER.as_secs_f64())
    .bind(expire.map(|expire| expire.as_secs_f64()))
    .fetch_all(db)
    .await?;
    Ok(rows.into_iter().collect())
}

/// Each replica's stop of its claimed work (ADR 38, "Stopping voluntarily is not lapsing"): whether it's stopping, and
/// how many workers still act on claimed rows. By replica, as tests run many replicas in one process.
static STOPS: std::sync::LazyLock<std::sync::Mutex<HashMap<Uuid, std::sync::Arc<Stop>>>> =
    std::sync::LazyLock::new(Default::default);

struct Stop(tokio::sync::watch::Sender<(bool, usize)>);

fn stop_of(replica: Uuid) -> std::sync::Arc<Stop> {
    STOPS
        .lock()
        .expect("stops lock")
        .entry(replica)
        .or_insert_with(|| std::sync::Arc::new(Stop(tokio::sync::watch::channel((false, 0)).0)))
        .clone()
}

/// Whether `replica` is stopping its claimed work ([`stop`]): it claims nothing more.
pub fn stopping(replica: Uuid) -> bool {
    stop_of(replica).0.borrow().0
}

/// A worker acting on a row `replica` claimed, which [`stop`] waits for until it's dropped; `None` once the replica is
/// stopping, when the worker is to start nothing.
pub fn working(replica: Uuid) -> Option<Working> {
    let stop = stop_of(replica);
    let mut started = false;
    stop.0.send_if_modified(|(stopping, working)| {
        if !*stopping {
            *working += 1;
            started = true;
        }
        started
    });
    started.then(|| Working(stop))
}

/// See [`working`].
pub struct Working(std::sync::Arc<Stop>);

impl Drop for Working {
    fn drop(&mut self) {
        self.0.0.send_modify(|(_, working)| *working -= 1);
    }
}

/// Returns once `replica` is stopping its claimed work: a long-lived worker (a watch) stops at it.
pub async fn stopped(replica: Uuid) {
    let mut stops = stop_of(replica).0.subscribe();
    let _ = stops.wait_for(|(stopping, _)| *stopping).await;
}

/// Stops `replica`'s claimed work as it drains (ADR 38): it claims nothing more, its long-lived watches stop, and the
/// workers acting on a row finish it. Waits for them for up to `within`; says whether they all finished in time. Only
/// then may its claims go ([`release_replica`]): those of workers still going lapse with the replica instead, so
/// nobody acts beside them.
pub async fn stop(replica: Uuid, within: std::time::Duration) -> bool {
    let stop = stop_of(replica);
    stop.0.send_modify(|(stopping, _)| *stopping = true);
    let mut stops = stop.0.subscribe();
    tokio::time::timeout(within, stops.wait_for(|(_, working)| *working == 0))
        .await
        .is_ok()
}

/// Lets go of every claim in `row_claims` that `replica` holds, once its claimed work has stopped ([`stop`]), so other
/// replicas take the rows at once rather than when it's gone.
pub async fn release_replica(db: &PgPool, replica: Uuid) {
    let released = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        sqlx::query("delete from row_claims where claimed_by = $1")
            .bind(replica)
            .execute(db),
    )
    .await;
    match released {
        Ok(Ok(done)) => tracing::info!(
            released = done.rows_affected(),
            "let go of the replica's claims"
        ),
        Ok(Err(e)) => {
            tracing::warn!(error = %e, "letting go of the replica's claims; they lapse with it")
        }
        Err(_) => {
            tracing::warn!("letting go of the replica's claims timed out; they lapse with it")
        }
    }
}

/// Lets go of a claim, once its loop is done with the row; says whether it was still the row's claim.
pub async fn release(db: &PgPool, kind: &str, key: &str, claim: i64) -> sqlx::Result<bool> {
    let deleted = sqlx::query("delete from row_claims where kind = $1 and key = $2 and claim = $3")
        .bind(kind)
        .bind(key)
        .bind(claim)
        .execute(db)
        .await?;
    Ok(deleted.rows_affected() > 0)
}

/// Lets go of the claims of `kind` in `claimed`, as [`take`] gave them, that are still current.
pub async fn release_all(
    db: &PgPool,
    kind: &str,
    claimed: &HashMap<String, i64>,
) -> sqlx::Result<()> {
    let (keys, numbers): (Vec<&str>, Vec<i64>) =
        claimed.iter().map(|(k, n)| (k.as_str(), *n)).unzip();
    sqlx::query(
        "delete from row_claims c using unnest($2::text[], $3::bigint[]) as x(key, claim) \
         where c.kind = $1 and c.key = x.key and c.claim = x.claim",
    )
    .bind(kind)
    .bind(&keys)
    .bind(&numbers)
    .execute(db)
    .await?;
    Ok(())
}

/// Whether `claim` is still the row's claim, as a long-lived worker checks between its steps, to stop once another
/// replica took the row over.
pub async fn still_held(db: &PgPool, kind: &str, key: &str, claim: i64) -> sqlx::Result<bool> {
    let held: Option<i64> = sqlx::query_scalar(
        "select claim from row_claims where kind = $1 and key = $2 and claim = $3",
    )
    .bind(kind)
    .bind(key)
    .bind(claim)
    .fetch_optional(db)
    .await?;
    Ok(held.is_some())
}

/// Whether `claim` is still the row's claim, holding it so in `conn`'s transaction: an outcome written in the same
/// transaction is written only under the current claim, and no newer claim is taken before it commits.
pub async fn holds(
    conn: &mut PgConnection,
    kind: &str,
    key: &str,
    claim: i64,
) -> sqlx::Result<bool> {
    let held: Option<i64> = sqlx::query_scalar(
        "select claim from row_claims where kind = $1 and key = $2 and claim = $3 for update",
    )
    .bind(kind)
    .bind(key)
    .bind(claim)
    .fetch_optional(conn)
    .await?;
    Ok(held.is_some())
}

/// Deletes the claims of replicas that are dead or gone, whose rows no loop listed again to take them over, once they
/// are older than [`FORGET_AFTER`]; says how many. Not sooner: a worker that paused past its claim may still hold the
/// row's lock and record its outcome under it, and a claim deleted from under it would fail that, to be done again.
pub async fn forget_lapsed(db: &PgPool) -> sqlx::Result<u64> {
    let deleted = sqlx::query(AssertSqlSafe(format!(
        "delete from row_claims where claimed_at < now() - make_interval(secs => $2) and {}",
        lapsed("claimed_by", "$1")
    )))
    .bind(DEAD_AFTER.as_secs_f64())
    .bind(FORGET_AFTER.as_secs_f64())
    .execute(db)
    .await?;
    Ok(deleted.rows_affected())
}

/// Acts, one at a time, on each row `list` gives that this replica claims under `kind` (ADR 38, class 2), and lets each
/// claim go once it's done: another replica running the same loop acts on the others. `key` names a row as its claim
/// does. For each row listed, in turn:
///
/// 1. its advisory lock is taken, on a connection of its own, or the row is left: another worker, perhaps one that
///    paused past its claim, is acting on it. A pause can't lose this lock; it goes only with its connection.
/// 2. under the lock, the row is claimed, or left to the live replica that holds it. A worker that holds the lock
///    therefore never has its claim replaced by one that couldn't take it.
/// 3. under both, the row alone is listed again (`list` gets its key; given none, it lists every row), and it's acted
///    on only if it's still listed, as it is now: one another worker finished meanwhile isn't acted on again, nor
///    from what it was before.
///
/// `act` gets the claim's number, for an outcome it records under it ([`holds`]). A claim left by an error letting it
/// go lapses with the replica, or is taken again by its next pass.
pub async fn each_claimed<T, L, LFut, K, F, Fut>(
    db: &PgPool,
    replica: Uuid,
    kind: &str,
    list: L,
    key: K,
    mut act: F,
) where
    L: Fn(Option<String>) -> LFut,
    LFut: std::future::Future<Output = anyhow::Result<Vec<T>>>,
    K: Fn(&T) -> String,
    F: FnMut(T, i64) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let listed = match list(None).await {
        Ok(rows) => rows,
        Err(e) => {
            tracing::warn!(kind, error = %e, "listing rows to act on");
            return;
        }
    };
    let mut seen = std::collections::HashSet::new();
    let keys: Vec<String> = listed
        .iter()
        .map(&key)
        .filter(|k| seen.insert(k.clone()))
        .collect();
    for wanted in keys {
        let Some(_working) = working(replica) else {
            return;
        };
        let lock = match Lock::take(db, kind, &wanted).await {
            Ok(Some(lock)) => lock,
            Ok(None) => continue,
            Err(e) => {
                tracing::warn!(kind, key = wanted, error = %e, "taking a row's lock");
                continue;
            }
        };
        let claim = match take(db, kind, std::slice::from_ref(&wanted), replica).await {
            Ok(claimed) => claimed.get(&wanted).copied(),
            Err(e) => {
                tracing::warn!(kind, key = wanted, error = %e, "claiming a row to act on");
                None
            }
        };
        if let Some(claim) = claim {
            match list(Some(wanted.clone())).await {
                Ok(rows) => {
                    if let Some(row) = rows.into_iter().find(|row| key(row) == wanted) {
                        act(row, claim).await;
                    }
                }
                Err(e) => tracing::warn!(kind, error = %e, "listing a claimed row to act on"),
            }
            let_go(db, kind, &wanted, claim).await;
        }
        lock.release().await;
    }
}

/// The watches this replica runs, each under a claim in `row_claims` that it holds for its life (ADR 38, class 2): every
/// replica resumes every watch now and then, and starts only those it newly claims, so a watch runs once in all, and a
/// dead replica's watches are taken over once its claims lapse. One running here isn't started again: [`take`] would
/// take its claim anew, and it would run twice.
#[derive(Default)]
pub struct Watches(std::sync::Mutex<std::collections::HashSet<(&'static str, Uuid)>>);

impl Watches {
    /// Starts `watch` on row `id` under `kind`, unless it runs here already or another live replica holds its claim.
    /// It gets the claim's number, to check ([`still_held`]) and to record and tell under, and the claim is let go once
    /// it ends. Gives back its task if it started.
    pub async fn start<F, Fut>(
        self: &std::sync::Arc<Self>,
        db: &PgPool,
        replica: Uuid,
        kind: &'static str,
        id: Uuid,
        watch: F,
    ) -> Option<tokio::task::JoinHandle<()>>
    where
        F: FnOnce(i64) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let working = working(replica)?;
        if !self.0.lock().unwrap().insert((kind, id)) {
            return None;
        }
        let running = Running(self.clone(), (kind, id));
        let key = id.to_string();
        let claim = match take(db, kind, std::slice::from_ref(&key), replica).await {
            Ok(taken) => taken.get(&key).copied()?,
            Err(e) => {
                tracing::warn!(kind, key, error = %e, "claiming a watch");
                return None;
            }
        };
        let db = db.clone();
        Some(tokio::spawn(async move {
            let _running = running;
            let steps = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let watching = STEPS.scope(steps.clone(), watch(claim));
            tokio::pin!(watching);
            let ended = tokio::select! {
                () = &mut watching => true,
                () = stopped(replica) => false,
            };
            // Stopping, it lets a step under way ([`step`]) finish first, under its lock and claim: one cut off halfway
            // could leave a call to GitHub in flight as the next replica takes the watch over. It holds the replica's
            // stop as long as it takes; past the stop's wait, the claim isn't let go, and lapses with the replica.
            if !ended {
                while steps.load(std::sync::atomic::Ordering::SeqCst) > 0 {
                    tokio::select! {
                        () = &mut watching => break,
                        () = tokio::time::sleep(std::time::Duration::from_millis(20)) => {}
                    }
                }
            }
            let_go(&db, kind, &key, claim).await;
            drop(working);
        }))
    }

    /// Whether the watch of row `id` under `kind` runs here.
    pub fn running(&self, kind: &'static str, id: Uuid) -> bool {
        self.0.lock().unwrap().contains(&(kind, id))
    }
}

tokio::task_local! {
    /// The steps under way of the watch this task runs ([`Watches::start`]).
    static STEPS: std::sync::Arc<std::sync::atomic::AtomicUsize>;
}

/// A step of a watch ([`Watches::start`]) acting on its row, until it's dropped: a replica that stops lets it finish
/// before the watch goes. Outside a watch it marks nothing.
pub struct Step(Option<std::sync::Arc<std::sync::atomic::AtomicUsize>>);

/// Starts a step of the watch this task runs ([`Step`]).
pub fn step() -> Step {
    Step(
        STEPS
            .try_with(|steps| {
                steps.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                steps.clone()
            })
            .ok(),
    )
}

impl Drop for Step {
    fn drop(&mut self) {
        if let Some(steps) = &self.0 {
            steps.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        }
    }
}

/// A watch running here, until it's dropped: it ended, or was cancelled.
struct Running(std::sync::Arc<Watches>, (&'static str, Uuid));

impl Drop for Running {
    fn drop(&mut self) {
        self.0.0.lock().unwrap().remove(&self.1);
    }
}

/// The id a row's key names, for a `list` given one (see [`each_claimed`]).
pub fn id(key: Option<String>) -> anyhow::Result<Option<Uuid>> {
    Ok(key.map(|key| key.parse()).transpose()?)
}

async fn let_go(db: &PgPool, kind: &str, key: &str, claim: i64) {
    if let Err(e) = release(db, kind, key, claim).await {
        tracing::warn!(kind, key, error = %e, "letting go of a claim on a row");
    }
}

/// A row's advisory lock, held on a connection of its own for as long as its worker acts on it (ADR 38: "a lock that
/// a pause can't lose"). A claim lapses with its replica's heartbeat while a paused worker may still act; the lock goes
/// only with its connection, so the worker of a newer claim can't act beside one that paused, or one still finishing
/// while its replica stops.
struct Lock(Option<PoolConnection<Postgres>>);

/// The lock of row `$1`.
const LOCK: &str = "hashtextextended('sloppod.row:' || $1, 0)";

impl Lock {
    async fn take(db: &PgPool, kind: &str, key: &str) -> sqlx::Result<Option<Self>> {
        let mut conn = db.acquire().await?;
        let locked: bool = sqlx::query_scalar(AssertSqlSafe(format!(
            "select pg_try_advisory_lock({LOCK})"
        )))
        .bind(format!("{kind}:{key}"))
        .fetch_one(&mut *conn)
        .await?;
        Ok(locked.then_some(Self(Some(conn))))
    }

    async fn release(mut self) {
        let Some(mut conn) = self.0.take() else {
            return;
        };
        let unlocked = sqlx::query("select pg_advisory_unlock_all()")
            .execute(&mut *conn)
            .await;
        if unlocked.is_err() {
            // The lock goes with the connection, rather than back to the pool with it.
            drop(conn.detach());
        }
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        // Dropped without being released (its worker was cancelled): closed, so the lock goes with it.
        if let Some(conn) = self.0.take() {
            drop(conn.detach());
        }
    }
}

#[cfg(any(test, feature = "test-util"))]
pub mod test_util {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use sqlx::PgPool;
    use uuid::Uuid;

    /// Runs one pass of a loop on two replicas at once, over what `list` gives under `kind` as the loop does, acting
    /// slowly enough that the passes overlap; says how many times each row was acted on, by its key. Acting on a row
    /// finishes it, as the loop's own acting does: it isn't listed again.
    pub async fn two_runners<T, L, LFut, K>(
        db: &PgPool,
        kind: &str,
        list: L,
        key: K,
    ) -> HashMap<String, usize>
    where
        L: Fn(Option<String>) -> LFut,
        LFut: std::future::Future<Output = anyhow::Result<Vec<T>>>,
        K: Fn(&T) -> String + Copy,
    {
        let acted = Mutex::new(HashMap::<String, usize>::new());
        let pass = |replica: Uuid| {
            let (acted, list) = (&acted, &list);
            let unfinished = move |only: Option<String>| async move {
                let rows = list(only).await?;
                let acted = acted.lock().unwrap();
                Ok(rows
                    .into_iter()
                    .filter(|row| !acted.contains_key(&key(row)))
                    .collect())
            };
            async move {
                crate::replicas::register(db, replica, None).await.unwrap();
                super::each_claimed(db, replica, kind, unfinished, key, |row, _| async move {
                    *acted.lock().unwrap().entry(key(&row)).or_default() += 1;
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                })
                .await;
            }
        };
        tokio::join!(pass(Uuid::now_v7()), pass(Uuid::now_v7()));
        acted.into_inner().unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use crate::replicas;

    async fn replica(db: &PgPool) -> Uuid {
        let id = Uuid::now_v7();
        replicas::register(db, id, None).await.unwrap();
        id
    }

    async fn lapse(db: &PgPool, replica: Uuid) {
        sqlx::query(
            "update runtime_replicas set heartbeat_at = now() - interval '1 minute' where id = $1",
        )
        .bind(replica)
        .execute(db)
        .await
        .unwrap();
    }

    fn keys(keys: &[&str]) -> Vec<String> {
        keys.iter().map(|k| (*k).to_owned()).collect()
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_draining_replica_finishes_its_claimed_work_then_lets_its_claims_go(db: PgPool) {
        let (a, b) = (replica(&db).await, replica(&db).await);
        assert_eq!(take(&db, "k", &keys(&["one"]), a).await.unwrap().len(), 1);
        let watches = std::sync::Arc::new(Watches::default());
        let watch = watches
            .start(&db, a, "w", Uuid::now_v7(), |_| {
                std::future::pending::<()>()
            })
            .await
            .expect("started");
        let worker = working(a).expect("not stopping yet");

        let stopping = tokio::spawn(stop(a, std::time::Duration::from_secs(10)));
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while !super::stopping(a) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        // It claims and starts nothing more, and its watch stops, but the work going on finishes first.
        assert!(working(a).is_none());
        assert!(take(&db, "k", &keys(&["two"]), a).await.unwrap().is_empty());
        tokio::time::timeout(std::time::Duration::from_secs(5), watch)
            .await
            .unwrap()
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(!stopping.is_finished(), "it waits for the work going on");
        assert!(take(&db, "k", &keys(&["one"]), b).await.unwrap().is_empty());
        drop(worker);
        assert!(stopping.await.unwrap());
        // Stopping lets nothing go by itself: that's for the caller, once everything it waits for has stopped.
        assert!(take(&db, "k", &keys(&["one"]), b).await.unwrap().is_empty());
        release_replica(&db, a).await;
        // Its claims go at once, though it's still alive.
        assert_eq!(take(&db, "k", &keys(&["one"]), b).await.unwrap().len(), 1);
        // Another replica in the process isn't stopped.
        assert!(working(b).is_some());
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_stopping_replicas_watch_finishes_the_step_it_is_in(db: PgPool) {
        let (a, b) = (replica(&db).await, replica(&db).await);
        let id = Uuid::now_v7();
        let (in_step, mut stepping) = tokio::sync::mpsc::unbounded_channel();
        let (finish, finishing) = tokio::sync::oneshot::channel::<()>();
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let watches = std::sync::Arc::new(Watches::default());
        let watch = watches
            .start(&db, a, "w", id, {
                let done = done.clone();
                move |_| async move {
                    let _step = step();
                    let _ = in_step.send(());
                    let _ = finishing.await;
                    done.store(true, std::sync::atomic::Ordering::SeqCst);
                    drop(_step);
                    std::future::pending::<()>().await
                }
            })
            .await
            .expect("started");
        stepping.recv().await.unwrap();

        let stopping = tokio::spawn(stop(a, std::time::Duration::from_secs(10)));
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        // Mid-step, the watch goes on, and keeps its claim.
        assert!(!watch.is_finished(), "the step under way finishes first");
        assert!(!stopping.is_finished());
        let key = id.to_string();
        assert!(
            take(&db, "w", std::slice::from_ref(&key), b)
                .await
                .unwrap()
                .is_empty()
        );
        // Once the step is done, the watch goes at its next wait, and lets its claim go.
        finish.send(()).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), watch)
            .await
            .unwrap()
            .unwrap();
        assert!(done.load(std::sync::atomic::Ordering::SeqCst));
        assert!(stopping.await.unwrap());
        assert_eq!(
            take(&db, "w", std::slice::from_ref(&key), b)
                .await
                .unwrap()
                .len(),
            1
        );
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_row_is_held_by_one_live_replica_at_a_time(db: PgPool) {
        let (a, b) = (replica(&db).await, replica(&db).await);
        let got = take(&db, "k", &keys(&["one", "two"]), a).await.unwrap();
        assert_eq!(got.len(), 2);
        let other = take(&db, "k", &keys(&["one", "two", "three"]), b)
            .await
            .unwrap();
        assert_eq!(
            other.keys().collect::<Vec<_>>(),
            ["three"],
            "not those a live replica holds"
        );
        assert_eq!(
            take(&db, "other", &keys(&["one"]), b).await.unwrap().len(),
            1,
            "each loop claims a row of its own"
        );

        // Released, it's free; a stale number lets nothing go.
        assert!(!release(&db, "k", "one", got["one"] + 100).await.unwrap());
        assert!(release(&db, "k", "one", got["one"]).await.unwrap());
        assert!(!release(&db, "k", "one", got["one"]).await.unwrap());
        let one = take(&db, "k", &keys(&["one"]), b).await.unwrap();
        assert!(one["one"] > got["one"], "numbered anew, never as before");

        // A dead replica's claim is taken over, and its worker's number no longer holds the row.
        lapse(&db, a).await;
        let two = take(&db, "k", &keys(&["two"]), b).await.unwrap();
        assert!(two["two"] > got["two"]);
        let mut tx = db.begin().await.unwrap();
        assert!(!holds(&mut tx, "k", "two", got["two"]).await.unwrap());
        assert!(holds(&mut tx, "k", "two", two["two"]).await.unwrap());
        tx.commit().await.unwrap();

        // A replica takes its own claim again, after a pass that couldn't let it go.
        let again = take(&db, "k", &keys(&["two"]), b).await.unwrap();
        assert!(again["two"] > two["two"]);
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn two_replicas_taking_at_once_split_the_rows(db: PgPool) {
        let (a, b) = (replica(&db).await, replica(&db).await);
        let all: Vec<String> = (0..50).map(|i| i.to_string()).collect();
        let (x, y) = tokio::join!(take(&db, "k", &all, a), take(&db, "k", &all, b));
        let (x, y) = (x.unwrap(), y.unwrap());
        assert_eq!(x.len() + y.len(), all.len());
        assert!(x.keys().all(|k| !y.contains_key(k)));
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_dead_replicas_claims_are_forgotten(db: PgPool) {
        let (a, b) = (replica(&db).await, replica(&db).await);
        take(&db, "k", &keys(&["one"]), a).await.unwrap();
        take(&db, "k", &keys(&["two"]), b).await.unwrap();
        assert_eq!(forget_lapsed(&db).await.unwrap(), 0);
        replicas::deregister(&db, a).await.unwrap();
        assert_eq!(
            forget_lapsed(&db).await.unwrap(),
            0,
            "not while its worker may still be finishing"
        );
        sqlx::query("update row_claims set claimed_at = now() - interval '2 days'")
            .execute(&db)
            .await
            .unwrap();
        assert_eq!(
            forget_lapsed(&db).await.unwrap(),
            1,
            "only the dead replica's"
        );
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn two_replicas_act_on_each_row_once(db: PgPool) {
        let rows: Vec<String> = (0..20).map(|i| i.to_string()).collect();
        let list = |_| async { Ok(rows.clone()) };
        let acted = test_util::two_runners(&db, "k", list, |row: &String| row.clone()).await;
        assert_eq!(acted.len(), rows.len());
        assert!(acted.values().all(|n| *n == 1), "{acted:?}");
        let left: i64 = sqlx::query_scalar("select count(*) from row_claims")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(left, 0, "every claim let go");
    }

    /// A row another replica finished after this one listed it, and before it claimed it, isn't acted on again.
    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_row_finished_before_it_was_claimed_is_left(db: PgPool) {
        let replica = Uuid::now_v7();
        replicas::register(&db, replica, None).await.unwrap();
        let listed = AtomicUsize::new(0);
        // Listed first with the row, then, once claimed, without it: the other replica finished it in between.
        let list = |_| async {
            Ok(match listed.fetch_add(1, Ordering::Relaxed) {
                0 => vec!["done", "open"],
                _ => vec!["open"],
            })
        };
        let acted = Mutex::new(Vec::new());
        each_claimed(
            &db,
            replica,
            "k",
            list,
            |row: &&str| (*row).to_owned(),
            |row, _| {
                acted.lock().unwrap().push(row);
                async {}
            },
        )
        .await;
        assert_eq!(*acted.lock().unwrap(), ["open"]);
        let left: i64 = sqlx::query_scalar("select count(*) from row_claims")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(left, 0, "the claim on the row no longer listed let go too");
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_key_given_twice_is_claimed_once(db: PgPool) {
        let a = replica(&db).await;
        let got = take(&db, "k", &keys(&["one", "two", "one"]), a)
            .await
            .unwrap();
        assert_eq!(got.len(), 2);
    }

    /// A worker that paused past its claim keeps its row's lock, so the replica that claims the row since leaves it
    /// until the worker is done, rather than acting beside it.
    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_row_a_paused_worker_still_acts_on_is_left(db: PgPool) {
        let (paused, other) = (replica(&db).await, replica(&db).await);
        let one = |_| async { Ok(vec!["one"]) };
        let key = |row: &&str| (*row).to_owned();
        let held = Lock::take(&db, "k", "one").await.unwrap().unwrap();
        take(&db, "k", &keys(&["one"]), paused).await.unwrap();
        lapse(&db, paused).await;

        let acted = AtomicUsize::new(0);
        let count = |_, _| {
            acted.fetch_add(1, Ordering::Relaxed);
            async {}
        };
        each_claimed(&db, other, "k", one, key, count).await;
        assert_eq!(
            acted.load(Ordering::Relaxed),
            0,
            "left while its lock is held"
        );

        held.release().await;
        each_claimed(&db, other, "k", one, key, count).await;
        assert_eq!(acted.load(Ordering::Relaxed), 1, "acted on once it's free");
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn an_expiring_claim_holds_others_back_only_for_a_while(db: PgPool) {
        let (a, b) = (replica(&db).await, replica(&db).await);
        let expire = std::time::Duration::from_secs(600);
        assert_eq!(
            take_expiring(&db, "k", &keys(&["one"]), a, expire)
                .await
                .unwrap()
                .len(),
            1
        );
        assert!(
            take_expiring(&db, "k", &keys(&["one"]), b, expire)
                .await
                .unwrap()
                .is_empty()
        );
        sqlx::query("update row_claims set claimed_at = now() - interval '11 minutes'")
            .execute(&db)
            .await
            .unwrap();
        assert!(
            take(&db, "k", &keys(&["one"]), b).await.unwrap().is_empty(),
            "a claim that doesn't expire is still held"
        );
        assert_eq!(
            take_expiring(&db, "k", &keys(&["one"]), b, expire)
                .await
                .unwrap()
                .len(),
            1,
            "taken over from a live replica once it's old"
        );
    }

    /// Two replicas resuming the same watches start one of each between them, and resuming again starts none; once a
    /// replica dies, the other takes its watches over, and the dead one's see that their claims are gone.
    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_watch_runs_once_and_a_dead_replicas_are_taken_over(db: PgPool) {
        use std::sync::Arc;
        let (a, b) = (replica(&db).await, replica(&db).await);
        let (on_a, on_b) = (Arc::new(Watches::default()), Arc::new(Watches::default()));
        let rows: Vec<Uuid> = (0..10).map(|_| Uuid::now_v7()).collect();
        let (stop, _) = tokio::sync::broadcast::channel::<()>(1);
        // A watch that runs until told to stop, then says whether it still held its claim.
        let started = Arc::new(Mutex::new(Vec::<(Uuid, Uuid)>::new()));
        let resume = |watches: Arc<Watches>, by: Uuid| {
            let (db, rows, started, stop) =
                (db.clone(), rows.clone(), started.clone(), stop.clone());
            async move {
                let mut tasks = Vec::new();
                for id in rows {
                    let (db2, started, mut stop) = (db.clone(), started.clone(), stop.subscribe());
                    let watch = move |claim| async move {
                        started.lock().unwrap().push((id, by));
                        let _ = stop.recv().await;
                        let held = still_held(&db2, "w", &id.to_string(), claim).await.unwrap();
                        assert_eq!(
                            held,
                            by != a,
                            "{id}: only the dead replica's claims are gone"
                        );
                    };
                    tasks.extend(watches.start(&db, by, "w", id, watch).await);
                }
                tasks
            }
        };
        let (x, y) = tokio::join!(resume(on_a.clone(), a), resume(on_b.clone(), b));
        assert_eq!(x.len() + y.len(), rows.len(), "one watch per row");
        let (x2, y2) = tokio::join!(resume(on_a.clone(), a), resume(on_b.clone(), b));
        assert!(x2.is_empty() && y2.is_empty(), "none started twice");
        let on_a_rows: Vec<Uuid> = rows
            .iter()
            .copied()
            .filter(|id| on_a.running("w", *id))
            .collect();
        assert_eq!(on_a_rows.len(), x.len());

        lapse(&db, a).await;
        let taken = resume(on_b.clone(), b).await;
        assert_eq!(
            taken.len(),
            x.len(),
            "the dead replica's watches taken over"
        );
        assert!(on_a_rows.iter().all(|id| on_b.running("w", *id)));

        stop.send(()).unwrap();
        for task in x.into_iter().chain(y).chain(taken) {
            task.await.unwrap();
        }
        assert_eq!(started.lock().unwrap().len(), rows.len() + on_a_rows.len());
        assert!(
            rows.iter()
                .all(|id| !on_a.running("w", *id) && !on_b.running("w", *id))
        );
        let left: i64 = sqlx::query_scalar("select count(*) from row_claims")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(
            left, 0,
            "every claim let go, the dead replica's by the one that took them over"
        );
    }
}
