//! Proposals on a repository on a Forgejo (ADR 40), against the fake Forgejo.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::json;
use sloppod_contracts::{Grant, ProposalKind, SessionContext};
use sloppod_forgejo::tests::{Fake as Server, LOGIN, serve};
use sqlx::PgPool;
use uuid::Uuid;

use super::merge::{ForgejoMerge, Settling, set_to_merge};
use super::{Acting, IssueUpdates, Merge, PullRequest, PullRequestUpdates, Stack};
use crate::credentials::Credentials;
use crate::github::{Held, LocalPushes, PushLog};

const REPO: &str = "git.example.com/o/r";
const OWN: &str = "sloppod/s1234abcd";

const QUICK: Settling = Settling {
    every: Duration::from_millis(1),
    for_at_most: Duration::from_millis(50),
};

/// The fake's `o/r`, with a commit on the session's branch.
fn server() -> Server {
    let server = Server::with_repo("o/r");
    server.branch("o/r", OWN, &server.head("o/r", "main"));
    server.commit(
        "o/r",
        OWN,
        "Change",
        &[("src/lib.rs", Some("fn main() {}\n"))],
    );
    server
}

/// The fake served, its client stored as the owner's bot's token, and a session granted `o/r` on it with that token.
async fn connected(db: PgPool, server: Server) -> (Arc<Server>, Arc<Credentials>, SessionContext) {
    let (server, client) = serve(server).await;
    let key = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, [7u8; 32]);
    let vault = sloppod_base::vault::Vault::from_base64(&key).unwrap();
    let credentials = Credentials::new(db, vault).await.unwrap();
    let id = credentials
        .add_forgejo_client("dev", json!({"account": "bot"}), client)
        .await;
    let session = SessionContext {
        session_id: Uuid::nil().to_string(),
        owner: "dev".into(),
        role: Default::default(),
        grants: vec![Grant::new(
            "repo",
            json!({
                "repo": REPO, "access": "rw", "branch": OWN, "credential": id.to_string(), "as": LOGIN,
                "account": "bot",
            }),
        )],
    };
    (server, Arc::new(credentials), session)
}

fn pending(server: &Server, sha: &str) {
    server.repo("o/r", |r| {
        r.statuses.insert(
            sha.to_owned(),
            vec![json!({"id": 1, "context": "ci", "status": "pending"})],
        )
    });
}

/// A push log in which a push to every branch is let through while a merge is being scheduled.
struct PushedMeanwhile;

