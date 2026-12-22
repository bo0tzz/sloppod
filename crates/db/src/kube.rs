//! The `kube` capability's records (ADR 11, 2026-12-10): the RBAC bindings made for sessions' grants, and the sessions
//! whose access is being taken away.

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

/// One of a session's `kube` grants that hasn't run out, with its row's id.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct KubeGrant {
    pub id: Uuid,
    pub params: Value,
    pub expires_at: Option<DateTime<Utc>>,
}

/// A binding recorded for a session's grant.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct KubeBinding {
    pub grant_id: Uuid,
    /// `RoleBinding` or `ClusterRoleBinding`.
    pub kind: String,
    /// Empty for a ClusterRoleBinding.
    pub namespace: String,
    pub name: String,
    pub params_hash: String,
}

/// What the authorizer reads of a session for each of its API requests, in one go: its live grants, its recorded
/// bindings, and whether a teardown is under way.
pub struct KubeState {
    pub grants: Vec<KubeGrant>,
    pub bindings: Vec<KubeBinding>,
    pub teardown: bool,
    /// Which of the session's ServiceAccounts it has now, as the time its oldest binding was recorded: a new one is
    /// made only once every binding has gone, so each replica's cached tokens can tell an account deleted and made
    /// again.
    pub identity: Option<DateTime<Utc>>,
}

/// The session's `kube` grants that haven't run out, by `now` (the time of the request, so an expiry needs no event).
pub async fn live_grants(db: &PgPool, session: Uuid) -> sqlx::Result<Vec<KubeGrant>> {
    sqlx::query_as(
        "select id, params, expires_at from session_grants where session_id = $1 and capability in ('kube', 'namespace') \
         and (expires_at is null or expires_at > now()) order by created_at",
    )
    .bind(session)
    .fetch_all(db)
    .await
}

pub async fn bindings(db: &PgPool, session: Uuid) -> sqlx::Result<Vec<KubeBinding>> {
    sqlx::query_as(
        "select grant_id, kind, namespace, name, params_hash from kube_bindings where session_id = $1 \
         order by kind, namespace, name",
    )
    .bind(session)
    .fetch_all(db)
    .await
}

pub async fn state(db: &PgPool, session: Uuid) -> sqlx::Result<KubeState> {
    let mut tx = db.begin().await?;
    sqlx::query("set transaction isolation level repeatable read read only")
        .execute(&mut *tx)
        .await?;
    let grants = sqlx::query_as(
        "select id, params, expires_at from session_grants where session_id = $1 and capability in ('kube', 'namespace') \
         order by created_at",
    )
    .bind(session)
    .fetch_all(&mut *tx)
    .await?;
    let bindings = sqlx::query_as(
        "select grant_id, kind, namespace, name, params_hash from kube_bindings where session_id = $1",
    )
    .bind(session)
    .fetch_all(&mut *tx)
    .await?;
    let teardown: bool =
        sqlx::query_scalar("select exists(select 1 from kube_teardowns where session_id = $1)")
            .bind(session)
            .fetch_one(&mut *tx)
            .await?;
    let identity =
        sqlx::query_scalar("select min(created_at) from kube_bindings where session_id = $1")
            .bind(session)
            .fetch_one(&mut *tx)
            .await?;
    tx.commit().await?;
    Ok(KubeState {
        grants,
        bindings,
        teardown,
        identity,
    })
}

/// Records a binding before it's made; one recorded already stays as it was.
pub async fn record_binding(db: &PgPool, session: Uuid, binding: &KubeBinding) -> sqlx::Result<()> {
    sqlx::query(
        "insert into kube_bindings (session_id, grant_id, kind, namespace, name, params_hash) \
         values ($1, $2, $3, $4, $5, $6) on conflict do nothing",
    )
    .bind(session)
    .bind(binding.grant_id)
    .bind(&binding.kind)
    .bind(&binding.namespace)
    .bind(&binding.name)
    .bind(&binding.params_hash)
    .execute(db)
    .await?;
    Ok(())
}

/// Clears a binding's record, once the API server says it isn't there.
pub async fn forget_binding(db: &PgPool, binding: &KubeBinding) -> sqlx::Result<()> {
    sqlx::query("delete from kube_bindings where kind = $1 and namespace = $2 and name = $3")
        .bind(&binding.kind)
        .bind(&binding.namespace)
        .bind(&binding.name)
        .execute(db)
        .await?;
    Ok(())
}

pub async fn start_teardown(db: &PgPool, session: Uuid) -> sqlx::Result<()> {
    sqlx::query("insert into kube_teardowns (session_id) values ($1) on conflict do nothing")
        .bind(session)
        .execute(db)
        .await?;
    Ok(())
}

/// Moves the session on to a kube listener it never had, as its access is cut.
pub async fn next_listener(db: &PgPool, session: Uuid) -> sqlx::Result<i64> {
    sqlx::query_scalar(
        "insert into kube_listeners (session_id, epoch) values ($1, 1) \
         on conflict (session_id) do update set epoch = kube_listeners.epoch + 1 returning epoch",
    )
    .bind(session)
    .fetch_one(db)
    .await
}

