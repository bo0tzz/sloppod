use sloppod_contracts::forge::{
    CheckState, Forge, IssueChange, NewPull, PullChange, PullState, ReviewState, RunHead, RunRef,
};

use super::*;
use crate::TokenInfo;

const R: &str = "o/r";
const REPO: &str = "git.example.com/o/r";

async fn fake() -> (Arc<Fake>, Forgejo) {
    serve(Fake::with_repo(R)).await
}

/// `feature`, off `main`, with one commit changing files.
fn feature(fake: &Fake, files: &[(&str, Option<&str>)]) -> String {
    fake.branch(R, "feature", &fake.head(R, "main"));
    fake.commit(R, "feature", "Change", files)
}

async fn inspect(
    fake: &Fake,
    token: &str,
    login: Option<&str>,
    repositories: &[&str],
) -> Result<TokenInfo, String> {
    let repositories: Vec<String> = repositories.iter().map(|r| (*r).to_owned()).collect();
    Forgejo::inspect(fake.base(), HOST, token, login, &repositories)
        .await
        .unwrap()
}

#[test]
fn only_a_forges_host_and_a_token_that_fits_a_header_make_a_client() {
    let make = |host: &str, token: &str| Forgejo::new(host, token.into(), LOGIN.into());
    assert!(make(HOST, TOKEN).is_ok());
    for host in [
        "",
        "localhost",
        "10.0.0.1",
        "github.com",
        "git.example.com:3000",
        "a.example/x",
        "x@a.example",
    ] {
        assert!(make(host, TOKEN).is_err(), "{host}");
    }
    for token in ["", "a b", "a\nb", "é"] {
        assert!(make(HOST, token).is_err(), "{token:?}");
    }
}

#[test]
fn git_and_the_api_take_the_token_each_in_its_own_way() {
    let forgejo = Forgejo::new(HOST, "t0k".into(), "octo".into()).unwrap();
    assert_eq!(forgejo.api_authorization(), "token t0k");
    // `octo:t0k`
    assert_eq!(forgejo.git_authorization(), "Basic b2N0bzp0MGs=");
}

#[tokio::test]
async fn a_repository_on_another_host_is_never_asked_about() {
    let (fake, forgejo) = fake().await;
    for repo in [
        "o/r",
        "other.example.com/o/r",
        "git.example.com/o/r/../x",
        "github.com/o/r",
    ] {
        assert!(forgejo.default_branch(repo).await.is_err(), "{repo}");
        assert!(
            forgejo
                .descends_from(repo, &"a".repeat(40), &"b".repeat(40))
                .await
                .is_err()
        );
        assert!(forgejo.cancel_auto_merge(repo, "main").await.is_err());
        assert!(forgejo.create_issue(repo, "t", "b", &[]).await.is_err());
        assert!(forgejo.run_head(repo, RunRef::Run(1)).await.is_err());
    }
    assert!(fake.requests().is_empty());
    assert_eq!(
        forgejo.default_branch("GIT.example.com/O/R").await.unwrap(),
        "main"
    );
}

#[tokio::test]
async fn a_redirect_isnt_followed_with_the_token() {
    let (fake, forgejo) = fake().await;
    fake.answer_instead("GET /repos/o/r", 307, json!({}));
    let refused = forgejo.default_branch(REPO).await.unwrap_err().to_string();
    assert!(refused.contains("redirect"), "{refused}");
    assert!(!fake.requests().iter().any(|r| r.contains("elsewhere")));
}

#[tokio::test]
async fn a_refusal_says_what_the_forgejo_said_and_never_the_token() {
    let (fake, forgejo) = fake().await;
    let said = json!({"message": format!("no scope\nfor {TOKEN}"), "errors": ["ask  again"]});
    fake.answer_instead("GET /repos/o/r", 403, said);
    let refused = forgejo.default_branch(REPO).await.unwrap_err().to_string();
    assert!(refused.contains("403"), "{refused}");
    assert!(refused.contains("no scope for …: ask again"), "{refused}");
    assert!(!refused.contains(TOKEN), "{refused}");
}

#[tokio::test]
async fn a_token_that_reads_its_account_says_whose_it_is_and_what_it_reaches() {
    let fake = Fake::with_repo(R);
    for n in 0..120 {
        fake.add_repo(&format!("o/n{n}"));
        fake.repo(&format!("o/n{n}"), |r| r.push = n % 2 == 0);
    }
    let (fake, _) = serve(fake).await;
    let found = inspect(&fake, TOKEN, None, &[]).await.unwrap();
    assert_eq!((found.login.as_str(), found.user_id), (LOGIN, Some(7)));
    assert_eq!(found.version, "17.0.4+gitea-1.22.0");
    assert_eq!(found.repositories.len(), 121);
    assert_eq!(found.writable.len(), 61);
    assert!(
        found
            .repositories
            .contains(&"git.example.com/o/n119".into())
    );
    assert!(!found.writable.contains(&"git.example.com/o/n119".into()));
    assert!(!found.more_repositories);

    fake.data(|data| data.longest_page = 5);
    let found = inspect(&fake, TOKEN, None, &[]).await.unwrap();
    assert_eq!(found.repositories.len(), 50);
    assert!(found.more_repositories);

    // Named, only those, as the Forgejo spells them; the login is the token's own.
    let found = inspect(
        &fake,
        TOKEN,
        Some("octo"),
        &["O/R", "git.example.com/o/N1", "o/r"],
    )
    .await
    .unwrap();
    assert_eq!(found.login, LOGIN);
    assert_eq!(
        found.repositories,
        ["git.example.com/o/r", "git.example.com/o/n1"]
    );
    assert_eq!(found.writable, ["git.example.com/o/r"]);
    let refused = inspect(&fake, TOKEN, Some("hubot"), &[]).await.unwrap_err();
    assert!(refused.contains("Octo's, not hubot's"), "{refused}");
}

