//! The tests of credentials that need the runtime: falling back between accounts at their limits (`limits`), and the
//! accounts an owner gives a model grant (`grants`).

use base64::Engine;
use chrono::Utc;
use serde_json::json;
use sloppod_contracts::{Grant, SessionContext, SessionRole};
use sloppod_protocol::api::NewCredential;
use sqlx::PgPool;
use uuid::Uuid;

use crate::credentials::{Account, CLAUDE, CredentialRow, Credentials, ENDPOINT};

async fn credentials(db: PgPool) -> Credentials {
    let key = base64::engine::general_purpose::STANDARD.encode([7u8; 32]);
    Credentials::new(db, crate::vault::Vault::from_base64(&key).unwrap())
        .await
        .unwrap()
}

fn claude(name: &str) -> NewCredential {
    NewCredential {
        kind: CLAUDE.into(),
        name: name.into(),
        config: Default::default(),
        secret: "sk-test".into(),
    }
}

async fn add(credentials: &Credentials, owner: &str, new: NewCredential) -> CredentialRow {
    credentials.create(owner, new).await.unwrap().unwrap()
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_limit_is_kept_against_the_account_that_was_used(db: PgPool) {
    let credentials = credentials(db.clone()).await;
    let work = add(&credentials, "dev", claude("Work")).await;
    let personal = add(&credentials, "dev", claude("Personal")).await;
    let session = SessionContext {
        session_id: "s".into(),
        owner: "dev".into(),
        grants: vec![Grant::new(
            "model",
            json!({"credentials": [work.id.to_string(), personal.id.to_string()]}),
        )],
        role: SessionRole::Work,
    };
    let name = |row: Option<CredentialRow>| row.map(|r| r.name);
    let attached = match credentials.attach(&session, CLAUDE).await.unwrap() {
        Account::Found(row) => row.name,
        _ => unreachable!(),
    };
    assert_eq!(attached, "Work");
    // Work's report that it's limited comes before the turn fails: the account chosen now moves on, but the
    // failure is still Work's.
    let rejected = crate::quota::Observation {
        banked: None,
        observed_at: Utc::now(),
        limited: true,
        resets_at: Some(Utc::now() + chrono::Duration::hours(1)),
        windows: Default::default(),
    };
    crate::quota::store(&db, work.id, &rejected).await.unwrap();
    assert_eq!(
        name(credentials.used(&session, CLAUDE).await.unwrap()).as_deref(),
        Some("Work")
    );
    let (used, next) = crate::limits::fall_back(
        &credentials,
        &db,
        &Default::default(),
        &session,
        CLAUDE,
        None,
        Utc::now(),
    )
    .await
    .unwrap();
    assert_eq!(
        (name(used).as_deref(), name(next).as_deref()),
        (Some("Work"), Some("Personal"))
    );
    assert!(
        !crate::quota::is_limited(&db, personal.id, Utc::now())
            .await
            .unwrap()
    );

    // Then Personal is attached, and hits its limit too: nothing is left to fall back to.
    credentials.attach(&session, CLAUDE).await.unwrap();
    let (used, next) = crate::limits::fall_back(
        &credentials,
        &db,
        &Default::default(),
        &session,
        CLAUDE,
        None,
        Utc::now(),
    )
    .await
    .unwrap();
    assert_eq!(
        (name(used).as_deref(), name(next).as_deref()),
        (Some("Personal"), None)
    );
    assert!(
        crate::quota::is_limited(&db, personal.id, Utc::now())
            .await
            .unwrap()
    );
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_wait_ends_when_a_limit_with_no_known_reset_is_tried_again(db: PgPool) {
    let credentials = credentials(db.clone()).await;
    let work = add(&credentials, "dev", claude("Work")).await;
    let personal = add(&credentials, "dev", claude("Personal")).await;
    let session = SessionContext {
        session_id: "s".into(),
        owner: "dev".into(),
        grants: vec![Grant::new(
            "model",
            json!({"credentials": [work.id.to_string(), personal.id.to_string()]}),
        )],
        role: SessionRole::Work,
    };
    let now = Utc::now();
    // Work said it's limited 20 minutes ago, without a reset; Personal is limited for five hours.
    let unknown = crate::quota::Observation {
        banked: None,
        observed_at: now - chrono::Duration::minutes(20),
        limited: true,
        resets_at: None,
        windows: Default::default(),
    };
    crate::quota::store(&db, work.id, &unknown).await.unwrap();
    let known = crate::quota::Observation {
        banked: None,
        observed_at: now,
        limited: true,
        resets_at: Some(now + chrono::Duration::hours(5)),
        windows: Default::default(),
    };
    crate::quota::store(&db, personal.id, &known).await.unwrap();
    let lasts = crate::limits::lasts(&credentials, &db, CLAUDE, &session, now).await;
    // Within the database's microseconds of Work's probe deadline, not Personal's reset.
    let Some(crate::limits::Lasts::Until(until)) = lasts else {
        panic!("{lasts:?}");
    };
    let deadline = unknown.observed_at + crate::quota::PROBE_AFTER;
    assert!(
        (until - deadline).num_milliseconds().abs() < 1,
        "{until} {deadline}"
    );
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn the_owner_gives_a_model_grant_only_their_own_accounts_of_its_kind(db: PgPool) {
    let credentials = credentials(db.clone()).await;
    let personal = add(&credentials, "dev", claude("Personal")).await;
    let work = add(&credentials, "dev", claude("Work")).await;
    let theirs = add(&credentials, "someone", claude("Theirs")).await;
    let model = Grant::new("model", json!({}));
    let given = async |grant: &Grant, ids: &[Uuid]| {
        let ids: Vec<String> = ids.iter().map(Uuid::to_string).collect();
        crate::grants::accounts_given(&credentials, "dev", grant, &ids)
            .await
            .unwrap()
            .map(|rows| rows.into_iter().map(|r| r.name).collect::<Vec<_>>())
    };
    assert_eq!(
        given(&model, &[work.id, personal.id]).await.unwrap(),
        ["Work", "Personal"]
    );
    assert!(
        given(&model, &[])
            .await
            .unwrap_err()
            .contains("at least one")
    );
    assert!(given(&model, &[theirs.id]).await.is_err());
    assert!(
        given(&model, &[work.id, work.id])
            .await
            .unwrap_err()
            .contains("twice")
    );
    assert!(
        given(&Grant::new("codex", json!({})), &[work.id])
            .await
            .is_err()
    );
    assert!(
        given(&Grant::new("github", json!({})), &[work.id])
            .await
            .is_err()
    );
    // An endpoint grant's endpoint is its model's: it changes with the model, never on its own (#461).
    let endpoint = add(&credentials, "dev", {
        let mut config = serde_json::Map::new();
        config.insert("url".into(), json!("http://litellm:4000"));
        config.insert("models".into(), json!("qwen3"));
        NewCredential {
            kind: ENDPOINT.into(),
            name: "litellm".into(),
            config,
            secret: "sk".into(),
        }
    })
    .await;
    let refused = given(
        &Grant::new(
            "endpoint",
            json!({"credentials": [endpoint.id.to_string()]}),
        ),
        &[endpoint.id],
    )
    .await
    .unwrap_err();
    assert!(refused.contains("model selector"), "{refused}");
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_spent_window_of_one_model_moves_only_that_models_sessions(db: PgPool) {
    let credentials = credentials(db.clone()).await;
    let work = add(&credentials, "dev", claude("Work")).await;
    let personal = add(&credentials, "dev", claude("Personal")).await;
    let now = Utc::now();
    let fable_resets = now + chrono::Duration::days(3);
    let fable = |utilization: f64, refused: bool| crate::quota::Observation {
        banked: None,
        observed_at: now,
        limited: false,
        resets_at: None,
        windows: [(
            "seven_day_overage_included".to_owned(),
            crate::quota::Window {
                utilization: Some(utilization),
                resets_at: Some(fable_resets),
                status: sloppod_protocol::api::QuotaStatus::Rejected,
                refused: Some(refused),
            },
        )]
        .into(),
    };
    let session_on = async |model: &str, accounts: &[&CredentialRow]| {
        let id = sloppod_db::test_util::session(&db, "dev").await;
        sqlx::query("update sessions set model = $2 where id = $1")
            .bind(id)
            .bind(model)
            .execute(&db)
            .await
            .unwrap();
        let ids: Vec<String> = accounts.iter().map(|a| a.id.to_string()).collect();
        SessionContext {
            session_id: id.to_string(),
            owner: "dev".into(),
            grants: vec![Grant::new("model", json!({"credentials": ids}))],
            role: SessionRole::Work,
        }
    };
    let chosen = async |session: &SessionContext| match credentials
        .account(session, CLAUDE)
        .await
        .unwrap()
    {
        Account::Found(row) => row.name,
        _ => unreachable!(),
    };
    let sonnet = session_on("sonnet", &[&work, &personal]).await;
    let fable_session = session_on("claude-fable-5-2", &[&work, &personal]).await;
    let attached = match credentials.attach(&fable_session, CLAUDE).await.unwrap() {
        Account::Found(row) => row.name,
        _ => unreachable!(),
    };
    assert_eq!(attached, "Work");

    // Work's Fable allowance runs out: the Fable session's turn is refused and it moves to Personal, while Work isn't
    // kept as limited and Sonnet sessions stay on it.
    crate::quota::store(&db, work.id, &fable(1.0, true))
        .await
        .unwrap();
    let (used, next) = crate::limits::fall_back(
        &credentials,
        &db,
        &Default::default(),
        &fable_session,
        CLAUDE,
        None,
        now,
    )
    .await
    .unwrap();
    assert_eq!(used.map(|r| r.name).as_deref(), Some("Work"));
    assert_eq!(next.map(|r| r.name).as_deref(), Some("Personal"));
    assert!(!crate::quota::is_limited(&db, work.id, now).await.unwrap());
    assert_eq!(chosen(&sonnet).await, "Work");
    assert_eq!(
        crate::limits::lasts(&credentials, &db, CLAUDE, &sonnet, now).await,
        Some(crate::limits::Lasts::Not)
    );

    // With Fable spent on Personal too, a Fable session waits for the earliest of its windows' resets.
    crate::quota::store(&db, personal.id, &fable(1.0, true))
        .await
        .unwrap();
    let lasts = crate::limits::lasts(&credentials, &db, CLAUDE, &fable_session, now).await;
    let Some(crate::limits::Lasts::Until(until)) = lasts else {
        panic!("{lasts:?}");
    };
    assert_eq!(until.timestamp(), fable_resets.timestamp());

    // A spent window that usage credits carry on past isn't a refusal.
    let later = crate::quota::Observation {
        observed_at: now + chrono::Duration::seconds(1),
        ..fable(1.0, false)
    };
    crate::quota::store(&db, personal.id, &later).await.unwrap();
    assert_eq!(chosen(&fable_session).await, "Personal");
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_failed_turn_names_the_reset_a_limit_was_reported_without(db: PgPool) {
    let credentials = credentials(db.clone()).await;
    let work = add(&credentials, "dev", claude("Work")).await;
    let session = SessionContext {
        session_id: "s".into(),
        owner: "dev".into(),
        grants: vec![Grant::new(
            "model",
            json!({"credentials": [work.id.to_string()]}),
        )],
        role: SessionRole::Work,
    };
    let now = Utc::now();
    let unknown = crate::quota::Observation {
        banked: None,
        observed_at: now,
        limited: true,
        resets_at: None,
        windows: Default::default(),
    };
    crate::quota::store(&db, work.id, &unknown).await.unwrap();
    let reset = now + chrono::Duration::hours(2);
    crate::limits::fall_back(
        &credentials,
        &db,
        &Default::default(),
        &session,
        CLAUDE,
        Some(reset),
        now,
    )
    .await
    .unwrap();
    let quota = crate::quota::for_credential(&db, work.id, now)
        .await
        .unwrap()
        .unwrap();
    let kept: chrono::DateTime<Utc> = quota.resets_at.unwrap().parse().unwrap();
    assert_eq!(kept.timestamp(), reset.timestamp());
}
