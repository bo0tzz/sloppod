//! Rows the database's tests and the runtime's start from.

use serde_json::json;
use sloppod_protocol::api::{ReviewPolicy, SessionKind};
use sqlx::PgPool;
use uuid::Uuid;

use crate::db::{self, NewSessionRow};

pub async fn session(db: &PgPool, owner: &str) -> Uuid {
    session_of_kind(db, owner, SessionKind::Work).await
}

pub async fn session_of_kind(db: &PgPool, owner: &str, kind: SessionKind) -> Uuid {
    let id = Uuid::now_v7();
    db::insert_session(
        db,
        NewSessionRow {
            id,
            owner,
            title: "test",
            custom_title: false,
            pending_prompt: "",
            agent: "claude-code",
            kind,
            review: ReviewPolicy::Off,
            model: None,
            repo: None,
            grants: &[],
        },
    )
    .await
    .unwrap();
    id
}

pub async fn approval(
    db: &PgPool,
    owner: &str,
    kind: &str,
    target: Option<&str>,
    session_id: Option<Uuid>,
) -> Uuid {
    db::insert_standing_approval(
        db,
        db::NewStandingApproval {
            owner,
            kind,
            target,
            session_id,
            edits: &json!({}),
            expires_at: None,
            excluded_paths: &[],
            by_autopilot: false,
        },
    )
    .await
    .unwrap()
    .id
}

pub async fn matching(db: &PgPool, owner: &str, target: &str, session_id: Uuid) -> Option<Uuid> {
    db::matching_standing_approval(db, owner, "github.pr.create", Some(target), session_id)
        .await
        .unwrap()
        .map(|a| a.id)
}

pub async fn credential(db: &PgPool, owner: &str, kind: &str) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query(
        "insert into credentials (id, owner, kind, name, secret, is_default) values ($1, $2, $3, $3, '\\x00', true)",
    )
    .bind(id)
    .bind(owner)
    .bind(kind)
    .execute(db)
    .await
    .unwrap();
    id
}
