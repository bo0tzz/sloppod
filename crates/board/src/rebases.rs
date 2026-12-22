//! Keeps auto-merge on through a push that only brings a pull request up to date (#106). A push to the head of a
//! pull request set to merge itself turns that off, since new commits haven't been reviewed (ADR 3). Once the push
//! has landed, the change the pull request makes is compared with the one that was reviewed: if it's the same, as
//! after a rebase or a merge of the base, auto-merge goes back on, pinned to the new head. If it isn't, the runtime
//! proposes it to merge again at the new head (`Reapprove`), for a person to approve what changed.
//!
//! Pushes to a branch are admitted one at a time, each numbered as it is, and auto-merge only goes back on for the
//! latest, with the branch held so no push is admitted meanwhile. A push still landing never merges unreviewed.

use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;
use tracing::Instrument;

use sloppod_github::GitHubApp;
use sloppod_state::AppState;

pub use sloppod_state::rebases::{PushLog, Pusher, Recheck, Rechecks};

/// How long to wait for a push the authorizer let through to show as the pull request's head.
const LANDING: Duration = Duration::from_secs(120);
const POLL: Duration = Duration::from_secs(3);

/// A fingerprint of the change a diff makes, like `git patch-id`: the files it touches and the lines it adds and
/// removes, but not where they are or what's around them, so a rebase or a merge of the base doesn't change it.
/// `None` for a diff that changes binary files, whose content the diff doesn't show.
pub fn fingerprint(diff: &str) -> Option<String> {
    let mut hash = Sha256::new();
    for line in diff.lines() {
        if line.starts_with("Binary files ") || line.starts_with("GIT binary patch") {
            return None;
        }
        if line.starts_with(' ') || line.starts_with("@@") || line.starts_with("index ") {
            continue;
        }
        hash.update(line.as_bytes());
        hash.update(b"\n");
    }
    Some(hash.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// The files a diff touches, from its `diff --git a/<old> b/<new>` headers: both sides of a rename. Git quotes a name
/// with unusual characters (`"a/caf\303\251.md"`), which is unescaped. An unquoted header where a name has `" b/"` in
/// it can be split more than one way, so every way is listed: a standing approval that leaves paths out errs towards
/// leaving one out. `None` for a header that can't be read, which the caller takes as touching anything.
pub fn paths(diff: &str) -> Option<Vec<String>> {
    let mut paths: Vec<String> = Vec::new();
    let mut add = |path: String| {
        if !paths.contains(&path) {
            paths.push(path);
        }
    };
    for line in diff.lines() {
        let Some(names) = line.strip_prefix("diff --git ") else {
            continue;
        };
        if names.starts_with('"') || names.ends_with('"') {
            let (old, rest) = git_name(names)?;
            let (new, rest) = git_name(rest.strip_prefix(' ')?)?;
            if !rest.is_empty() {
                return None;
            }
            add(old.strip_prefix("a/")?.to_owned());
            add(new.strip_prefix("b/")?.to_owned());
            continue;
        }
        let names = names.strip_prefix("a/")?;
        let mut split = false;
        for (at, _) in names.match_indices(" b/") {
            add(names[..at].to_owned());
            add(names[at + 3..].to_owned());
            split = true;
        }
        if !split {
            return None;
        }
    }
    Some(paths)
}

/// One name of a `diff --git` header, quoted or not, and what follows it. An unquoted one runs to the next space,
/// which is only used where the other name is quoted.
fn git_name(text: &str) -> Option<(String, &str)> {
    let Some(quoted) = text.strip_prefix('"') else {
        return match text.find(' ') {
            Some(at) if text[at + 1..].starts_with('"') => {
                Some((text[..at].to_owned(), &text[at..]))
            }
            Some(_) => None,
            None => Some((text.to_owned(), "")),
        };
    };
    let mut bytes = Vec::new();
    let mut chars = quoted.char_indices();
    while let Some((at, c)) = chars.next() {
        match c {
            '"' => {
                return Some((
                    String::from_utf8_lossy(&bytes).into_owned(),
                    &quoted[at + 1..],
                ));
            }
            '\\' => {
                let (_, escaped) = chars.next()?;
                let byte = match escaped {
                    'a' => 7,
                    'b' => 8,
                    't' => b'\t',
                    'n' => b'\n',
                    'v' => 11,
                    'f' => 12,
                    'r' => b'\r',
                    '"' => b'"',
                    '\\' => b'\\',
                    '0'..='7' => {
                        let mut value = escaped.to_digit(8)?;
                        for _ in 0..2 {
                            value = value * 8 + chars.next()?.1.to_digit(8)?;
                        }
                        u8::try_from(value).ok()?
                    }
                    _ => return None,
                };
                bytes.push(byte);
            }
            c => bytes.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes()),
        }
    }
    None
}

/// What a recheck needs from GitHub.
#[async_trait]
trait Pulls: Send + Sync {
    /// A pull request's head commit, base branch, node id and whether it's open.
    async fn pull(&self, repo: &str, number: u64) -> anyhow::Result<Value>;
    /// The diff from `base` to the commit `sha`, as of their merge base.
    async fn diff(&self, repo: &str, base: &str, sha: &str) -> anyhow::Result<String>;
    async fn enable(&self, repo: &str, node_id: &str, sha: &str) -> anyhow::Result<()>;
}

#[async_trait]
impl Pulls for GitHubApp {
    async fn pull(&self, repo: &str, number: u64) -> anyhow::Result<Value> {
        GitHubApp::pull(self, repo, number).await
    }

    async fn diff(&self, repo: &str, base: &str, sha: &str) -> anyhow::Result<String> {
        self.diff_to(repo, base, sha).await
    }

    async fn enable(&self, repo: &str, node_id: &str, sha: &str) -> anyhow::Result<()> {
        self.enable_auto_merge(repo, node_id, sha, true)
            .await
            .map(|_| ())
    }
}

/// Has a person approve again a pull request whose change a push changed: the runtime proposes it to merge at the new
/// head. Returns what to tell the session.
#[async_trait]
pub trait Reapprove: Send + Sync {
    async fn reapprove(
        &self,
        state: &AppState,
        recheck: &Recheck,
        pull: u64,
    ) -> anyhow::Result<String>;
}

/// What runs after a push the authorizer let through, on the replica that let it through: its recheck here and the
/// board's update (`board::run`). A stopping replica waits for them ([`settle`]): the board's update isn't resumed
/// elsewhere, and a recheck resumed elsewhere ([`resume`]) starts over.
static AFTER_PUSH: std::sync::LazyLock<tokio::sync::watch::Sender<usize>> =
    std::sync::LazyLock::new(|| tokio::sync::watch::Sender::new(0));

/// One piece of work after a push, going until it's dropped.
pub struct AfterPush(());

pub fn after_push() -> AfterPush {
    AFTER_PUSH.send_modify(|going| *going += 1);
    AfterPush(())
}

impl Drop for AfterPush {
    fn drop(&mut self) {
        AFTER_PUSH.send_modify(|going| *going -= 1);
    }
}

/// Waits up to `within` for the work after pushes to finish, as the replica stops; says whether it did. Most finishes
/// in seconds, once GitHub shows the push. Work still going then is cut off with the process: another replica resumes a
/// recheck once this one is gone ([`resume`]), and the board reads the branch at its next push.
pub async fn settle(within: Duration) -> bool {
    let mut going = AFTER_PUSH.subscribe();
    tokio::time::timeout(within, going.wait_for(|going| *going == 0))
        .await
        .is_ok()
}

/// How often a replica looks for rechecks whose replica is gone.
const RESUME_EVERY: Duration = Duration::from_secs(30);

/// Takes over, every [`RESUME_EVERY`], the rechecks of pushes whose replica is gone, as one died or stopped before they
/// were done (ADR 38): each is rechecked here from the start, as if this replica had admitted its push. One taken over
/// from a replica that only paused may run there too; whichever holds the branch second finds its pull requests no
/// longer waiting, and leaves them.
async fn resume(state: AppState) {
    let mut every = tokio::time::interval(RESUME_EVERY);
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        every.tick().await;
        if sloppod_db::claims::stopping(state.replica) {
            return;
        }
        match state.rechecks.resume().await {
            Ok(resumed) => {
                for recheck in resumed {
                    tracing::info!(repo = %recheck.repo, branch = %recheck.branch, admission = recheck.admission, "resuming a push's recheck whose replica is gone");
                    state.rechecks.send(recheck);
                }
            }
            Err(e) => tracing::warn!(error = %e, "resuming rechecks whose replica is gone"),
        }
    }
}