/// The session's kube listener now: 0 until its access is first cut.
pub async fn listener(db: &PgPool, session: Uuid) -> sqlx::Result<i64> {
    sqlx::query_scalar(
        "select coalesce((select epoch from kube_listeners where session_id = $1), 0)",
    )
    .bind(session)
    .fetch_one(db)
    .await
}

pub async fn end_teardown(db: &PgPool, session: Uuid) -> sqlx::Result<()> {
    sqlx::query("delete from kube_teardowns where session_id = $1")
        .bind(session)
        .execute(db)
        .await?;
    Ok(())
}

pub async fn in_teardown(db: &PgPool, session: Uuid) -> sqlx::Result<bool> {
    sqlx::query_scalar("select exists(select 1 from kube_teardowns where session_id = $1)")
        .bind(session)
        .fetch_one(db)
        .await
}

/// The sessions with anything of `kube` to reconcile: a live grant, a recorded binding or a teardown under way.
pub async fn sessions(db: &PgPool) -> sqlx::Result<Vec<Uuid>> {
    sqlx::query_scalar(
        "select g.session_id from session_grants g join sessions s on s.id = g.session_id \
         where g.capability in ('kube', 'namespace') and s.deleted_at is null union select session_id from kube_bindings union select session_id from kube_teardowns",
    )
    .fetch_all(db)
    .await
}

/// The live sessions holding a grant of `level`, whose bindings follow when its rules change.
pub async fn sessions_with_level(db: &PgPool, level: &str) -> sqlx::Result<Vec<Uuid>> {
    sqlx::query_scalar(
        "select distinct session_id from session_grants where capability in ('kube', 'namespace') and params->>'level' = $1",
    )
    .bind(level)
    .fetch_all(db)
    .await
}

/// Whether a session's purge has begun: a deleted session keeps its namespace until then (ADR 13, 2026-12-22).
pub async fn purging(db: &PgPool, session: Uuid) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "select coalesce((select purge_started_at is not null from sessions where id = $1), true)",
    )
    .bind(session)
    .fetch_one(db)
    .await
}

/// The session's live `namespace` grant, with its row's id: what a request to change its quota names.
pub async fn live_namespace_grant(
    db: &PgPool,
    session: Uuid,
) -> sqlx::Result<Option<(Uuid, serde_json::Value)>> {
    sqlx::query_as(
        "select id, params from session_grants where session_id = $1 and capability = 'namespace' \
         and (expires_at is null or expires_at > now()) order by created_at limit 1",
    )
    .bind(session)
    .fetch_optional(db)
    .await
}

/// Grants the session its namespace unless it holds one already; says whether it was granted. One that ran out but
/// wasn't swept yet makes way for it. Two grants at once can't both land: they hold the session's lock.
pub async fn grant_namespace_once(
    db: &PgPool,
    session: Uuid,
    grant: &sloppod_contracts::Grant,
    expires_at: Option<DateTime<Utc>>,
) -> sqlx::Result<bool> {
    let mut tx = db.begin().await?;
    sqlx::query("select pg_advisory_xact_lock(hashtextextended('namespace ' || $1::text, 0))")
        .bind(session)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "delete from session_grants where session_id = $1 and capability = 'namespace' and expires_at <= now()",
    )
    .bind(session)
    .execute(&mut *tx)
    .await?;
    let held: bool = sqlx::query_scalar(
        "select exists(select 1 from session_grants where session_id = $1 and capability = 'namespace')",
    )
    .bind(session)
    .fetch_one(&mut *tx)
    .await?;
    if held {
        return Ok(false);
    }
    let expires_at = expires_at.map(|at| at.to_rfc3339());
    crate::db::insert_grant(&mut *tx, session, grant, expires_at.as_deref()).await?;
    tx.commit().await?;
    Ok(true)
}

