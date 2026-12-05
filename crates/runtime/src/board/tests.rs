use std::sync::Mutex;

use serde_json::json;
use sloppod_contracts::{Grant, capability};
use sloppod_protocol::api::{ReviewPolicy, SessionKind};

use super::*;

/// GitHub as far as the board reads it: the files each branch changes, against any base.
#[derive(Default)]
struct Fake {
    files: Mutex<HashMap<String, Vec<String>>>,
    compared: Mutex<Vec<(String, String)>>,
    /// How many comparisons fail before they work.
    failing: Mutex<u32>,
    /// Branches GitHub says are gone.
    gone: Mutex<BTreeSet<String>>,
}

impl Fake {
    fn changes(&self, branch: &str, files: &[&str]) {
        self.files.lock().unwrap().insert(
            branch.to_owned(),
            files.iter().map(|f| (*f).to_owned()).collect(),
        );
    }
}

#[async_trait]
impl Source for Fake {
    async fn default_branch(&self, _: &str) -> anyhow::Result<String> {
        Ok("main".into())
    }

    async fn changed_paths(
        &self,
        _: &str,
        base: &str,
        head: &str,
    ) -> anyhow::Result<Option<Vec<String>>> {
        self.compared
            .lock()
            .unwrap()
            .push((base.to_owned(), head.to_owned()));
        let mut failing = self.failing.lock().unwrap();
        if *failing > 0 {
            *failing -= 1;
            anyhow::bail!("GitHub is down");
        }
        Ok(self.files.lock().unwrap().get(head).cloned())
    }

    async fn branch_sha(&self, _: &str, _: &str) -> anyhow::Result<String> {
        Ok("abc".into())
    }

    async fn branch_exists(&self, _: &str, branch: &str) -> anyhow::Result<bool> {
        Ok(!self.gone.lock().unwrap().contains(branch))
    }
}

async fn session(db: &PgPool, title: &str, grants: &[Grant]) -> db::SessionRow {
    let id = Uuid::now_v7();
    db::insert_session(
        db,
        db::NewSessionRow {
            id,
            owner: "dev",
            title,
            custom_title: true,
            pending_prompt: "",
            agent: "claude-code",
            kind: SessionKind::Work,
            review: ReviewPolicy::Off,
            model: None,
            repo: Some("o/r"),
            grants,
        },
    )
    .await
    .unwrap()
}

fn hub(db: &PgPool) -> Arc<Hub> {
    Arc::new(Hub::new(Arc::new(crate::store::PgStore(db.clone()))))
}

/// What's waiting for the session's agent, which has none here, as text.
async fn told(db: &PgPool, id: Uuid) -> Vec<String> {
    db::queues(db)
        .await
        .unwrap()
        .into_iter()
        .filter(|(session, _)| *session == id)
        .flat_map(|(_, queue)| queue)
        .map(|message| message.to_string())
        .filter(|text| text.contains("overlaps other sessions"))
        .collect()
}