#[tokio::test]
async fn a_token_for_chosen_repositories_needs_to_be_told_whose_and_which() {
    let (fake, _) = fake().await;
    fake.add_repo("o/public");
    fake.repo("o/public", |r| (r.private, r.push) = (false, false));
    fake.data(|data| data.limited = true);
    let both = inspect(&fake, TOKEN, None, &[]).await.unwrap_err();
    assert!(
        both.contains("give the username it's of and name its repositories"),
        "{both}"
    );
    let login = inspect(&fake, TOKEN, None, &["o/r"]).await.unwrap_err();
    assert!(
        login.contains("can't read whose it is") && login.ends_with("give the username it's of"),
        "{login}"
    );
    let repositories = inspect(&fake, TOKEN, Some("octo"), &[]).await.unwrap_err();
    assert!(
        repositories.ends_with("name its repositories"),
        "{repositories}"
    );

    let found = inspect(&fake, TOKEN, Some(" octo "), &["o/r", "o/public"])
        .await
        .unwrap();
    assert_eq!((found.login.as_str(), found.user_id), (LOGIN, Some(7)));
    // Everybody can read a public one, so only what can be pushed to counts as writable.
    assert_eq!(
        found.repositories,
        ["git.example.com/o/r", "git.example.com/o/public"]
    );
    assert_eq!(found.writable, ["git.example.com/o/r"]);
    assert!(
        fake.requests()
            .contains(&"GET /users/octo anonymous".into())
    );

    fake.data(|data| data.hides_accounts = true);
    let found = inspect(&fake, TOKEN, Some("octo"), &["o/r"]).await.unwrap();
    assert_eq!((found.login.as_str(), found.user_id), ("octo", None));
}

#[tokio::test]
async fn what_a_token_cant_be_used_for_is_refused_with_the_reason() {
    let (fake, _) = fake().await;
    let refused = inspect(&fake, "revoked", None, &[]).await.unwrap_err();
    assert!(refused.contains("wrong, expired or revoked"), "{refused}");
    let refused = inspect(&fake, TOKEN, None, &["o/r", "o/gone"])
        .await
        .unwrap_err();
    assert!(refused.contains("git.example.com/o/gone"), "{refused}");
    let refused = inspect(&fake, TOKEN, None, &["other.example.com/o/r"])
        .await
        .unwrap_err();
    assert!(refused.contains("isn't on git.example.com"), "{refused}");
    let refused = inspect(&fake, TOKEN, None, &["r"]).await.unwrap_err();
    assert!(refused.contains("owner/name"), "{refused}");
    let refused = inspect(&fake, TOKEN, Some("a:b"), &[]).await.unwrap_err();
    assert!(refused.contains("isn't a username"), "{refused}");
    fake.answer_instead("GET /repos/o/r", 301, json!({}));
    let refused = inspect(&fake, TOKEN, None, &["o/r"]).await.unwrap_err();
    assert!(refused.contains("renamed or moved"), "{refused}");
}

#[tokio::test]
async fn what_isnt_a_forgejo_never_sees_the_token() {
    let (fake, _) = fake().await;
    fake.data(|data| data.version = "1.22.3".into());
    let refused = inspect(&fake, TOKEN, None, &[]).await.unwrap_err();
    assert!(refused.contains("as a Gitea would"), "{refused}");
    fake.answer_instead("GET /version", 404, json!("nothing here"));
    let refused = inspect(&fake, TOKEN, None, &[]).await.unwrap_err();
    assert!(refused.contains("doesn't answer as a Forgejo"), "{refused}");
    let requests = fake.requests();
    assert_eq!(
        requests,
        ["GET /version anonymous", "GET /version anonymous"]
    );
}

#[tokio::test]
async fn commits_are_by_the_accounts_noreply_address() {
    let (_, forgejo) = fake().await;
    let identity = forgejo.identity().await.unwrap();
    assert_eq!(identity.name, "Octo Cat");
    assert_eq!(identity.email, "octo@noreply.git.example.com");

    let (limited, forgejo) = fake().await;
    limited.data(|data| (data.limited, data.hides_accounts) = (true, true));
    let identity = forgejo.identity().await.unwrap();
    assert_eq!(identity.name, LOGIN);
    assert_eq!(identity.email, "octo@noreply.git.example.com");

    // An address that isn't a noreply one stays out of commits.
    let (shown, forgejo) = fake().await;
    let user = json!({"login": LOGIN, "email": "octo@home.example"});
    shown.answer_instead("GET /users/Octo", 200, user);
    let identity = forgejo.identity().await.unwrap();
    assert_eq!(identity.email, "octo@noreply.git.example.com");
}

#[tokio::test]
async fn a_branch_is_read_by_its_exact_name() {
    let (fake, forgejo) = fake().await;
    let main = fake.head(R, "main");
    let odd = "feat/a#b&c 50%é?x";
    fake.branch(R, odd, &main);
    assert!(forgejo.branch_exists(REPO, odd).await.unwrap());
    assert_eq!(forgejo.branch_sha(REPO, odd).await.unwrap(), main);
    assert_eq!(forgejo.branch_sha(REPO, &main).await.unwrap(), main);
    assert!(!forgejo.branch_exists(REPO, "feat").await.unwrap());
    assert!(forgejo.branch_sha(REPO, "feat").await.is_err());
    fake.answer_instead(
        "GET /repos/o/r/branches/one",
        200,
        json!({"name": "two", "commit": {"id": main}}),
    );
    assert!(forgejo.branch_exists(REPO, "one").await.is_err());
}

#[tokio::test]
async fn a_repository_the_token_lost_isnt_one_without_the_branch() {
    let (fake, _) = fake().await;
    // A revoked token is nobody to a Forgejo: a private repository's everything is "not found" then.
    let revoked = Forgejo::with_base(fake.base(), HOST, "revoked".into(), LOGIN.into()).unwrap();
    assert!(revoked.branch_exists(REPO, "main").await.is_err());
    assert!(revoked.compare(REPO, "main", "feature").await.is_err());
    assert!(revoked.open_pulls_from(REPO, "main").await.is_err());
    assert!(revoked.cancel_auto_merge(REPO, "main").await.is_err());
}

#[tokio::test]
async fn a_comparison_has_the_commits_oldest_first_and_the_diff_from_the_merge_base() {
    let (fake, forgejo) = fake().await;
    feature(&fake, &[("src/a.rs", Some("one\n\ntwo\n"))]);
    let head = fake.commit(
        R,
        "feature",
        "Second\n\nWith a body.",
        &[("README.md", None), ("src/a.rs", Some("one\n\n2"))],
    );
    fake.commit(R, "main", "Meanwhile", &[("other", Some("x\n"))]);
    let compared = forgejo
        .compare(REPO, "main", "feature")
        .await
        .unwrap()
        .unwrap();
    assert_eq!((compared.ahead_by, &compared.head_sha), (2, &head));
    let messages: Vec<&str> = compared.commits.iter().map(|(_, m)| m.as_str()).collect();
    assert_eq!(messages, ["Change", "Second\n\nWith a body."]);
    assert_eq!(compared.commits[1].0, head);
    let zeros = "0".repeat(40);
    let (readme, a) = (
        id(&("blob", b"# Read me\n".to_vec())),
        id(&("blob", b"one\n\n2".to_vec())),
    );
    assert_eq!(
        compared.diff,
        format!(
            "diff --git a/README.md b/README.md\ndeleted file mode 100644\nindex {readme}..{zeros}\n\
             --- a/README.md\n+++ /dev/null\n@@ -1 +0,0 @@\n-# Read me\n\
             diff --git a/src/a.rs b/src/a.rs\nnew file mode 100644\nindex {zeros}..{a}\n\
             --- /dev/null\n+++ b/src/a.rs\n@@ -0,0 +1,3 @@\n+one\n+\n+2\n\\ No newline at end of file\n"
        )
    );
    assert_eq!(
        forgejo.diff_to(REPO, "main", &head).await.unwrap(),
        compared.diff
    );
    let paths = forgejo
        .changed_paths(REPO, "main", "feature")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(paths, ["README.md", "src/a.rs"]);
}