/// Replaces the session's live `namespace` grant `held` with `grant`, another quota for the same namespace, expiry and
/// all (ADR 13, 2026-12-22): the same row, so its binding stays. False if that grant is gone, e.g. revoked meanwhile,
/// even if the session was granted a namespace again since, or
/// if its quota is no longer `quota`, the one the change was asked against: a change made meanwhile isn't undone.
pub async fn replace_namespace_grant(
    db: &PgPool,
    session: Uuid,
    held: Uuid,
    quota: &serde_json::Value,
    grant: &sloppod_contracts::Grant,
    expires_at: Option<DateTime<Utc>>,
) -> sqlx::Result<bool> {
    Ok(sqlx::query(
        "update session_grants set params = $3, expires_at = $4 \
         where id = $2 and session_id = $1 and capability = 'namespace' and params->'quota' = $5 \
         and (expires_at is null or expires_at > now())",
    )
    .bind(session)
    .bind(held)
    .bind(&grant.params)
    .bind(expires_at)
    .bind(quota)
    .execute(db)
    .await?
    .rows_affected()
        == 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    async fn session(db: &PgPool) -> Uuid {
        crate::test_util::session(db, "dev").await
    }

    /// Standing approvals of requests for `kube` in any case go with the upgrade: approvals match without regard to
    /// case, so one left would approve the built-in's requests unseen.
    #[sqlx::test(migrations = false)]
    async fn standing_approvals_of_kube_in_any_case_go(db: PgPool) {
        use sqlx::migrate::Migrate;
        const ANY_CASE: i64 = 20261214130346;
        let mut conn = db.acquire().await.unwrap();
        conn.ensure_migrations_table("_sqlx_migrations")
            .await
            .unwrap();
        for migration in crate::MIGRATOR
            .iter()
            .filter(|m| m.version < ANY_CASE && m.migration_type.is_up_migration())
        {
            conn.apply("_sqlx_migrations", migration).await.unwrap();
        }
        drop(conn);
        for target in ["kube", "Kube", "KUBE", "kube-1a2b3c4d", "github"] {
            sqlx::query(
                "insert into standing_approvals (id, owner, kind, target) values ($1, 'dev', 'sloppod.grant.request', $2)",
            )
            .bind(Uuid::now_v7())
            .bind(target)
            .execute(&db)
            .await
            .unwrap();
        }
        crate::MIGRATOR.run(&db).await.unwrap();
        let left: Vec<String> =
            sqlx::query_scalar("select target from standing_approvals order by target")
                .fetch_all(&db)
                .await
                .unwrap();
        assert_eq!(left, ["github", "kube-1a2b3c4d"]);
    }
    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn records_bindings_and_teardowns(db: PgPool) {
        let id = session(&db).await;
        let grant = crate::db::grant(
            &db,
            id,
            &sloppod_contracts::Grant::new("kube", json!({"level": "read", "namespaces": ["app"]})),
            None,
        )
        .await
        .unwrap();
        assert_eq!(live_grants(&db, id).await.unwrap()[0].id, grant);
        let binding = KubeBinding {
            grant_id: grant,
            kind: "RoleBinding".into(),
            namespace: "app".into(),
            name: format!("sloppod-kube-{grant}"),
            params_hash: "h".into(),
        };
        record_binding(&db, id, &binding).await.unwrap();
        record_binding(&db, id, &binding).await.unwrap();
        assert_eq!(bindings(&db, id).await.unwrap(), vec![binding.clone()]);
        assert_eq!(sessions(&db).await.unwrap(), vec![id]);
        assert_eq!(sessions_with_level(&db, "read").await.unwrap(), vec![id]);
        start_teardown(&db, id).await.unwrap();
        let now = state(&db, id).await.unwrap();
        assert!(now.teardown && now.bindings.len() == 1 && now.grants.len() == 1);
        end_teardown(&db, id).await.unwrap();
        forget_binding(&db, &binding).await.unwrap();
        assert!(!in_teardown(&db, id).await.unwrap());
        assert!(bindings(&db, id).await.unwrap().is_empty());
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn a_namespace_grant_counts_as_kube_access_and_its_quota_changes_in_place(db: PgPool) {
        let id = session(&db).await;
        let first = sloppod_contracts::Grant::new(
            "namespace",
            json!({"namespace": "sloppod-s-x", "quota": {"pods": "4"}, "own": true}),
        );
        assert!(grant_namespace_once(&db, id, &first, None).await.unwrap());
        // A second is refused: the session holds one.
        assert!(!grant_namespace_once(&db, id, &first, None).await.unwrap());
        let grant = live_namespace_grant(&db, id).await.unwrap().unwrap().0;
        assert_eq!(live_grants(&db, id).await.unwrap()[0].id, grant);
        assert_eq!(sessions(&db).await.unwrap(), vec![id]);
        let more = sloppod_contracts::Grant::new(
            "namespace",
            json!({"namespace": "sloppod-s-x", "quota": {"pods": "8"}, "own": true}),
        );
        assert!(
            replace_namespace_grant(&db, id, grant, &first.params["quota"], &more, None)
                .await
                .unwrap()
        );
        let live = live_grants(&db, id).await.unwrap();
        assert_eq!(live.len(), 1);
        assert_eq!(
            (live[0].id, &live[0].params["quota"]["pods"]),
            (grant, &json!("8"))
        );
        // Asked against the quota it had before, a change is refused: it would undo the one made since.
        assert!(
            !replace_namespace_grant(&db, id, grant, &first.params["quota"], &first, None)
                .await
                .unwrap()
        );
        // Another session holds none to change.
        let other = session(&db).await;
        assert!(
            !replace_namespace_grant(&db, other, grant, &first.params["quota"], &more, None)
                .await
                .unwrap()
        );
        assert!(!purging(&db, id).await.unwrap());
        sqlx::query(
            "update sessions set deleted_at = now(), purge_started_at = now() where id = $1",
        )
        .bind(id)
        .execute(&db)
        .await
        .unwrap();
        assert!(purging(&db, id).await.unwrap());
        assert!(purging(&db, Uuid::now_v7()).await.unwrap());
    }
}
