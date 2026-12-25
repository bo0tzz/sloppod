//! Session presets: an owner's saved ways to start a session. What a preset may hold is checked by
//! `sloppod_lifecycle::presets`; this is their storage.

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, sqlx::FromRow)]
pub struct Preset {
    pub id: Uuid,
    pub owner: String,
    pub name: String,
    pub agent: Option<String>,
    pub model: Option<String>,
    /// A starting set, as `StartingGrant[]`.
    pub grants: Value,
    pub tags: Vec<String>,
    pub template: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

const COLUMNS: &str =
    "id, owner, name, agent, model, grants, tags, template, created_at, updated_at";

/// A name taken by another of the owner's presets, whatever the case.
#[derive(Debug, PartialEq, Eq)]
pub struct NameTaken;

pub async fn list(db: &PgPool, owner: &str) -> sqlx::Result<Vec<Preset>> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select {COLUMNS} from session_presets where owner = $1 order by lower(name), id"
    )))
    .bind(owner)
    .fetch_all(db)
    .await
}

pub async fn get(db: &PgPool, owner: &str, id: Uuid) -> sqlx::Result<Option<Preset>> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "select {COLUMNS} from session_presets where owner = $1 and id = $2"
    )))
    .bind(owner)
    .bind(id)
    .fetch_optional(db)
    .await
}

pub async fn count(db: &PgPool, owner: &str) -> sqlx::Result<i64> {
    sqlx::query_scalar("select count(*) from session_presets where owner = $1")
        .bind(owner)
        .fetch_one(db)
        .await
}

fn is_taken(e: &sqlx::Error) -> bool {
    matches!(e, sqlx::Error::Database(d) if d.constraint() == Some("session_presets_by_name"))
}

/// Why a preset wasn't added.
#[derive(Debug, PartialEq, Eq)]
pub enum NotAdded {
    NameTaken,
    /// The owner has `max` presets already.
    Full,
}

/// Adds a preset unless the owner has one by its name or `max` of them already; the count and the insert hold an
/// owner-scoped lock, so two adds at once can't both take the last place.
pub async fn add(db: &PgPool, preset: &Preset, max: i64) -> sqlx::Result<Result<(), NotAdded>> {
    let mut tx = db.begin().await?;
    sqlx::query("select pg_advisory_xact_lock(hashtextextended('session_presets:' || $1, 0))")
        .bind(&preset.owner)
        .execute(&mut *tx)
        .await?;
    let count: i64 = sqlx::query_scalar("select count(*) from session_presets where owner = $1")
        .bind(&preset.owner)
        .fetch_one(&mut *tx)
        .await?;
    if count >= max {
        return Ok(Err(NotAdded::Full));
    }
    let done = sqlx::query(
        "insert into session_presets (id, owner, name, agent, model, grants, tags, template, created_at, updated_at) \
         values ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
    )
    .bind(preset.id)
    .bind(&preset.owner)
    .bind(&preset.name)
    .bind(&preset.agent)
    .bind(&preset.model)
    .bind(&preset.grants)
    .bind(&preset.tags)
    .bind(&preset.template)
    .bind(preset.created_at)
    .bind(preset.updated_at)
    .execute(&mut *tx)
    .await;
    match done {
        Ok(_) => {
            tx.commit().await?;
            Ok(Ok(()))
        }
        Err(e) if is_taken(&e) => Ok(Err(NotAdded::NameTaken)),
        Err(e) => Err(e),
    }
}

/// Replaces the owner's preset `preset.id` whole, keeping when it was made; `Ok(Ok(None))` when they have none by that
/// id.
pub async fn replace(
    db: &PgPool,
    preset: &Preset,
) -> sqlx::Result<Result<Option<Preset>, NameTaken>> {
    let done = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "update session_presets set name = $3, agent = $4, model = $5, grants = $6, tags = $7, template = $8, \
         updated_at = now() where owner = $1 and id = $2 returning {COLUMNS}"
    )))
    .bind(&preset.owner)
    .bind(preset.id)
    .bind(&preset.name)
    .bind(&preset.agent)
    .bind(&preset.model)
    .bind(&preset.grants)
    .bind(&preset.tags)
    .bind(&preset.template)
    .fetch_optional(db)
    .await;
    match done {
        Ok(found) => Ok(Ok(found)),
        Err(e) if is_taken(&e) => Ok(Err(NameTaken)),
        Err(e) => Err(e),
    }
}

/// Whether it removed one.
pub async fn remove(db: &PgPool, owner: &str, id: Uuid) -> sqlx::Result<bool> {
    let done = sqlx::query("delete from session_presets where owner = $1 and id = $2")
        .bind(owner)
        .bind(id)
        .execute(db)
        .await?;
    Ok(done.rows_affected() > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn preset(owner: &str, name: &str) -> Preset {
        let now = Utc::now();
        Preset {
            id: Uuid::now_v7(),
            owner: owner.into(),
            name: name.into(),
            agent: None,
            model: Some("claude-opus".into()),
            grants: serde_json::json!([{"capability": "web:read"}]),
            tags: vec!["immich".into()],
            template: "Triage {text}".into(),
            created_at: now,
            updated_at: now,
        }
    }

    #[sqlx::test(migrator = "crate::MIGRATOR")]
    async fn presets_are_their_owners_and_named_once(db: PgPool) {
        let triage = preset("dev", "Triage");
        assert_eq!(add(&db, &triage, 50).await.unwrap(), Ok(()));
        assert_eq!(
            add(&db, &preset("dev", "triage"), 50).await.unwrap(),
            Err(NotAdded::NameTaken)
        );
        assert_eq!(
            add(&db, &preset("other", "triage"), 50).await.unwrap(),
            Ok(())
        );
        let listed = list(&db, "dev").await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].grants, triage.grants);
        assert_eq!(count(&db, "dev").await.unwrap(), 1);
        assert!(get(&db, "other", triage.id).await.unwrap().is_none());

        let review = preset("dev", "Review");
        assert_eq!(add(&db, &review, 1).await.unwrap(), Err(NotAdded::Full));
        add(&db, &review, 50).await.unwrap().unwrap();
        let renamed = Preset {
            name: "TRIAGE".into(),
            ..review.clone()
        };
        assert_eq!(replace(&db, &renamed).await.unwrap(), Err(NameTaken));
        let edited = Preset {
            template: "Review {text}".into(),
            tags: Vec::new(),
            ..review.clone()
        };
        let saved = replace(&db, &edited).await.unwrap().unwrap().unwrap();
        assert_eq!(saved.template, "Review {text}");
        assert!(saved.tags.is_empty());
        let foreign = Preset {
            owner: "other".into(),
            ..edited
        };
        assert_eq!(replace(&db, &foreign).await.unwrap(), Ok(None));

        assert!(!remove(&db, "other", review.id).await.unwrap());
        assert!(remove(&db, "dev", review.id).await.unwrap());
        assert_eq!(count(&db, "dev").await.unwrap(), 1);
    }
}