#[tokio::test]
async fn nothing_to_compare_is_an_empty_diff_and_what_isnt_there_none() {
    let (fake, forgejo) = fake().await;
    let old = fake.head(R, "main");
    fake.branch(R, "old", &old);
    fake.commit(R, "main", "Newer", &[("x", Some("x"))]);
    for (base, head) in [("main", "main"), ("main", "old")] {
        let compared = forgejo.compare(REPO, base, head).await.unwrap().unwrap();
        assert_eq!((compared.ahead_by, compared.diff.as_str()), (0, ""));
        assert_eq!(compared.head_sha, fake.head(R, head));
        let paths = forgejo
            .changed_paths(REPO, base, head)
            .await
            .unwrap()
            .unwrap();
        assert!(paths.is_empty());
    }
    assert_eq!(forgejo.compare(REPO, "main", "gone").await.unwrap(), None);
    assert_eq!(
        forgejo.changed_paths(REPO, "gone", "main").await.unwrap(),
        None
    );
    assert!(
        forgejo
            .diff_to(REPO, "main", &"a".repeat(40))
            .await
            .is_err()
    );
}

/// The Forgejo gives 0 commits for these, as for a branch that has nothing new.
#[tokio::test]
async fn histories_with_nothing_in_common_arent_the_same_nor_a_fast_forward() {
    let (fake, forgejo) = fake().await;
    let orphan = fake.commit(R, "orphan", "Other history", &[("evil", Some("x"))]);
    let refused = forgejo
        .compare(REPO, "main", "orphan")
        .await
        .unwrap_err()
        .to_string();
    assert!(refused.contains("no history in common"), "{refused}");
    assert!(forgejo.changed_paths(REPO, "main", "orphan").await.is_err());
    let main = fake.head(R, "main");
    assert_eq!(
        forgejo.descends_from(REPO, &main, &orphan).await.unwrap(),
        Some(false)
    );
    assert_eq!(
        forgejo.descends_from(REPO, &orphan, &main).await.unwrap(),
        Some(false)
    );
}

#[tokio::test]
async fn a_branch_that_merged_its_base_shows_only_its_own_change() {
    let (fake, forgejo) = fake().await;
    feature(&fake, &[("mine", Some("1\n"))]);
    for round in ["one", "two", "three"] {
        let main = fake.commit(R, "main", round, &[(round, Some("base\n"))]);
        let parents = [fake.head(R, "feature"), main];
        let merged = fake.commit_with(
            R,
            &parents,
            "Merge",
            vec![(round, Some(("100644", b"base\n".to_vec())))],
        );
        fake.branch(R, "feature", &merged);
    }
    fake.commit(R, "main", "Later", &[("later", Some("x\n"))]);
    let paths = forgejo
        .changed_paths(REPO, "main", "feature")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(paths, ["mine"]);

    // A merge that undoes what the base did is part of the change, though no commit lists the file.
    let main = fake.commit(R, "main", "Fix", &[("fix", Some("safe\n"))]);
    let undone = fake.commit_with(
        R,
        &[fake.head(R, "feature"), main],
        "Merge",
        vec![("later", Some(("100644", b"x\n".to_vec())))],
    );
    fake.branch(R, "feature", &undone);
    let compared = forgejo
        .compare(REPO, "main", "feature")
        .await
        .unwrap()
        .unwrap();
    assert!(
        compared.diff.contains("deleted file mode 100644") && compared.diff.contains("-safe\n"),
        "{}",
        compared.diff
    );
}

#[tokio::test]
async fn the_diff_shows_modes_renames_links_submodules_and_binary_files() {
    let (fake, forgejo) = fake().await;
    let bytes = |text: &str| text.as_bytes().to_vec();
    let main = fake.head(R, "main");
    let base = fake.commit_with(
        R,
        &[main],
        "Base",
        vec![
            ("run.sh", Some(("100644", bytes("#!/bin/sh\n")))),
            ("docs/old name.md", Some(("100644", bytes("text\n")))),
            ("logo.png", Some(("100644", vec![0, 1, 2]))),
            ("target", Some(("100644", bytes("file\n")))),
            ("vendor", Some(("160000", bytes(&"1".repeat(40))))),
        ],
    );
    fake.branch(R, "main", &base);
    let head = fake.commit_with(
        R,
        &[base],
        "Change",
        vec![
            ("run.sh", Some(("100755", bytes("#!/bin/sh\n")))),
            ("docs/old name.md", None),
            ("docs/café.md", Some(("100644", bytes("text\n")))),
            ("logo.png", Some(("100644", vec![0, 1, 3]))),
            ("target", Some(("120000", bytes("README.md")))),
            ("vendor", Some(("160000", bytes(&"2".repeat(40))))),
            ("empty", Some(("100644", Vec::new()))),
        ],
    );
    let diff = forgejo.diff_to(REPO, "main", &head).await.unwrap();
    let blob = |content: &[u8]| id(&("blob", content.to_vec()));
    for part in [
        "diff --git a/run.sh b/run.sh\nold mode 100644\nnew mode 100755\ndiff --git a/target"
            .to_owned(),
        "diff --git \"a/docs/old name.md\"".replace('"', "")
            + " \"b/docs/caf\\303\\251.md\"\nsimilarity index 100%\nrename from docs/old name.md\n\
               rename to \"docs/caf\\303\\251.md\"\n",
        format!(
            "diff --git a/logo.png b/logo.png\nindex {}..{} 100644\nBinary files a/logo.png and b/logo.png differ\n",
            blob(&[0, 1, 2]),
            blob(&[0, 1, 3])
        ),
        format!(
            "diff --git a/target b/target\ndeleted file mode 100644\nindex {}..{}\n--- a/target\n+++ /dev/null\n@@ -1 +0,0 @@\n-file\n",
            blob(b"file\n"),
            "0".repeat(40)
        ),
        "diff --git a/target b/target\nnew file mode 120000\n".to_owned(),
        format!(
            "-Subproject commit {}\n+Subproject commit {}\n",
            "1".repeat(40),
            "2".repeat(40)
        ),
        format!(
            "diff --git a/empty b/empty\nnew file mode 100644\nindex {}..{}\ndiff --git",
            "0".repeat(40),
            blob(b"")
        ),
    ] {
        assert!(diff.contains(&part), "{part}\nisn't in\n{diff}");
    }
    let paths = forgejo
        .changed_paths(REPO, "main", &head)
        .await
        .unwrap()
        .unwrap();
    assert!(paths.contains(&"docs/old name.md".into()) && paths.contains(&"docs/café.md".into()));
}

