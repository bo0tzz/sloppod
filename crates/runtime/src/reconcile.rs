//! The runtime reconciles continuously (#71): every few minutes, what the cluster holds for each session is set right
//! against what the database says of it, as startup does after a restart. An active session whose pod or egress went
//! missing gets it back; a parked or stopped one whose pod runs again has it suspended and fenced in, and egress it
//! was released of removed. Each is decided again and done under the session's transition lock, so it can't land
//! beside a park or a wake. Objects of sessions the database doesn't know are left alone: the hourly sweep reports
//! them (`storage::sweep_leftovers`), as an empty or restored database would make every session look unknown.

use std::collections::BTreeSet;
use std::time::Duration;

use async_trait::async_trait;
use sloppod_contracts::{Enforcer, PlacementBackend};
use sloppod_protocol::api::Phase;
use sqlx::PgPool;
use uuid::Uuid;

use crate::session::Hub;
use crate::{AppState, db, lifecycle};

/// How often the runtime reconciles.
pub const EVERY: Duration = Duration::from_secs(5 * 60);

/// What puts an active session's objects back: the runtime's placing, or a test's stand-in.
#[async_trait]
pub trait Restore: Send + Sync {
    /// Places an active session whose pod is gone, as startup does.
    async fn place(&self, session: &db::SessionRow) -> anyhow::Result<()>;
    /// Applies an active session's egress again.
    async fn apply_egress(&self, id: Uuid) -> anyhow::Result<bool>;
}

#[async_trait]
impl Restore for AppState {
    async fn place(&self, session: &db::SessionRow) -> anyhow::Result<()> {
        lifecycle::place(self, session, "reconciled").await
    }

    async fn apply_egress(&self, id: Uuid) -> anyhow::Result<bool> {
        lifecycle::apply_egress(self, id).await
    }
}

/// What reconciling compares and acts on.
pub struct Cluster<'a> {
    pub db: &'a PgPool,
    pub hub: &'a Hub,
    pub placement: &'a dyn PlacementBackend,
    pub enforcer: &'a dyn Enforcer,
}

/// Reconciles the runtime's sessions with the cluster.
pub async fn run(state: &AppState) {
    let cluster = Cluster {
        db: &state.db,
        hub: &state.hub,
        placement: &*state.placement,
        enforcer: &*state.enforcer,
    };
    reconcile(&cluster, state).await;
}

/// Sessions as a backend lists them; `None` when it can't tell, or listing failed.
type Listed = Option<BTreeSet<Uuid>>;

fn ids(listed: Vec<String>) -> BTreeSet<Uuid> {
    listed.iter().filter_map(|s| s.parse().ok()).collect()
}

async fn running(cluster: &Cluster<'_>) -> Listed {
    match cluster.placement.running().await {
        Ok(listed) => listed.map(ids),
        Err(e) => {
            tracing::warn!(error = %e, "listing the sessions whose pods run");
            None
        }
    }
}

async fn in_force(cluster: &Cluster<'_>) -> Listed {
    match cluster.enforcer.in_force().await {
        Ok(listed) => listed.map(ids),
        Err(e) => {
            tracing::warn!(error = %e, "listing the sessions whose egress is in force");
            None
        }
    }
}

/// Sets each session's objects right; see the module's docs.
pub async fn reconcile(cluster: &Cluster<'_>, restore: &dyn Restore) {
    let running = running(cluster).await;
    let in_force = in_force(cluster).await;
    match db::active_sessions(cluster.db).await {
        Ok(sessions) => {
            for session in sessions {
                if let Err(e) = active(cluster, restore, &session, &running, &in_force).await {
                    tracing::warn!(session = %session.id, error = %e, "reconciling an active session");
                }
            }
        }
        Err(e) => tracing::warn!(error = %e, "listing active sessions to reconcile"),
    }
    let held = match cluster.enforcer.sessions().await {
        Ok(listed) => ids(listed),
        Err(e) => {
            tracing::warn!(error = %e, "listing the sessions egress is held for");
            BTreeSet::new()
        }
    };
    let runs = running.unwrap_or_default();
    let ids: Vec<Uuid> = runs.union(&held).copied().collect();
    match db::not_acting(cluster.db, &ids).await {
        Ok(sessions) => {
            for (id, released) in sessions {
                let held = held.contains(&id);
                if let Err(e) = not_acting(cluster, id, released, runs.contains(&id), held).await {
                    tracing::warn!(session = %id, error = %e, "reconciling a parked or stopped session");
                }
            }
        }
        Err(e) => tracing::warn!(error = %e, "listing parked and stopped sessions to reconcile"),
    }
}

