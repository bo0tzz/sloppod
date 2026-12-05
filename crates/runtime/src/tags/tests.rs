use serde_json::json;
use sloppod_contracts::Grant;
use sloppod_protocol::api::{ReviewPolicy, SessionKind};
use sqlx::PgPool;
use uuid::Uuid;

use super::*;
use crate::db::{self, NewSessionRow};

async fn session_of_kind(db: &PgPool, owner: &str, kind: SessionKind, repos: &[&str]) -> Uuid {
    let id = Uuid::now_v7();
    let grants: Vec<Grant> = repos.iter().map(|r| repo(r)).collect();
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
            repo: repos.first().copied(),
            grants: &grants,
        },
    )
    .await
    .unwrap();
    id
}

async fn session(db: &PgPool, owner: &str, repos: &[&str]) -> Uuid {
    session_of_kind(db, owner, SessionKind::Work, repos).await
}

fn repo(name: &str) -> Grant {
    Grant::new(
        "repo",
        json!({"repo": name, "access": "rw", "branch": "sloppod/x"}),
    )
}

async fn tags_of(db: &PgPool, id: Uuid) -> Vec<String> {
    let session = db::get_session(db, id).await.unwrap().unwrap().to_api();
    session.tags.into_iter().map(|t| t.name).collect()
}

async fn tag_named(db: &PgPool, owner: &str, name: &str) -> Tag {
    list(db, owner)
        .await
        .unwrap()
        .into_iter()
        .find(|t| t.name == name)
        .unwrap_or_else(|| panic!("no tag {name}"))
}