#[tokio::test]
async fn a_file_too_big_to_show_is_said_to_be_left_out() {
    let (fake, forgejo) = fake().await;
    let big = "x".repeat(600 * 1024);
    let head = feature(
        &fake,
        &[
            ("big", Some(&big)),
            ("held", Some("some content\n")),
            ("small", Some("y\n")),
        ],
    );
    fake.data(|data| data.biggest_blob = 10);
    let diff = forgejo.diff_to(REPO, "main", &head).await.unwrap();
    for name in ["big", "held"] {
        let said = format!(
            "+++ b/{name}\n@@ -0,0 +0,0 @@\n\\ This file's change is left out: the file is too big to show (0 bytes"
        );
        assert!(diff.contains(&said), "{diff}");
    }
    // Which version it was left out in is still told apart.
    assert!(diff.contains(&id(&("blob", big.into_bytes()))));
    assert!(diff.contains("+y\n"));
}

#[tokio::test]
async fn an_unchanged_empty_line_keeps_its_space_as_context() {
    let (fake, forgejo) = fake().await;
    fake.commit(R, "main", "Base", &[("f", Some("a\n\nb\n"))]);
    let head = feature(&fake, &[("f", Some("a\n\nc\n"))]);
    let diff = forgejo.diff_to(REPO, "main", &head).await.unwrap();
    assert!(diff.ends_with("@@ -1,3 +1,3 @@\n a\n \n-b\n+c\n"), "{diff}");
}

#[tokio::test]
async fn directories_longer_than_a_page_are_read_whole() {
    let (fake, forgejo) = fake().await;
    fake.data(|data| data.longest_page = 3);
    let names: Vec<String> = (0..10).map(|n| format!("d/{n}")).collect();
    let files: Vec<(&str, Option<&str>)> =
        names.iter().map(|n| (n.as_str(), Some("x\n"))).collect();
    feature(&fake, &files);
    let paths = forgejo
        .changed_paths(REPO, "main", "feature")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(paths, names);
}

#[tokio::test]
async fn only_a_commit_with_the_other_in_its_history_descends_from_it() {
    let (fake, forgejo) = fake().await;
    let old = fake.head(R, "main");
    let new = fake.commit(R, "main", "New", &[("x", Some("x"))]);
    let side = feature(&fake, &[("y", Some("y"))]);
    fake.branch(R, "beside", &old);
    let beside = fake.commit(R, "beside", "Beside", &[("z", Some("z"))]);
    let descends = async |ancestor: &str, commit: &str| {
        forgejo.descends_from(REPO, ancestor, commit).await.unwrap()
    };
    assert_eq!(descends(&old, &new).await, Some(true));
    assert_eq!(descends(&old, &side).await, Some(true));
    assert_eq!(descends(&new, &new).await, Some(true));
    assert_eq!(descends(&new, &old).await, Some(false));
    assert_eq!(descends(&new, &beside).await, Some(false));
    let gone = "a".repeat(40);
    assert_eq!(descends(&old, &gone).await, None);
    assert_eq!(descends(&gone, &new).await, None);
    assert_eq!(descends(&gone, &gone).await, None);
}

#[tokio::test]
async fn an_answer_that_doesnt_say_a_push_is_a_fast_forward_is_an_error() {
    let (fake, forgejo) = fake().await;
    let old = fake.head(R, "main");
    let new = fake.commit(R, "main", "New", &[("x", Some("x"))]);
    for name in ["main", &old[..12], "", "HEAD", "main...main"] {
        assert!(
            forgejo.descends_from(REPO, name, &new).await.is_err(),
            "{name}"
        );
        assert!(
            forgejo.descends_from(REPO, &old, name).await.is_err(),
            "{name}"
        );
    }
    // No count with it, whatever else it says.
    for answer in [
        json!([]),
        json!({}),
        json!(null),
        json!({"total_commits": 0}),
    ] {
        let (fake, forgejo) = serve(Fake::with_repo(R)).await;
        let old = fake.head(R, "main");
        let new = fake.commit(R, "main", "New", &[("x", Some("x"))]);
        fake.answer_instead("GET /repos/o/r/commits?", 200, answer);
        assert!(forgejo.descends_from(REPO, &old, &new).await.is_err());
    }
    fake.answer_instead("GET /repos/o/r/commits?", 500, json!({"message": ""}));
    assert!(forgejo.descends_from(REPO, &old, &new).await.is_err());
}

#[tokio::test]
async fn conflicts_are_the_files_both_sides_changed_in_the_same_place() {
    let (fake, forgejo) = fake().await;
    let lines = |n: usize, line: &str| {
        let lines: Vec<String> = (0..20)
            .map(|i| if i == n { line.into() } else { i.to_string() })
            .collect();
        lines.join("\n") + "\n"
    };
    let original = lines(99, "");
    let files = ["apart", "same", "alike", "gone"].map(|name| (name, Some(original.as_str())));
    fake.commit(R, "main", "Base", &files);
    let (first, last, both) = (lines(1, "mine"), lines(18, "theirs"), lines(1, "other"));
    feature(
        &fake,
        &[
            ("apart", Some(&first)),
            ("same", Some(&first)),
            ("alike", Some(&first)),
            ("gone", Some(&first)),
            ("only", Some("x")),
        ],
    );
    assert!(
        forgejo
            .conflicts(REPO, "main", "feature")
            .await
            .unwrap()
            .is_empty()
    );
    fake.commit(
        R,
        "main",
        "Meanwhile",
        &[
            ("apart", Some(&last)),
            ("same", Some(&both)),
            ("alike", Some(&first)),
            ("gone", None),
        ],
    );
    assert_eq!(
        forgejo.conflicts(REPO, "main", "feature").await.unwrap(),
        ["gone", "same"]
    );

    // With a new file too, the one gone may have moved there, which git follows.
    fake.commit(R, "main", "Move", &[("moved", Some(&original))]);
    assert_eq!(
        forgejo.conflicts(REPO, "main", "feature").await.unwrap(),
        ["same"]
    );
}