fn files(names: &[&str]) -> Vec<String> {
    names.iter().map(|n| (*n).to_owned()).collect()
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn posts_go_away_with_their_work(db: PgPool) {
    let a = session(&db, "a", &[]).await;
    let b = session(&db, "b", &[]).await;
    db::post_session_started(&db, "dev", "O/R", a.id, None)
        .await
        .unwrap();
    db::post_branch(&db, "dev", "o/r", a.id, "sloppod/a", "main", &files(&["x"]))
        .await
        .unwrap();
    db::post_branch(&db, "dev", "o/r", b.id, "sloppod/b", "main", &files(&["y"]))
        .await
        .unwrap();
    let pull = db::PullSeen {
        owner: "dev",
        repo: "o/r",
        session: a.id,
        number: 7,
        branch: "sloppod/a",
        base: "main",
        state: "OPEN",
    };
    assert_eq!(db::post_pull(&db, &pull).await.unwrap(), None, "new");
    let before = db::post_pull(&db, &pull).await.unwrap().unwrap();
    assert_eq!(before.base.as_deref(), Some("main"));
    assert_eq!(
        db::board_pull_base(&db, "o/r", "sloppod/a").await.unwrap(),
        Some("main".into())
    );
    let kinds = |posts: Vec<db::BoardPost>| -> Vec<(String, Uuid)> {
        posts.into_iter().map(|p| (p.kind, p.session_id)).collect()
    };
    assert_eq!(
        kinds(db::board_posts(&db, "dev", "o/r").await.unwrap()),
        [
            ("session".into(), a.id),
            ("branch".into(), a.id),
            ("branch".into(), b.id),
            ("pull_request".into(), a.id),
        ]
    );
    assert!(
        db::board_posts(&db, "else", "o/r")
            .await
            .unwrap()
            .is_empty(),
        "the owner's own"
    );
    assert_eq!(
        db::board_repos(&db, "dev").await.unwrap(),
        [("o/r".into(), 2)]
    );

    // Merged: the pull request and its branch go; the session's post stays while the session does.
    db::post_pull(
        &db,
        &db::PullSeen {
            state: "MERGED",
            ..pull
        },
    )
    .await
    .unwrap();
    assert_eq!(
        kinds(db::board_posts(&db, "dev", "o/r").await.unwrap()),
        [("session".into(), a.id), ("branch".into(), b.id)]
    );
    // A branch that changes nothing has no post, until it changes something again.
    db::post_branch(&db, "dev", "o/r", b.id, "sloppod/b", "main", &[])
        .await
        .unwrap();
    assert_eq!(db::board_posts(&db, "dev", "o/r").await.unwrap().len(), 1);
    db::post_branch(&db, "dev", "o/r", b.id, "sloppod/b", "main", &files(&["z"]))
        .await
        .unwrap();
    assert_eq!(db::board_posts(&db, "dev", "o/r").await.unwrap().len(), 2);
    db::end_branch_post(&db, "o/r", "sloppod/b").await.unwrap();
    assert_eq!(db::board_posts(&db, "dev", "o/r").await.unwrap().len(), 1);

    // The session ends: its posts go.
    db::mark_deleted(&db, a.id).await.unwrap();
    assert!(db::board_posts(&db, "dev", "o/r").await.unwrap().is_empty());
    assert!(db::board_repos(&db, "dev").await.unwrap().is_empty());
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_push_that_shares_files_with_another_branch_is_told_once(db: PgPool) {
    let (hub, fake) = (hub(&db), Fake::default());
    let theirs = session(&db, "theirs", &[]).await;
    let ours = session(&db, "ours", &[]).await;
    let apart = session(&db, "apart", &[]).await;
    fake.changes("sloppod/theirs", &["src/api.rs", "src/db.rs"]);
    branch_changed(&db, &hub, &fake, &theirs, "o/r", "sloppod/theirs", None)
        .await
        .unwrap();
    db::post_pull(
        &db,
        &db::PullSeen {
            owner: "dev",
            repo: "o/r",
            session: theirs.id,
            number: 12,
            branch: "sloppod/theirs",
            base: "main",
            state: "OPEN",
        },
    )
    .await
    .unwrap();
    assert!(
        told(&db, theirs.id).await.is_empty(),
        "nothing to overlap yet"
    );

    // A session whose branch shares nothing hears nothing.
    fake.changes("sloppod/apart", &["docs/readme.md"]);
    branch_changed(&db, &hub, &fake, &apart, "o/r", "sloppod/apart", None)
        .await
        .unwrap();
    assert!(told(&db, apart.id).await.is_empty());

    // One that shares a file is told who, which files, the branch and its pull request.
    fake.changes("sloppod/ours", &["src/db.rs", "src/main.rs"]);
    branch_changed(&db, &hub, &fake, &ours, "o/r", "sloppod/ours", None)
        .await
        .unwrap();
    let notices = told(&db, ours.id).await;
    assert_eq!(notices.len(), 1, "{notices:?}");
    let notice = &notices[0];
    assert!(notice.contains(&theirs.id.to_string()), "{notice}");
    assert!(notice.contains("`src/db.rs`"), "{notice}");
    assert!(
        !notice.contains("src/api.rs"),
        "only what's shared: {notice}"
    );
    assert!(notice.contains("`sloppod/theirs`"), "{notice}");
    assert!(notice.contains("o/r#12"), "{notice}");
    assert!(notice.contains("propose_stack"), "{notice}");
    assert!(
        told(&db, theirs.id).await.is_empty(),
        "the other isn't told"
    );
    assert!(told(&db, apart.id).await.is_empty());

    // Pushing again with the same overlap tells nothing new; another shared file does.
    branch_changed(&db, &hub, &fake, &ours, "o/r", "sloppod/ours", None)
        .await
        .unwrap();
    assert_eq!(told(&db, ours.id).await.len(), 1);
    fake.changes("sloppod/ours", &["src/api.rs", "src/db.rs"]);
    branch_changed(&db, &hub, &fake, &ours, "o/r", "sloppod/ours", None)
        .await
        .unwrap();
    assert_eq!(told(&db, ours.id).await.len(), 2);

    // Once their pull request has merged, their work is gone from the board.
    db::post_pull(
        &db,
        &db::PullSeen {
            owner: "dev",
            repo: "o/r",
            session: theirs.id,
            number: 12,
            branch: "sloppod/theirs",
            base: "main",
            state: "MERGED",
        },
    )
    .await
    .unwrap();
    let late = session(&db, "late", &[]).await;
    fake.changes("sloppod/late", &["src/db.rs"]);
    branch_changed(&db, &hub, &fake, &late, "o/r", "sloppod/late", None)
        .await
        .unwrap();
    let notices = told(&db, late.id).await;
    assert_eq!(notices.len(), 1, "it still overlaps ours");
    assert!(!notices[0].contains(&theirs.id.to_string()));
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn sessions_in_one_tree_are_no_overlap(db: PgPool) {
    let (hub, fake) = (hub(&db), Fake::default());
    let parent = session(&db, "parent", &[]).await;
    let child = session(&db, "child", &[]).await;
    db::set_parent(&db, child.id, parent.id).await.unwrap();
    fake.changes("sloppod/parent", &["f"]);
    fake.changes("sloppod/parent-child", &["f"]);
    branch_changed(&db, &hub, &fake, &parent, "o/r", "sloppod/parent", None)
        .await
        .unwrap();
    branch_changed(
        &db,
        &hub,
        &fake,
        &child,
        "o/r",
        "sloppod/parent-child",
        None,
    )
    .await
    .unwrap();
    assert!(told(&db, child.id).await.is_empty());
    assert!(told(&db, parent.id).await.is_empty());
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_pull_request_is_compared_against_its_base(db: PgPool) {
    let (hub, fake) = (hub(&db), Fake::default());
    let ours = session(&db, "ours", &[]).await;
    fake.changes("sloppod/ours", &["f"]);
    let seen = db::PullSeen {
        owner: "dev",
        repo: "o/r",
        session: ours.id,
        number: 3,
        branch: "sloppod/ours",
        base: "sloppod/theirs",
        state: "OPEN",
    };
    pull_seen(&db, &hub, &fake, &seen).await.unwrap();
    pull_seen(&db, &hub, &fake, &seen).await.unwrap();
    // A later push reads the branch against its pull request's base too.
    branch_changed(&db, &hub, &fake, &ours, "o/r", "sloppod/ours", None)
        .await
        .unwrap();
    pull_seen(
        &db,
        &hub,
        &fake,
        &db::PullSeen {
            base: "main",
            ..seen
        },
    )
    .await
    .unwrap();
    assert_eq!(
        *fake.compared.lock().unwrap(),
        [
            ("sloppod/theirs".into(), "sloppod/ours".into()),
            ("sloppod/theirs".into(), "sloppod/ours".into()),
            ("main".into(), "sloppod/ours".into()),
        ],
        "once when first seen, after the push, and when its base moved"
    );
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_session_on_an_item_next_to_an_active_one_is_told(db: PgPool) {
    let hub = hub(&db);
    let actor = crate::work::Actor {
        user: "dev",
        session: None,
    };
    let graph = crate::work::create_graph(&db, "dev", "g").await.unwrap();
    let item = |title: &str, parent_id: Option<Uuid>| crate::work::NewItem {
        title: title.into(),
        description: String::new(),
        parent_id,
        after: None,
    };
    let parent = crate::work::create_item(&db, actor, graph.id, &item("feature", None))
        .await
        .unwrap();
    let first =
        crate::work::create_item(&db, actor, graph.id, &item("first step", Some(parent.id)))
            .await
            .unwrap();
    let second =
        crate::work::create_item(&db, actor, graph.id, &item("second step", Some(parent.id)))
            .await
            .unwrap();
    let elsewhere = crate::work::create_item(&db, actor, graph.id, &item("elsewhere", None))
        .await
        .unwrap();
    let grant = Grant::new(
        capability::WORK,
        json!({"graph": graph.id, "name": "g", "level": "track"}),
    );

    let theirs = session(&db, "theirs", std::slice::from_ref(&grant)).await;
    crate::work::claim(&db, actor, first.id, theirs.id)
        .await
        .unwrap();
    session_started(&db, &hub, &theirs, Some(first.id))
        .await
        .unwrap();
    assert!(told(&db, theirs.id).await.is_empty());

    // On an unrelated item: nothing.
    let apart = session(&db, "apart", std::slice::from_ref(&grant)).await;
    crate::work::claim(&db, actor, elsewhere.id, apart.id)
        .await
        .unwrap();
    session_started(&db, &hub, &apart, Some(elsewhere.id))
        .await
        .unwrap();
    assert!(told(&db, apart.id).await.is_empty());

    // On a sibling, without a grant of the graph: nothing either, since the item is the graph's to tell.
    let blind = session(&db, "blind", &[]).await;
    session_started(&db, &hub, &blind, Some(second.id))
        .await
        .unwrap();
    assert!(told(&db, blind.id).await.is_empty());

    // On a sibling, with one: told of the session on the first step.
    let ours = session(&db, "ours", std::slice::from_ref(&grant)).await;
    crate::work::claim(&db, actor, second.id, ours.id)
        .await
        .unwrap();
    session_started(&db, &hub, &ours, Some(second.id))
        .await
        .unwrap();
    let notices = told(&db, ours.id).await;
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert!(
        notices[0].contains(&theirs.id.to_string()),
        "{}",
        notices[0]
    );
    assert!(notices[0].contains("first step"), "{}", notices[0]);
    assert!(
        notices[0].contains("part of the same item"),
        "{}",
        notices[0]
    );
    assert!(
        told(&db, theirs.id).await.is_empty(),
        "the other isn't told"
    );

    // Linking itself to the item again tells nothing new.
    session_linked(&db, &hub, &ours, second.id).await.unwrap();
    assert_eq!(told(&db, ours.id).await.len(), 1);

    // An item blocked by the active one is next to it too.
    let blocked = crate::work::create_item(&db, actor, graph.id, &item("after", None))
        .await
        .unwrap();
    crate::work::add_block(&db, actor, first.id, blocked.id)
        .await
        .unwrap();
    let after = session(&db, "after", std::slice::from_ref(&grant)).await;
    session_linked(&db, &hub, &after, blocked.id).await.unwrap();
    let notices = told(&db, after.id).await;
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert!(notices[0].contains("which blocks yours"), "{}", notices[0]);
}

#[test]
fn the_notice_names_the_other_session_its_branch_and_what_they_share() {
    let id = Uuid::nil();
    let item = Uuid::max();
    let text = notice(
        "o/r",
        &[Other {
            id,
            title: "Autopilot view".into(),
            item: Some((item, "Move autopilot".into())),
            blocks: None,
            branches: vec![
                ("sloppod/abc".into(), Some(591)),
                ("sloppod/abc-2".into(), None),
            ],
            files: files(&["ui/src/a.svelte"]),
        }],
    );
    assert_eq!(
        text.lines().take(2).collect::<Vec<_>>(),
        [
            "sloppod: your work on o/r overlaps other sessions' work there:",
            &format!(
                "- session \"Autopilot view\" ({id}), on the work item \"Move autopilot\" ({item}), also changes \
                 `ui/src/a.svelte`, on `sloppod/abc` (pull request o/r#591, https://github.com/o/r/pull/591) and \
                 `sloppod/abc-2` (no pull request yet)."
            ),
        ]
    );
    let many: Vec<String> = (0..25).map(|i| format!("f{i}")).collect();
    assert!(code_list(&many).ends_with("`f19`, and 5 more"));
}

#[test]
fn proposals_name_the_branches_they_would_open_from() {
    assert_eq!(
        proposed_branches(
            "github.pr.create",
            &json!({"repo": "o/r", "head": "s", "base": "main"})
        ),
        [("s".to_owned(), "main".to_owned())]
    );
    assert_eq!(
        proposed_branches(
            "github.stack.create",
            &json!({"repo": "o/r", "base": "main", "pull_requests": [{"head": "s-1"}, {"head": "s-2"}]})
        ),
        [
            ("s-1".to_owned(), "main".to_owned()),
            ("s-2".to_owned(), "s-1".to_owned())
        ]
    );
    assert!(proposed_branches("github.issue.create", &json!({})).is_empty());
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_pull_requests_branch_is_read_again_until_reading_it_works(db: PgPool) {
    let (hub, fake) = (hub(&db), Fake::default());
    let ours = session(&db, "ours", &[]).await;
    fake.changes("sloppod/ours", &["f"]);
    *fake.failing.lock().unwrap() = 1;
    let seen = db::PullSeen {
        owner: "dev",
        repo: "o/r",
        session: ours.id,
        number: 3,
        branch: "sloppod/ours",
        base: "main",
        state: "OPEN",
    };
    assert!(pull_seen(&db, &hub, &fake, &seen).await.is_err());
    assert!(
        db::board_posts(&db, "dev", "o/r")
            .await
            .unwrap()
            .iter()
            .all(|p| p.kind != "branch")
    );
    pull_seen(&db, &hub, &fake, &seen).await.unwrap();
    pull_seen(&db, &hub, &fake, &seen).await.unwrap();
    assert_eq!(
        fake.compared.lock().unwrap().len(),
        2,
        "not again once it worked"
    );
    let posts = db::board_posts(&db, "dev", "o/r").await.unwrap();
    let branch = posts.iter().find(|p| p.kind == "branch").unwrap();
    assert_eq!(branch.files, ["f"]);
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_deleted_branch_goes_only_once_github_says_it_is_gone(db: PgPool) {
    let (hub, fake) = (hub(&db), Fake::default());
    let ours = session(&db, "ours", &[]).await;
    db::post_branch(
        &db,
        "dev",
        "o/r",
        ours.id,
        "sloppod/ours",
        "main",
        &files(&["f"]),
    )
    .await
    .unwrap();
    let deletion = Pushed {
        owner: "dev".into(),
        credential: None,
        session: ours.id,
        repo: "o/r".into(),
        branch: "sloppod/ours".into(),
        sha: "0".repeat(40),
    };
    // GitHub refused the deletion: the branch is still there.
    push_landing(&db, &hub, &fake, &deletion, Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(db::board_posts(&db, "dev", "o/r").await.unwrap().len(), 1);
    fake.gone.lock().unwrap().insert("sloppod/ours".into());
    push_landing(&db, &hub, &fake, &deletion, Duration::ZERO)
        .await
        .unwrap();
    assert!(db::board_posts(&db, "dev", "o/r").await.unwrap().is_empty());

    // A push is read once it has landed, not before.
    let push = Pushed {
        sha: "def".into(),
        ..deletion
    };
    fake.changes("sloppod/ours", &["f"]);
    push_landing(&db, &hub, &fake, &push, Duration::ZERO)
        .await
        .unwrap();
    assert!(fake.compared.lock().unwrap().is_empty());
    push_landing(
        &db,
        &hub,
        &fake,
        &Pushed {
            sha: "abc".into(),
            ..push
        },
        Duration::ZERO,
    )
    .await
    .unwrap();
    assert_eq!(db::board_posts(&db, "dev", "o/r").await.unwrap().len(), 1);
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn an_item_handed_back_leaves_the_board(db: PgPool) {
    let (hub, fake) = (hub(&db), Fake::default());
    let actor = crate::work::Actor {
        user: "dev",
        session: None,
    };
    let graph = crate::work::create_graph(&db, "dev", "g").await.unwrap();
    let item = crate::work::create_item(
        &db,
        actor,
        graph.id,
        &crate::work::NewItem {
            title: "the feature".into(),
            description: String::new(),
            parent_id: None,
            after: None,
        },
    )
    .await
    .unwrap();
    let grant = Grant::new(
        capability::WORK,
        json!({"graph": graph.id, "name": "g", "level": "track"}),
    );
    let theirs = session(&db, "theirs", std::slice::from_ref(&grant)).await;
    let link = crate::work::claim(&db, actor, item.id, theirs.id)
        .await
        .unwrap();
    session_started(&db, &hub, &theirs, Some(item.id))
        .await
        .unwrap();
    fake.changes("sloppod/theirs", &["f"]);
    branch_changed(&db, &hub, &fake, &theirs, "o/r", "sloppod/theirs", None)
        .await
        .unwrap();
    let item_on_board = |posts: Vec<db::BoardPost>| posts.iter().find_map(|p| p.item_id);
    assert_eq!(
        item_on_board(db::board_posts(&db, "dev", "o/r").await.unwrap()),
        Some(item.id)
    );

    crate::work::remove_link(&db, actor, link.id).await.unwrap();
    assert_eq!(
        item_on_board(db::board_posts(&db, "dev", "o/r").await.unwrap()),
        None
    );
    let ours = session(&db, "ours", std::slice::from_ref(&grant)).await;
    fake.changes("sloppod/ours", &["f"]);
    branch_changed(&db, &hub, &fake, &ours, "o/r", "sloppod/ours", None)
        .await
        .unwrap();
    let notices = told(&db, ours.id).await;
    assert_eq!(notices.len(), 1);
    assert!(!notices[0].contains("the feature"), "{}", notices[0]);
}
