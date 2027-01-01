use std::sync::Mutex;

use async_trait::async_trait;
use serde_json::json;
use sloppod_contracts::forge::Comparison;
use sloppod_contracts::{Error, Grant, Manifest, Result, capability};
use sloppod_protocol::api::{ReviewPolicy, SessionKind};

use super::*;

/// GitHub as far as the board reads it: the files each branch changes, against any base.
#[derive(Default)]
struct Fake {
    files: Mutex<HashMap<String, Vec<String>>>,
    compared: Mutex<Vec<(String, String)>>,
    /// How many comparisons fail before they work.
    failing: Mutex<u32>,
    /// How many reads of the default branch fail before they work.
    default_failing: Mutex<u32>,
    /// Branches GitHub says are gone.
    gone: Mutex<BTreeSet<String>>,
    /// The base of each branch's open pull request on GitHub.
    pulls: Mutex<HashMap<String, String>>,
    /// Each lookup of an open pull request's base: the branch and the pull request the grant named.
    looked_up: Mutex<Vec<(String, Option<u64>)>>,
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
impl Forge for Fake {
    fn manifest(&self) -> Manifest {
        Manifest::builtin("fake")
    }

    async fn compare(&self, _: &str, _: &str, _: &str) -> Result<Option<Comparison>> {
        unreachable!("the board reads which files changed, not how")
    }

    async fn descends_from(&self, _: &str, _: &str, _: &str) -> Result<Option<bool>> {
        unreachable!("the push guard asks this, not the board")
    }

    async fn default_branch(&self, _: &str) -> Result<String> {
        let mut failing = self.default_failing.lock().unwrap();
        if *failing > 0 {
            *failing -= 1;
            return Err(Error::new("GitHub is down"));
        }
        Ok("main".into())
    }

    async fn changed_paths(&self, _: &str, base: &str, head: &str) -> Result<Option<Vec<String>>> {
        self.compared
            .lock()
            .unwrap()
            .push((base.to_owned(), head.to_owned()));
        let mut failing = self.failing.lock().unwrap();
        if *failing > 0 {
            *failing -= 1;
            return Err(Error::new("GitHub is down"));
        }
        Ok(self.files.lock().unwrap().get(head).cloned())
    }

    async fn branch_sha(&self, _: &str, _: &str) -> Result<String> {
        Ok("abc".into())
    }

    async fn branch_exists(&self, _: &str, branch: &str) -> Result<bool> {
        Ok(!self.gone.lock().unwrap().contains(branch))
    }