pub async fn run(
    state: AppState,
    mut rechecks: mpsc::UnboundedReceiver<Recheck>,
    reapprove: std::sync::Arc<dyn Reapprove>,
) {
    tokio::spawn(resume(state.clone()));
    while let Some(recheck) = rechecks.recv().await {
        let (state, reapprove) = (state.clone(), reapprove.clone());
        let going = after_push();
        tokio::spawn(async move {
            let _going = going;
            let span = sloppod_github::acting_span(
                &recheck.session.to_string(),
                recheck.credential.as_deref(),
            );
            let app = match state
                .credentials
                .github_as(&recheck.owner, recheck.credential.as_deref())
                .await
            {
                Ok(app) => app,
                Err(e) => {
                    tracing::warn!(error = %e, "nothing to recheck a push with");
                    // Told once: not by a recheck of the same push that another replica finished, or took over and gave
                    // up on, first, nor once a later push took over. The pull requests stay waiting, for the next push
                    // to recheck.
                    match state.rechecks.give_up(&recheck).await {
                        Ok(true) => {}
                        Ok(false) => return,
                        Err(e) => {
                            tracing::warn!(repo = %recheck.repo, branch = %recheck.branch, error = %e, "giving up a push's recheck")
                        }
                    }
                    state
                        .hub
                        .notify(
                            recheck.session,
                            format!(
                                "sloppod: your push to `{}` turned auto-merge off, and it couldn't be checked to turn it \
                                 back on ({e}), so {} need{} merging by hand. {}",
                                recheck.branch,
                                recheck
                                    .pulls
                                    .iter()
                                    .map(|(n, _)| crate::pulls::pull_ref(&recheck.repo, *n))
                                    .collect::<Vec<_>>()
                                    .join(", "),
                                if recheck.pulls.len() == 1 { "s" } else { "" },
                                crate::pulls::TELL_THE_USER
                            ),
                        )
                        .await;
                    return;
                }
            };
            let outcomes = recheck_push(&state.rechecks, app.as_ref(), &recheck, LANDING, POLL)
                .instrument(span)
                .await;
            for (pull, mut outcome) in outcomes {
                if outcome == Outcome::Changed {
                    match reapprove.reapprove(&state, &recheck, pull).await {
                        Ok(text) => {
                            state.hub.notify(recheck.session, text).await;
                            continue;
                        }
                        Err(e) => {
                            tracing::warn!(repo = %recheck.repo, pull, error = %e, "proposing a changed pull request to merge again");
                            outcome = Outcome::Off(format!(
                                "the change it makes isn't the one that was reviewed, and it couldn't be proposed to merge \
                                 again ({e:#})"
                            ));
                        }
                    }
                }
                if let Some(text) = notice(&recheck.repo, &recheck.branch, pull, &outcome) {
                    state.hub.notify(recheck.session, text).await;
                }
            }
        });
    }
}

