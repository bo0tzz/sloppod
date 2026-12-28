use std::sync::Mutex;

use serde_json::json;
use sloppod_contracts::forge::Comparison;
use sloppod_contracts::{Error, Grant, SessionRole};
use sloppod_github::LocalPushes;

use super::super::pack::tests::{Entry, commit, pack};
use super::*;

const HOST: &str = "git.example.com";
const SESSION: &str = "1234abcd-0000-0000-0000-000000000000";
const GIT: &str = "Basic Ym90OnQx";
const API: &str = "token t1";

/// A Forgejo whose token `t1` is on [`HOST`], and what it was asked.
struct Fake {
    host: &'static str,
    /// Pull requests with a merge scheduled, by their branch.
    scheduled: Mutex<Vec<(&'static str, u64)>>,
    cancelling_fails: bool,
    /// Which commit has which in its history; anything else is unknown.
    descends: Vec<(String, String, bool)>,
    runs: Vec<(RunRef, &'static str, &'static str)>,
    asked: Mutex<Vec<String>>,
}

impl Default for Fake {
    fn default() -> Self {
        Self {
            host: HOST,
            scheduled: Mutex::default(),
            cancelling_fails: false,
            descends: Vec::new(),
            runs: Vec::new(),
            asked: Mutex::default(),
        }
    }
}

#[async_trait]
impl Acting for Fake {
    fn host(&self) -> &str {
        self.host
    }

    fn login(&self) -> &str {
        "bot"
    }

    fn git_authorization(&self) -> String {
        GIT.into()
    }

    fn api_authorization(&self) -> String {
        API.into()
    }

    fn forge(&self) -> &dyn Forge {
        self
    }

    async fn cancel_auto_merge(&self, repo: &str, branch: &str) -> Result<Vec<u64>> {
        self.asked
            .lock()
            .unwrap()
            .push(format!("cancel {repo} {branch}"));
        if self.cancelling_fails {
            return Err(Error::new("the Forgejo is down"));
        }
        let mut scheduled = self.scheduled.lock().unwrap();
        let (off, left) = scheduled.drain(..).partition(|(head, _)| *head == branch);
        *scheduled = left;
        Ok(Vec::into_iter(off).map(|(_, number)| number).collect())
    }

    async fn run_head(&self, _: &str, run: RunRef) -> Result<Option<RunHead>> {
        Ok(self
            .runs
            .iter()
            .find(|(of, ..)| *of == run)
            .map(|(_, repo, branch)| RunHead {
                repo: (*repo).into(),
                branch: (*branch).into(),
                sha: "a".repeat(40),
            }))
    }
}

#[async_trait]
impl Forge for Fake {
    fn manifest(&self) -> Manifest {
        Manifest::builtin("fake")
    }

    async fn default_branch(&self, _: &str) -> Result<String> {
        unreachable!()
    }

    async fn branch_sha(&self, _: &str, _: &str) -> Result<String> {
        unreachable!()
    }

    async fn branch_exists(&self, _: &str, _: &str) -> Result<bool> {
        unreachable!()
    }

    async fn compare(&self, _: &str, _: &str, _: &str) -> Result<Option<Comparison>> {
        unreachable!()
    }

    async fn changed_paths(&self, _: &str, _: &str, _: &str) -> Result<Option<Vec<String>>> {
        unreachable!()
    }

    async fn open_pull_base(&self, _: &str, _: &str, _: Option<u64>) -> Result<Option<String>> {
        unreachable!()
    }