    async fn open_pull_base(
        &self,
        _: &str,
        branch: &str,
        pull: Option<u64>,
    ) -> Result<Option<String>> {
        self.looked_up
            .lock()
            .unwrap()
            .push((branch.to_owned(), pull));
        Ok(self.pulls.lock().unwrap().get(branch).cloned())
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
    Arc::new(Hub::new(Arc::new(sloppod_db::store::PgStore(db.clone()))))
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

#[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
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

#[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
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

#[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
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

#[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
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

#[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
async fn a_session_on_an_item_next_to_an_active_one_is_told(db: PgPool) {
    let hub = hub(&db);
    let actor = sloppod_work::Actor {
        user: "dev",
        session: None,
    };
    let graph = sloppod_work::create_graph(&db, "dev", "g").await.unwrap();
    let item = |title: &str, parent_id: Option<Uuid>| sloppod_work::NewItem {
        title: title.into(),
        description: String::new(),
        parent_id,
        after: None,
    };
    let parent = sloppod_work::create_item(&db, actor, graph.id, &item("feature", None))
        .await
        .unwrap();
    let first =
        sloppod_work::create_item(&db, actor, graph.id, &item("first step", Some(parent.id)))
            .await
            .unwrap();
    let second =
        sloppod_work::create_item(&db, actor, graph.id, &item("second step", Some(parent.id)))
            .await
            .unwrap();
    let elsewhere = sloppod_work::create_item(&db, actor, graph.id, &item("elsewhere", None))
        .await
        .unwrap();
    let grant = Grant::new(
        capability::WORK,
        json!({"graph": graph.id, "name": "g", "level": "track"}),
    );

    let theirs = session(&db, "theirs", std::slice::from_ref(&grant)).await;
    sloppod_work::claim(&db, actor, first.id, theirs.id)
        .await
        .unwrap();
    session_started(&db, &hub, &theirs, Some(first.id))
        .await
        .unwrap();
    assert!(told(&db, theirs.id).await.is_empty());

    // On an unrelated item: nothing.
    let apart = session(&db, "apart", std::slice::from_ref(&grant)).await;
    sloppod_work::claim(&db, actor, elsewhere.id, apart.id)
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
    sloppod_work::claim(&db, actor, second.id, ours.id)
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
    let blocked = sloppod_work::create_item(&db, actor, graph.id, &item("after", None))
        .await
        .unwrap();
    sloppod_work::add_block(&db, actor, first.id, blocked.id, None)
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

#[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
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

#[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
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
        granted: None,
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

#[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
async fn a_granted_branch_is_read_against_its_pull_requests_base(db: PgPool) {
    let (hub, fake) = (hub(&db), Fake::default());
    let ours = session(&db, "ours", &[]).await;
    fake.changes("renovate/x", &["Cargo.lock"]);
    fake.pulls
        .lock()
        .unwrap()
        .insert("renovate/x".into(), "release".into());
    let push = Pushed {
        owner: "dev".into(),
        credential: None,
        session: ours.id,
        repo: "o/r".into(),
        branch: "renovate/x".into(),
        sha: "abc".into(),
        granted: Some(Granted { pull: Some(640) }),
    };
    push_landing(&db, &hub, &fake, &push, Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(
        *fake.looked_up.lock().unwrap(),
        vec![("renovate/x".to_owned(), Some(640))]
    );
    assert_eq!(
        fake.compared.lock().unwrap().pop(),
        Some(("release".into(), "renovate/x".into()))
    );

    // With no open pull request, the default branch.
    fake.pulls.lock().unwrap().clear();
    push_landing(&db, &hub, &fake, &push, Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(
        fake.compared.lock().unwrap().pop(),
        Some(("main".into(), "renovate/x".into()))
    );

    // The board's own post of its pull request needs no lookup.
    db::post_pull(
        &db,
        &db::PullSeen {
            owner: "dev",
            repo: "o/r",
            session: ours.id,
            number: 640,
            branch: "renovate/x",
            base: "next",
            state: "OPEN",
        },
    )
    .await
    .unwrap();
    push_landing(&db, &hub, &fake, &push, Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(fake.looked_up.lock().unwrap().len(), 2);
    assert_eq!(
        fake.compared.lock().unwrap().pop(),
        Some(("next".into(), "renovate/x".into()))
    );

    // A branch that's only the session's own work isn't looked up.
    fake.changes("sloppod/ours", &["f"]);
    push_landing(
        &db,
        &hub,
        &fake,
        &Pushed {
            branch: "sloppod/ours".into(),
            granted: None,
            ..push
        },
        Duration::ZERO,
    )
    .await
    .unwrap();
    assert_eq!(fake.looked_up.lock().unwrap().len(), 2);
}

#[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
async fn an_item_handed_back_leaves_the_board(db: PgPool) {
    let (hub, fake) = (hub(&db), Fake::default());
    let actor = sloppod_work::Actor {
        user: "dev",
        session: None,
    };
    let graph = sloppod_work::create_graph(&db, "dev", "g").await.unwrap();
    let item = sloppod_work::create_item(
        &db,
        actor,
        graph.id,
        &sloppod_work::NewItem {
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
    let link = sloppod_work::claim(&db, actor, item.id, theirs.id)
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

    sloppod_work::remove_link(&db, actor, link.id)
        .await
        .unwrap();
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

fn repo_grant(branch: &str) -> Grant {
    Grant::new(
        capability::REPO,
        json!({"repo": "o/r", "access": "rw", "branch": branch}),
    )
}

/// The plans waiting for the session's agent, as text.
async fn plans_told(db: &PgPool, id: Uuid) -> Vec<String> {
    db::queues(db)
        .await
        .unwrap()
        .into_iter()
        .filter(|(session, _)| *session == id)
        .flat_map(|(_, queue)| queue)
        .map(|message| {
            message["blocks"][0]["text"]
                .as_str()
                .unwrap_or_default()
                .to_owned()
        })
        .filter(|text| text.contains(" plan "))
        .collect()
}

async fn plan(
    db: &PgPool,
    hub: &Arc<Hub>,
    session: &db::SessionRow,
    arguments: Value,
) -> std::result::Result<String, String> {
    call(db, hub, session, POST_PLAN, &arguments).await
}

fn plan_id(answer: &str) -> String {
    answer
        .split_whitespace()
        .nth(2)
        .expect("Posted plan <id> …")
        .to_owned()
}

#[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
async fn a_plan_reaches_the_sessions_whose_files_it_touches(db: PgPool) {
    let (hub, fake) = (hub(&db), Fake::default());
    let poster = session(&db, "poster", &[repo_grant("sloppod/poster")]).await;
    let near = session(&db, "near", &[repo_grant("sloppod/near")]).await;
    let apart = session(&db, "apart", &[repo_grant("sloppod/apart")]).await;
    fake.changes("sloppod/near", &["src/api/routes.rs"]);
    fake.changes("sloppod/apart", &["docs/guide.md", "src/apiary.rs"]);
    for (s, branch) in [(&near, "sloppod/near"), (&apart, "sloppod/apart")] {
        branch_changed(&db, &hub, &fake, s, "o/r", branch, None)
            .await
            .unwrap();
    }

    let answer = plan(
        &db,
        &hub,
        &poster,
        json!({"what": "Moving the API routes into one module.\nRename `routes()`.", "paths": ["./src/api/"]}),
    )
    .await
    .unwrap();
    assert!(answer.contains("\"near\""), "{answer}");
    assert!(!answer.contains("\"apart\""), "{answer}");
    let id = plan_id(&answer);
    let told = plans_told(&db, near.id).await;
    assert_eq!(told.len(), 1, "{told:?}");
    for part in [
        "\"poster\"",
        &id,
        "`src/api/routes.rs`, which your work changes",
        "> Rename `routes()`.",
        "authorizes nothing",
    ] {
        assert!(told[0].contains(part), "{part}: {}", told[0]);
    }
    assert!(plans_told(&db, apart.id).await.is_empty(), "nothing shared");
    assert!(plans_told(&db, poster.id).await.is_empty());

    // A session whose work comes to overlap it later hears of it then, once.
    let late = session(&db, "late", &[repo_grant("sloppod/late")]).await;
    fake.changes("sloppod/late", &["src/api/auth.rs"]);
    for _ in 0..2 {
        branch_changed(&db, &hub, &fake, &late, "o/r", "sloppod/late", None)
            .await
            .unwrap();
    }
    assert_eq!(plans_told(&db, late.id).await.len(), 1);
    // Not the poster's own sub-session, which its parent coordinates.
    let child = session(&db, "child", &[repo_grant("sloppod/poster-child")]).await;
    db::set_parent(&db, child.id, poster.id).await.unwrap();
    fake.changes("sloppod/poster-child", &["src/api/routes.rs"]);
    branch_changed(
        &db,
        &hub,
        &fake,
        &child,
        "o/r",
        "sloppod/poster-child",
        None,
    )
    .await
    .unwrap();
    assert!(plans_told(&db, child.id).await.is_empty());

    // Changed: told again. Only its own session may change or withdraw it.
    assert!(
        plan(
            &db,
            &hub,
            &near,
            json!({"id": id, "what": "mine now", "paths": ["x"]})
        )
        .await
        .is_err()
    );
    plan(
        &db,
        &hub,
        &poster,
        json!({"id": id, "what": "Moving them into `src/api/mod.rs`."}),
    )
    .await
    .unwrap();
    let told = plans_told(&db, near.id).await;
    assert_eq!(told.len(), 2, "{told:?}");
    assert!(told[1].contains("changed its plan"), "{}", told[1]);
    assert!(
        call(&db, &hub, &near, WITHDRAW_PLAN, &json!({"id": id}))
            .await
            .is_err()
    );

    // The board shows it, and search finds it by its words and by path.
    let search = |arguments: Value| {
        let (db, hub, near) = (&db, &hub, &near);
        async move { call(db, hub, near, SEARCH_BOARD, &arguments).await.unwrap() }
    };
    let all = search(json!({})).await;
    assert!(all.contains(&format!("plan {id}")), "{all}");
    assert!(
        all.contains("branch `sloppod/apart`"),
        "sloppod's own too: {all}"
    );
    assert!(search(json!({"query": "SRC/API/MOD"})).await.contains(&id));
    let by_path = search(json!({"path": "src/api"})).await;
    assert!(
        by_path.contains(&id) && !by_path.contains("sloppod/apart"),
        "{by_path}"
    );
    assert!(
        call(
            &db,
            &hub,
            &near,
            SEARCH_BOARD,
            &json!({"repo": "else/where"})
        )
        .await
        .is_err(),
        "a repository it doesn't hold"
    );

    // Withdrawn: the sessions it reached hear so, and it's gone.
    call(&db, &hub, &poster, WITHDRAW_PLAN, &json!({"id": id}))
        .await
        .unwrap();
    let told = plans_told(&db, near.id).await;
    assert!(told[2].contains("withdrew its plan"), "{}", told[2]);
    assert!(!search(json!({})).await.contains(&id));
}

#[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
async fn a_plan_goes_away_with_its_work(db: PgPool) {
    let hub = hub(&db);
    let poster = session(&db, "poster", &[repo_grant("sloppod/poster")]).await;
    let plans = || async {
        db::board_posts(&db, "dev", "o/r")
            .await
            .unwrap()
            .into_iter()
            .filter(|p| p.kind == "plan")
            .map(|p| p.branch.unwrap_or_default())
            .collect::<Vec<_>>()
    };
    assert!(
        plan(
            &db,
            &hub,
            &poster,
            json!({"what": "w", "paths": ["a"], "branch": "main"})
        )
        .await
        .is_err(),
        "only its own branches"
    );
    assert!(
        plan(&db, &hub, &poster, json!({"what": "w", "paths": ["../a"]}))
            .await
            .is_err()
    );
    for branch in ["sloppod/poster", "sloppod/poster-docs"] {
        plan(
            &db,
            &hub,
            &poster,
            json!({"what": "w", "paths": ["a"], "branch": branch}),
        )
        .await
        .unwrap();
    }
    assert_eq!(plans().await, ["sloppod/poster", "sloppod/poster-docs"]);

    // The pull request from its branch merges: that branch's plan ends.
    db::post_pull(
        &db,
        &db::PullSeen {
            owner: "dev",
            repo: "o/r",
            session: poster.id,
            number: 3,
            branch: "sloppod/poster-docs",
            base: "main",
            state: "MERGED",
        },
    )
    .await
    .unwrap();
    assert_eq!(plans().await, ["sloppod/poster"]);

    // The session ends: the rest go.
    db::mark_deleted(&db, poster.id).await.unwrap();
    assert!(plans().await.is_empty());
}

#[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
async fn a_plan_reaches_sessions_on_neighbouring_items_with_the_graphs_grant(db: PgPool) {
    let hub = hub(&db);
    let actor = sloppod_work::Actor {
        user: "dev",
        session: None,
    };
    let graph = sloppod_work::create_graph(&db, "dev", "g").await.unwrap();
    let item = |title: &str, parent_id: Option<Uuid>| sloppod_work::NewItem {
        title: title.into(),
        description: String::new(),
        parent_id,
        after: None,
    };
    let parent = sloppod_work::create_item(&db, actor, graph.id, &item("feature", None))
        .await
        .unwrap();
    let mut steps = Vec::new();
    for title in ["first", "second", "third"] {
        steps.push(
            sloppod_work::create_item(&db, actor, graph.id, &item(title, Some(parent.id)))
                .await
                .unwrap(),
        );
    }
    let elsewhere = sloppod_work::create_item(&db, actor, graph.id, &item("elsewhere", None))
        .await
        .unwrap();
    let work = Grant::new(
        capability::WORK,
        json!({"graph": graph.id, "name": "g", "level": "track"}),
    );
    let on = async |title: &str, item: Uuid, grants: &[Grant]| {
        let s = session(&db, title, grants).await;
        sloppod_work::claim(&db, actor, item, s.id).await.unwrap();
        session_started(&db, &hub, &s, Some(item)).await.unwrap();
        s
    };
    let sibling = on("sibling", steps[1].id, std::slice::from_ref(&work)).await;
    let blind = on("blind", steps[2].id, &[]).await;
    let apart = on("apart", elsewhere.id, std::slice::from_ref(&work)).await;
    let poster = on(
        "poster",
        steps[0].id,
        &[work.clone(), repo_grant("sloppod/poster")],
    )
    .await;

    plan(
        &db,
        &hub,
        &poster,
        json!({"what": "Renaming the shared helper.", "paths": ["src/shared.rs"]}),
    )
    .await
    .unwrap();
    let told = plans_told(&db, sibling.id).await;
    assert_eq!(told.len(), 1, "{told:?}");
    assert!(told[0].contains("\"first\""), "{}", told[0]);
    assert!(
        plans_told(&db, blind.id).await.is_empty(),
        "no grant of the graph"
    );
    assert!(
        plans_told(&db, apart.id).await.is_empty(),
        "not a neighbour"
    );

    // A session starting on a neighbouring item later hears of it as it starts.
    let blocked = sloppod_work::create_item(&db, actor, graph.id, &item("after", None))
        .await
        .unwrap();
    sloppod_work::add_block(&db, actor, blocked.id, steps[0].id, None)
        .await
        .unwrap();
    let blocker = on("blocker", blocked.id, std::slice::from_ref(&work)).await;
    assert_eq!(plans_told(&db, blocker.id).await.len(), 1);
}

#[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
async fn a_change_that_takes_a_plan_off_a_sessions_work_tells_it(db: PgPool) {
    let (hub, fake) = (hub(&db), Fake::default());
    let poster = session(&db, "poster", &[repo_grant("sloppod/poster")]).await;
    let api = session(&db, "api", &[repo_grant("sloppod/api")]).await;
    let ui = session(&db, "ui", &[repo_grant("sloppod/ui")]).await;
    fake.changes("sloppod/api", &["src/api/auth.rs"]);
    fake.changes("sloppod/ui", &["src/ui/page.ts"]);
    for (s, branch) in [(&api, "sloppod/api"), (&ui, "sloppod/ui")] {
        branch_changed(&db, &hub, &fake, s, "o/r", branch, None)
            .await
            .unwrap();
    }
    let id = plan_id(
        &plan(
            &db,
            &hub,
            &poster,
            json!({"what": "w", "paths": ["src/api"]}),
        )
        .await
        .unwrap(),
    );
    assert_eq!(plans_told(&db, api.id).await.len(), 1);
    assert!(plans_told(&db, ui.id).await.is_empty());

    // Its paths move from one session's files to the other's: one hears it no longer applies, the other hears of it.
    let answer = plan(&db, &hub, &poster, json!({"id": id, "paths": ["src/ui"]}))
        .await
        .unwrap();
    assert!(
        answer.contains("\"ui\"") && !answer.contains("\"api\""),
        "{answer}"
    );
    let told = plans_told(&db, api.id).await;
    assert_eq!(told.len(), 2, "{told:?}");
    assert!(
        told[1].contains("no longer touches your work"),
        "{}",
        told[1]
    );
    assert_eq!(plans_told(&db, ui.id).await.len(), 1);

    // A change that keeps it off the first session's work tells it nothing more; one that brings it back does.
    plan(&db, &hub, &poster, json!({"id": id, "what": "w2"}))
        .await
        .unwrap();
    assert_eq!(plans_told(&db, api.id).await.len(), 2);
    plan(&db, &hub, &poster, json!({"id": id, "paths": ["src"]}))
        .await
        .unwrap();
    let told = plans_told(&db, api.id).await;
    assert_eq!(told.len(), 3, "{told:?}");
    assert!(told[2].contains("changed its plan"), "{}", told[2]);
}

#[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
async fn a_change_delivered_meanwhile_is_not_taken_back(db: PgPool) {
    let (hub, fake) = (hub(&db), Fake::default());
    let poster = session(&db, "poster", &[repo_grant("sloppod/poster")]).await;
    let api = session(&db, "api", &[repo_grant("sloppod/api")]).await;
    fake.changes("sloppod/api", &["src/api/auth.rs"]);
    branch_changed(&db, &hub, &fake, &api, "o/r", "sloppod/api", None)
        .await
        .unwrap();
    let id: Uuid = plan_id(
        &plan(
            &db,
            &hub,
            &poster,
            json!({"what": "w", "paths": ["src/api"]}),
        )
        .await
        .unwrap(),
    )
    .parse()
    .unwrap();

    // The plan changes, and a push of the other session's is read before the change's own delivery runs: that tells
    // it of the new version, which the change mustn't then take back.
    let changed = db::edit_plan(&db, poster.id, id, Some("w2"), None)
        .await
        .unwrap()
        .unwrap();
    branch_changed(&db, &hub, &fake, &api, "o/r", "sloppod/api", None)
        .await
        .unwrap();
    plans::dropped(&db, &hub, &poster, &changed).await.unwrap();
    let told = plans_told(&db, api.id).await;
    assert_eq!(told.len(), 2, "{told:?}");
    assert!(told[1].contains("changed its plan"), "{}", told[1]);
    assert!(!told.iter().any(|t| t.contains("no longer touches")));
    assert_eq!(db::plan_told(&db, id).await.unwrap(), [api.id]);
}

/// The merge notices waiting for the session's agent, as text.
async fn told_merged(db: &PgPool, id: Uuid) -> Vec<String> {
    db::queues(db)
        .await
        .unwrap()
        .into_iter()
        .filter(|(session, _)| *session == id)
        .flat_map(|(_, queue)| queue)
        .map(|message| message.to_string())
        .filter(|text| text.contains("merged into"))
        .collect()
}

#[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
async fn a_merge_is_told_to_the_sessions_sharing_its_files(db: PgPool) {
    let (hub, fake) = (hub(&db), Fake::default());
    let merging = session(&db, "merging", &[]).await;
    let sharing = session(&db, "sharing", &[]).await;
    let apart = session(&db, "apart", &[]).await;
    let child = session(&db, "child", &[]).await;
    db::set_parent(&db, child.id, merging.id).await.unwrap();
    fake.changes("sloppod/merging", &["a", "b"]);
    fake.changes("sloppod/sharing", &["b", "c"]);
    fake.changes("sloppod/apart", &["c"]);
    fake.changes("sloppod/merging-child", &["a"]);
    for (s, branch) in [
        (&merging, "sloppod/merging"),
        (&sharing, "sloppod/sharing"),
        (&apart, "sloppod/apart"),
        (&child, "sloppod/merging-child"),
    ] {
        branch_changed(&db, &hub, &fake, s, "o/r", branch, None)
            .await
            .unwrap();
    }
    let merged_pull = db::PullSeen {
        owner: "dev",
        repo: "o/r",
        session: merging.id,
        number: 9,
        branch: "sloppod/merging",
        base: "main",
        state: "MERGED",
    };
    // Told under the pull request watch's claim.
    let replica = Uuid::now_v7();
    sloppod_db::replicas::register(&db, replica, None)
        .await
        .unwrap();
    let kind = sloppod_db::claims::kinds::PULL_WATCH;
    let claim = sloppod_db::claims::take(&db, kind, &["o/r#9".to_owned()], replica)
        .await
        .unwrap()["o/r#9"];
    let receipt = Receipt::claimed(kind, claim, 9);
    // GitHub can't say what the default branch is: nobody is told, and the watcher tries again.
    *fake.default_failing.lock().unwrap() = 1;
    pull_seen(&db, &hub, &fake, &merged_pull).await.unwrap();
    assert!(
        merged(&db, &hub, &fake, &merged_pull, &receipt)
            .await
            .is_err()
    );
    assert!(told_merged(&db, sharing.id).await.is_empty());

    // The merge ended the branch's post, but its files are still there to tell of.
    merged(&db, &hub, &fake, &merged_pull, &receipt)
        .await
        .unwrap();
    let notices = told_merged(&db, sharing.id).await;
    assert_eq!(notices.len(), 1, "{notices:?}");
    assert!(notices[0].contains("o/r#9"), "{}", notices[0]);
    assert!(notices[0].contains("`sloppod/sharing`"), "{}", notices[0]);
    assert!(notices[0].contains("`b`"), "{}", notices[0]);
    assert!(!notices[0].contains("`a`"), "{}", notices[0]);
    assert!(
        told_merged(&db, apart.id).await.is_empty(),
        "no shared file"
    );
    assert!(told_merged(&db, child.id).await.is_empty(), "one tree");

    // Told again, as by a replica that took the watch over before the merge was saved: nobody hears it twice.
    merged(&db, &hub, &fake, &merged_pull, &receipt)
        .await
        .unwrap();
    assert_eq!(told_merged(&db, sharing.id).await.len(), 1);
}

#[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
async fn a_merge_into_another_branch_is_not_told(db: PgPool) {
    let (hub, fake) = (hub(&db), Fake::default());
    let merging = session(&db, "merging", &[]).await;
    let sharing = session(&db, "sharing", &[]).await;
    fake.changes("sloppod/merging", &["a"]);
    fake.changes("sloppod/sharing", &["a"]);
    branch_changed(&db, &hub, &fake, &sharing, "o/r", "sloppod/sharing", None)
        .await
        .unwrap();
    branch_changed(
        &db,
        &hub,
        &fake,
        &merging,
        "o/r",
        "sloppod/merging",
        Some("sloppod/base"),
    )
    .await
    .unwrap();
    let pull = db::PullSeen {
        owner: "dev",
        repo: "o/r",
        session: merging.id,
        number: 4,
        branch: "sloppod/merging",
        base: "sloppod/base",
        state: "MERGED",
    };
    pull_seen(&db, &hub, &fake, &pull).await.unwrap();
    merged(
        &db,
        &hub,
        &fake,
        &pull,
        &Receipt::claimed("pull_watch", 0, 0),
    )
    .await
    .unwrap();
    assert!(told_merged(&db, sharing.id).await.is_empty());
}

/// Building the routes panics on two that conflict.
#[test]
fn a_board_is_routed_to_with_or_without_a_host() {
    let _ = super::routes();
}