fn pull_from(fake: &Fake, head: &str) -> u64 {
    if !fake.repo(R, |r| r.branches.contains_key(head)) {
        fake.branch(R, head, &fake.head(R, "main"));
    }
    fake.open_pull(R, head, "main")
}

#[tokio::test]
async fn a_branchs_pull_requests_are_those_from_it_and_not_a_forks() {
    for is_15 in [false, true] {
        let (fake, forgejo) = fake().await;
        fake.data(|data| (data.is_15, data.longest_page) = (is_15, 3));
        let first = pull_from(&fake, "feature");
        for n in 0..10 {
            pull_from(&fake, &format!("other-{n}"));
        }
        let (fork, agit, closed) = (
            pull_from(&fake, "feature"),
            pull_from(&fake, "feature"),
            pull_from(&fake, "feature"),
        );
        fake.pull(R, fork, |p| p.head_repo = Some("x/r".into()));
        fake.pull(R, agit, |p| p.agit = true);
        fake.pull(R, closed, |p| p.open = false);
        let gone = pull_from(&fake, "feature");
        fake.pull(R, gone, |p| p.head_repo = None);
        let second = fake.open_pull(R, "feature", "release");
        let from = |pulls: Vec<sloppod_contracts::forge::Pull>| {
            pulls.iter().map(|p| p.number).collect::<Vec<_>>()
        };
        assert_eq!(
            from(forgejo.open_pulls_from(REPO, "feature").await.unwrap()),
            [first, second]
        );
        // A deleted branch can come back with the next push.
        fake.repo(R, |r| r.branches.remove("feature"));
        assert_eq!(
            from(forgejo.open_pulls_from(REPO, "feature").await.unwrap()),
            [first, second]
        );
        assert!(
            forgejo
                .open_pulls_from(REPO, "Feature")
                .await
                .unwrap()
                .is_empty()
        );

        let base = async |pull| forgejo.open_pull_base(REPO, "feature", pull).await.unwrap();
        assert_eq!(base(Some(second)).await.as_deref(), Some("release"));
        assert_eq!(base(Some(closed)).await.as_deref(), Some("main"));
        assert_eq!(base(None).await.as_deref(), Some("main"));
        assert_eq!(
            forgejo.open_pull_base(REPO, "none", None).await.unwrap(),
            None
        );
    }
}

#[tokio::test]
async fn a_list_that_may_leave_a_pull_request_out_is_an_error() {
    let (fake, forgejo) = fake().await;
    let number = pull_from(&fake, "feature");
    fake.pull(R, number, |p| p.broken = true);
    assert!(forgejo.open_pulls_from(REPO, "feature").await.is_err());
    assert!(forgejo.cancel_auto_merge(REPO, "feature").await.is_err());

    // More of them than are read.
    let (fake, forgejo) = serve(Fake::with_repo(R)).await;
    fake.data(|data| (data.is_15, data.longest_page) = (true, 1));
    for n in 0..41 {
        pull_from(&fake, &format!("b{n}"));
    }
    assert!(forgejo.open_pulls_from(REPO, "b0").await.is_err());
    for answer in [json!({}), json!("x")] {
        let (fake, forgejo) = serve(Fake::with_repo(R)).await;
        fake.answer_instead("GET /repos/o/r/pulls?", 200, answer);
        assert!(forgejo.open_pulls_from(REPO, "b0").await.is_err());
    }
}

#[tokio::test]
async fn a_push_cancels_every_scheduled_merge_of_its_branch() {
    let (fake, forgejo) = fake().await;
    let (one, two, idle) = (
        pull_from(&fake, "feature"),
        pull_from(&fake, "feature"),
        pull_from(&fake, "feature"),
    );
    let other = pull_from(&fake, "other");
    for number in [one, two, other] {
        fake.pull(R, number, |p| p.scheduled = Some(json!({})));
    }
    assert_eq!(
        forgejo.cancel_auto_merge(REPO, "feature").await.unwrap(),
        [one, two]
    );
    assert!(fake.pull(R, other, |p| p.scheduled.is_some()));
    assert!(
        forgejo
            .cancel_auto_merge(REPO, "feature")
            .await
            .unwrap()
            .is_empty()
    );

    assert!(forgejo.cancel_merge(REPO, other).await.unwrap());
    assert!(!forgejo.cancel_merge(REPO, idle).await.unwrap());
    // The same 404 as for one that had none scheduled.
    assert!(forgejo.cancel_merge(REPO, 9999).await.is_err());

    for status in [401, 403, 423, 500, 200] {
        let (fake, forgejo) = serve(Fake::with_repo(R)).await;
        let number = pull_from(&fake, "feature");
        fake.answer_instead(
            &format!("DELETE /repos/o/r/pulls/{number}/merge"),
            status,
            json!({"message": "no"}),
        );
        assert!(
            forgejo.cancel_auto_merge(REPO, "feature").await.is_err(),
            "{status}"
        );
    }
}

#[tokio::test]
async fn a_pull_request_is_read_with_its_draft_told_apart_from_its_title() {
    let (fake, forgejo) = fake().await;
    let number = pull_from(&fake, "feature");
    fake.pull(R, number, |p| p.title = "wip: [WIP] Add it".into());
    let pull = forgejo.pull(REPO, number).await.unwrap();
    assert_eq!(
        (pull.title.as_str(), pull.draft, pull.state),
        ("Add it", true, PullState::Open)
    );
    assert_eq!(
        pull.url,
        format!("https://git.example.com/o/r/pulls/{number}")
    );
    assert_eq!(
        (pull.head.as_str(), pull.base.as_str()),
        ("feature", "main")
    );
    assert_eq!(pull.head_repo.as_deref(), Some(REPO));
    assert_eq!(
        (pull.author.as_str(), pull.head_sha),
        (LOGIN, fake.head(R, "feature"))
    );
    fake.pull(R, number, |p| (p.open, p.merged) = (false, true));
    fake.repo(R, |r| r.branches.remove("feature"));
    let pull = forgejo.pull(REPO, number).await.unwrap();
    assert_eq!(
        (pull.state, pull.head.as_str()),
        (PullState::Merged, "feature")
    );
    assert!(forgejo.pull(REPO, 9999).await.is_err());
}