    async fn descends_from(&self, _: &str, old: &str, new: &str) -> Result<Option<bool>> {
        Ok(self
            .descends
            .iter()
            .find(|(ancestor, commit, _)| ancestor == old && commit == new)
            .map(|(_, _, descends)| *descends))
    }
}

/// The owner's one token, `c1`.
struct OneToken(Arc<Fake>);

#[async_trait]
impl Tokens for OneToken {
    async fn acting(
        &self,
        owner: &str,
        _: &str,
        credential: &str,
    ) -> anyhow::Result<Arc<dyn Acting>> {
        anyhow::ensure!(owner == "dev" && credential == "c1", "it's gone");
        Ok(self.0.clone())
    }
}

type Landed = tokio::sync::mpsc::UnboundedReceiver<crate::board::Pushed>;

fn policy(fake: Fake) -> (ForgejoPolicy, Arc<Fake>, Landed) {
    let fake = Arc::new(fake);
    let (board, landed) = crate::board::Pushes::new();
    let policy = ForgejoPolicy {
        tokens: Arc::new(OneToken(fake.clone())),
        pushes: Arc::new(LocalPushes::default()),
        board,
    };
    (policy, fake, landed)
}

fn repo(name: &str, access: &str, credential: Option<&str>) -> Grant {
    let mut params = json!({"repo": name, "access": access, "branch": "sloppod/s"});
    if let Some(credential) = credential {
        params["credential"] = json!(credential);
        params["as"] = json!("bot");
        params["account"] = json!("bot");
    }
    Grant::new(capability::REPO, params)
}

fn branch(name: &str, force: bool) -> Grant {
    Grant::new(
        capability::BRANCH,
        json!({"repo": "git.example.com/o/r", "branch": name, "force": force, "pull": 7}),
    )
}

fn session(grants: Vec<Grant>) -> SessionContext {
    SessionContext {
        session_id: SESSION.into(),
        owner: "dev".into(),
        grants,
        role: SessionRole::Work,
    }
}

/// A session that can push to `o/r` and read `o/docs`.
fn working() -> SessionContext {
    session(vec![
        repo("git.example.com/o/r", "rw", Some("c1")),
        repo("git.example.com/o/docs", "ro", Some("c1")),
    ])
}

fn request(method: &str, path: &str) -> HttpRequest {
    HttpRequest {
        method: method.into(),
        host: HOST.into(),
        path: path.into(),
        headers: Default::default(),
        body: Vec::new(),
        body_truncated: false,
    }
}

fn get(path: &str) -> HttpRequest {
    request("GET", path)
}

#[derive(Debug, PartialEq)]
enum Got {
    Token(String),
    Anonymous,
    Refused(String),
}

async fn decide(policy: &ForgejoPolicy, session: &SessionContext, request: &HttpRequest) -> Got {
    match policy.decide(session, request).await.unwrap() {
        Decision::Allow {
            set_headers,
            remove_headers,
        } => {
            assert_eq!(remove_headers, ["sudo"], "{}", request.path);
            match set_headers.as_slice() {
                [] => Got::Anonymous,
                [(name, value)] if name == "authorization" => Got::Token(value.clone()),
                other => panic!("{other:?}"),
            }
        }
        Decision::Deny { message, .. } => Got::Refused(message),
    }
}

fn refused(got: &Got, why: &str) -> bool {
    matches!(got, Got::Refused(message) if message.contains(why))
}

fn pkt(line: &str) -> Vec<u8> {
    let mut out = format!("{:04x}", line.len() + 4).into_bytes();
    out.extend_from_slice(line.as_bytes());
    out
}

/// A push of `updates` (ref, old, new) to `path`, whose client asks for `capabilities`.
fn push_to(path: &str, updates: &[(&str, &str, &str)], capabilities: &str) -> HttpRequest {
    let mut body = Vec::new();
    for (n, (name, old, new)) in updates.iter().enumerate() {
        let asked = if n == 0 {
            format!("\0{capabilities}")
        } else {
            String::new()
        };
        body.extend(pkt(&format!("{old} {new} {name}{asked}\n")));
    }
    body.extend(b"0000");
    HttpRequest {
        body,
        ..request("POST", path)
    }
}

const RECEIVE: &str = "/o/r.git/git-receive-pack";
const ASKED: &str = "report-status side-band-64k object-format=sha1";

fn push(updates: &[(&str, &str, &str)]) -> HttpRequest {
    push_to(RECEIVE, updates, ASKED)
}

#[test]
fn its_hosts_are_those_of_the_session_s_repositories_with_a_token() {
    let (policy, ..) = policy(Fake::default());
    assert!(policy.hosts().is_empty());
    let hosts = |grants| policy.session_hosts(&session(grants));
    assert!(hosts(vec![]).is_empty());
    assert!(hosts(vec![repo("o/r", "rw", Some("c1"))]).is_empty());
    assert!(hosts(vec![repo("git.example.com/o/r", "rw", None)]).is_empty());
    assert_eq!(
        hosts(vec![
            repo("Git.Example.com/o/r", "rw", Some("c1")),
            repo("git.example.com/o/r2", "ro", Some("c1")),
            repo("code.example.org/o/r", "ro", Some("c2")),
            repo("o/r", "rw", None),
        ]),
        ["code.example.org", "git.example.com"]
    );
}

#[tokio::test]
async fn git_reads_a_granted_repository_with_its_token_and_any_other_without() {
    let (policy, ..) = policy(Fake::default());
    let session = working();
    let token = Got::Token(GIT.into());
    for path in [
        "/o/r.git/info/refs?service=git-upload-pack",
        "/o/r/info/refs?service=git-upload-pack",
        "/O/R.git/info/refs?service=git-upload-pack",
        "/o/docs.git/info/refs?service=git-upload-pack",
    ] {
        assert_eq!(decide(&policy, &session, &get(path)).await, token, "{path}");
    }
    let fetch = request("POST", "/o/r.git/git-upload-pack");
    assert_eq!(decide(&policy, &session, &fetch).await, token);
    for path in [
        "/o/other.git/info/refs?service=git-upload-pack",
        // A wiki is another repository, as is any name that only decodes to the granted one.
        "/o/r.wiki.git/info/refs?service=git-upload-pack",
        "/o/r.wiki/info/refs?service=git-upload-pack",
        "/o/r.git.git/info/refs?service=git-upload-pack",
        "/o/%72.git/info/refs?service=git-upload-pack",
        "/o%2fr.git/info/refs?service=git-upload-pack",
        "/x/o%2fr.git/info/refs?service=git-upload-pack",
        // Git's old protocol reads files one by one, and no token goes on those.
        "/o/r.git/HEAD",
        "/o/r.git/objects/info/packs",
    ] {
        assert_eq!(
            decide(&policy, &session, &get(path)).await,
            Got::Anonymous,
            "{path}"
        );
    }
    let fetch = request("POST", "/o/other.git/git-upload-pack");
    assert_eq!(decide(&policy, &session, &fetch).await, Got::Anonymous);
}

#[tokio::test]
async fn a_token_goes_only_to_the_host_its_repository_is_on() {
    // The same `o/r`, granted on one host and asked for on another the session also has a repository on.
    let (policy, ..) = policy(Fake::default());
    let both = session(vec![
        repo("git.example.com/o/r", "rw", Some("c1")),
        repo("code.example.org/o/else", "ro", Some("c1")),
    ]);
    let elsewhere = |path: &str| HttpRequest {
        host: "code.example.org".into(),
        ..get(path)
    };
    for path in [
        "/o/r.git/info/refs?service=git-upload-pack",
        "/api/v1/repos/o/r/issues",
    ] {
        assert_eq!(
            decide(&policy, &both, &elsewhere(path)).await,
            Got::Anonymous,
            "{path}"
        );
    }
    // A grant whose credential is for another host than its own: refused, not sent there nor without one.
    for path in [
        "/o/else.git/info/refs?service=git-upload-pack",
        "/api/v1/repos/o/else/issues",
    ] {
        let got = decide(&policy, &both, &elsewhere(path)).await;
        assert!(
            refused(&got, "it's for git.example.com, not code.example.org"),
            "{path}: {got:?}"
        );
    }
    // A host the session has nothing on isn't this policy's, whatever sent it here.
    let nowhere = HttpRequest {
        host: "git.example.net".into(),
        ..get("/o/r")
    };
    let got = decide(&policy, &both, &nowhere).await;
    assert!(refused(&got, "no repository on git.example.net"), "{got:?}");
}

#[tokio::test]
async fn without_a_grant_or_a_credential_no_token_is_used() {
    let (policy, ..) = policy(Fake::default());
    for grants in [
        vec![],
        vec![repo("o/r", "rw", None)],
        vec![repo("git.example.com/o/r", "rw", None)],
    ] {
        let got = decide(&policy, &session(grants), &get("/api/v1/repos/o/r")).await;
        assert!(refused(&got, "has no repository on"), "{got:?}");
    }
    // One without a credential beside one with: read as anyone would, and not pushed to.
    let mixed = session(vec![
        repo("git.example.com/o/r", "rw", None),
        repo("git.example.com/o/docs", "ro", Some("c1")),
    ]);
    for path in [
        "/o/r.git/info/refs?service=git-upload-pack",
        "/api/v1/repos/o/r/issues",
    ] {
        assert_eq!(
            decide(&policy, &mixed, &get(path)).await,
            Got::Anonymous,
            "{path}"
        );
    }
    let got = decide(
        &policy,
        &mixed,
        &get("/o/r.git/info/refs?service=git-receive-pack"),
    )
    .await;
    assert!(refused(&got, "names no token"), "{got:?}");
    // A token that's gone is said, never replaced by a request without one.
    let gone = session(vec![repo("git.example.com/o/r", "rw", Some("c2"))]);
    for path in [
        "/o/r.git/info/refs?service=git-upload-pack",
        "/api/v1/repos/o/r/issues",
    ] {
        let got = decide(&policy, &gone, &get(path)).await;
        assert!(refused(&got, "can't be used (it's gone)"), "{got:?}");
    }
}

#[tokio::test]
async fn nobody_is_impersonated_and_no_token_comes_from_the_query() {
    let (policy, ..) = policy(Fake::default());
    let session = working();
    for query in [
        "sudo=admin",
        "SUDO=admin",
        "s%75do=admin",
        "%73%75%64%6f=admin",
        "limit=1&sudo=admin",
        "limit=1;sudo=admin",
        "sudo",
        "token=t",
        "Token=t",
        "access_token=t",
        "access%5Ftoken=t",
    ] {
        for path in ["/api/v1/repos/o/r/issues", "/api/v1/version", "/o/r"] {
            let got = decide(&policy, &session, &get(&format!("{path}?{query}"))).await;
            assert!(refused(&got, "in its query is refused"), "{query}: {got:?}");
        }
    }
    let fine = get("/api/v1/repos/o/r/issues?q=sudo&labels=token");
    assert_eq!(
        decide(&policy, &session, &fine).await,
        Got::Token(API.into())
    );
    // The Forgejo reads a form in a `GET`'s body as it reads the query.
    let mut form = get("/api/v1/repos/o/r/issues");
    form.headers.insert(
        "content-type".into(),
        "multipart/form-data; boundary=x".into(),
    );
    form.body =
        b"--x\r\ncontent-disposition: form-data; name=\"sudo\"\r\n\r\nadmin\r\n--x--".to_vec();
    assert!(refused(
        &decide(&policy, &session, &form).await,
        "with a body"
    ));
    for (name, value) in [("content-length", "9"), ("transfer-encoding", "chunked")] {
        let mut said = get("/api/v1/repos/o/r/issues");
        said.headers.insert(name.into(), value.into());
        let got = decide(&policy, &session, &said).await;
        assert!(refused(&got, "with a body"), "{name}: {got:?}");
    }
}

#[tokio::test]
async fn a_path_that_reads_two_ways_is_refused_or_goes_without_the_token() {
    let (policy, ..) = policy(Fake::default());
    let session = working();
    for path in [
        "/api/v1/repos/o/r/../../../../user",
        "/api/v1/repos/o/r/%2e%2e/secret",
        "/api/v1/repos/o/r/%2E%2e/secret/issues",
        "/api/v1/repos/o/r/branches/%2e%2e/hooks",
        "/o/r.git/%2e%2e/%2e%2e/x/y.git/info/refs?service=git-upload-pack",
        "/o/./r",
    ] {
        let got = decide(&policy, &session, &get(path)).await;
        assert!(refused(&got, "dot segment"), "{path}: {got:?}");
    }
    for path in [
        // What an encoded segment holds once it's decoded again, or split.
        "/api/v1/repos/o/r/branches/x%2f..%2f..%2fhooks",
        "/api/v1/repos/o/r/branches/x%2f%2e%2e%2fhooks",
        "/api/v1/repos/o/r/branches/x%252f..%252fhooks",
        "/api/v1/repos/o/r/branches/%5c..%5chooks",
        "/api/v1/repos/o/r/git/trees/x%2f..%2f..%2fhooks",
        "/api/v1/repos/o/r/git/trees/x%3fsudo=admin",
        "/api/v1/repos/o/r/tags/v1%00",
        // A route on the list is written plainly.
        "/api/v1/repos/o/r/%69ssues",
        "/api/v1/repos/o/r/issues%2f1",
        "/api/v1/repos/o/r/issues/%31",
    ] {
        let got = decide(&policy, &session, &get(path)).await;
        assert!(refused(&got, "sessions don't read"), "{path}: {got:?}");
    }
    for path in [
        "/api/v1/repos/o%2fr/issues",
        "/api/v1/repos/o%2fr/x/issues",
        "/api/v1/repos/o/r%2fissues",
        "/api/v1/repos/o/r.git/issues",
        "/%61pi/v1/repos/o/r/issues",
        "/API/v1/repos/o/r/issues",
        "/api/v2/repos/o/r/issues",
    ] {
        assert_eq!(
            decide(&policy, &session, &get(path)).await,
            Got::Anonymous,
            "{path}"
        );
    }
    // A branch's own `/`, encoded or not.
    for path in [
        "/api/v1/repos/o/r/branches/sloppod/s",
        "/api/v1/repos/o/r/branches/sloppod%2Fs",
        "/api/v1/repos/O/r/branches/renovate%2Frust-1.x",
        "/api/v1/repos/o/r/compare/main...sloppod%2Fs",
        "/api/v1/repos/o/r/releases/tags/v1%2B2",
    ] {
        assert_eq!(
            decide(&policy, &session, &get(path)).await,
            Got::Token(API.into()),
            "{path}"
        );
    }
}

/// Every `GET` under a repository in Forgejo 17's API description (`/repos/{owner}/{repo}/…`), and what's decided of it.
const ROUTES: &[(&str, bool)] = &[
    ("", true),
    ("/actions/artifacts", true),
    ("/actions/artifacts/{id}", true),
    ("/actions/artifacts/{id}/zip", true),
    ("/actions/jobs/{id}", true),
    ("/actions/jobs/{id}/logs", true),
    // Whoever has a runner's registration token gets the repository's CI jobs, with their secrets.
    ("/actions/runners", false),
    ("/actions/runners/jobs", false),
    ("/actions/runners/registration-token", false),
    ("/actions/runners/{id}", false),
    ("/actions/runs", true),
    ("/actions/runs/{id}", true),
    ("/actions/runs/{id}/artifacts", true),
    ("/actions/runs/{id}/jobs", true),
    ("/actions/runs/{id}/logs", true),
    ("/actions/secrets", false),
    ("/actions/tasks", true),
    // Settings, which may hold what only CI should.
    ("/actions/variables", false),
    ("/actions/variables/{name}", false),
    ("/activities/feeds", false),
    ("/archive/{name}", true),
    // People, and what they may do.
    ("/assignees", false),
    ("/collaborators", false),
    ("/collaborators/{name}", false),
    ("/collaborators/{name}/permission", false),
    ("/reviewers", false),
    ("/stargazers", false),
    ("/subscribers", false),
    ("/subscription", false),
    ("/teams", false),
    ("/teams/{name}", false),
    // Settings.
    ("/branch_protections", false),
    ("/branch_protections/{name}", false),
    ("/flags", false),
    ("/flags/{name}", false),
    ("/hooks", false),
    ("/hooks/git", false),
    ("/hooks/git/{id}", false),
    ("/hooks/{id}", false),
    ("/keys", false),
    ("/keys/{id}", false),
    ("/push_mirrors", false),
    ("/push_mirrors/{name}", false),
    ("/signing-key.gpg", false),
    ("/tag_protections", false),
    ("/tag_protections/{id}", false),
    ("/branches", true),
    ("/branches/{name}", true),
    ("/commits", true),
    ("/commits/{name}/status", true),
    ("/commits/{name}/statuses", true),
    ("/commits/{name}/pull", true),
    ("/compare/{name}", true),
    // Files, which a clone has.
    ("/contents", false),
    ("/contents/{name}", false),
    ("/editorconfig/{name}", false),
    ("/git/blobs", false),
    ("/git/blobs/{name}", false),
    ("/issue_config", false),
    ("/issue_config/validate", false),
    ("/issue_templates", false),
    ("/media/{name}", false),
    ("/raw/{name}", false),
    // Other repositories: forks the token can read, and what an issue is linked to in them.
    ("/forks", false),
    ("/issues/{id}/blocks", false),
    ("/issues/{id}/dependencies", false),
    ("/issues/{id}/timeline", false),
    ("/sync_fork", false),
    ("/sync_fork/{name}", false),
    ("/git/commits/{name}", true),
    ("/git/commits/{name}.diff", true),
    ("/git/notes/{name}", true),
    ("/git/refs", true),
    ("/git/refs/{name}", true),
    ("/git/tags/{name}", true),
    ("/git/trees/{name}", true),
    ("/issues", true),
    ("/issues/comments", true),
    ("/issues/comments/{id}", true),
    ("/issues/comments/{id}/assets", true),
    ("/issues/comments/{id}/assets/{id}", true),
    ("/issues/comments/{id}/reactions", true),
    ("/issues/pinned", true),
    ("/issues/{id}", true),
    ("/issues/{id}/assets", true),
    ("/issues/{id}/assets/{id}", true),
    ("/issues/{id}/comments", true),
    ("/issues/{id}/labels", true),
    ("/issues/{id}/reactions", true),
    // What people do with an issue, not the issue.
    ("/issues/{id}/subscriptions", false),
    ("/issues/{id}/subscriptions/check", false),
    ("/issues/{id}/times", false),
    ("/new_pin_allowed", false),
    ("/notifications", false),
    ("/times", false),
    ("/times/{name}", false),
    ("/labels", true),
    ("/labels/{id}", true),
    ("/languages", true),
    ("/milestones", true),
    ("/milestones/{id}", true),
    ("/pulls", true),
    ("/pulls/pinned", true),
    // Allowing it would allow whatever route is ever added under a pull request.
    ("/pulls/{name}/{name}", false),
    ("/pulls/{id}", true),
    ("/pulls/{id}.diff", true),
    ("/pulls/{id}/commits", true),
    ("/pulls/{id}/files", true),
    ("/pulls/{id}/merge", true),
    ("/pulls/{id}/reviews", true),
    ("/pulls/{id}/reviews/{id}", true),
    ("/pulls/{id}/reviews/{id}/comments", true),
    ("/pulls/{id}/reviews/{id}/comments/{id}", true),
    ("/releases", true),
    ("/releases/latest", true),
    ("/releases/tags/{name}", true),
    ("/releases/{id}", true),
    ("/releases/{id}/assets", true),
    ("/releases/{id}/assets/{id}", true),
    ("/statuses/{name}", true),
    ("/tags", true),
    ("/tags/{name}", true),
    ("/topics", true),
    // The wiki is a repository of its own, which isn't granted.
    ("/wiki/page/{name}", false),
    ("/wiki/pages", false),
    ("/wiki/revisions/{name}", false),
];

#[tokio::test]
async fn only_the_listed_routes_of_a_granted_repository_get_the_token() {
    let (policy, ..) = policy(Fake::default());
    let session = working();
    for (route, readable) in ROUTES {
        let route = route.replace("{id}", "5").replace("{name}", "main");
        for method in ["GET", "HEAD"] {
            let path = format!("/api/v1/repos/o/r{route}?limit=2");
            let got = decide(&policy, &session, &request(method, &path)).await;
            if *readable {
                assert_eq!(got, Got::Token(API.into()), "{method} {path}");
            } else {
                assert!(matches!(got, Got::Refused(_)), "{method} {path}: {got:?}");
            }
        }
        // Nothing but reading.
        for method in ["POST", "PUT", "PATCH", "DELETE", "OPTIONS"] {
            let path = format!("/api/v1/repos/o/r{route}");
            let got = decide(&policy, &session, &request(method, &path)).await;
            assert!(refused(&got, "are refused"), "{method} {path}: {got:?}");
        }
        // Of a repository that isn't granted, what anyone can read, files aside.
        let path = format!("/api/v1/repos/o/other{route}");
        let got = decide(&policy, &session, &get(&path)).await;
        assert!(
            got == Got::Anonymous || refused(&got, "clone the repository instead"),
            "{path}: {got:?}"
        );
    }
}

#[tokio::test]
async fn a_comparison_with_a_fork_is_refused() {
    let (policy, ..) = policy(Fake::default());
    for path in [
        "/api/v1/repos/o/r/compare/main...someone:secret",
        "/api/v1/repos/o/r/compare/main...someone%3Asecret",
        "/api/v1/repos/o/r/compare/feat/x...someone:feat/y",
    ] {
        let got = decide(&policy, &working(), &get(path)).await;
        assert!(refused(&got, "sessions don't read"), "{path}: {got:?}");
    }
}

#[tokio::test]
async fn one_file_is_read_in_a_clone_and_the_rest_of_the_host_as_anyone_would() {
    let (policy, ..) = policy(Fake::default());
    let session = working();
    for (path, repo) in [
        ("/api/v1/repos/o/r/contents/src/main.rs", "o/r"),
        ("/api/v1/repos/o/r/raw/README.md", "o/r"),
        ("/api/v1/repos/o/r/media/logo.png", "o/r"),
        ("/api/v1/repos/x/y/git/blobs/8e2a1c", "x/y"),
        ("/o/r/src/branch/main/src/main.rs", "o/r"),
        ("/o/r/raw/branch/main/README.md", "o/r"),
        ("/x/y/media/branch/main/logo.png", "x/y"),
    ] {
        let got = decide(&policy, &session, &get(path)).await;
        let name = repo.rsplit('/').next().unwrap();
        assert!(
            refused(
                &got,
                &format!("https://git.example.com/{repo} /workspace/tmp/{name}`")
            ),
            "{path}: {got:?}"
        );
    }
    for path in [
        "/",
        "/o/r",
        "/o/r/pulls/3",
        "/o/r/releases/download/v1/x.tar.gz",
        "/api/v1/version",
        "/api/v1/user",
        "/api/v1/repos/search?q=x",
        "/api/v1/repos/issues/search",
        "/api/v1/repos/x/y",
        "/api/v1/repos/o/r2/hooks",
        "/api/v1/repositories/5",
        "/api/v1/admin/users",
        "/api/packages/o/npm/x",
        "/v2/",
    ] {
        assert_eq!(
            decide(&policy, &session, &get(path)).await,
            Got::Anonymous,
            "{path}"
        );
    }
}

#[tokio::test]
async fn writes_go_through_proposals() {
    let (policy, ..) = policy(Fake::default());
    let session = working();
    for (method, path) in [
        ("POST", "/api/v1/repos/o/r/pulls"),
        ("POST", "/api/v1/repos/o/r/issues/5/comments"),
        ("PUT", "/api/v1/repos/o/r/contents/x"),
        ("PATCH", "/api/v1/repos/o/r"),
        ("DELETE", "/api/v1/repos/o/r"),
        ("POST", "/api/v1/repos/o/r/actions/runs/5/cancel"),
        ("POST", "/api/v1/markdown"),
        ("POST", "/api/v1/user/repos"),
        ("POST", "/user/login"),
        ("PUT", "/api/packages/o/npm/x"),
    ] {
        let got = decide(&policy, &session, &request(method, path)).await;
        assert!(refused(&got, "propose_pull_request"), "{path}: {got:?}");
        assert!(refused(&got, "Other Forgejo writes"), "{path}: {got:?}");
    }
    // As on GitHub, LFS's transfers are refused, and what it reads with a `GET` goes without a token.
    let got = decide(
        &policy,
        &session,
        &request("POST", "/o/r.git/info/lfs/objects/batch"),
    )
    .await;
    assert!(refused(&got, "GIT_LFS_SKIP_SMUDGE"), "{got:?}");
    assert_eq!(
        decide(&policy, &session, &get("/o/r.git/info/lfs/locks")).await,
        Got::Anonymous
    );
}

#[tokio::test]
async fn a_push_updates_only_the_session_s_branches() {
    let (zero, head, new) = ("0".repeat(40), "1".repeat(40), "2".repeat(40));
    let (policy, fake, mut landed) = policy(Fake::default());
    let mut session = working();
    session
        .grants
        .extend([branch("renovate/x", false), branch("feat/y", true)]);
    let ready = get("/o/r.git/info/refs?service=git-receive-pack");
    assert_eq!(
        decide(&policy, &session, &ready).await,
        Got::Token(GIT.into())
    );
    for (name, old, new) in [
        ("sloppod/s", &zero, &new),
        ("sloppod/s", &head, &new),
        ("sloppod/s-fix", &head, &zero),
        ("feat/y", &head, &new),
        ("feat/y", &head, &zero),
        ("renovate/x", &zero, &new),
    ] {
        let request = push(&[(&format!("refs/heads/{name}"), old, new)]);
        assert_eq!(
            decide(&policy, &session, &request).await,
            Got::Token(GIT.into()),
            "{name}"
        );
        let pushed = landed.try_recv().unwrap();
        assert_eq!(
            (pushed.repo.as_str(), pushed.branch.as_str(), pushed.sha),
            ("git.example.com/o/r", name, new.clone())
        );
        assert_eq!(pushed.credential.as_deref(), Some("c1"));
        assert_eq!(pushed.granted.is_some(), !name.starts_with("sloppod/"));
    }
    fake.asked.lock().unwrap().clear();
    for (name, old, new, why) in [
        (
            "refs/heads/main",
            &head,
            &new,
            "`refs/heads/main` was refused",
        ),
        ("refs/heads/main", &head, &zero, "was refused"),
        // A push there opens a pull request.
        ("refs/for/main", &zero, &new, "`refs/for/main` was refused"),
        ("refs/for/main/sloppod/s", &zero, &new, "was refused"),
        ("refs/for-review/7", &zero, &new, "was refused"),
        ("refs/draft/main", &zero, &new, "was refused"),
        ("refs/tags/v1", &zero, &new, "was refused"),
        ("refs/heads/renovate/x", &head, &zero, "deleting it"),
        ("refs/heads/renovate/x", &head, &new, "couldn't tell"),
    ] {
        let got = decide(&policy, &session, &push(&[(name, old, new)])).await;
        assert!(refused(&got, why), "{name}: {got:?}");
        assert!(
            refused(&got, &format!("ng {name} refused by sloppod")),
            "{name}: {got:?}"
        );
    }
    // One bad ref refuses the whole push.
    let both = push(&[
        ("refs/heads/sloppod/s", &zero, &new),
        ("refs/heads/main", &head, &new),
    ]);
    assert!(refused(
        &decide(&policy, &session, &both).await,
        "was refused"
    ));
    assert!(landed.try_recv().is_err());
    assert!(fake.asked.lock().unwrap().is_empty());

    // git's probe before a large push, and what can't be read.
    let mut probe = push(&[]);
    assert_eq!(
        decide(&policy, &session, &probe).await,
        Got::Token(GIT.into())
    );
    probe.body = b"\x1f\x8b\x08compressed".to_vec();
    let got = decide(&policy, &session, &probe).await;
    assert!(refused(&got, "could not read which refs"), "{got:?}");

    // Repositories it can't push to: read only, not granted, the wiki of one it can.
    for path in [
        "/o/docs.git/git-receive-pack",
        "/o/other.git/git-receive-pack",
        "/o/r.wiki.git/git-receive-pack",
    ] {
        let request = push_to(path, &[("refs/heads/sloppod/s", &zero, &new)], ASKED);
        let got = decide(&policy, &session, &request).await;
        assert!(
            refused(&got, "can't push to git.example.com/o/"),
            "{path}: {got:?}"
        );
    }
}

#[tokio::test]
async fn a_granted_branch_only_moves_forward_unless_force_push_is_granted() {
    let (head, elsewhere) = ("1".repeat(40), "2".repeat(40));
    let (policy, ..) = policy(Fake {
        descends: vec![(head.clone(), elsewhere.clone(), false)],
        ..Default::default()
    });
    let mut session = working();
    session
        .grants
        .extend([branch("renovate/x", false), branch("feat/y", true)]);
    let (ahead, ahead_sha) = commit(&[&head], "fix\n");
    let (rewritten, rewritten_sha) = commit(&[&elsewhere], "rewrite\n");
    let pushed = |branch: &str, new: &str, commit: &Vec<u8>| {
        let mut request = push(&[(&format!("refs/heads/{branch}"), &head, new)]);
        request
            .body
            .extend(pack(&[Entry::Whole(1, commit.clone())]));
        request
    };
    let token = Got::Token(GIT.into());
    assert_eq!(
        decide(&policy, &session, &pushed("renovate/x", &ahead_sha, &ahead)).await,
        token
    );
    let rewrite = pushed("renovate/x", &rewritten_sha, &rewritten);
    let got = decide(&policy, &session, &rewrite).await;
    assert!(refused(&got, "isn't a fast-forward"), "{got:?}");
    let forced = pushed("feat/y", &rewritten_sha, &rewritten);
    assert_eq!(decide(&policy, &session, &forced).await, token);
}

#[tokio::test]
async fn a_push_with_options_is_refused_however_they_are_asked_for() {
    let (zero, new) = ("0".repeat(40), "2".repeat(40));
    let (policy, _, mut landed) = policy(Fake::default());
    let session = working();
    let update = ("refs/heads/sloppod/s", zero.as_str(), new.as_str());
    for capabilities in [
        "report-status side-band-64k push-options agent=git/2.47",
        "side-band-64k push-options",
        "side-band-64k push-options=x",
        "side-band-64k\tpush-options",
        "side-band-64k push-options\0report-status",
    ] {
        let got = decide(
            &policy,
            &session,
            &push_to(RECEIVE, &[update], capabilities),
        )
        .await;
        assert!(refused(&got, "push options"), "{capabilities:?}: {got:?}");
    }
    // Asked for on one line and not on the next, which git takes together.
    let mut twice = push(&[]);
    twice.body = [
        pkt(&format!(
            "{zero} {new} refs/heads/sloppod/s\0side-band-64k push-options\n"
        )),
        pkt(&format!(
            "{zero} {new} refs/heads/sloppod/s-b\0side-band-64k report-status\n"
        )),
        b"0000".to_vec(),
        pkt("repo.private=false"),
        b"0000".to_vec(),
    ]
    .concat();
    assert!(refused(
        &decide(&policy, &session, &twice).await,
        "push options"
    ));
    assert!(landed.try_recv().is_err());
}

#[tokio::test]
async fn a_push_calls_off_a_scheduled_merge_and_goes_through_the_next_time() {
    let (head, new) = ("1".repeat(40), "2".repeat(40));
    let (policy, fake, mut landed) = policy(Fake {
        scheduled: Mutex::new(vec![("sloppod/s", 4), ("other", 5)]),
        ..Default::default()
    });
    let session = working();
    let request = push(&[
        ("refs/heads/sloppod/s", &head, &new),
        ("refs/heads/sloppod/s-b", &head, &new),
    ]);
    let got = decide(&policy, &session, &request).await;
    for why in [
        "git.example.com/o/r#4",
        "auto-merge is now off",
        "Push again to go ahead",
        "Tell the user",
        "ng refs/heads/sloppod/s refused",
        "ng refs/heads/sloppod/s-b refused",
    ] {
        assert!(refused(&got, why), "{why}: {got:?}");
    }
    assert!(landed.try_recv().is_err());
    assert_eq!(
        *fake.asked.lock().unwrap(),
        [
            "cancel git.example.com/o/r sloppod/s",
            "cancel git.example.com/o/r sloppod/s-b"
        ]
    );
    assert_eq!(*fake.scheduled.lock().unwrap(), [("other", 5)]);
    assert_eq!(
        decide(&policy, &session, &request).await,
        Got::Token(GIT.into())
    );
    assert!(landed.try_recv().is_ok());
    // Whoever schedules a merge can tell that the push may still be landing.
    let since = policy.pushes.mark().await.unwrap();
    let pushed = policy
        .pushes
        .pushed_since(
            "git.example.com/o/r",
            &["sloppod/s"],
            since,
            Duration::from_secs(60),
        )
        .await
        .unwrap();
    assert_eq!(pushed.as_deref(), Some("sloppod/s"));
}

#[tokio::test]
async fn a_push_is_refused_while_its_merges_can_t_be_cancelled() {
    let (head, new) = ("1".repeat(40), "2".repeat(40));
    let (policy, _, mut landed) = policy(Fake {
        cancelling_fails: true,
        ..Default::default()
    });
    let request = push(&[("refs/heads/sloppod/s", &head, &new)]);
    let got = decide(&policy, &working(), &request).await;
    assert!(refused(&got, "the Forgejo is down"), "{got:?}");
    assert!(refused(&got, "ng refs/heads/sloppod/s refused"), "{got:?}");
    assert!(landed.try_recv().is_err());
}

#[tokio::test]
async fn ci_is_rerun_only_on_branches_the_session_may_push() {
    const R: &str = "git.example.com/o/r";
    let (policy, ..) = policy(Fake {
        runs: vec![
            (RunRef::Run(1), R, "sloppod/s"),
            (RunRef::Run(2), "Git.Example.com/O/r", "renovate/x"),
            (RunRef::Run(3), R, "main"),
            (RunRef::Run(4), "git.example.com/fork/r", "sloppod/s"),
            (RunRef::Run(5), "", ""),
            (RunRef::Job(10), R, "sloppod/s-fix"),
            (RunRef::Job(30), R, "main"),
        ],
        ..Default::default()
    });
    let mut session = working();
    session.grants.push(branch("renovate/x", false));
    let rerun = |path: &str| request("POST", &format!("/api/v1/repos/{path}"));
    for path in [
        "o/r/actions/runs/1/rerun",
        "O/R/actions/runs/2/rerun",
        "o/r/actions/jobs/10/rerun",
    ] {
        assert_eq!(
            decide(&policy, &session, &rerun(path)).await,
            Got::Token(API.into()),
            "{path}"
        );
    }
    for (path, why) in [
        ("o/r/actions/runs/3/rerun", "`main` in git.example.com/o/r"),
        ("o/r/actions/runs/4/rerun", "in git.example.com/fork/r"),
        ("o/r/actions/jobs/30/rerun", "`main`"),
        ("o/r/actions/runs/5/rerun", "can't tell which branch"),
        ("o/r/actions/runs/9/rerun", "no such CI run"),
        ("o/docs/actions/runs/1/rerun", "can't push to"),
        ("o/other/actions/runs/1/rerun", "can't push to"),
        ("o/r/actions/runs/1/cancel", "are refused"),
        ("o/r/actions/runs/1%2frerun", "are refused"),
        ("o/r/actions/runs/x/rerun", "are refused"),
        ("o/r/actions/runs/1/rerun?sudo=admin", "in its query"),
    ] {
        let got = decide(&policy, &session, &rerun(path)).await;
        assert!(refused(&got, why), "{path}: {got:?}");
    }
    let mut form = rerun("o/r/actions/runs/1/rerun");
    form.body = b"sudo=admin".to_vec();
    assert!(refused(&decide(&policy, &session, &form).await, "no body"));
}

#[test]
fn another_policy_never_gets_a_forgejo_s_host() {
    use sloppod_base::capabilities::Part;

    struct Fixed;
    #[async_trait]
    impl RequestPolicy for Fixed {
        fn manifest(&self) -> Manifest {
            Manifest::builtin("fixed")
        }
        fn hosts(&self) -> Vec<String> {
            vec!["api.example.com".into()]
        }
        async fn decide(&self, _: &SessionContext, _: &HttpRequest) -> Result<Decision> {
            Ok(Decision::allow())
        }
    }

    let mut policies = crate::policies::Policies::default();
    policies.register(Part::Github, Arc::new(Fixed));
    policies.register_by_grants(Arc::new(policy(Fake::default()).0));
    let deciding = |session: &SessionContext, host: &str| {
        policies
            .deciding(session, host)
            .map(|(policy, held)| (policy.manifest().name, held))
    };
    assert_eq!(policies.hosts(), ["api.example.com"]);

    // Without a repository there, the host is nobody's.
    let without = session(vec![Grant::new(capability::GITHUB, json!({}))]);
    assert_eq!(deciding(&without, HOST), None);
    assert_eq!(policies.hosts_for(&without), ["api.example.com"]);
    assert_eq!(
        deciding(&without, "api.example.com"),
        Some(("fixed".into(), true))
    );

    let with = working();
    assert_eq!(
        deciding(&with, "GIT.example.com"),
        Some(("forgejo".into(), true))
    );
    assert_eq!(policies.hosts_for(&with), [HOST]);
    assert_eq!(
        deciding(&with, "api.example.com"),
        Some(("fixed".into(), false))
    );

    // A repository named on another policy's host doesn't open that host.
    let odd = session(vec![repo("api.example.com/o/r", "ro", Some("c1"))]);
    assert_eq!(
        deciding(&odd, "api.example.com"),
        Some(("fixed".into(), false))
    );
    assert!(policies.hosts_for(&odd).is_empty());
}

/// Through the owner's stored credentials and a client's real requests.
#[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
async fn a_stored_token_goes_only_to_its_own_host_and_calls_off_merges(db: sqlx::PgPool) {
    use base64::Engine;
    use sloppod_forgejo::tests::{Fake as Server, HOST as ITS_HOST, LOGIN, TOKEN, serve};

    let server = Server::with_repo("o/r");
    let old = server.commit("o/r", "main", "start", &[("a", Some("1"))]);
    server.branch("o/r", "sloppod/s", &old);
    let new = server.commit("o/r", "sloppod/s", "more", &[("a", Some("2"))]);
    server.branch("o/r", "renovate/x", &new);
    let unrelated = server.commit("o/r", "elsewhere", "another start", &[("b", Some("1"))]);
    let number = server.open_pull("o/r", "sloppod/s", "main");
    server.pull("o/r", number, |pull| pull.scheduled = Some(json!({})));
    let (server, client) = serve(server).await;

    let key = base64::engine::general_purpose::STANDARD.encode([7u8; 32]);
    let vault = sloppod_base::vault::Vault::from_base64(&key).unwrap();
    let credentials = Credentials::new(db, vault).await.unwrap();
    let id = credentials
        .add_forgejo_client("dev", json!({"account": "bot"}), client)
        .await
        .to_string();
    let policy = ForgejoPolicy::new(
        Arc::new(credentials),
        Arc::new(LocalPushes::default()),
        Arc::default(),
    );
    let mut session = session(vec![
        repo("git.example.com/o/r", "rw", Some(&id)),
        repo("code.example.org/o/r", "rw", Some(&id)),
    ]);
    session.grants.push(branch("renovate/x", false));
    assert_eq!(ITS_HOST, HOST);

    let api = Got::Token(format!("token {TOKEN}"));
    let pair = base64::engine::general_purpose::STANDARD.encode(format!("{LOGIN}:{TOKEN}"));
    let git = Got::Token(format!("Basic {pair}"));
    let issues = get("/api/v1/repos/O/R/issues");
    assert_eq!(decide(&policy, &session, &issues).await, api);
    let update = [("refs/heads/sloppod/s", old.as_str(), new.as_str())];
    let elsewhere = |request: HttpRequest| HttpRequest {
        host: "code.example.org".into(),
        ..request
    };
    for request in [
        elsewhere(get("/api/v1/repos/o/r/issues")),
        elsewhere(get("/o/r.git/info/refs?service=git-upload-pack")),
        elsewhere(push(&update)),
    ] {
        let got = decide(&policy, &session, &request).await;
        assert!(
            refused(&got, "is for git.example.com, not code.example.org"),
            "{}: {got:?}",
            request.path
        );
    }
    let mut others = session.clone();
    others.owner = "someone".into();
    let got = decide(&policy, &others, &issues).await;
    assert!(refused(&got, "is gone"), "{got:?}");

    let got = decide(&policy, &session, &push(&update)).await;
    assert!(
        refused(&got, &format!("git.example.com/o/r#{number}")),
        "{got:?}"
    );
    assert!(server.pull("o/r", number, |pull| pull.scheduled.is_none()));
    assert_eq!(decide(&policy, &session, &push(&update)).await, git);

    // A granted branch moved back to where it was, or to a history that shares nothing with its own (which a Forgejo's
    // comparison counts no commits for, as it does an ancestor), and forward.
    for elsewhere in [&old, &unrelated] {
        let away = push(&[("refs/heads/renovate/x", &new, elsewhere)]);
        let got = decide(&policy, &session, &away).await;
        assert!(refused(&got, "isn't a fast-forward"), "{got:?}");
    }
    let forward = push(&[("refs/heads/renovate/x", &old, &new)]);
    assert_eq!(decide(&policy, &session, &forward).await, git);
}