/// Whether an active session's pod is one to put back when it's missing. One starting is being placed right now; one
/// whose copied workspace is still being removed is left to its sweep (#478), as at startup.
fn placeable(session: &db::SessionRow) -> bool {
    session.phase() != Phase::Starting
        && session.workspace_copy_stage.as_deref() != Some(lifecycle::COPY_DROPPING)
}

fn lacks(listed: &Listed, id: Uuid) -> bool {
    listed.as_ref().is_some_and(|listed| !listed.contains(&id))
}

/// Puts back an active session's pod, or its egress, if it's missing.
async fn active(
    cluster: &Cluster<'_>,
    restore: &dyn Restore,
    session: &db::SessionRow,
    running: &Listed,
    in_force: &Listed,
) -> anyhow::Result<()> {
    let pod = placeable(session) && lacks(running, session.id);
    if !pod && !lacks(in_force, session.id) {
        return Ok(());
    }
    cluster
        .hub
        .while_so(
            session.id,
            |row| row.not_acting().is_none(),
            |row| async move {
                // Asked again under the lock: a wake or a placement may have put it right since it was listed.
                if placeable(&row) && lacks(&self::running(cluster).await, row.id) {
                    tracing::info!(session = %row.id, "putting back an active session's pod");
                    return restore.place(&row).await;
                }
                if lacks(&self::in_force(cluster).await, row.id) {
                    tracing::info!(session = %row.id, "putting back an active session's egress");
                    restore.apply_egress(row.id).await?;
                }
                Ok(())
            },
        )
        .await?;
    Ok(())
}