#[tokio::test]
async fn a_draft_stays_one_until_its_marked_ready() {
    let (fake, forgejo) = fake().await;
    fake.branch(R, "feature", &fake.head(R, "main"));
    let new = |title: &str, draft| NewPull {
        title: title.into(),
        body: "Why.\n\nCo-Authored-By: Claude <noreply@anthropic.com>".into(),
        base: "main".into(),
        head: "feature".into(),
        draft,
    };
    let pull = forgejo
        .create_pull(REPO, &new("Add it", true))
        .await
        .unwrap();
    assert_eq!(
        (pull.title.as_str(), pull.draft, pull.body.as_str()),
        ("Add it", true, "Why.")
    );
    let title = || fake.pull(R, pull.number, |p| p.title.clone());
    assert_eq!(title(), "WIP: Add it");
    let change = async |change: PullChange| forgejo.update_pull(REPO, pull.number, &change).await;
    change(PullChange {
        title: Some("Add that".into()),
        ..PullChange::default()
    })
    .await
    .unwrap();
    assert_eq!(title(), "WIP: Add that");
    change(PullChange {
        body: Some("New.".into()),
        open: Some(false),
        ..PullChange::default()
    })
    .await
    .unwrap();
    assert_eq!(
        fake.pull(R, pull.number, |p| (
            p.title.clone(),
            p.body.clone(),
            p.open
        )),
        ("WIP: Add that".into(), "New.".into(), false)
    );
    change(PullChange {
        ready: true,
        open: Some(true),
        ..PullChange::default()
    })
    .await
    .unwrap();
    assert_eq!(title(), "Add that");
    // One that isn't a draft doesn't become one by its title.
    change(PullChange {
        title: Some("WIP: Other".into()),
        ..PullChange::default()
    })
    .await
    .unwrap();
    assert_eq!(title(), "Other");
    assert!(
        change(PullChange {
            title: Some("[wip] ".into()),
            ..PullChange::default()
        })
        .await
        .is_err()
    );
    let writes = fake.requests().len();
    change(PullChange::default()).await.unwrap();
    assert_eq!(fake.requests().len(), writes);

    let ready = forgejo
        .create_pull(REPO, &new("wip:Add it", false))
        .await
        .unwrap();
    assert!(!ready.draft);
    assert!(forgejo.create_pull(REPO, &new("", true)).await.is_err());
    assert!(
        forgejo
            .create_pull(
                REPO,
                &NewPull {
                    head: "x:feature".into(),
                    ..new("t", false)
                }
            )
            .await
            .is_err()
    );
    assert!(
        forgejo
            .create_pull(
                REPO,
                &NewPull {
                    head: "gone".into(),
                    ..new("t", false)
                }
            )
            .await
            .is_err()
    );
}

#[tokio::test]
async fn a_draft_marked_in_a_way_sloppod_doesnt_know_isnt_said_to_be_ready() {
    let (fake, forgejo) = fake().await;
    let number = pull_from(&fake, "feature");
    let still = json!({"number": number, "title": "Entwurf: X", "draft": true, "state": "open"});
    fake.answer_instead(
        &format!("GET /repos/o/r/pulls/{number}"),
        200,
        still.clone(),
    );
    fake.answer_instead(&format!("PATCH /repos/o/r/pulls/{number}"), 201, still);
    let ready = PullChange {
        ready: true,
        ..PullChange::default()
    };
    let refused = forgejo
        .update_pull(REPO, number, &ready)
        .await
        .unwrap_err()
        .to_string();
    assert!(refused.contains("still a draft"), "{refused}");
}

fn status(fake: &Fake, sha: &str, id: u64, context: &str, state: &str) {
    let status =
        json!({"id": id, "context": context, "status": state, "target_url": "/o/r/actions/runs/1"});
    fake.repo(R, |r| {
        r.statuses.entry(sha.into()).or_default().push(status)
    });
}

#[tokio::test]
async fn a_pull_requests_status_has_its_newest_checks_and_the_reviews_that_stand() {
    let (fake, forgejo) = fake().await;
    fake.data(|data| data.longest_page = 2);
    let sha = feature(&fake, &[("x", Some("x"))]);
    let number = pull_from(&fake, "feature");
    let checks = forgejo.pull_status(REPO, number).await.unwrap().checks;
    assert!(checks.is_empty());
    for (id, (context, state)) in [
        ("build", "failure"),
        ("lint", "pending"),
        ("test", "error"),
        ("build", "success"),
        ("docs", "warning"),
    ]
    .into_iter()
    .enumerate()
    {
        status(&fake, &sha, id as u64 + 1, context, state);
    }
    let review = |id: u64, state: &str, stale: bool, dismissed: bool| {
        json!({"id": id, "user": {"login": "rev"}, "state": state, "body": "b", "stale": stale, "dismissed": dismissed,
               "html_url": "javascript:alert(1)"})
    };
    fake.pull(R, number, |p| {
        p.reviews = vec![
            review(1, "APPROVED", true, false),
            review(2, "APPROVED", false, false),
            review(3, "REQUEST_CHANGES", true, false),
            review(4, "REQUEST_CHANGES", false, true),
            review(5, "PENDING", false, false),
            review(6, "COMMENT", false, false),
            review(7, "REQUEST_REVIEW", false, false),
        ];
    });
    let found = forgejo.pull_status(REPO, number).await.unwrap();
    let checks: Vec<_> = found
        .checks
        .iter()
        .map(|c| (c.name.as_str(), c.state))
        .collect();
    assert_eq!(
        checks,
        [
            ("build", CheckState::Success),
            ("docs", CheckState::Success),
            ("lint", CheckState::Pending),
            ("test", CheckState::Failure)
        ]
    );
    assert_eq!(
        found.checks[0].url.as_deref(),
        Some("https://git.example.com/o/r/actions/runs/1")
    );
    let reviews: Vec<_> = found
        .reviews
        .iter()
        .map(|r| (r.id.as_str(), r.state))
        .collect();
    assert_eq!(
        reviews,
        [
            ("2", ReviewState::Approved),
            ("3", ReviewState::ChangesRequested),
            ("6", ReviewState::Commented)
        ]
    );
    assert_eq!(found.reviews[0].url, found.pull.url);
    assert_eq!(found.mergeable, Some(true));
}