fn rules(rules: &[&str]) -> Vec<String> {
    rules.iter().map(|r| r.to_string()).collect()
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_repository_no_rule_matches_gets_a_tag_of_its_own(db: PgPool) {
    let first = session(&db, "alice", &["Bo0tzz/sloppod"]).await;
    let second = session(&db, "alice", &["bo0tzz/sloppod"]).await;
    let untagged = session(&db, "alice", &[]).await;
    let other_owner = session(&db, "bob", &["bo0tzz/sloppod"]).await;

    assert_eq!(tags_of(&db, first).await, ["Bo0tzz/sloppod"]);
    assert_eq!(tags_of(&db, second).await, ["Bo0tzz/sloppod"]);
    assert!(tags_of(&db, untagged).await.is_empty());
    let tag = tag_named(&db, "alice", "Bo0tzz/sloppod").await;
    assert_eq!(tag.rules, ["bo0tzz/sloppod"]);
    assert_eq!(tag.sessions, 2);
    // Each owner's tags are their own.
    assert_eq!(tags_of(&db, other_owner).await, ["bo0tzz/sloppod"]);
    assert_eq!(list(&db, "bob").await.unwrap().len(), 1);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn rules_tag_sessions_by_pattern(db: PgPool) {
    create(&db, "alice", "immich", &rules(&["Immich-App/*"]))
        .await
        .unwrap();
    create(&db, "alice", "web", &rules(&["*/web", "a/b_c"]))
        .await
        .unwrap();

    let both = session(&db, "alice", &["immich-app/web"]).await;
    assert_eq!(tags_of(&db, both).await, ["immich", "web"]);
    // `_` is a character, not a wildcard, and a matched repository makes no tag of its own.
    let neither = session(&db, "alice", &["a/bxc"]).await;
    assert_eq!(tags_of(&db, neither).await, ["a/bxc"]);
    assert_eq!(list(&db, "alice").await.unwrap().len(), 3);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_repository_added_later_tags_the_session(db: PgPool) {
    create(&db, "alice", "immich", &rules(&["immich-app/*"]))
        .await
        .unwrap();
    let id = session(&db, "alice", &["bo0tzz/sloppod"]).await;
    db::add_grant(&db, id, &repo("immich-app/immich"))
        .await
        .unwrap();
    assert_eq!(tags_of(&db, id).await, ["bo0tzz/sloppod", "immich"]);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_tag_removed_by_hand_isnt_put_back_for_the_same_repository(db: PgPool) {
    create(&db, "alice", "immich", &rules(&["immich-app/*"]))
        .await
        .unwrap();
    let id = session(&db, "alice", &["immich-app/immich"]).await;
    let tag = tag_named(&db, "alice", "immich").await;
    assert!(remove_from_session(&db, id, tag.id).await.unwrap());
    assert!(!remove_from_session(&db, id, tag.id).await.unwrap());

    // Granted again after a revoke: not put back.
    let grant =
        sqlx::query_scalar::<_, Uuid>("select id from session_grants where session_id = $1")
            .bind(id)
            .fetch_one(&db)
            .await
            .unwrap();
    db::revoke_grant(&db, id, grant).await.unwrap();
    db::add_grant(&db, id, &repo("immich-app/immich"))
        .await
        .unwrap();
    assert!(tags_of(&db, id).await.is_empty());
    // Another repository the rule matches puts it back.
    db::add_grant(&db, id, &repo("immich-app/docs"))
        .await
        .unwrap();
    assert_eq!(tags_of(&db, id).await, ["immich"]);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_tag_named_like_a_repository_gains_its_rule(db: PgPool) {
    create(&db, "alice", "a/one", &[]).await.unwrap();
    let id = session(&db, "alice", &["A/One"]).await;
    assert_eq!(tags_of(&db, id).await, ["a/one"]);
    assert_eq!(tag_named(&db, "alice", "a/one").await.rules, ["a/one"]);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn only_work_sessions_are_tagged(db: PgPool) {
    let review = session_of_kind(&db, "alice", SessionKind::Review, &["a/one"]).await;
    let utility = session_of_kind(&db, "alice", SessionKind::Utility, &["a/one"]).await;
    assert!(tags_of(&db, review).await.is_empty());
    assert!(tags_of(&db, utility).await.is_empty());
    assert!(list(&db, "alice").await.unwrap().is_empty());
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn names_and_rules_are_checked(db: PgPool) {
    create(&db, "alice", " ui ", &[]).await.unwrap();
    assert!(matches!(
        create(&db, "alice", "UI", &[]).await,
        Err(TagError::Conflict(_))
    ));
    assert!(matches!(
        create(&db, "alice", "  ", &[]).await,
        Err(TagError::Invalid(_))
    ));
    assert!(matches!(
        create(&db, "alice", "x", &rules(&["no-slash"])).await,
        Err(TagError::Invalid(_))
    ));
    assert!(matches!(
        create(&db, "alice", "x", &rules(&["a/b%"])).await,
        Err(TagError::Invalid(_))
    ));
    let tag = create(&db, "alice", "x", &rules(&["A/B", "a/b", "*/*"]))
        .await
        .unwrap();
    assert_eq!(tag.rules, ["a/b", "*/*"]);
    assert_eq!(
        tag_named(&db, "alice", "ui").await.rules,
        Vec::<String>::new()
    );

    let (renamed, _) = edit(&db, "alice", tag.id, Some("y"), None).await.unwrap();
    assert_eq!((renamed.name.as_str(), renamed.rules.len()), ("y", 2));
    assert!(matches!(
        edit(&db, "alice", tag.id, Some("Ui"), None).await,
        Err(TagError::Conflict(_))
    ));
    assert!(matches!(
        edit(&db, "bob", tag.id, Some("z"), None).await,
        Err(TagError::NotFound)
    ));
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn tags_are_added_by_name_and_merged(db: PgPool) {
    let id = session(&db, "alice", &["a/one"]).await;
    let other = session(&db, "alice", &[]).await;
    let ui = add_to_session(&db, "alice", id, "ui").await.unwrap();
    assert_eq!(
        add_to_session(&db, "alice", id, "UI").await.unwrap().id,
        ui.id
    );
    add_to_session(&db, "alice", other, "frontend")
        .await
        .unwrap();
    add_to_session(&db, "alice", id, "frontend").await.unwrap();
    assert_eq!(tags_of(&db, id).await, ["a/one", "ui", "frontend"]);

    let frontend = tag_named(&db, "alice", "frontend").await;
    let repo_tag = tag_named(&db, "alice", "a/one").await;
    let (merged, moved) = merge(&db, "alice", frontend.id, ui.id).await.unwrap();
    assert_eq!(merged.sessions, 2);
    assert_eq!(moved.len(), 2);
    assert_eq!(tags_of(&db, id).await, ["a/one", "ui"]);
    assert_eq!(tags_of(&db, other).await, ["ui"]);

    let (merged, _) = merge(&db, "alice", repo_tag.id, ui.id).await.unwrap();
    assert_eq!(merged.rules, ["a/one"]);
    assert!(matches!(
        merge(&db, "alice", ui.id, ui.id).await,
        Err(TagError::Invalid(_))
    ));
    assert!(matches!(
        merge(&db, "alice", ui.id, Uuid::now_v7()).await,
        Err(TagError::NotFound)
    ));

    let untagged = remove(&db, "alice", ui.id).await.unwrap();
    assert_eq!(untagged.len(), 2);
    assert!(tags_of(&db, id).await.is_empty());
    assert!(matches!(
        remove(&db, "alice", ui.id).await,
        Err(TagError::NotFound)
    ));
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn existing_sessions_are_tagged_from_their_repositories(db: PgPool) {
    let id = session(&db, "alice", &["a/one", "b/two"]).await;
    // As it was before the migration: no tags.
    sqlx::query("delete from tags").execute(&db).await.unwrap();
    let migration = include_str!("../../migrations/0049_tags.sql");
    sqlx::raw_sql(&migration[migration.find("-- Existing sessions").unwrap()..])
        .execute(&db)
        .await
        .unwrap();
    assert_eq!(tags_of(&db, id).await, ["a/one", "b/two"]);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_session_tagged_during_a_merge_keeps_the_merged_tag(db: PgPool) {
    let from = create(&db, "alice", "immich", &rules(&["immich-app/*"]))
        .await
        .unwrap();
    let into = create(&db, "alice", "photos", &[]).await.unwrap();
    let id = session(&db, "alice", &[]).await;

    // A grant that tags the session with `from`, not committed yet while the merge starts.
    let mut grant = db.begin().await.unwrap();
    sqlx::query(
        "insert into session_grants (session_id, capability, params) \
         values ($1, 'repo', '{\"repo\": \"immich-app/immich\", \"access\": \"rw\", \"branch\": \"sloppod/x\"}')",
    )
    .bind(id)
    .execute(&mut *grant)
    .await
    .unwrap();
    let merging = tokio::spawn({
        let db = db.clone();
        async move { merge(&db, "alice", from.id, into.id).await.unwrap() }
    });
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert!(!merging.is_finished(), "the merge waits for the grant");
    grant.commit().await.unwrap();
    merging.await.unwrap();

    assert_eq!(tags_of(&db, id).await, ["photos"]);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_tag_named_after_the_longest_repository_can_be_added_by_name(db: PgPool) {
    let repo = format!("{}/{}", "o".repeat(39), "r".repeat(100));
    session(&db, "alice", &[&repo]).await;
    let other = session(&db, "alice", &[]).await;
    add_to_session(&db, "alice", other, &repo).await.unwrap();
    assert_eq!(tags_of(&db, other).await, [repo]);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn the_agent_tags_its_session_with_an_existing_tag_and_takes_it_off(db: PgPool) {
    create(&db, "alice", "UI", &[]).await.unwrap();
    let id = session(&db, "alice", &[]).await;

    let said = agent_add(&db, "alice", id, "ui").await.unwrap();
    assert_eq!(said, "The session is tagged UI.");
    assert_eq!(tags_of(&db, id).await, ["UI"]);
    assert!(
        agent_add(&db, "alice", id, " UI ")
            .await
            .unwrap()
            .contains("already")
    );
    assert_eq!(tags_of(&db, id).await, ["UI"]);

    agent_remove(&db, "alice", id, "UI").await.unwrap();
    assert!(tags_of(&db, id).await.is_empty());
    let err = agent_remove(&db, "alice", id, "UI").await.unwrap_err();
    assert!(err.contains("doesn't have"), "{err}");
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn the_agent_cant_create_tags_or_use_anothers(db: PgPool) {
    create(&db, "alice", "ui", &[]).await.unwrap();
    create(&db, "alice", "homelab", &[]).await.unwrap();
    create(&db, "bob", "secret", &[]).await.unwrap();
    let id = session(&db, "alice", &[]).await;

    for name in ["new", "secret"] {
        let err = agent_add(&db, "alice", id, name).await.unwrap_err();
        assert!(err.contains("homelab, ui"), "{err}");
        assert!(
            !err.contains("secret, ") && !err.contains(", secret"),
            "{err}"
        );
        let err = agent_remove(&db, "alice", id, name).await.unwrap_err();
        assert!(err.contains("homelab, ui"), "{err}");
    }
    assert_eq!(list(&db, "alice").await.unwrap().len(), 2);
    assert!(tags_of(&db, id).await.is_empty());

    let err = agent_add(&db, "carol", id, "x").await.unwrap_err();
    assert!(err.contains("no tags"), "{err}");
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn the_agent_tagging_waits_for_a_delete_in_progress_and_is_then_refused(db: PgPool) {
    create(&db, "alice", "ui", &[]).await.unwrap();
    let id = session(&db, "alice", &[]).await;

    // Another change holds the owner's lock and deletes the tag, as a merge or delete does.
    let mut tx = db.begin().await.unwrap();
    lock(&mut tx, "alice").await.unwrap();
    let pool = db.clone();
    let agent = tokio::spawn(async move { agent_add(&pool, "alice", id, "ui").await });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(!agent.is_finished(), "the agent didn't wait for the lock");
    sqlx::query("delete from tags where owner = 'alice'")
        .execute(&mut *tx)
        .await
        .unwrap();
    tx.commit().await.unwrap();

    let err = agent.await.unwrap().unwrap_err();
    assert!(err.contains("isn't one of the owner's tags"), "{err}");
    assert!(tags_of(&db, id).await.is_empty());
}