/// Suspends a parked or stopped session's pod that runs again, and fences it in; removes egress it was released of
/// once its pod is gone. Release (`storage::release_unused`) takes it from a fence on, as after any park.
async fn not_acting(
    cluster: &Cluster<'_>,
    id: Uuid,
    released: bool,
    runs: bool,
    held: bool,
) -> anyhow::Result<()> {
    if !runs && !(released && held) {
        return Ok(());
    }
    cluster
        .hub
        .while_so(
            id,
            |row| matches!(row.phase(), Phase::Parked | Phase::Stopped),
            |_| async move {
                let session = id.to_string();
                if runs {
                    // Fenced first, so a pod that won't suspend is still denied egress, and release takes it from here.
                    cluster.hub.release_egress(id, cluster.enforcer).await?;
                    db::set_released(cluster.db, id, false).await?;
                    tracing::info!(%session, "suspending the pod of a session that's parked or stopped");
                    return cluster
                        .placement
                        .suspend(&session)
                        .await
                        .map_err(|e| anyhow::anyhow!(e.to_string()));
                }
                // Released, yet its egress is held.
                let gone = cluster
                    .placement
                    .pod_gone(&session)
                    .await
                    .map_err(|e| anyhow::anyhow!(e.to_string()))?;
                if gone {
                    tracing::info!(%session, "removing the egress a session was released of");
                    cluster.hub.remove_egress(id, cluster.enforcer).await
                } else {
                    cluster.hub.release_egress(id, cluster.enforcer).await?;
                    db::set_released(cluster.db, id, false).await?;
                    Ok(())
                }
            },
        )
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};

    use sloppod_contracts::{EgressSpec, Manifest, PlacementSpec, Result};
    use sloppod_protocol::api;

    use super::*;

    /// A placement backend that runs the pods of the sessions in `running`, whose pods are gone once suspended but for
    /// those in `terminating`.
    #[derive(Default)]
    struct Placement {
        running: Mutex<BTreeSet<String>>,
        suspended: Mutex<Vec<String>>,
        terminating: Mutex<BTreeSet<String>>,
        /// Whether suspending fails, as when the cluster refuses the patch.
        refuses: std::sync::atomic::AtomicBool,
    }

    #[async_trait]
    impl PlacementBackend for Placement {
        fn manifest(&self) -> Manifest {
            Manifest::builtin("fake")
        }

        async fn ensure(&self, spec: &PlacementSpec) -> Result<()> {
            self.running.lock().unwrap().insert(spec.session_id.clone());
            Ok(())
        }

        async fn suspend(&self, session_id: &str) -> Result<()> {
            if self.refuses.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(sloppod_contracts::Error::new("the cluster refused"));
            }
            self.running.lock().unwrap().remove(session_id);
            self.suspended.lock().unwrap().push(session_id.to_owned());
            Ok(())
        }

        async fn replace_pod(&self, _session_id: &str) -> Result<()> {
            unreachable!("nothing replaces a pod here")
        }

        async fn delete(&self, _session_id: &str) -> Result<()> {
            unreachable!("reconciling deletes nothing")
        }

        async fn pod_gone(&self, session_id: &str) -> Result<bool> {
            Ok(!self.running.lock().unwrap().contains(session_id)
                && !self.terminating.lock().unwrap().contains(session_id))
        }

        async fn sessions(&self) -> Result<Vec<String>> {
            Ok(self.running.lock().unwrap().iter().cloned().collect())
        }

        async fn running(&self) -> Result<Option<Vec<String>>> {
            Ok(Some(self.sessions().await?))
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Egress {
        Applied,
        Fenced,
    }

    /// An enforcer that keeps each session's egress as applied or fenced.
    #[derive(Default)]
    struct Enforcing {
        egress: Mutex<BTreeMap<String, Egress>>,
    }

    impl Enforcing {
        fn of(&self, id: Uuid) -> Option<Egress> {
            self.egress.lock().unwrap().get(&id.to_string()).copied()
        }

        fn set(&self, id: Uuid, egress: Egress) {
            self.egress.lock().unwrap().insert(id.to_string(), egress);
        }
    }

    #[async_trait]
    impl Enforcer for Enforcing {
        fn manifest(&self) -> Manifest {
            Manifest::builtin("fake")
        }

        async fn apply(&self, egress: &EgressSpec) -> Result<()> {
            self.egress
                .lock()
                .unwrap()
                .insert(egress.session_id.clone(), Egress::Applied);
            Ok(())
        }

        async fn release(
            &self,
            session_id: &str,
            _labels: &BTreeMap<String, String>,
        ) -> Result<()> {
            self.egress
                .lock()
                .unwrap()
                .insert(session_id.to_owned(), Egress::Fenced);
            Ok(())
        }

        async fn remove(&self, session_id: &str) -> Result<()> {
            self.egress.lock().unwrap().remove(session_id);
            Ok(())
        }

        async fn in_force(&self) -> Result<Option<Vec<String>>> {
            let egress = self.egress.lock().unwrap();
            Ok(Some(
                egress
                    .iter()
                    .filter(|(_, e)| **e == Egress::Applied)
                    .map(|(id, _)| id.clone())
                    .collect(),
            ))
        }

        async fn sessions(&self) -> Result<Vec<String>> {
            Ok(self.egress.lock().unwrap().keys().cloned().collect())
        }
    }

    /// The runtime's placing, cut down to what the fakes keep: the pod, and its egress first.
    struct Placing<'a> {
        hub: &'a Hub,
        placement: &'a Placement,
        enforcer: &'a Enforcing,
        placed: Mutex<Vec<Uuid>>,
    }

    #[async_trait]
    impl Restore for Placing<'_> {
        async fn place(&self, session: &db::SessionRow) -> anyhow::Result<()> {
            self.placed.lock().unwrap().push(session.id);
            self.apply_egress(session.id).await?;
            self.placement
                .ensure(&PlacementSpec {
                    session_id: session.id.to_string(),
                    image: String::new(),
                    labels: BTreeMap::new(),
                    env: Vec::new(),
                    cpu: None,
                    memory: None,
                    storage_size: String::new(),
                    storage_class: None,
                    clone_from: None,
                })
                .await
                .map_err(|e| anyhow::anyhow!(e.to_string()))
        }

        async fn apply_egress(&self, id: Uuid) -> anyhow::Result<bool> {
            self.hub
                .apply_egress(id, self.enforcer, |row| async move {
                    Ok(EgressSpec {
                        session_id: row.id.to_string(),
                        pod_labels: BTreeMap::new(),
                        intercepted_hosts: Vec::new(),
                        direct_hosts: Vec::new(),
                        linked_hosts: Vec::new(),
                    })
                })
                .await
        }
    }

    struct World {
        db: PgPool,
        hub: Hub,
        placement: Placement,
        enforcer: Enforcing,
    }

    impl World {
        fn new(db: PgPool) -> Self {
            Self {
                hub: Hub::new(Arc::new(crate::store::PgStore(db.clone()))),
                db,
                placement: Placement::default(),
                enforcer: Enforcing::default(),
            }
        }

        /// A session in `phase`, with its pod running if `runs`.
        async fn session(&self, phase: Phase, runs: bool) -> Uuid {
            let id = Uuid::now_v7();
            db::insert_session(
                &self.db,
                db::NewSessionRow {
                    id,
                    owner: "dev",
                    title: "test",
                    custom_title: false,
                    pending_prompt: "",
                    agent: "claude-code",
                    kind: api::SessionKind::Work,
                    review: api::ReviewPolicy::Off,
                    model: None,
                    repo: None,
                    grants: &[],
                },
            )
            .await
            .unwrap();
            self.hub.save_phase(id, phase).await.unwrap();
            if runs {
                self.placement
                    .running
                    .lock()
                    .unwrap()
                    .insert(id.to_string());
            }
            id
        }

        /// Reconciles once, and says which sessions it placed.
        async fn reconcile(&self) -> Vec<Uuid> {
            let placing = Placing {
                hub: &self.hub,
                placement: &self.placement,
                enforcer: &self.enforcer,
                placed: Mutex::default(),
            };
            let cluster = Cluster {
                db: &self.db,
                hub: &self.hub,
                placement: &self.placement,
                enforcer: &self.enforcer,
            };
            reconcile(&cluster, &placing).await;
            placing.placed.into_inner().unwrap()
        }
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn an_active_session_missing_its_policy_has_it_put_back(db: PgPool) {
        let world = World::new(db);
        let id = world.session(Phase::Idle, true).await;
        assert_eq!(world.enforcer.of(id), None);

        // Its pod runs, so only its egress is applied again.
        assert!(world.reconcile().await.is_empty());
        assert_eq!(world.enforcer.of(id), Some(Egress::Applied));

        // A fence left on it, as a park whose suspend failed leaves until its agent is given back, is lifted too.
        world.enforcer.set(id, Egress::Fenced);
        world.reconcile().await;
        assert_eq!(world.enforcer.of(id), Some(Egress::Applied));
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn an_active_session_whose_pod_is_gone_is_placed_again(db: PgPool) {
        let world = World::new(db);
        let id = world.session(Phase::Working, false).await;
        // One that's starting is being placed right now, and is left to it.
        let starting = world.session(Phase::Starting, false).await;

        assert_eq!(world.reconcile().await, [id]);
        assert!(
            world
                .placement
                .running
                .lock()
                .unwrap()
                .contains(&id.to_string())
        );
        assert_eq!(world.enforcer.of(id), Some(Egress::Applied));
        assert!(
            !world
                .placement
                .running
                .lock()
                .unwrap()
                .contains(&starting.to_string())
        );

        // Put right, it's left alone from then on.
        assert!(world.reconcile().await.is_empty());
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_parked_sessions_released_policy_is_removed(db: PgPool) {
        let world = World::new(db);
        let id = world.session(Phase::Parked, false).await;
        // Released, yet something put its policy back.
        db::set_released(&world.db, id, true).await.unwrap();
        world.enforcer.set(id, Egress::Applied);
        // One not released yet keeps its fence until release removes it.
        let fenced = world.session(Phase::Parked, false).await;
        world.enforcer.set(fenced, Egress::Fenced);

        assert!(world.reconcile().await.is_empty());
        assert_eq!(world.enforcer.of(id), None);
        assert_eq!(world.enforcer.of(fenced), Some(Egress::Fenced));
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_parked_sessions_pod_that_runs_again_is_suspended_and_fenced(db: PgPool) {
        let world = World::new(db);
        let id = world.session(Phase::Parked, true).await;
        // Its pod takes a while to end once suspended.
        world
            .placement
            .terminating
            .lock()
            .unwrap()
            .insert(id.to_string());
        db::set_released(&world.db, id, true).await.unwrap();
        world.enforcer.set(id, Egress::Applied);

        world.reconcile().await;
        assert_eq!(*world.placement.suspended.lock().unwrap(), [id.to_string()]);
        // Fenced, and left to release, which removes the fence once the pod is gone.
        assert_eq!(world.enforcer.of(id), Some(Egress::Fenced));
        let unreleased = db::unreleased(&world.db, None).await.unwrap();
        assert!(unreleased.iter().any(|row| row.id == id));
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_pod_that_wont_suspend_is_fenced_all_the_same(db: PgPool) {
        let world = World::new(db);
        let id = world.session(Phase::Parked, true).await;
        db::set_released(&world.db, id, true).await.unwrap();
        world.enforcer.set(id, Egress::Applied);
        world
            .placement
            .refuses
            .store(true, std::sync::atomic::Ordering::SeqCst);

        world.reconcile().await;
        assert!(world.placement.suspended.lock().unwrap().is_empty());
        assert_eq!(world.enforcer.of(id), Some(Egress::Fenced));
        let unreleased = db::unreleased(&world.db, None).await.unwrap();
        assert!(unreleased.iter().any(|row| row.id == id));
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn objects_of_a_session_the_database_doesnt_know_are_left_alone(db: PgPool) {
        let world = World::new(db);
        let unknown = Uuid::now_v7();
        world.enforcer.set(unknown, Egress::Applied);
        world
            .placement
            .running
            .lock()
            .unwrap()
            .insert(unknown.to_string());

        assert!(world.reconcile().await.is_empty());
        assert_eq!(world.enforcer.of(unknown), Some(Egress::Applied));
        assert!(world.placement.suspended.lock().unwrap().is_empty());
        assert!(
            world
                .placement
                .running
                .lock()
                .unwrap()
                .contains(&unknown.to_string())
        );
    }
}