#[tokio::test]
async fn a_pull_request_is_unmergeable_only_when_its_files_conflict() {
    let (fake, forgejo) = fake().await;
    feature(&fake, &[("README.md", Some("mine\n"))]);
    let number = pull_from(&fake, "feature");
    // Still being checked: the Forgejo says no.
    fake.pull(R, number, |p| p.mergeable = false);
    assert_eq!(
        forgejo.pull_status(REPO, number).await.unwrap().mergeable,
        None
    );
    fake.commit(R, "main", "Meanwhile", &[("README.md", Some("theirs\n"))]);
    assert_eq!(
        forgejo.pull_status(REPO, number).await.unwrap().mergeable,
        Some(false)
    );
}

#[tokio::test]
async fn a_merge_is_scheduled_at_the_commit_it_was_approved_at() {
    let (fake, forgejo) = fake().await;
    let sha = feature(&fake, &[("x", Some("x"))]);
    status(&fake, &sha, 1, "build", "pending");
    let number = pull_from(&fake, "feature");
    fake.pull(R, number, |p| {
        p.body = "Why.\nCo-Authored-By: Claude <noreply@anthropic.com>".into()
    });
    assert!(
        forgejo
            .schedule_merge(REPO, number, &"a".repeat(40))
            .await
            .is_err()
    );
    assert!(fake.pull(R, number, |p| p.scheduled.is_none()));
    forgejo.schedule_merge(REPO, number, &sha).await.unwrap();
    let with = fake.pull(R, number, |p| p.scheduled.clone()).unwrap();
    assert_eq!(
        (&with["Do"], &with["head_commit_id"]),
        (&json!("squash"), &json!(sha))
    );
    assert_eq!(
        with["MergeTitleField"],
        format!("Change feature (#{number})")
    );
    assert_eq!(with["MergeMessageField"], "Why.");
    // Again is fine.
    forgejo.schedule_merge(REPO, number, &sha).await.unwrap();
    forgejo.cancel_merge(REPO, number).await.unwrap();

    // Not the repository's default when it doesn't allow it.
    fake.repo(R, |r| r.merging["allow_squash_merge"] = json!(false));
    forgejo.schedule_merge(REPO, number, &sha).await.unwrap();
    assert_eq!(
        fake.pull(R, number, |p| p.scheduled.take()).unwrap()["Do"],
        "merge"
    );
    fake.repo(R, |r| r.merging = json!({}));
    assert!(forgejo.schedule_merge(REPO, number, &sha).await.is_err());
}

#[tokio::test]
async fn a_push_landing_as_a_merge_is_scheduled_cancels_it() {
    let (fake, forgejo) = fake().await;
    let sha = feature(&fake, &[("x", Some("x"))]);
    status(&fake, &sha, 1, "build", "pending");
    let number = pull_from(&fake, "feature");
    let pushed = fake.commit_with(R, std::slice::from_ref(&sha), "Unreviewed", vec![]);
    fake.data(|data| data.push_as_scheduled = Some((R.into(), "feature".into(), pushed)));
    let refused = forgejo
        .schedule_merge(REPO, number, &sha)
        .await
        .unwrap_err()
        .to_string();
    assert!(refused.contains("its merge was cancelled"), "{refused}");
    assert!(fake.pull(R, number, |p| p.scheduled.is_none()));
}

#[tokio::test]
async fn one_whose_checks_passed_is_merged_and_a_draft_or_closed_one_refused() {
    let (fake, forgejo) = fake().await;
    let sha = feature(&fake, &[("x", Some("x"))]);
    let number = pull_from(&fake, "feature");
    fake.pull(R, number, |p| p.title = "WIP: x".into());
    let refused = forgejo
        .schedule_merge(REPO, number, &sha)
        .await
        .unwrap_err()
        .to_string();
    assert!(refused.contains("Work in progress"), "{refused}");
    fake.pull(R, number, |p| p.title = "x".into());
    forgejo.schedule_merge(REPO, number, &sha).await.unwrap();
    assert!(fake.pull(R, number, |p| p.merged));
    assert!(forgejo.schedule_merge(REPO, number, &sha).await.is_err());
}

#[tokio::test]
async fn issues_are_opened_changed_and_commented_on() {
    let (fake, forgejo) = fake().await;
    fake.repo(R, |r| {
        r.labels = BTreeMap::from([(900, "Bug".into()), (901, "12".into())])
    });
    fake.data(|data| {
        let labels = BTreeMap::from([(950, "area/ci".to_owned())]);
        data.organisations.insert("o".into(), labels);
    });
    let labels = ["bug", "AREA/CI", "new one"].map(str::to_owned);
    let issue = forgejo
        .create_issue(REPO, "T", "B\n🤖 Generated with Claude Code", &labels)
        .await
        .unwrap();
    assert_eq!(
        (issue.title.as_str(), issue.body.as_str(), issue.open),
        ("T", "B", true)
    );
    assert_eq!(issue.labels, ["Bug", "area/ci", "new one"]);
    assert_eq!(
        issue.url,
        format!("https://git.example.com/o/r/issues/{}", issue.number)
    );
    assert_eq!(fake.repo(R, |r| r.labels.len()), 3);

    let change = IssueChange {
        title: Some("T2".into()),
        open: Some(false),
        add_labels: vec!["12".into()],
        remove_labels: vec!["Area/CI".into(), "bug".into(), "never had".into()],
        ..IssueChange::default()
    };
    forgejo
        .update_issue(REPO, issue.number, &change)
        .await
        .unwrap();
    let now = forgejo.issue(REPO, issue.number).await.unwrap();
    assert_eq!(
        (now.title.as_str(), now.body.as_str(), now.open),
        ("T2", "B", false)
    );
    assert_eq!(now.labels, ["new one", "12"]);

    forgejo.comment(REPO, issue.number, "One").await.unwrap();
    forgejo.comment(REPO, issue.number, "Two").await.unwrap();
    assert_eq!(
        forgejo.comments(REPO, issue.number).await.unwrap(),
        ["One", "Two"]
    );
    assert!(forgejo.comment(REPO, 9999, "x").await.is_err());
    assert!(forgejo.issue(REPO, 9999).await.is_err());
}

#[tokio::test]
async fn a_token_that_cant_read_organisations_still_labels() {
    let (fake, forgejo) = fake().await;
    fake.data(|data| data.limited = true);
    let issue = forgejo
        .create_issue(REPO, "T", "B", &["x".into()])
        .await
        .unwrap();
    assert_eq!(issue.labels, ["x"]);
}

