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

fn done(tagging: AgentTagging) -> String {
    match tagging {
        AgentTagging::Done(said) => said,
        AgentTagging::Instructed(tag) => panic!("{} has instructions", tag.name),
        AgentTagging::New(name) => panic!("{name} proposed as a new tag"),
    }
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
    create(&db, "alice", "immich", &rules(&["Immich-App/*"]), None)
        .await
        .unwrap();
    create(&db, "alice", "web", &rules(&["*/web", "a/b_c"]), None)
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
    create(&db, "alice", "immich", &rules(&["immich-app/*"]), None)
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
    create(&db, "alice", "immich", &rules(&["immich-app/*"]), None)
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
    create(&db, "alice", "a/one", &[], None).await.unwrap();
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
    create(&db, "alice", " ui ", &[], None).await.unwrap();
    assert!(matches!(
        create(&db, "alice", "UI", &[], None).await,
        Err(TagError::Conflict(_))
    ));
    assert!(matches!(
        create(&db, "alice", "  ", &[], None).await,
        Err(TagError::Invalid(_))
    ));
    assert!(matches!(
        create(&db, "alice", "x", &rules(&["no-slash"]), None).await,
        Err(TagError::Invalid(_))
    ));
    assert!(matches!(
        create(&db, "alice", "x", &rules(&["a/b%"]), None).await,
        Err(TagError::Invalid(_))
    ));
    let tag = create(&db, "alice", "x", &rules(&["A/B", "a/b", "*/*"]), None)
        .await
        .unwrap();
    assert_eq!(tag.rules, ["a/b", "*/*"]);
    assert_eq!(
        tag_named(&db, "alice", "ui").await.rules,
        Vec::<String>::new()
    );

    let (renamed, _) = edit(&db, "alice", tag.id, Some("y"), None, None)
        .await
        .unwrap();
    assert_eq!((renamed.name.as_str(), renamed.rules.len()), ("y", 2));
    assert!(matches!(
        edit(&db, "alice", tag.id, Some("Ui"), None, None).await,
        Err(TagError::Conflict(_))
    ));
    assert!(matches!(
        edit(&db, "bob", tag.id, Some("z"), None, None).await,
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
    let from = create(&db, "alice", "immich", &rules(&["immich-app/*"]), None)
        .await
        .unwrap();
    let into = create(&db, "alice", "photos", &[], None).await.unwrap();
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
    create(&db, "alice", "UI", &[], None).await.unwrap();
    let id = session(&db, "alice", &[]).await;

    let said = done(agent_add(&db, "alice", id, "ui").await.unwrap());
    assert_eq!(said, "The session is tagged UI.");
    assert_eq!(tags_of(&db, id).await, ["UI"]);
    assert!(done(agent_add(&db, "alice", id, " UI ").await.unwrap()).contains("already"));
    assert_eq!(tags_of(&db, id).await, ["UI"]);

    agent_remove(&db, "alice", id, "UI").await.unwrap();
    assert!(tags_of(&db, id).await.is_empty());
    let err = agent_remove(&db, "alice", id, "UI").await.unwrap_err();
    assert!(err.contains("doesn't have"), "{err}");
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn the_agent_proposes_a_tag_it_doesnt_find_and_cant_use_anothers(db: PgPool) {
    create(&db, "alice", "ui", &[], None).await.unwrap();
    create(&db, "alice", "homelab", &[], None).await.unwrap();
    create(&db, "bob", "secret", &[], None).await.unwrap();
    let id = session(&db, "alice", &[]).await;

    for name in ["new", "secret"] {
        // Adding an unknown name proposes it, as it would be stored; nothing changes yet.
        assert!(matches!(
            agent_add(&db, "alice", id, &format!(" {name} ")).await.unwrap(),
            AgentTagging::New(n) if n == name
        ));
        let err = agent_remove(&db, "alice", id, name).await.unwrap_err();
        assert!(err.contains("homelab, ui"), "{err}");
        assert!(
            !err.contains("secret, ") && !err.contains(", secret"),
            "{err}"
        );
    }
    assert_eq!(list(&db, "alice").await.unwrap().len(), 2);
    assert!(tags_of(&db, id).await.is_empty());
    assert!(
        agent_add(&db, "alice", id, &"x".repeat(MAX_NAME + 1))
            .await
            .is_err()
    );

    assert!(choices(&db, "carol").await.contains("no tags"));
    assert_eq!(
        choices(&db, "alice").await,
        "the owner's tags are: homelab, ui"
    );
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_new_tag_approved_is_created_and_put_on_the_session(db: PgPool) {
    let id = session(&db, "alice", &[]).await;
    let proposal = Uuid::now_v7();
    assert_eq!(
        create_on_session(&db, "alice", id, " Photos ", proposal)
            .await
            .unwrap(),
        "The tag Photos is created, and the session is tagged with it."
    );
    assert_eq!(tags_of(&db, id).await, ["Photos"]);
    let tag = tag_named(&db, "alice", "Photos").await;
    assert!(tag.rules.is_empty());
    assert_eq!(tag.instructions, None);

    // Carried out again after a restart, it answers as before and leaves the owner's change since be.
    remove(&db, "alice", tag.id).await.unwrap();
    assert_eq!(
        create_on_session(&db, "alice", id, "Photos", proposal)
            .await
            .unwrap(),
        "The tag Photos is created, and the session is tagged with it."
    );
    assert!(list(&db, "alice").await.unwrap().is_empty());
    assert!(tags_of(&db, id).await.is_empty());
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_new_tag_the_owner_made_meanwhile_is_used(db: PgPool) {
    let id = session(&db, "alice", &[]).await;
    let AgentTagging::New(name) = agent_add(&db, "alice", id, "photos").await.unwrap() else {
        panic!("not proposed");
    };
    let made = create(&db, "alice", "Photos", &["immich-app/*".into()], None)
        .await
        .unwrap();
    let said = create_on_session(&db, "alice", id, &name, Uuid::now_v7())
        .await
        .unwrap();
    assert!(said.contains("meanwhile"), "{said}");
    assert_eq!(tags_of(&db, id).await, ["Photos"]);
    let tags = list(&db, "alice").await.unwrap();
    assert_eq!(tags.len(), 1);
    assert_eq!(tags[0].id, made.id);
    assert_eq!(tags[0].rules, ["immich-app/*"]);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn the_agent_tagging_waits_for_a_delete_in_progress_and_then_proposes_the_tag(db: PgPool) {
    create(&db, "alice", "ui", &[], None).await.unwrap();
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

    assert!(matches!(
        agent.await.unwrap().unwrap(),
        AgentTagging::New(_)
    ));
    assert!(tags_of(&db, id).await.is_empty());
}

async fn instruct(db: &PgPool, owner: &str, name: &str, instructions: Option<&str>) -> Tag {
    let tag = tag_named(db, owner, name).await;
    edit(db, owner, tag.id, None, None, Some(instructions))
        .await
        .unwrap()
        .0
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn instructions_are_checked_and_cleared(db: PgPool) {
    let tag = create(&db, "alice", "ui", &[], Some("  Use @immich/ui.  "))
        .await
        .unwrap();
    assert_eq!(tag.instructions.as_deref(), Some("Use @immich/ui."));
    // Renaming leaves them be; blank clears them.
    let (tag, _) = edit(&db, "alice", tag.id, Some("web"), None, None)
        .await
        .unwrap();
    assert_eq!(tag.instructions.as_deref(), Some("Use @immich/ui."));
    assert_eq!(
        instruct(&db, "alice", "web", Some(" ")).await.instructions,
        None
    );
    let long = "x".repeat(MAX_INSTRUCTIONS + 1);
    assert!(matches!(
        edit(&db, "alice", tag.id, None, None, Some(Some(&long))).await,
        Err(TagError::Invalid(_))
    ));
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_sessions_instructions_are_the_owners_then_its_tags_in_the_order_they_were_added(
    db: PgPool,
) {
    db::set_user_instructions(&db, "alice", Some("Be brief."))
        .await
        .unwrap();
    for name in ["zebra", "apple", "label"] {
        create(&db, "alice", name, &[], None).await.unwrap();
    }
    instruct(&db, "alice", "zebra", Some("Zebra's way.")).await;
    instruct(&db, "alice", "apple", Some("Apple's way.")).await;
    let id = session(&db, "alice", &[]).await;
    // Added zebra first, though apple sorts before it; label has no instructions and adds nothing.
    for name in ["label", "zebra", "apple"] {
        add_to_session(&db, "alice", id, name).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert_eq!(
        session_instructions(&db, "alice", id)
            .await
            .unwrap()
            .as_deref(),
        Some(
            "Be brief.\n\n# From the tag zebra\n\nZebra's way.\n\n# From the tag apple\n\nApple's way."
        )
    );

    // Read at every start: a tag taken off drops out of the next.
    let zebra = tag_named(&db, "alice", "zebra").await;
    remove_from_session(&db, id, zebra.id).await.unwrap();
    assert_eq!(
        session_instructions(&db, "alice", id)
            .await
            .unwrap()
            .as_deref(),
        Some("Be brief.\n\n# From the tag apple\n\nApple's way.")
    );

    // A session with only labels has only the owner's, and with neither, none.
    let other = session(&db, "alice", &[]).await;
    add_to_session(&db, "alice", other, "label").await.unwrap();
    assert_eq!(
        session_instructions(&db, "alice", other)
            .await
            .unwrap()
            .as_deref(),
        Some("Be brief.")
    );
    db::set_user_instructions(&db, "alice", None).await.unwrap();
    assert_eq!(
        session_instructions(&db, "alice", other).await.unwrap(),
        None
    );
    assert_eq!(
        session_instructions(&db, "alice", id)
            .await
            .unwrap()
            .as_deref(),
        Some("# From the tag apple\n\nApple's way.")
    );
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn the_agent_changing_a_tag_with_instructions_waits_for_the_owner(db: PgPool) {
    create(&db, "alice", "ui", &[], Some("Use @immich/ui."))
        .await
        .unwrap();
    let id = session(&db, "alice", &[]).await;

    let AgentTagging::Instructed(tag) = agent_add(&db, "alice", id, "UI").await.unwrap() else {
        panic!("tagged at once");
    };
    assert!(tags_of(&db, id).await.is_empty());
    // Approved, it's carried out.
    let adding = Uuid::now_v7();
    assert_eq!(
        set_on_session(&db, "alice", id, tag.id, true, adding)
            .await
            .unwrap(),
        "The session is tagged ui."
    );
    assert_eq!(tags_of(&db, id).await, ["ui"]);
    // Already on, adding needs nothing approved.
    assert!(done(agent_add(&db, "alice", id, "ui").await.unwrap()).contains("already"));

    // The owner takes it off; the proposal carried out again after a restart answers as before and leaves that be.
    remove_from_session(&db, id, tag.id).await.unwrap();
    assert_eq!(
        set_on_session(&db, "alice", id, tag.id, true, adding)
            .await
            .unwrap(),
        "The session is tagged ui."
    );
    assert!(tags_of(&db, id).await.is_empty());

    add_to_session(&db, "alice", id, "ui").await.unwrap();
    assert!(matches!(
        agent_remove(&db, "alice", id, "ui").await.unwrap(),
        AgentTagging::Instructed(_)
    ));
    assert_eq!(tags_of(&db, id).await, ["ui"]);
    set_on_session(&db, "alice", id, tag.id, false, Uuid::now_v7())
        .await
        .unwrap();
    assert!(tags_of(&db, id).await.is_empty());

    // Another owner's tag, or one deleted before approval, isn't carried out.
    assert!(
        set_on_session(&db, "bob", id, tag.id, true, Uuid::now_v7())
            .await
            .is_err()
    );
    remove(&db, "alice", tag.id).await.unwrap();
    let err = set_on_session(&db, "alice", id, tag.id, true, Uuid::now_v7())
        .await
        .unwrap_err();
    assert!(err.contains("deleted"), "{err}");
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn merging_keeps_both_tags_instructions(db: PgPool) {
    let from = create(&db, "alice", "a", &[], Some("From a."))
        .await
        .unwrap();
    let into = create(&db, "alice", "b", &[], Some("From b."))
        .await
        .unwrap();
    let (merged, _) = merge(&db, "alice", from.id, into.id).await.unwrap();
    assert_eq!(merged.instructions.as_deref(), Some("From b.\n\nFrom a."));
    let label = create(&db, "alice", "c", &[], None).await.unwrap();
    let (merged, _) = merge(&db, "alice", merged.id, label.id).await.unwrap();
    assert_eq!(merged.instructions.as_deref(), Some("From b.\n\nFrom a."));
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_merge_whose_instructions_would_be_too_long_changes_nothing(db: PgPool) {
    // The two blank lines between them count: exactly the limit merges, a byte more doesn't.
    let half = MAX_INSTRUCTIONS / 2 - 1;
    let a = create(&db, "alice", "a", &[], Some(&"a".repeat(half)))
        .await
        .unwrap();
    let b = create(&db, "alice", "b", &[], Some(&"b".repeat(half + 1)))
        .await
        .unwrap();
    let c = create(&db, "alice", "c", &[], Some(&"c".repeat(half)))
        .await
        .unwrap();
    let id = session(&db, "alice", &[]).await;
    add_to_session(&db, "alice", id, "b").await.unwrap();

    assert!(matches!(
        merge(&db, "alice", b.id, c.id).await,
        Err(TagError::Invalid(_))
    ));
    assert_eq!(list(&db, "alice").await.unwrap().len(), 3);
    assert_eq!(tags_of(&db, id).await, ["b"]);

    let (merged, _) = merge(&db, "alice", a.id, c.id).await.unwrap();
    assert_eq!(merged.instructions.unwrap().len(), MAX_INSTRUCTIONS);
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_new_tag_isnt_swapped_for_one_with_instructions_made_meanwhile(db: PgPool) {
    let id = session(&db, "alice", &[]).await;
    create(&db, "alice", "photos", &[], Some("Use Immich's API."))
        .await
        .unwrap();
    let err = create_on_session(&db, "alice", id, "Photos", Uuid::now_v7())
        .await
        .unwrap_err();
    assert!(err.contains("instructions"), "{err}");
    assert!(tags_of(&db, id).await.is_empty());
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn a_new_tag_settings_creates_at_the_same_moment_is_used(db: PgPool) {
    let id = session(&db, "alice", &[]).await;
    // Settings creating the tag, not yet committed, without the owner's lock.
    let mut tx = db.begin().await.unwrap();
    let made = Uuid::now_v7();
    sqlx::query("insert into tags (id, owner, name) values ($1, 'alice', 'photos')")
        .bind(made)
        .execute(&mut *tx)
        .await
        .unwrap();
    let pool = db.clone();
    let approving = tokio::spawn(async move {
        create_on_session(&pool, "alice", id, "Photos", Uuid::now_v7()).await
    });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(
        !approving.is_finished(),
        "the insert didn't wait for Settings'"
    );
    tx.commit().await.unwrap();

    let said = approving.await.unwrap().unwrap();
    assert!(said.contains("meanwhile"), "{said}");
    assert_eq!(tags_of(&db, id).await, ["photos"]);
    assert_eq!(list(&db, "alice").await.unwrap()[0].id, made);
}

#[test]
fn a_rule_can_name_a_repository_off_github() {
    let checked = |rule: &str| check_rules(&[rule.to_owned()]);
    for good in [
        "immich-app/*",
        "Git.Example.com/some_one/r.js",
        "git.example.com/*/*",
        "*/o/r",
    ] {
        assert_eq!(checked(good).unwrap(), [good.to_ascii_lowercase()]);
    }
    for bad in [
        "o",
        "some_one/r",
        "git.example.com/o/r/x",
        "git.example.com:443/o/r",
        "https://git.example.com/o/r",
        "git.example.com//r",
    ] {
        assert!(checked(bad).is_err(), "{bad}");
    }
}