#[async_trait::async_trait]
impl PushLog for PushedMeanwhile {
    async fn admit(&self, _: &str, _: &str, _: &str) -> anyhow::Result<()> {
        Ok(())
    }
    async fn mark(&self) -> anyhow::Result<DateTime<Utc>> {
        Ok(Utc::now())
    }
    async fn pushed_since(
        &self,
        _: &str,
        branches: &[&str],
        _: DateTime<Utc>,
        _: Duration,
    ) -> anyhow::Result<Option<String>> {
        Ok(branches.first().map(|b| (*b).to_owned()))
    }
    async fn pushed_from(
        &self,
        _: &str,
        _: &[(&str, &str)],
        _: DateTime<Utc>,
        _: Duration,
    ) -> anyhow::Result<Option<String>> {
        Ok(None)
    }
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_pull_request_is_proposed_and_opened_on_a_forgejo(db: PgPool) {
    let (server, credentials, session) = connected(db, server()).await;
    let kind = PullRequest::new(credentials, Arc::new(LocalPushes::default()));
    let payload = kind
        .prepare(&session, json!({"title": "Change it", "body": "Why."}))
        .await
        .unwrap();
    assert_eq!(payload["repo"], REPO);
    assert_eq!(payload["base"], "main");
    assert_eq!(payload["head"], OWN);
    assert_eq!(payload["head_sha"], server.head("o/r", OWN));
    let detail = kind.detail(&session, &payload).await.unwrap();
    assert!(
        detail["diff"].as_str().unwrap().contains("+fn main() {}"),
        "{detail}"
    );

    let opened = kind.execute(&session, Uuid::nil(), &payload).await.unwrap();
    let number = opened["number"].as_u64().unwrap();
    assert_eq!(
        opened["url"],
        format!("https://git.example.com/o/r/pulls/{number}")
    );
    server.pull("o/r", number, |pull| {
        assert_eq!(
            (pull.title.as_str(), pull.head.as_str()),
            ("Change it", OWN)
        );
        assert!(pull.scheduled.is_none());
    });
    // Carried out again, after a restart, it opens nothing new.
    let again = kind.execute(&session, Uuid::nil(), &payload).await.unwrap();
    assert_eq!(again["number"], number);
    assert_eq!(server.repo("o/r", |r| r.pulls.len()), 1);
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_pull_request_with_nothing_to_propose_or_onto_a_missing_branch_is_refused(db: PgPool) {
    let (server, credentials, session) = connected(db, Server::with_repo("o/r")).await;
    let kind = PullRequest::new(credentials, Arc::new(LocalPushes::default()));
    let missing = kind
        .prepare(&session, json!({"title": "Change it", "body": ""}))
        .await
        .unwrap_err();
    assert!(missing.0.contains("push it first"), "{}", missing.0);
    server.branch("o/r", OWN, &server.head("o/r", "main"));
    let empty = kind
        .prepare(&session, json!({"title": "Change it", "body": ""}))
        .await
        .unwrap_err();
    assert!(
        empty.0.contains("has no commits that aren't on `main`"),
        "{}",
        empty.0
    );
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_pull_request_opened_to_merge_itself_has_its_merge_scheduled(db: PgPool) {
    let server = server();
    let head = server.head("o/r", OWN);
    pending(&server, &head);
    let (server, credentials, session) = connected(db, server).await;
    let kind = PullRequest::new(credentials, Arc::new(LocalPushes::default()));
    let mut payload = kind
        .prepare(
            &session,
            json!({"title": "Change it", "body": "", "auto_merge": true}),
        )
        .await
        .unwrap();
    assert_eq!(payload["auto_merge"], true);
    let opened = kind.execute(&session, Uuid::nil(), &payload).await.unwrap();
    let number = opened["number"].as_u64().unwrap();
    assert_eq!(opened["auto_merge"], true, "{opened}");
    let scheduled = server.pull("o/r", number, |pull| pull.scheduled.clone());
    assert_eq!(scheduled.unwrap()["head_commit_id"], head);

    // Onto another branch it isn't: a Forgejo would merge it into that branch.
    server.branch("o/r", "other", &server.head("o/r", "main"));
    payload["base"] = json!("other");
    server.repo("o/r", |r| r.pulls.clear());
    let opened = kind.execute(&session, Uuid::nil(), &payload).await.unwrap();
    assert_eq!(opened["auto_merge"], false);
    assert!(
        opened["message"]
            .as_str()
            .unwrap()
            .contains("propose_merge"),
        "{opened}"
    );
    let number = opened["number"].as_u64().unwrap();
    assert!(server.pull("o/r", number, |pull| pull.scheduled.is_none()));
}

/// The push guard logs a push before it cancels the branch's merges, so a merge scheduled just after the cancelling
/// finds the push in the log, and is cancelled.
#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_merge_scheduled_while_a_push_was_let_through_is_cancelled(db: PgPool) {
    let server = server();
    let head = server.head("o/r", OWN);
    pending(&server, &head);
    let (server, credentials, session) = connected(db, server).await;
    let kind = PullRequest::new(credentials.clone(), Arc::new(PushedMeanwhile));
    let payload = kind
        .prepare(
            &session,
            json!({"title": "Change it", "body": "", "auto_merge": true}),
        )
        .await
        .unwrap();
    let opened = kind.execute(&session, Uuid::nil(), &payload).await.unwrap();
    let number = opened["number"].as_u64().unwrap();
    assert_eq!(opened["auto_merge"], false);
    assert!(
        opened["message"]
            .as_str()
            .unwrap()
            .contains("was pushed to while it was being set to merge"),
        "{opened}"
    );
    assert!(server.pull("o/r", number, |pull| pull.scheduled.is_none()));
    assert!(
        server
            .requests()
            .iter()
            .any(|r| r.starts_with(&format!("DELETE /repos/o/r/pulls/{number}/merge"))),
        "it was cancelled"
    );

    // The same through propose_merge's carrying out, which then waits for the branch to hold still and gives up.
    let forgejo = credentials
        .forgejo_for("dev", REPO, session.repo_credential(REPO))
        .await
        .unwrap();
    let held = ForgejoMerge {
        forgejo: &forgejo,
        pushes: &PushedMeanwhile,
        repo: REPO,
        number,
        head: OWN,
        reviewed: &head,
        since: Utc::now(),
    }
    .hold()
    .await
    .unwrap();
    assert!(matches!(held, Held::Unsettled(_)), "{held:?}");
    let merge =
        json!({"repo": REPO, "number": number, "head": OWN, "head_sha": head, "base": "main"});
    let failed = set_to_merge(&Acting::Forgejo(forgejo), &PushedMeanwhile, &merge, QUICK)
        .await
        .unwrap_err();
    assert!(failed.0.contains("wasn't set to merge"), "{}", failed.0);
    assert!(server.pull("o/r", number, |pull| pull.scheduled.is_none()));
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_pull_request_is_set_to_merge_on_a_forgejo_only_from_the_sessions_own_branch(db: PgPool) {
    let server = server();
    let head = server.head("o/r", OWN);
    let other = server.commit("o/r", "renovate/x", "Bump", &[("Cargo.lock", Some("x"))]);
    pending(&server, &head);
    let own = server.open_pull("o/r", OWN, "main");
    let renovate = server.open_pull("o/r", "renovate/x", "main");
    let (server, credentials, mut session) = connected(db, server).await;
    session.grants.push(Grant::new(
        "branch",
        json!({"repo": REPO, "branch": "renovate/x", "force": false, "pull": renovate}),
    ));
    let kind = Merge::new(credentials, Arc::new(LocalPushes::default()));
    let refused = kind
        .prepare(&session, json!({"number": renovate, "sha": other}))
        .await
        .unwrap_err();
    assert!(refused.0.contains("merged by hand"), "{}", refused.0);

    let payload = kind
        .prepare(&session, json!({"number": own, "sha": &head[..7]}))
        .await
        .unwrap();
    assert_eq!(payload["head"], OWN);
    assert_eq!(
        payload["url"],
        format!("https://git.example.com/o/r/pulls/{own}")
    );
    let set = kind.execute(&session, Uuid::nil(), &payload).await.unwrap();
    assert_eq!(set["auto_merge"], true, "{set}");
    assert_eq!(set["watch_head"], false);
    assert!(server.pull("o/r", own, |pull| pull.scheduled.is_some()));
    // Merged, it's moot.
    server.pull("o/r", own, |pull| (pull.open, pull.merged) = (false, true));
    let mut payload = payload;
    payload["as"] = json!(LOGIN);
    let moot = kind.stale(&session, &payload).await.unwrap();
    assert_eq!(moot.as_deref(), Some(format!("#{own} has merged").as_str()));
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_draft_on_a_forgejo_isnt_set_to_merge(db: PgPool) {
    let server = server();
    let head = server.head("o/r", OWN);
    let own = server.open_pull("o/r", OWN, "main");
    server.pull("o/r", own, |pull| pull.title = "WIP: Change".into());
    let (_server, credentials, session) = connected(db, server).await;
    let kind = Merge::new(credentials, Arc::new(LocalPushes::default()));
    let refused = kind
        .prepare(&session, json!({"number": own, "sha": head}))
        .await
        .unwrap_err();
    assert!(
        refused.0.contains("a draft, which Forgejo doesn't merge"),
        "{}",
        refused.0
    );
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_stack_is_refused_on_a_forgejo_when_its_proposed(db: PgPool) {
    let (server, credentials, session) = connected(db, server()).await;
    let kind = Stack::new(credentials, Arc::new(LocalPushes::default()));
    let refused = kind
        .prepare(
            &session,
            json!({"pull_requests": [
                {"head": OWN, "title": "One", "body": ""},
                {"head": format!("{OWN}-two"), "title": "Two", "body": ""},
            ]}),
        )
        .await
        .unwrap_err();
    assert!(
        refused
            .0
            .contains("is on a Forgejo, which has no stacks of pull requests"),
        "{}",
        refused.0
    );
    assert!(refused.0.contains("propose_pull_request"), "{}", refused.0);
    assert!(server.requests().is_empty(), "the Forgejo wasn't asked");
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_pull_request_whose_base_is_gone_is_held_for_its_author(db: PgPool) {
    let server = server();
    server.branch("o/r", "feature", &server.head("o/r", "main"));
    let (server, credentials, session) = connected(db, server).await;
    let kind = PullRequest::new(credentials, Arc::new(LocalPushes::default()));
    let payload = kind
        .prepare(
            &session,
            json!({"title": "Change it", "body": "", "base": "feature"}),
        )
        .await
        .unwrap();
    assert!(kind.follow(&session, &payload).await.unwrap().is_none());
    server.repo("o/r", |r| r.branches.remove("feature"));
    let followed = kind.follow(&session, &payload).await.unwrap().unwrap();
    let held = followed.held.unwrap();
    assert!(held.contains("doesn't follow a base that merged"), "{held}");
    assert_eq!(followed.payload, payload);
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn issues_are_filed_and_found_again_on_a_forgejo(db: PgPool) {
    let (server, credentials, session) = connected(db.clone(), server()).await;
    let kind = super::Issues::new(db, credentials);
    let payload = kind
        .prepare(
            &session,
            json!({"issues": [{"title": "One", "body": "First.", "labels": ["bug"]}, {"title": "Two", "body": ""}]}),
        )
        .await
        .unwrap();
    assert_eq!(payload["repo"], REPO);
    let proposal = Uuid::now_v7();
    let filed = kind.execute(&session, proposal, &payload).await.unwrap();
    let numbers: Vec<u64> = filed["issues"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["number"].as_u64().unwrap())
        .collect();
    assert_eq!(numbers.len(), 2, "{filed}");
    assert_eq!(
        filed["issues"][0]["url"],
        format!("https://git.example.com/o/r/issues/{}", numbers[0])
    );
    server.repo("o/r", |r| {
        let one = &r.issues[&numbers[0]];
        assert_eq!(one.labels, ["bug"]);
        assert!(one.body.starts_with("First."));
    });
    // After an uncertain attempt it files nothing, and finds what it filed by its marks.
    let again = kind.reconcile(&session, proposal, &payload).await.unwrap();
    assert_eq!(again["issues"][1]["number"], numbers[1]);
    assert_eq!(server.repo("o/r", |r| r.issues.len()), 2);
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn issues_and_pull_requests_are_updated_on_a_forgejo(db: PgPool) {
    let server = server();
    let pull = server.open_pull("o/r", OWN, "main");
    server.pull("o/r", pull, |p| p.title = "WIP: Draft".into());
    // A pull request is an issue too, to the API, which the fake doesn't know by itself.
    server.repo("o/r", |r| {
        let issue = sloppod_forgejo::tests::FakeIssue {
            number: pull,
            title: "WIP: Draft".into(),
            body: String::new(),
            open: true,
            labels: Vec::new(),
            comments: Vec::new(),
            is_pull: true,
        };
        r.issues.insert(pull, issue)
    });
    let (server, credentials, session) = connected(db.clone(), server).await;
    let issue = {
        let kind = super::Issues::new(db, credentials.clone());
        let payload = kind
            .prepare(&session, json!({"issues": [{"title": "Bug", "body": ""}]}))
            .await
            .unwrap();
        let filed = kind
            .execute(&session, Uuid::now_v7(), &payload)
            .await
            .unwrap();
        filed["issues"][0]["number"].as_u64().unwrap()
    };

    let kind = IssueUpdates::new(credentials.clone());
    let payload = kind
        .prepare(
            &session,
            json!({"updates": [{"number": issue, "comment": "Fixed.", "close": "completed", "add_labels": ["done"]}]}),
        )
        .await
        .unwrap();
    let detail = kind.detail(&session, &payload).await.unwrap();
    assert_eq!(detail["current"][0]["title"], "Bug");
    kind.execute(&session, Uuid::now_v7(), &payload)
        .await
        .unwrap();
    server.repo("o/r", |r| {
        let issue = &r.issues[&issue];
        assert!(!issue.open);
        assert_eq!(issue.labels, ["done"]);
        assert!(issue.comments[0].starts_with("Fixed."));
    });

    let kind = PullRequestUpdates::new(credentials);
    let payload = kind
        .prepare(
            &session,
            json!({"updates": [{"number": pull, "title": "Better", "ready": true, "comment": "Ready."}]}),
        )
        .await
        .unwrap();
    let detail = kind.detail(&session, &payload).await.unwrap();
    assert_eq!(detail["current"][0]["title"], "Draft");
    kind.execute(&session, Uuid::now_v7(), &payload)
        .await
        .unwrap();
    assert_eq!(server.pull("o/r", pull, |p| p.title.clone()), "Better");
    let comments = server.repo("o/r", |r| r.issues[&pull].comments.clone());
    assert!(comments[0].starts_with("Ready."), "{comments:?}");
    // An issue's number isn't a pull request's.
    let payload = kind
        .prepare(
            &session,
            json!({"updates": [{"number": issue, "comment": "Hi"}]}),
        )
        .await
        .unwrap();
    assert!(
        kind.execute(&session, Uuid::now_v7(), &payload)
            .await
            .is_err()
    );
}

#[test]
fn a_forgejo_pull_request_reads_as_githubs() {
    let pull = super::acting::pull_json(&sloppod_contracts::forge::Pull {
        number: 3,
        url: "https://git.example.com/o/r/pulls/3".into(),
        title: "T".into(),
        body: String::new(),
        state: sloppod_contracts::forge::PullState::Merged,
        draft: false,
        author: "a".into(),
        base: "main".into(),
        head: "b".into(),
        head_repo: Some(REPO.into()),
        head_sha: "abc".into(),
    });
    assert_eq!(pull["state"], "closed");
    assert_eq!(pull["merged"], true);
    assert_eq!(pull["head"]["repo"]["full_name"], REPO);
    assert_eq!(pull["base"]["ref"], "main");
    assert_eq!(pull["html_url"], pull["url"]);
}