#[derive(Debug, PartialEq)]
enum Outcome {
    /// The change is the one that was reviewed; auto-merge is on again.
    Kept,
    /// The change isn't the one that was reviewed: auto-merge stays off, and it's proposed to merge again.
    Changed,
    /// Auto-merge stays off, for this reason.
    Off(String),
    /// A later push to the branch was admitted; its own recheck says what happened.
    Superseded,
}

fn notice(repo: &str, branch: &str, pull: u64, outcome: &Outcome) -> Option<String> {
    let pull_ref = crate::pulls::pull_ref(repo, pull);
    match outcome {
        // What was expected: nothing for the agent to do, and a notice would cost an idle session a turn.
        Outcome::Kept => None,
        // Told by what proposes it again.
        Outcome::Changed => None,
        Outcome::Off(why) => Some(format!(
            "sloppod: `{branch}` is the head of {pull_ref}, which was set to merge once its checks pass. After \
             your push {why}, so auto-merge is off and it needs merging by hand. {} It's at {}.",
            crate::pulls::TELL_THE_USER,
            crate::pulls::pull_url(repo, pull)
        )),
        Outcome::Superseded => None,
    }
}

/// What checking one pull request found, before anything is turned back on.
enum Checked {
    /// Its change is the one reviewed; auto-merge can go back on for this node id.
    Matches(String),
    Changed,
    Off(String),
    Superseded,
}

/// Rechecks each pull request a push landed on, then, holding the branch, turns auto-merge back on where the change
/// is the one reviewed, if no later push has been admitted. No push can be admitted while it does.
async fn recheck_push(
    rechecks: &Rechecks,
    github: &dyn Pulls,
    recheck: &Recheck,
    landing: Duration,
    poll: Duration,
) -> Vec<(u64, Outcome)> {
    let mut checked = Vec::new();
    for (pull, reviewed) in &recheck.pulls {
        let found = check_pull(rechecks, github, recheck, *pull, reviewed, landing, poll)
            .await
            .unwrap_or_else(|e| Checked::Off(format!("it couldn't be checked ({e:#})")));
        checked.push((*pull, found));
    }
    let superseded = || {
        recheck
            .pulls
            .iter()
            .map(|(pull, _)| (*pull, Outcome::Superseded))
            .collect()
    };
    if checked
        .iter()
        .any(|(_, c)| matches!(c, Checked::Superseded))
    {
        return superseded();
    }
    let branch = match rechecks.hold(&recheck.repo, &recheck.branch).await {
        Ok(branch) => branch,
        Err(e) => {
            return recheck
                .pulls
                .iter()
                .map(|(pull, _)| {
                    (
                        *pull,
                        Outcome::Off(format!("it couldn't be checked ({e:#})")),
                    )
                })
                .collect();
        }
    };
    // Another replica's recheck of the same push finished them, having taken it over while this one paused.
    if branch.latest != recheck.admission
        || !recheck.pulls.iter().any(|(pull, _)| branch.waits_on(*pull))
    {
        return superseded();
    }
    let mut outcomes = Vec::new();
    for (pull, found) in checked {
        let outcome = match found {
            Checked::Matches(node_id) => {
                match github.enable(&recheck.repo, &node_id, &recheck.sha).await {
                    Ok(()) => Outcome::Kept,
                    Err(e) => Outcome::Off(format!("it couldn't be set to merge again ({e:#})")),
                }
            }
            Checked::Changed => Outcome::Changed,
            Checked::Off(why) => Outcome::Off(why),
            Checked::Superseded => Outcome::Superseded,
        };
        outcomes.push((pull, outcome));
    }
    if let Err(e) = branch.clear().await {
        tracing::warn!(repo = %recheck.repo, branch = %recheck.branch, error = %e, "clearing a branch's rechecked pull requests");
    }
    outcomes
}