#[tokio::test]
async fn issues_are_listed_whole_without_pull_requests() {
    let (fake, forgejo) = fake().await;
    fake.data(|data| data.longest_page = 4);
    fake.repo(R, |r| {
        for number in 1..=30 {
            let issue = FakeIssue {
                number,
                title: format!("#{number}"),
                body: String::new(),
                open: number % 2 == 0,
                labels: Vec::new(),
                comments: Vec::new(),
                is_pull: number % 10 == 0,
            };
            r.issues.insert(number, issue);
        }
    });
    let open = forgejo.open_issues(REPO).await.unwrap();
    assert_eq!(open.len(), 12);
    let since = chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap();
    assert_eq!(forgejo.issues_since(REPO, since).await.unwrap().len(), 27);
    let asked = fake.requests().join("\n");
    assert!(asked.contains("since=2023-11-14T22:13:20Z"), "{asked}");
}

#[tokio::test]
async fn a_run_is_of_the_branch_it_ran_on_in_the_repository_thats_in() {
    let (fake, forgejo) = fake().await;
    let run = |fork: Value, event: &str, prettyref: &str, payload: Value| {
        json!({"id": 1, "commit_sha": "abc", "is_fork_pull_request": fork, "event": event, "trigger_event": event,
               "prettyref": prettyref, "event_payload": payload.to_string()})
    };
    let pull = |repo: Value, flow: u8| json!({"pull_request": {"flow": flow, "head": {"label": "feature", "ref": "feature", "repo": repo}}});
    let (own, fork) = (json!({"full_name": R}), json!({"full_name": "x/r"}));
    let at = |repo: &str, branch: &str| (repo.to_owned(), branch.to_owned());
    for (run, expected) in [
        (
            run(
                json!(false),
                "push",
                "feature",
                json!({"ref": "refs/heads/feature"}),
            ),
            at(REPO, "feature"),
        ),
        // A tag called what a branch is.
        (
            run(
                json!(false),
                "push",
                "feature",
                json!({"ref": "refs/tags/feature"}),
            ),
            at("", ""),
        ),
        (
            run(
                json!(false),
                "workflow_dispatch",
                "a/b",
                json!({"ref": "refs/heads/a/b"}),
            ),
            at(REPO, "a/b"),
        ),
        (
            run(json!(false), "schedule", "main", json!({})),
            at(REPO, "main"),
        ),
        (run(json!(false), "issues", "#3", json!({})), at("", "")),
        (
            run(json!(false), "pull_request", "#3", pull(own.clone(), 0)),
            at(REPO, "feature"),
        ),
        (
            run(json!(true), "pull_request", "#3", pull(fork, 0)),
            at("git.example.com/x/r", "feature"),
        ),
        // A comment on a pull request, whose run is the default branch's though it names the head.
        (
            run(json!(false), "issue_comment", "main", pull(own.clone(), 0)),
            at(REPO, "main"),
        ),
        (
            run(json!(false), "release", "feature", json!({})),
            at("", ""),
        ),
        // Said to be a fork's, but not which.
        (
            run(json!(true), "pull_request", "#3", pull(own.clone(), 0)),
            at("", ""),
        ),
        (
            run(json!(true), "pull_request", "#3", pull(json!(null), 0)),
            at("", ""),
        ),
        (
            run(json!(true), "pull_request", "feature", json!({})),
            at("", ""),
        ),
        (
            run(
                json!(null),
                "push",
                "feature",
                json!({"ref": "refs/heads/feature"}),
            ),
            at("", ""),
        ),
        (
            run(json!(false), "pull_request", "#3", pull(own, 1)),
            at("", ""),
        ),
    ] {
        fake.repo(R, |r| {
            r.runs.insert(1, run.clone());
            r.jobs.insert(5, json!({"id": 5, "run_id": 1}));
        });
        let (repo, branch) = expected;
        let expected = Some(RunHead {
            repo,
            branch,
            sha: "abc".into(),
        });
        assert_eq!(
            forgejo.run_head(REPO, RunRef::Run(1)).await.unwrap(),
            expected,
            "{run}"
        );
        assert_eq!(
            forgejo.run_head(REPO, RunRef::Job(5)).await.unwrap(),
            expected
        );
    }
    assert_eq!(forgejo.run_head(REPO, RunRef::Run(2)).await.unwrap(), None);
    assert_eq!(forgejo.run_head(REPO, RunRef::Job(2)).await.unwrap(), None);
    fake.data(|data| data.is_15 = true);
    assert_eq!(forgejo.run_head(REPO, RunRef::Job(5)).await.unwrap(), None);
}

#[tokio::test]
async fn a_pull_requests_checks_are_read_without_its_reviews() {
    let (fake, forgejo) = fake().await;
    let sha = feature(&fake, &[("x", Some("x"))]);
    let number = pull_from(&fake, "feature");
    status(&fake, &sha, 1, "build", "failure");
    status(&fake, &sha, 2, "build", "success");
    status(&fake, &sha, 3, "test", "pending");
    let (pull, checks) = forgejo.pull_checks(REPO, number).await.unwrap();
    assert_eq!(
        (pull.number, pull.head_sha.as_str()),
        (number, sha.as_str())
    );
    let checks: Vec<_> = checks.iter().map(|c| (c.name.as_str(), c.state)).collect();
    assert_eq!(
        checks,
        [
            ("build", CheckState::Success),
            ("test", CheckState::Pending)
        ]
    );
    assert!(forgejo.pull_checks(REPO, 999).await.is_err());
}

#[tokio::test]
async fn a_skills_commit_and_archive_are_fetched_with_the_token() {
    let (fake, forgejo) = fake().await;
    let main = fake.head(R, "main");
    assert_eq!(
        forgejo.commit_at(REPO, "HEAD").await.unwrap(),
        Some(main.clone())
    );
    assert_eq!(
        forgejo.commit_at(REPO, "main").await.unwrap(),
        Some(main.clone())
    );
    assert_eq!(forgejo.commit_at(REPO, "nothing").await.unwrap(), None);
    fake.answer_instead(
        &format!("GET /repos/o/r/archive/{main}.tar.gz"),
        200,
        json!("x".repeat(100)),
    );
    let archive = forgejo.tarball(REPO, &main, 1000).await.unwrap();
    assert_eq!(archive.len(), 102, "the answer as it came");
    assert!(
        fake.requests()
            .contains(&format!("GET /repos/o/r/archive/{main}.tar.gz")),
        "with the token: {:?}",
        fake.requests()
    );
    let refused = forgejo
        .tarball(REPO, &main, 50)
        .await
        .unwrap_err()
        .to_string();
    assert!(refused.contains("over"), "{refused}");
    assert!(
        forgejo.tarball(REPO, "main", 1000).await.is_err(),
        "a branch moves"
    );
    assert!(
        forgejo
            .tarball("other.example.org/o/r", &main, 1000)
            .await
            .is_err(),
        "another host's"
    );
}