async fn check_pull(
    rechecks: &Rechecks,
    github: &dyn Pulls,
    recheck: &Recheck,
    number: u64,
    reviewed: &str,
    landing: Duration,
    poll: Duration,
) -> anyhow::Result<Checked> {
    let deadline = tokio::time::Instant::now() + landing;
    let pull = loop {
        if !rechecks.is_latest(recheck).await? {
            return Ok(Checked::Superseded);
        }
        let pull = github.pull(&recheck.repo, number).await?;
        if pull["head"]["sha"] == recheck.sha.as_str() {
            break pull;
        }
        if tokio::time::Instant::now() >= deadline {
            return Ok(Checked::Off("the push didn't show up on it".into()));
        }
        tokio::time::sleep(poll).await;
    };
    if pull["state"] != "open" {
        return Ok(Checked::Off("it's no longer open".into()));
    }
    let base = pull["base"]["ref"].as_str().unwrap_or_default();
    let diff = github.diff(&recheck.repo, base, &recheck.sha).await?;
    if fingerprint(&diff).as_deref() != Some(reviewed) {
        return Ok(Checked::Changed);
    }
    Ok(Checked::Matches(
        pull["node_id"].as_str().unwrap_or_default().to_owned(),
    ))
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use sqlx::PgPool;
    use uuid::Uuid;

    use super::*;

    const REVIEWED: &str = "diff --git a/src/a.rs b/src/a.rs
index 1111111..2222222 100644
--- a/src/a.rs
+++ b/src/a.rs
@@ -10,6 +10,7 @@ fn main() {
     let a = 1;
-    let b = 2;
+    let b = 3;
+    let c = 4;
     done();
 }
";

    #[test]
    fn a_diff_names_the_files_it_touches_both_sides_of_a_rename() {
        let renamed =
            "diff --git a/docs/adr/0001-x.md b/docs/old/0001-x.md\nsimilarity index 100%\n";
        assert_eq!(paths(REVIEWED).unwrap(), ["src/a.rs"]);
        assert_eq!(
            paths(&format!("{REVIEWED}{renamed}")).unwrap(),
            ["src/a.rs", "docs/adr/0001-x.md", "docs/old/0001-x.md"]
        );
        // Git quotes unusual names, escaping their bytes.
        let quoted = "diff --git \"a/docs/adr/caf\\303\\251 \\\"x\\\".md\" \"b/docs/adr/caf\\303\\251 \\\"x\\\".md\"\n";
        assert_eq!(paths(quoted).unwrap(), ["docs/adr/café \"x\".md"]);
        let one_quoted = "diff --git a/plain.md \"b/tab\\there.md\"\n";
        assert_eq!(paths(one_quoted).unwrap(), ["plain.md", "tab\there.md"]);
        // A name with " b/" in it can be split more than one way: every way is listed.
        let spaced = "diff --git a/x b/y b/x b/y\n";
        assert_eq!(
            paths(spaced).unwrap(),
            ["x", "y b/x b/y", "x b/y", "x b/y b/x", "y"]
        );
        // What can't be read isn't taken for nothing.
        assert_eq!(paths("diff --git \"a/unterminated\n"), None);
        assert_eq!(paths("diff --git \"a/x\\q\" \"b/x\"\n"), None);
    }

    /// The same change on a base that moved: other line numbers, index and context.
    const REBASED: &str = "diff --git a/src/a.rs b/src/a.rs
index 3333333..4444444 100644
--- a/src/a.rs
+++ b/src/a.rs
@@ -42,6 +42,7 @@ fn start() {
     let a = 10;
-    let b = 2;
+    let b = 3;
+    let c = 4;
     finish();
 }
";

    #[test]
    fn a_rebase_keeps_the_fingerprint() {
        assert!(fingerprint(REVIEWED).is_some());
        assert_eq!(fingerprint(REVIEWED), fingerprint(REBASED));
    }

    #[test]
    fn any_other_change_changes_it() {
        for changed in [
            REVIEWED.replace("let c = 4", "let c = 5"),
            REVIEWED.replace("+    let c = 4;\n", ""),
            REVIEWED.replace("src/a.rs", "src/b.rs"),
            format!(
                "{REVIEWED}diff --git a/x b/x\nnew file mode 100644\n--- /dev/null\n+++ b/x\n@@ -0,0 +1 @@\n+x\n"
            ),
        ] {
            assert_ne!(fingerprint(REVIEWED), fingerprint(&changed), "{changed}");
        }
    }

    #[test]
    fn a_binary_change_has_none() {
        let binary = format!(
            "{REVIEWED}diff --git a/logo.png b/logo.png\nindex 1..2 100644\nBinary files a/logo.png and b/logo.png differ\n"
        );
        assert_eq!(fingerprint(&binary), None);
    }

    #[test]
    fn the_agent_hears_why() {
        // Auto-merge going back on is what was expected, and nothing to act on.
        assert_eq!(notice("o/r", "s", 7, &Outcome::Kept), None);
        assert!(
            notice("o/r", "s", 7, &Outcome::Off("it's no longer open".into()))
                .unwrap()
                .contains("After your push it's no longer open, so auto-merge is off")
        );
        assert_eq!(notice("o/r", "s", 7, &Outcome::Superseded), None);
        // What proposes it to merge again tells the session.
        assert_eq!(notice("o/r", "s", 7, &Outcome::Changed), None);
    }

    /// A fake GitHub with one pull request, #7, whose head moves to whatever `heads` says next on each lookup.
    struct Fake {
        heads: Mutex<Vec<String>>,
        diff: String,
        calls: Mutex<Vec<String>>,
        /// Held while auto-merge is being turned on, to see what can happen meanwhile.
        enabling: tokio::sync::Mutex<()>,
    }

    impl Fake {
        fn new(heads: &[&str], diff: &str) -> Self {
            Self {
                heads: Mutex::new(heads.iter().rev().map(|h| (*h).to_owned()).collect()),
                diff: diff.to_owned(),
                calls: Mutex::default(),
                enabling: tokio::sync::Mutex::default(),
            }
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl Pulls for Fake {
        async fn pull(&self, _: &str, number: u64) -> anyhow::Result<Value> {
            let head = {
                let mut heads = self.heads.lock().unwrap();
                if heads.len() > 1 {
                    heads.pop().unwrap()
                } else {
                    heads[0].clone()
                }
            };
            Ok(serde_json::json!({
                "number": number, "state": "open", "node_id": format!("PR{number}"),
                "head": {"sha": head}, "base": {"ref": "main"},
            }))
        }

        async fn diff(&self, _: &str, _: &str, sha: &str) -> anyhow::Result<String> {
            self.calls.lock().unwrap().push(format!("diff {sha}"));
            Ok(self.diff.clone())
        }

        async fn enable(&self, _: &str, node_id: &str, sha: &str) -> anyhow::Result<()> {
            let _held = self.enabling.lock().await;
            self.calls
                .lock()
                .unwrap()
                .push(format!("enable {node_id} {sha}"));
            Ok(())
        }
    }

    /// One replica's rechecks.
    async fn rechecks(db: &PgPool) -> Arc<Rechecks> {
        Rechecks::new(db.clone(), Uuid::now_v7()).0
    }

    /// The session pushing `sha`.
    fn pusher(sha: &str) -> Pusher {
        Pusher {
            session: Uuid::nil(),
            owner: "dev".into(),
            credential: None,
            sha: sha.into(),
        }
    }

    /// Admits a push of `sha` to `s-1`, the head of #7, as the guard does, and returns its recheck.
    async fn push(rechecks: &Rechecks, sha: &str) -> Recheck {
        let admission = rechecks.admit("o/r", "s-1").await.unwrap();
        admission
            .recheck(vec![(7, fingerprint(REVIEWED).unwrap())], pusher(sha))
            .await
            .unwrap()
    }

    const QUICK: Duration = Duration::from_millis(1);

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn a_rebase_turns_auto_merge_back_on_at_the_new_head(db: PgPool) {
        let rechecks = rechecks(&db).await;
        let recheck = push(&rechecks, "b").await;
        let github = Fake::new(&["a", "b"], REBASED);
        let outcomes = recheck_push(&rechecks, &github, &recheck, QUICK * 100, QUICK).await;
        assert_eq!(outcomes, [(7, Outcome::Kept)]);
        assert_eq!(github.calls(), ["diff b", "enable PR7 b"]);
        assert!(
            rechecks
                .admit("o/r", "s-1")
                .await
                .unwrap()
                .waiting()
                .is_empty()
        );
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn any_other_change_leaves_it_off_to_be_approved_again(db: PgPool) {
        let rechecks = rechecks(&db).await;
        let recheck = push(&rechecks, "b").await;
        let github = Fake::new(&["b"], &REVIEWED.replace("let c = 4", "let c = 5"));
        let outcomes = recheck_push(&rechecks, &github, &recheck, QUICK * 100, QUICK).await;
        assert_eq!(outcomes, [(7, Outcome::Changed)]);
        assert_eq!(github.calls(), ["diff b"]);
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn a_later_push_takes_over_from_an_earlier_one(db: PgPool) {
        let rechecks = rechecks(&db).await;
        let first = push(&rechecks, "b").await;
        // A second push is admitted before the first has landed; auto-merge is already off by then.
        let second = rechecks.admit("o/r", "s-1").await.unwrap();
        assert_eq!(second.waiting(), [7], "the later push rechecks #7 too");
        let second = second.recheck(Vec::new(), pusher("c")).await.unwrap();
        let github = Fake::new(&["a", "b", "c"], REBASED);
        assert_eq!(
            recheck_push(&rechecks, &github, &first, QUICK * 100, QUICK).await,
            [(7, Outcome::Superseded)]
        );
        assert_eq!(
            recheck_push(&rechecks, &github, &second, QUICK * 100, QUICK).await,
            [(7, Outcome::Kept)]
        );
        assert_eq!(github.calls(), ["diff c", "enable PR7 c"]);
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn a_push_admitted_on_another_replica_takes_over(db: PgPool) {
        // Two replicas, each with its own rechecks over the one database.
        let (one, other) = (rechecks(&db).await, rechecks(&db).await);
        let first = push(&one, "b").await;
        let second = other.admit("O/R", "s-1").await.unwrap();
        assert_eq!(second.waiting(), [7], "the other replica sees #7 waiting");
        assert!(second.number > first.admission);
        let second = second.recheck(Vec::new(), pusher("c")).await.unwrap();
        assert!(!one.is_latest(&first).await.unwrap());
        let github = Fake::new(&["c"], REBASED);
        assert_eq!(
            recheck_push(&one, &github, &first, QUICK * 100, QUICK).await,
            [(7, Outcome::Superseded)]
        );
        assert_eq!(
            recheck_push(&other, &github, &second, QUICK * 100, QUICK).await,
            [(7, Outcome::Kept)]
        );
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn pushes_are_admitted_one_at_a_time_in_order(db: PgPool) {
        // The second push comes to another replica.
        let (one, other) = (rechecks(&db).await, rechecks(&db).await);
        // A push is being admitted: auto-merge is turned off and fingerprints are looked up while it holds the branch.
        let first = one.admit("o/r", "s-1").await.unwrap();
        let later = tokio::spawn(async move {
            let admission = other.admit("o/r", "s-1").await.unwrap();
            (admission.number, admission.waiting())
        });
        tokio::time::sleep(QUICK * 200).await;
        assert!(
            !later.is_finished(),
            "a second push waits for the first to be decided"
        );
        let first_number = first.number;
        first
            .recheck(vec![(7, fingerprint(REVIEWED).unwrap())], pusher("b"))
            .await
            .unwrap();
        let (number, waiting) = later.await.unwrap();
        assert!(number > first_number);
        assert_eq!(waiting, [7], "and then sees what the first left waiting");
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn a_push_after_its_recheck_died_rechecks_what_waited_on_it(db: PgPool) {
        // A replica admits a push and dies before its recheck, its heartbeat still fresh.
        let dying = rechecks(&db).await;
        let lost = push(&dying, "b").await;
        drop(dying);
        // The next push, on another replica, rechecks #7 itself, though GitHub had nothing left to turn off.
        let other = rechecks(&db).await;
        let next = other.admit("o/r", "s-1").await.unwrap();
        assert_eq!(next.waiting(), [7]);
        let next = next.recheck(Vec::new(), pusher("c")).await.unwrap();
        assert_eq!(
            next.pulls, lost.pulls,
            "against the change that was reviewed"
        );
        // Auto-merge goes back on only if the change is still the one reviewed.
        let changed = Fake::new(&["c"], &REVIEWED.replace("let c = 4", "let c = 5"));
        assert_eq!(
            recheck_push(&other, &changed, &next, QUICK * 100, QUICK).await,
            [(7, Outcome::Changed)]
        );
        assert!(changed.calls().iter().all(|c| !c.starts_with("enable")));
    }

    /// One live replica's rechecks: registered, so the others take its rechecks for its own.
    async fn live(db: &PgPool) -> (Uuid, Arc<Rechecks>) {
        let replica = Uuid::now_v7();
        sloppod_db::replicas::register(db, replica, None)
            .await
            .unwrap();
        (replica, Rechecks::new(db.clone(), replica).0)
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn a_recheck_whose_replica_is_gone_is_resumed_on_another(db: PgPool) {
        let (gone, one) = live(&db).await;
        let (_, other) = live(&db).await;
        let first = push(&one, "b").await;
        assert!(
            other.resume().await.unwrap().is_empty(),
            "not while its replica is alive"
        );
        sloppod_db::replicas::deregister(&db, gone).await.unwrap();
        let resumed = other.resume().await.unwrap();
        assert_eq!(resumed.len(), 1);
        let resumed = &resumed[0];
        assert_eq!(
            (
                &resumed.owner,
                &resumed.credential,
                resumed.session,
                &resumed.repo,
                &resumed.branch,
                &resumed.pulls,
                &resumed.sha,
                resumed.admission
            ),
            (
                &first.owner,
                &first.credential,
                first.session,
                &first.repo,
                &first.branch,
                &first.pulls,
                &first.sha,
                first.admission
            )
        );
        assert!(
            other.resume().await.unwrap().is_empty(),
            "it's the other replica's now"
        );
        let github = Fake::new(&["b"], REBASED);
        assert_eq!(
            recheck_push(&other, &github, resumed, QUICK * 100, QUICK).await,
            [(7, Outcome::Kept)]
        );
        // Done, it isn't resumed again once this replica is gone too.
        sqlx::query("delete from runtime_replicas")
            .execute(&db)
            .await
            .unwrap();
        assert!(one.resume().await.unwrap().is_empty());
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn a_recheck_taken_over_from_a_paused_replica_acts_once(db: PgPool) {
        let (_, one) = live(&db).await;
        let (_, other) = live(&db).await;
        let recheck = push(&one, "b").await;
        let github = Fake::new(&["b"], REBASED);
        assert_eq!(
            recheck_push(&other, &github, &recheck, QUICK * 100, QUICK).await,
            [(7, Outcome::Kept)]
        );
        // The replica it was taken from wakes and finishes its own: the pull request no longer waits.
        assert_eq!(
            recheck_push(&one, &github, &recheck, QUICK * 100, QUICK).await,
            [(7, Outcome::Superseded)]
        );
        assert_eq!(github.calls(), ["diff b", "enable PR7 b", "diff b"]);
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn a_recheck_given_up_is_told_once_and_left_for_the_next_push(db: PgPool) {
        let (gone, one) = live(&db).await;
        let (_, other) = live(&db).await;
        let recheck = push(&one, "b").await;
        // Its credential couldn't be read: given up once, by whichever replica gets there first.
        assert!(one.give_up(&recheck).await.unwrap());
        assert!(!other.give_up(&recheck).await.unwrap(), "told once");
        sloppod_db::replicas::deregister(&db, gone).await.unwrap();
        assert!(other.resume().await.unwrap().is_empty(), "not resumed");
        // The next push still rechecks #7, against the change that was reviewed.
        let next = other.admit("o/r", "s-1").await.unwrap();
        assert_eq!(next.waiting(), [7]);
        let next = next.recheck(Vec::new(), pusher("c")).await.unwrap();
        assert!(
            !other.give_up(&recheck).await.unwrap(),
            "nor once a later push took over"
        );
        let github = Fake::new(&["c"], REBASED);
        assert_eq!(
            recheck_push(&other, &github, &next, QUICK * 100, QUICK).await,
            [(7, Outcome::Kept)]
        );
        assert!(!other.give_up(&next).await.unwrap(), "nor once it finished");
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn a_later_push_that_kept_nothing_to_resume_isnt_resumed(db: PgPool) {
        let (gone, one) = live(&db).await;
        let (_, other) = live(&db).await;
        push(&one, "b").await;
        // An older replica admits the next push, keeping nothing of it for another to resume (as during a rollback).
        let mut tx = db.begin().await.unwrap();
        sloppod_db::pushes::admit_recheck(&mut tx, "o/r", "s-1")
            .await
            .unwrap();
        tx.commit().await.unwrap();
        sloppod_db::replicas::deregister(&db, gone).await.unwrap();
        assert!(
            other.resume().await.unwrap().is_empty(),
            "what's kept is the earlier push's, which a later one superseded"
        );
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn branches_held_at_once_leave_the_pool_room_to_read(
        _: sqlx::postgres::PgPoolOptions,
        options: sqlx::postgres::PgConnectOptions,
    ) {
        // A pool barely larger than the branches one replica may hold, with many pushes to one branch at once.
        let db = sqlx::postgres::PgPoolOptions::new()
            .max_connections(5)
            .acquire_timeout(Duration::from_secs(5))
            .connect_with(options)
            .await
            .unwrap();
        let rechecks = rechecks(&db).await;
        let pushes: Vec<_> = (0..20)
            .map(|_| {
                let rechecks = rechecks.clone();
                tokio::spawn(async move {
                    let mut admission = rechecks.admit("o/r", "s-1").await.unwrap();
                    admission.reviewed(&[7]).await.unwrap();
                    // Something else the guard reads meanwhile.
                    rechecks
                        .is_latest(&Recheck {
                            owner: "dev".into(),
                            credential: None,
                            session: Uuid::nil(),
                            repo: "o/r".into(),
                            branch: "s-1".into(),
                            pulls: Vec::new(),
                            sha: "b".into(),
                            admission: admission.number,
                        })
                        .await
                        .unwrap();
                    admission.pass().await.unwrap();
                })
            })
            .collect();
        tokio::time::timeout(Duration::from_secs(30), async {
            for push in pushes {
                push.await.unwrap();
            }
        })
        .await
        .expect("every push is admitted");
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn a_push_refused_for_an_error_is_never_admitted(db: PgPool) {
        let rechecks = rechecks(&db).await;
        let first = push(&rechecks, "b").await;
        // Turning auto-merge off failed, say: the push is refused and its admission dropped.
        drop(rechecks.admit("o/r", "s-1").await.unwrap());
        assert!(rechecks.is_latest(&first).await.unwrap());
        let next = rechecks.admit("o/r", "s-1").await.unwrap();
        assert_eq!(next.waiting(), [7]);
        assert!(
            next.number > first.admission + 1,
            "a number is never reused"
        );
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn no_push_is_admitted_while_auto_merge_goes_back_on(db: PgPool) {
        let rechecks = rechecks(&db).await;
        let first = push(&rechecks, "b").await;
        let github = Arc::new(Fake::new(&["b"], REBASED));
        // The enable mutation is slow to answer; a push comes in meanwhile.
        let enabling = github.enabling.lock().await;
        let recheck = {
            let (rechecks, github) = (rechecks.clone(), github.clone());
            tokio::spawn(async move {
                recheck_push(&rechecks, github.as_ref(), &first, QUICK * 100, QUICK).await
            })
        };
        tokio::time::sleep(QUICK * 200).await;
        let later = {
            let rechecks = rechecks.clone();
            tokio::spawn(async move { rechecks.admit("o/r", "s-1").await.unwrap().number })
        };
        tokio::time::sleep(QUICK * 200).await;
        assert!(
            !later.is_finished(),
            "the push waits until auto-merge is back on"
        );
        drop(enabling);
        assert_eq!(recheck.await.unwrap(), [(7, Outcome::Kept)]);
        // Admitted only now, the push turns auto-merge off again in the guard, after the enable, never before it.
        later.await.unwrap();
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn a_push_that_never_lands_leaves_it_off(db: PgPool) {
        let rechecks = rechecks(&db).await;
        let recheck = push(&rechecks, "b").await;
        let github = Fake::new(&["a"], REBASED);
        let outcomes = recheck_push(&rechecks, &github, &recheck, QUICK * 5, QUICK).await;
        assert!(matches!(outcomes[..], [(7, Outcome::Off(_))]));
        assert!(github.calls().is_empty());
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn a_push_admitted_on_one_replica_holds_a_merge_on_another(db: PgPool) {
        use sloppod_github::PushLog as _;
        let (one, other) = (
            sloppod_state::rebases::PushLog(db.clone()),
            sloppod_state::rebases::PushLog(db),
        );
        let since = other.mark().await.unwrap();
        assert_eq!(
            other
                .pushed_since("o/r", &["s-1", "s-2"], since, Duration::ZERO)
                .await
                .unwrap(),
            None
        );
        one.admit("O/R", "s-2", "b0").await.unwrap();
        assert_eq!(
            other
                .pushed_since("o/r", &["s-1", "s-2"], since, Duration::ZERO)
                .await
                .unwrap()
                .as_deref(),
            Some("s-2")
        );
        // Long after, it's settled; within the settling time, it isn't.
        let later = since + Duration::from_secs(600);
        let settle = Duration::from_secs(60);
        assert_eq!(
            other
                .pushed_since("o/r", &["s-2"], later, settle)
                .await
                .unwrap(),
            None
        );
        assert!(
            other
                .pushed_since("o/r", &["s-2"], later, Duration::from_secs(601))
                .await
                .unwrap()
                .is_some()
        );
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn only_a_push_from_a_branchs_commit_may_still_land_on_it(db: PgPool) {
        use sloppod_github::PushLog as _;
        let (one, other) = (
            sloppod_state::rebases::PushLog(db.clone()),
            sloppod_state::rebases::PushLog(db.clone()),
        );
        let settle = Duration::from_secs(600);
        // The push that put `s-1` at `a1`, sent from `a0`: git refuses one like it once the branch is at `a1`.
        one.admit("O/R", "s-1", "a0").await.unwrap();
        let since = other.mark().await.unwrap();
        let from = |layers: &'static [(&'static str, &'static str)]| {
            let other = &other;
            async move {
                other
                    .pushed_from("o/r", layers, since, settle)
                    .await
                    .unwrap()
            }
        };
        assert_eq!(from(&[("s-1", "a1")]).await, None);
        assert_eq!(from(&[("s-1", "a0")]).await.as_deref(), Some("s-1"));
        // Then one sent from `a1`, which may still land on it, and one from elsewhere after it, which doesn't hide it.
        one.admit("o/r", "s-1", "a1").await.unwrap();
        one.admit("o/r", "s-1", "zz").await.unwrap();
        assert_eq!(
            from(&[("s-2", "b1"), ("s-1", "a1")]).await.as_deref(),
            Some("s-1")
        );
        // Long after, it's settled.
        assert_eq!(
            other
                .pushed_from("o/r", &[("s-1", "a1")], since + settle * 2, settle)
                .await
                .unwrap(),
            None
        );

        // A push a replica from before sources were kept let through: its commit isn't known, so it counts.
        sloppod_db::pushes::admit_push(&db, "o/r", "s-3", "c0")
            .await
            .unwrap();
        sqlx::query(
            "update branch_pushes set admitted_at = clock_timestamp() where branch = 's-3'",
        )
        .execute(&db)
        .await
        .unwrap();
        assert_eq!(from(&[("s-3", "c1")]).await.as_deref(), Some("s-3"));
        // A later push from another commit, on a replica that records it, doesn't hide it.
        one.admit("o/r", "s-3", "c0").await.unwrap();
        assert_eq!(from(&[("s-3", "c1")]).await.as_deref(), Some("s-3"));

        // git reads object ids in either case, so one sent in upper case is the same commit.
        one.admit("o/r", "s-4", "D1E2").await.unwrap();
        assert_eq!(from(&[("s-4", "d1e2")]).await.as_deref(), Some("s-4"));

        // Sources a day old go when they are purged, whichever branch they were on.
        sqlx::query(
            "update branch_push_sources set admitted_at = admitted_at - interval '2 days' \
             where branch = 's-4'",
        )
        .execute(&db)
        .await
        .unwrap();
        assert_eq!(sloppod_db::pushes::purge_sources(&db).await.unwrap(), 1);
        let left: i64 =
            sqlx::query_scalar("select count(*) from branch_push_sources where branch = 's-4'")
                .fetch_one(&db)
                .await
                .unwrap();
        assert_eq!(left, 0);
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn a_push_an_older_replica_admits_alongside_isnt_lost(db: PgPool) {
        use sloppod_github::PushLog as _;
        let log = sloppod_state::rebases::PushLog(db.clone());
        // The branch was pushed to long ago, so its row is there to update rather than insert.
        sqlx::query(
            "insert into branch_pushes (repo, branch, admitted_at) \
             values ('o/r', 's-1', clock_timestamp() - interval '1 hour')",
        )
        .execute(&db)
        .await
        .unwrap();
        let since = log.mark().await.unwrap();
        // An older replica admits a push, which records no source, and hasn't committed yet.
        let mut older = db.begin().await.unwrap();
        sqlx::query(
            "insert into branch_pushes (repo, branch, admitted_at) values ('o/r', 's-1', clock_timestamp()) \
             on conflict (repo, branch) do update set admitted_at = excluded.admitted_at",
        )
        .execute(&mut *older)
        .await
        .unwrap();
        // Meanwhile this replica admits one from another commit on the same branch.
        let admitting = tokio::spawn({
            let db = db.clone();
            async move {
                sloppod_state::rebases::PushLog(db)
                    .admit("o/r", "s-1", "a0")
                    .await
                    .unwrap()
            }
        });
        // Commit only once Postgres shows the admission waiting on the older transaction, so it has started.
        let older_pid: i32 = sqlx::query_scalar("select pg_backend_pid()")
            .fetch_one(&mut *older)
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let blocked: bool = sqlx::query_scalar(
                    "select exists (select 1 from pg_stat_activity where $1 = any(pg_blocking_pids(pid)))",
                )
                .bind(older_pid)
                .fetch_one(&db)
                .await
                .unwrap();
                if blocked {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the admission should wait on the older replica's transaction");
        assert!(!admitting.is_finished());
        older.commit().await.unwrap();
        admitting.await.unwrap();
        // The older replica's push may land on any commit, so it still holds a merge at `a1` off.
        assert_eq!(
            log.pushed_from("o/r", &[("s-1", "a1")], since, Duration::from_secs(600))
                .await
                .unwrap()
                .as_deref(),
            Some("s-1")
        );
    }
}
