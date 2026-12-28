//! GitHub's webhooks (#204), and Forgejos' (ADR 40). A delivery is only a hint that something changed on a repository:
//! what watches it (pull requests' notices, undecided proposals following their base, stacks and pull requests waiting
//! to merge, the issues and pull requests work items link to) looks again at once, reading the forge itself, rather
//! than at its next poll. Nothing a delivery says is acted on as true, but for sessions' waits (#72, `waits`): a
//! delivery an owner's App or Forgejo signed ends their sessions' waits for it, and its payload is what the session is
//! told. Polling stays as a backstop, slower for a repository whose deliveries arrive, since a delivery can be lost and
//! the forges send none when a pull request comes to conflict with its base.
//!
//! A delivery is taken only signed with the webhook secret of a GitHub App some owner added (`X-Hub-Signature-256`),
//! and only once by its id (`X-GitHub-Delivery`): one sent again is refused. A Forgejo's comes to a path of its own,
//! signed with the webhook secret of a Forgejo some owner added (`X-Forgejo-Signature`, the HMAC's hex alone), and is
//! only taken about a repository on that Forgejo's host: whoever knows one Forgejo's secret can't speak for another's
//! repositories, or GitHub's.

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use hmac::{KeyInit, Mac};
use serde_json::Value;
use sloppod_contracts::forge::RepoName;
use sqlx::PgPool;

use crate::credentials::{CredentialRow, Credentials, token_reaches};
use crate::{AppState, db};

pub use sloppod_state::webhooks::{About, Event, Events};

pub const PATH: &str = "/webhooks/github";
pub const FORGEJO_PATH: &str = "/webhooks/forgejo";

/// How long deliveries are remembered, to refuse one sent again.
const KEEP_DAYS: i32 = 30;

/// Whether `signature` (`sha256=<hex>`) is `body`'s HMAC with `secret`.
fn signed(secret: &[u8], body: &[u8], signature: &str) -> bool {
    signature
        .strip_prefix("sha256=")
        .is_some_and(|hex| signed_hex(secret, body, hex))
}

/// Whether `hex` is `body`'s HMAC-SHA256 with `secret`, compared in constant time.
fn signed_hex(secret: &[u8], body: &[u8], hex: &str) -> bool {
    let Some(expected) = decode_hex(hex) else {
        return false;
    };
    let Ok(mut mac) = hmac::Hmac::<sha2::Sha256>::new_from_slice(secret) else {
        return false;
    };
    mac.update(body);
    mac.verify_slice(&expected).is_ok()
}

fn decode_hex(hex: &str) -> Option<Vec<u8>> {
    if !hex.len().is_multiple_of(2) {
        return None;
    }
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(hex.get(i..i + 2)?, 16).ok())
        .collect()
}

/// What a delivery of `kind` is about. Kinds nothing here watches, and actions that change nothing watched (checks
/// starting), are about nothing.
fn events(kind: &str, payload: &Value) -> Vec<Event> {
    let Some(repo) = payload["repository"]["full_name"].as_str() else {
        return Vec::new();
    };
    let numbers = |pulls: &Value| -> Vec<About> {
        let numbers: Vec<About> = pulls
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|pull| pull["number"].as_u64().map(About::Pull))
            .collect();
        // GitHub leaves out pull requests from forks.
        if numbers.is_empty() {
            vec![About::Repo]
        } else {
            numbers
        }
    };
    let about = match kind {
        "pull_request"
        | "pull_request_review"
        | "pull_request_review_comment"
        | "pull_request_review_thread" => pull_of(payload),
        "issue_comment" => commented_pull(payload),
        "issues"
            if matches!(
                payload["action"].as_str(),
                Some("closed" | "reopened" | "opened" | "transferred" | "unlabeled")
            ) =>
        {
            issue_of(payload)
        }
        "check_suite" if payload["action"] == "completed" => {
            numbers(&payload["check_suite"]["pull_requests"])
        }
        "status" if payload["state"] != "pending" => vec![About::Repo],
        "push" => pushed(payload),
        _ => Vec::new(),
    };
    on(repo, about)
}

/// What a Forgejo's delivery of `kind` about `repo`, its whole name, is about, as [`events`] says of GitHub's. A
/// Forgejo sends no event for a commit's status: its own CI's runs finishing stand for them, the rest only polling sees.
fn forgejo_events(kind: &str, payload: &Value, repo: &str) -> Vec<Event> {
    let about = match kind {
        // Its pull requests' changes, labels, assignees and pushes are all `pull_request`, and reviews have their own.
        "pull_request"
        | "pull_request_approved"
        | "pull_request_rejected"
        | "pull_request_comment" => pull_of(payload),
        "issue_comment" => commented_pull(payload),
        // Labels are `label_updated` whether one was added or taken off.
        "issues"
            if matches!(
                payload["action"].as_str(),
                Some("closed" | "reopened" | "opened" | "label_updated" | "label_cleared")
            ) =>
        {
            issue_of(payload)
        }
        "push" => pushed(payload),
        kind if run_finished(kind) => vec![About::Repo],
        _ => Vec::new(),
    };
    on(repo, about)
}

/// The events a Forgejo's webhook delivers (`X-Forgejo-Event`), as of 17.
pub(crate) const FORGEJO_EVENTS: &[&str] = &[
    "create",
    "delete",
    "fork",
    "push",
    "issues",
    "issue_comment",
    "pull_request",
    "pull_request_approved",
    "pull_request_rejected",
    "pull_request_comment",
    "wiki",
    "repository",
    "release",
    "action_run_failure",
    "action_run_success",
    "workflow_run_blocked",
    "workflow_run_cancelled",
    "workflow_run_failure",
    "workflow_run_running",
    "workflow_run_skipped",
    "workflow_run_success",
    "workflow_run_waiting",
    "workflow_job_blocked",
    "workflow_job_cancelled",
    "workflow_job_failure",
    "workflow_job_running",
    "workflow_job_skipped",
    "workflow_job_success",
    "workflow_job_waiting",
];

/// Whether a Forgejo's delivery of `kind` says one of its own CI's runs or jobs finished.
pub(crate) fn run_finished(kind: &str) -> bool {
    matches!(
        kind,
        "action_run_success"
            | "action_run_failure"
            | "workflow_run_success"
            | "workflow_run_failure"
            | "workflow_run_cancelled"
            | "workflow_run_skipped"
            | "workflow_job_success"
            | "workflow_job_failure"
            | "workflow_job_cancelled"
            | "workflow_job_skipped"
    )
}

fn on(repo: &str, about: Vec<About>) -> Vec<Event> {
    about
        .into_iter()
        .map(|about| Event {
            repo: repo.to_owned(),
            about,
        })
        .collect()
}

fn pull_of(payload: &Value) -> Vec<About> {
    payload["pull_request"]["number"]
        .as_u64()
        .map(About::Pull)
        .into_iter()
        .collect()
}

fn issue_of(payload: &Value) -> Vec<About> {
    payload["issue"]["number"]
        .as_u64()
        .map(About::Issue)
        .into_iter()
        .collect()
}

/// A comment on a pull request, which both forges deliver as one on an issue.
fn commented_pull(payload: &Value) -> Vec<About> {
    if !payload["issue"]["pull_request"].is_object() {
        return Vec::new();
    }
    payload["issue"]["number"]
        .as_u64()
        .map(About::Pull)
        .into_iter()
        .collect()
}

fn pushed(payload: &Value) -> Vec<About> {
    payload["ref"]
        .as_str()
        .and_then(|r| r.strip_prefix("refs/heads/"))
        .map(|branch| About::Branch(branch.to_owned()))
        .into_iter()
        .collect()
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

/// `POST /webhooks/github`, which the authenticating proxy lets through without a user: the signature is what
/// authenticates it. What it delivers may also end sessions' waits (#72), looked at once it's answered.
pub async fn receive(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    let taken = take(
        &state.credentials,
        &state.db,
        &state.github_events,
        &headers,
        &body,
    )
    .await;
    pass_on(&state, taken)
}

/// `POST /webhooks/forgejo`: as [`receive`], for a Forgejo's webhook.
pub async fn receive_forgejo(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let taken = take_forgejo(
        &state.credentials,
        &state.db,
        &state.github_events,
        &headers,
        &body,
    )
    .await;
    pass_on(&state, taken)
}

/// Answers a delivery, and passes what was taken on to sessions' waits.
fn pass_on(
    state: &AppState,
    (status, text, delivery): (StatusCode, &'static str, Option<Delivery>),
) -> Response {
    if let Some(delivery) = delivery {
        let state = state.clone();
        let ending = crate::waits::ending(&state.hub, state.replica);
        tokio::spawn(async move { crate::waits::delivered(&state, &delivery, ending).await });
    }
    (status, text).into_response()
}

/// A delivery taken: what it is, and whose GitHub Apps' or Forgejos' secrets it was signed with.
#[derive(Debug)]
pub struct Delivery {
    /// The owners of the GitHub Apps, or of the Forgejos on the repository's host, whose webhook secret signed it.
    pub owners: Vec<String>,
    /// Its event, e.g. `pull_request`.
    pub kind: String,
    /// The repository it's about, by its whole name: `owner/name` on GitHub, `host/owner/name` on a Forgejo.
    pub repo: Option<String>,
    pub payload: Value,
}

type Taken = (StatusCode, &'static str, Option<Delivery>);

async fn take(
    credentials: &Credentials,
    db: &PgPool,
    events: &Events,
    headers: &HeaderMap,
    body: &[u8],
) -> Taken {
    let Some(signature) = header(headers, "x-hub-signature-256") else {
        return (StatusCode::UNAUTHORIZED, "unsigned", None);
    };
    // A Forgejo signs this way too, so one pointed here could otherwise speak for GitHub's repositories of its names.
    if header(headers, "x-forgejo-event").is_some() || header(headers, "x-gitea-event").is_some() {
        return (
            StatusCode::BAD_REQUEST,
            "a Forgejo's deliveries go to /webhooks/forgejo",
            None,
        );
    }
    // An App's own webhook names it; a repository's doesn't, and is tried against every App's secret.
    let app_id = (header(headers, "x-github-hook-installation-target-type") == Some("integration"))
        .then(|| header(headers, "x-github-hook-installation-target-id"))
        .flatten();
    let secrets = match credentials.webhook_secrets(app_id).await {
        Ok(secrets) => secrets,
        Err(e) => {
            tracing::warn!(error = ?e, "reading the GitHub Apps' webhook secrets");
            return (StatusCode::INTERNAL_SERVER_ERROR, "", None);
        }
    };
    let owners = signers(secrets, |secret| signed(secret, body, signature));
    if owners.is_empty() {
        tracing::debug!(app = ?app_id, "refused a GitHub delivery whose signature doesn't match");
        return (StatusCode::UNAUTHORIZED, "bad signature", None);
    }
    let Some(delivery) = header(headers, "x-github-delivery").filter(|d| !d.is_empty()) else {
        return (StatusCode::BAD_REQUEST, "no delivery id", None);
    };
    if let Err((status, text)) = once(db, delivery).await {
        return (status, text, None);
    }
    let kind = header(headers, "x-github-event").unwrap_or_default();
    let Ok(payload) = serde_json::from_slice::<Value>(body) else {
        return (StatusCode::BAD_REQUEST, "not JSON", None);
    };
    let about = self::events(kind, &payload);
    tracing::debug!(delivery, kind, events = ?about, "GitHub delivery");
    let repo = payload["repository"]["full_name"]
        .as_str()
        .map(str::to_owned);
    accept(events, about, owners, kind, repo, payload)
}

/// The owners of the secrets that `signed` says signed a delivery, once each.
fn signers<T>(secrets: Vec<(String, T)>, signed: impl Fn(&T) -> bool) -> Vec<String> {
    let mut owners: Vec<String> = secrets
        .into_iter()
        .filter(|(_, secret)| signed(secret))
        .map(|(owner, _)| owner)
        .collect();
    owners.sort();
    owners.dedup();
    owners
}

/// Records a delivery's id, refusing one taken before.
async fn once(db: &PgPool, delivery: &str) -> Result<(), (StatusCode, &'static str)> {
    match db::take_delivery(db, delivery).await {
        Ok(true) => Ok(()),
        Ok(false) => Err((StatusCode::CONFLICT, "already delivered")),
        Err(e) => {
            tracing::warn!(error = %e, "recording a webhook delivery");
            Err((StatusCode::INTERNAL_SERVER_ERROR, ""))
        }
    }
}

/// Passes what a delivery is about on to what watches it, and the delivery to sessions' waits.
fn accept(
    events: &Events,
    about: Vec<Event>,
    owners: Vec<String>,
    kind: &str,
    repo: Option<String>,
    payload: Value,
) -> Taken {
    for event in about {
        events.send(event);
    }
    let delivery = Delivery {
        owners,
        kind: kind.to_owned(),
        repo,
        payload,
    };
    (StatusCode::NO_CONTENT, "", Some(delivery))
}

/// The repository a Forgejo's delivery is about, by its whole name, and its host, lowercased: its `repository`, or
/// for its CI's runs and jobs, the run's. None for a repository not on a host a Forgejo can be on.
fn forgejo_repo(payload: &Value) -> Option<(String, String)> {
    let repository = match &payload["repository"] {
        Value::Object(_) => &payload["repository"],
        _ => &payload["run"]["repository"],
    };
    let full_name = repository["full_name"].as_str()?;
    let page = repository["html_url"].as_str()?;
    let rest = page
        .strip_prefix("https://")
        .or_else(|| page.strip_prefix("http://"))?;
    let host = rest.split('/').next()?.to_ascii_lowercase();
    let repo = format!("{host}/{full_name}");
    let name = RepoName::parse(&repo)?;
    (name.host == Some(host.as_str())).then(|| (repo.clone(), host))
}

async fn take_forgejo(
    credentials: &Credentials,
    db: &PgPool,
    events: &Events,
    headers: &HeaderMap,
    body: &[u8],
) -> Taken {
    let Some(signature) = header(headers, "x-forgejo-signature").filter(|s| !s.is_empty()) else {
        return (StatusCode::UNAUTHORIZED, "unsigned", None);
    };
    let secrets = match credentials.forgejo_webhook_secrets().await {
        Ok(secrets) => secrets,
        Err(e) => {
            tracing::warn!(error = ?e, "reading the Forgejos' webhook secrets");
            return (StatusCode::INTERNAL_SERVER_ERROR, "", None);
        }
    };
    let signed_by: Vec<CredentialRow> = secrets
        .into_iter()
        .filter(|(_, secret)| signed_hex(secret, body, signature))
        .map(|(row, _)| row)
        .collect();
    if signed_by.is_empty() {
        tracing::debug!("refused a Forgejo delivery whose signature doesn't match");
        return (StatusCode::UNAUTHORIZED, "bad signature", None);
    }
    let Ok(payload) = serde_json::from_slice::<Value>(body) else {
        return (StatusCode::BAD_REQUEST, "not JSON", None);
    };
    let Some((repo, host)) = forgejo_repo(&payload) else {
        return (StatusCode::BAD_REQUEST, "not about a repository", None);
    };
    // Each user sets their own secret, so one speaks only for its owner, of a repository its token reaches there.
    let owners = signers(
        signed_by
            .into_iter()
            .map(|row| (row.owner.clone(), row))
            .collect(),
        |row| {
            row.config("host")
                .is_some_and(|of| of.eq_ignore_ascii_case(&host))
                && token_reaches(row, &repo).is_some()
        },
    );
    if owners.is_empty() {
        tracing::info!(%repo, "refused a Forgejo delivery about a repository its signer's token doesn't reach");
        return (
            StatusCode::UNAUTHORIZED,
            "not signed by a Forgejo whose token reaches its repository",
            None,
        );
    }
    let Some(delivery) = header(headers, "x-forgejo-delivery").filter(|d| !d.is_empty()) else {
        return (StatusCode::BAD_REQUEST, "no delivery id", None);
    };
    // Ids are the Forgejo's own, so another host's can't take one of this one's.
    if let Err((status, text)) = once(db, &format!("{host}/{delivery}")).await {
        return (status, text, None);
    }
    let kind = header(headers, "x-forgejo-event").unwrap_or_default();
    let about = forgejo_events(kind, &payload, &repo);
    tracing::debug!(delivery, kind, events = ?about, "Forgejo delivery");
    accept(events, about, owners, kind, Some(repo), payload)
}

pub async fn purge(state: &AppState) {
    if let Err(e) = db::purge_deliveries(&state.db, KEEP_DAYS).await {
        tracing::warn!(error = %e, "forgetting old GitHub deliveries");
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use serde_json::json;

    use super::*;
    use sloppod_state::webhooks::{BACKSTOP, Hints};

    fn sign(secret: &[u8], body: &[u8]) -> String {
        let mut mac = hmac::Hmac::<sha2::Sha256>::new_from_slice(secret).unwrap();
        mac.update(body);
        let bytes = mac.finalize().into_bytes();
        format!(
            "sha256={}",
            bytes.iter().map(|b| format!("{b:02x}")).collect::<String>()
        )
    }

    #[test]
    fn checks_the_signature() {
        // GitHub's own example (docs: "Validating webhook deliveries").
        assert!(signed(
            b"It's a Secret to Everybody",
            b"Hello, World!",
            "sha256=757107ea0eb2509fc211221cce984b8a37570b6d7586c22c46f4379c8b043e17"
        ));
        let body = br#"{"zen": "hi"}"#;
        let signature = sign(b"secret", body);
        assert!(signed(b"secret", body, &signature));
        assert!(!signed(b"other", body, &signature), "another secret");
        assert!(
            !signed(b"secret", br#"{"zen": "ho"}"#, &signature),
            "another body"
        );
        assert!(!signed(
            b"secret",
            body,
            signature.trim_start_matches("sha256=")
        ));
        assert!(!signed(b"secret", body, "sha256=zz"));
        assert!(!signed(b"secret", body, ""));
    }

    #[test]
    fn reads_what_a_delivery_is_about() {
        let repo = json!({"full_name": "o/r"});
        let on = |about| Event {
            repo: "o/r".into(),
            about,
        };
        assert_eq!(
            events(
                "pull_request",
                &json!({"action": "closed", "repository": repo, "pull_request": {"number": 7, "merged": true}})
            ),
            [on(About::Pull(7))]
        );
        assert_eq!(
            events(
                "issue_comment",
                &json!({"repository": repo, "issue": {"number": 8, "pull_request": {}}})
            ),
            [on(About::Pull(8))]
        );
        assert!(
            events(
                "issue_comment",
                &json!({"repository": repo, "issue": {"number": 8}})
            )
            .is_empty(),
            "a comment on an issue"
        );
        assert_eq!(
            events(
                "issues",
                &json!({"action": "closed", "repository": repo, "issue": {"number": 9}})
            ),
            [on(About::Issue(9))]
        );
        // A new issue is swept into its graph's Inbox (#611).
        assert_eq!(
            events(
                "issues",
                &json!({"action": "opened", "repository": repo, "issue": {"number": 10}})
            ),
            [on(About::Issue(10))]
        );
        assert!(
            events(
                "issues",
                &json!({"action": "labeled", "repository": repo, "issue": {"number": 9}})
            )
            .is_empty()
        );
        assert_eq!(
            events(
                "check_suite",
                &json!({"action": "completed", "repository": repo, "check_suite": {"pull_requests": [{"number": 1}, {"number": 2}]}})
            ),
            [on(About::Pull(1)), on(About::Pull(2))]
        );
        assert_eq!(
            events(
                "check_suite",
                &json!({"action": "completed", "repository": repo, "check_suite": {"pull_requests": []}})
            ),
            [on(About::Repo)]
        );
        assert!(
            events(
                "check_suite",
                &json!({"action": "requested", "repository": repo})
            )
            .is_empty()
        );
        assert_eq!(
            events(
                "push",
                &json!({"ref": "refs/heads/main", "repository": repo})
            ),
            [on(About::Branch("main".into()))]
        );
        assert!(events("ping", &json!({"repository": repo})).is_empty());
        assert!(events("pull_request", &json!({"pull_request": {"number": 7}})).is_empty());
    }

    #[test]
    fn events_touch_their_pull_requests() {
        let event = |about| Event {
            repo: "O/R".into(),
            about,
        };
        assert!(event(About::Pull(7)).touches("o/r", &[6, 7]));
        assert!(!event(About::Pull(7)).touches("o/r", &[6]));
        assert!(!event(About::Pull(7)).touches("o/other", &[7]));
        assert!(event(About::Issue(7)).touches("o/r", &[7]));
        assert!(event(About::Repo).touches("o/r", &[6]));
        assert!(!event(About::Branch("main".into())).touches("o/r", &[6]));
        let hints = Hints::Events(vec![event(About::Branch("main".into()))]);
        assert!(hints.touch("o/r", None));
        assert!(!hints.touch("o/r", Some(7)));
        assert!(Hints::Everything.touch("x/y", Some(1)));
    }

    #[tokio::test(start_paused = true)]
    async fn a_burst_is_gathered_and_polling_slows_once_heard() {
        let events = Events::default();
        assert_eq!(events.every("o/r", crate::pulls::POLL), crate::pulls::POLL);
        let mut listener = events.listen();
        let pull = Event {
            repo: "o/r".into(),
            about: About::Pull(7),
        };
        events.send(pull.clone());
        events.send(pull.clone());
        events.send(Event {
            repo: "o/r".into(),
            about: About::Repo,
        });
        match listener.next().await {
            Hints::Events(got) => assert_eq!(got.len(), 2, "{got:?}"),
            Hints::Everything => panic!("nothing was missed"),
        }
        assert_eq!(events.every("O/R", crate::pulls::POLL), BACKSTOP);
        assert_eq!(
            events.every("o/other", crate::pulls::POLL),
            crate::pulls::POLL
        );

        // Waiting on one pull request ends at a delivery about it, and not at one about another.
        let waiting = tokio::spawn(async move {
            listener
                .until(&Events::default(), "o/r", &[7], Duration::from_secs(30))
                .await;
            tokio::time::Instant::now()
        });
        tokio::task::yield_now().await;
        let start = tokio::time::Instant::now();
        events.send(Event {
            repo: "o/r".into(),
            about: About::Pull(8),
        });
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert!(!waiting.is_finished());
        events.send(pull);
        let ended = waiting.await.unwrap();
        assert!(ended.duration_since(start) < Duration::from_secs(10));
    }

    fn delivery(id: &str, kind: &str, signature: Option<&str>) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert("x-github-delivery", id.parse().unwrap());
        headers.insert("x-github-event", kind.parse().unwrap());
        headers.insert(
            "x-github-hook-installation-target-type",
            "integration".parse().unwrap(),
        );
        headers.insert(
            "x-github-hook-installation-target-id",
            "123".parse().unwrap(),
        );
        if let Some(signature) = signature {
            headers.insert("x-hub-signature-256", signature.parse().unwrap());
        }
        headers
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn takes_only_signed_deliveries_once(db: PgPool) {
        use base64::Engine;
        let key = base64::engine::general_purpose::STANDARD.encode([7u8; 32]);
        let credentials =
            Credentials::new(db.clone(), crate::vault::Vault::from_base64(&key).unwrap())
                .await
                .unwrap();
        let pem = rcgen::KeyPair::generate_for(&rcgen::PKCS_RSA_SHA256)
            .unwrap()
            .serialize_pem();
        let app = credentials
            .create(
                "dev",
                sloppod_protocol::api::NewCredential {
                    kind: crate::credentials::GITHUB_APP.into(),
                    name: "app".into(),
                    config: [("app_id".to_owned(), json!("123"))].into_iter().collect(),
                    secret: pem,
                },
            )
            .await
            .unwrap()
            .unwrap();
        let events = Events::default();
        let mut listener = events.listen();
        let body = serde_json::to_vec(&json!({
            "action": "closed",
            "repository": {"full_name": "o/r"},
            "pull_request": {"number": 7, "merged": true},
        }))
        .unwrap();
        let take = |headers: HeaderMap| {
            let (credentials, db, events, body) = (&credentials, &db, &events, &body);
            async move { take(credentials, db, events, &headers, body).await.0 }
        };

        // Without a secret set, nothing is signed with it.
        let signature = sign(b"hush", &body);
        assert_eq!(
            take(delivery("a", "pull_request", Some(&signature))).await,
            StatusCode::UNAUTHORIZED
        );
        let set = credentials
            .set_webhook_secret("dev", app.id, Some("hush"))
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(set.to_api().config["webhook"], true);
        assert!(
            credentials
                .set_webhook_secret("someone-else", app.id, Some("hush"))
                .await
                .unwrap()
                .unwrap()
                .is_none(),
            "only its owner sets it"
        );

        assert_eq!(
            take(delivery("a", "pull_request", None)).await,
            StatusCode::UNAUTHORIZED,
            "unsigned"
        );
        assert_eq!(
            take(delivery("a", "pull_request", Some(&sign(b"guess", &body)))).await,
            StatusCode::UNAUTHORIZED,
            "signed with another secret"
        );
        let mut other_app = delivery("a", "pull_request", Some(&signature));
        other_app.insert(
            "x-github-hook-installation-target-id",
            "999".parse().unwrap(),
        );
        assert_eq!(
            take(other_app).await,
            StatusCode::UNAUTHORIZED,
            "another App's delivery isn't checked against this one's secret"
        );
        assert_eq!(
            take(delivery("a", "pull_request", Some(&signature))).await,
            StatusCode::NO_CONTENT
        );
        // A pull request merged is what the poll of pull request #7 looks at.
        match listener.next().await {
            Hints::Events(got) => {
                assert_eq!(
                    got,
                    [Event {
                        repo: "o/r".into(),
                        about: About::Pull(7)
                    }]
                );
                let hints = Some(Hints::Events(got));
                let just = Some(Instant::now());
                assert!(events.due(hints.as_ref(), "o/r", Some(7), just, crate::pulls::POLL));
                assert!(!events.due(hints.as_ref(), "o/r", Some(8), just, crate::pulls::POLL));
                assert!(
                    !events.due(None, "o/r", Some(7), just, crate::pulls::POLL),
                    "nor a poll"
                );
            }
            Hints::Everything => panic!("nothing was missed"),
        }
        assert_eq!(
            take(delivery("a", "pull_request", Some(&signature))).await,
            StatusCode::CONFLICT,
            "sent again"
        );
        // What it delivers goes on to sessions' waits (#72), with whose App signed it.
        let (_, _, taken) = super::take(
            &credentials,
            &db,
            &events,
            &delivery("c", "pull_request", Some(&signature)),
            &body,
        )
        .await;
        let taken = taken.unwrap();
        assert_eq!(
            (taken.owners, taken.kind.as_str()),
            (vec!["dev".to_owned()], "pull_request")
        );
        assert_eq!(taken.payload["pull_request"]["number"], 7);

        credentials
            .set_webhook_secret("dev", app.id, None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            take(delivery("b", "pull_request", Some(&signature))).await,
            StatusCode::UNAUTHORIZED,
            "cleared"
        );
    }

    fn hex_of(secret: &[u8], body: &[u8]) -> String {
        sign(secret, body).trim_start_matches("sha256=").to_owned()
    }

    #[test]
    fn checks_a_forgejos_signature() {
        let body = br#"{"zen": "hi"}"#;
        let signature = hex_of(b"secret", body);
        assert!(signed_hex(b"secret", body, &signature));
        assert!(signed_hex(b"secret", body, &signature.to_ascii_uppercase()));
        assert!(!signed_hex(b"other", body, &signature), "another secret");
        assert!(!signed_hex(b"secret", br#"{"zen": "ho"}"#, &signature));
        assert!(
            !signed_hex(b"secret", body, &format!("sha256={signature}")),
            "a Forgejo's is the hex alone"
        );
        assert!(!signed_hex(b"secret", body, &signature[..62]), "cut short");
        assert!(!signed_hex(b"secret", body, ""));
    }

    #[test]
    fn reads_which_repository_a_forgejos_delivery_is_about() {
        let repository = |html_url: &str| json!({"full_name": "o/r", "html_url": html_url});
        assert_eq!(
            forgejo_repo(&json!({"repository": repository("https://Git.Example.com/o/r")})),
            Some(("git.example.com/o/r".into(), "git.example.com".into()))
        );
        // Its CI's runs and jobs carry it in the run.
        assert_eq!(
            forgejo_repo(
                &json!({"run": {"repository": repository("https://git.example.com/o/r")}})
            ),
            Some(("git.example.com/o/r".into(), "git.example.com".into()))
        );
        for page in [
            "https://github.com/o/r",
            "https://git.example.com:3000/o/r",
            "https://127.0.0.1/o/r",
            "ftp://git.example.com/o/r",
            "git.example.com/o/r",
        ] {
            assert_eq!(
                forgejo_repo(&json!({"repository": repository(page)})),
                None,
                "{page}"
            );
        }
        assert_eq!(
            forgejo_repo(
                &json!({"repository": {"full_name": "o/r/../x", "html_url": "https://git.example.com/o/r"}})
            ),
            None
        );
        assert_eq!(forgejo_repo(&json!({"pusher": {}})), None);
    }

    #[test]
    fn reads_what_a_forgejos_delivery_is_about() {
        const REPO: &str = "git.example.com/o/r";
        let on = |about| Event {
            repo: REPO.into(),
            about,
        };
        let events = |kind, payload| forgejo_events(kind, &payload, REPO);
        assert_eq!(
            events(
                "pull_request",
                json!({"action": "synchronized", "number": 7, "pull_request": {"number": 7}})
            ),
            [on(About::Pull(7))]
        );
        assert_eq!(
            events(
                "pull_request_approved",
                json!({"action": "reviewed", "pull_request": {"number": 7}})
            ),
            [on(About::Pull(7))]
        );
        assert_eq!(
            events(
                "issue_comment",
                json!({"action": "created", "issue": {"number": 8, "pull_request": {"merged": false}}})
            ),
            [on(About::Pull(8))]
        );
        assert!(
            events(
                "issue_comment",
                json!({"action": "created", "issue": {"number": 8, "pull_request": null}})
            )
            .is_empty(),
            "a comment on an issue"
        );
        assert_eq!(
            events(
                "issues",
                json!({"action": "label_cleared", "issue": {"number": 9}})
            ),
            [on(About::Issue(9))]
        );
        assert!(
            events(
                "issues",
                json!({"action": "assigned", "issue": {"number": 9}})
            )
            .is_empty()
        );
        assert_eq!(
            events("push", json!({"ref": "refs/heads/main"})),
            [on(About::Branch("main".into()))]
        );
        assert!(events("push", json!({"ref": "refs/tags/v1"})).is_empty());
        assert_eq!(
            events("workflow_run_failure", json!({"action": "run_completed"})),
            [on(About::Repo)]
        );
        assert!(events("workflow_run_running", json!({})).is_empty());
        assert!(events("status", json!({"state": "success"})).is_empty());
    }

    fn forgejo_delivery(id: &str, kind: &str, signature: Option<&str>) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert("x-forgejo-delivery", id.parse().unwrap());
        headers.insert("x-forgejo-event", kind.parse().unwrap());
        // As a Forgejo sends them, which the GitHub path mustn't take.
        headers.insert("x-github-delivery", id.parse().unwrap());
        headers.insert("x-github-event", kind.parse().unwrap());
        if let Some(signature) = signature {
            headers.insert("x-forgejo-signature", signature.parse().unwrap());
            headers.insert(
                "x-hub-signature-256",
                format!("sha256={signature}").parse().unwrap(),
            );
        }
        headers
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn takes_a_forgejos_deliveries_only_for_its_signers_repositories(db: PgPool) {
        use base64::Engine;
        let key = base64::engine::general_purpose::STANDARD.encode([7u8; 32]);
        let credentials =
            Credentials::new(db.clone(), crate::vault::Vault::from_base64(&key).unwrap())
                .await
                .unwrap();
        let forgejo =
            |host: &str| sloppod_forgejo::Forgejo::new(host, "token".into(), "bot".into()).unwrap();
        let ours = credentials
            .add_forgejo_client(
                "dev",
                json!({"account": "bot", "repositories": ["git.example.com/o/r"]}),
                forgejo("git.example.com"),
            )
            .await;
        // Another user's, on the same host and reaching the same repository, with a secret of their own.
        let neighbour = credentials
            .add_forgejo_client(
                "neighbour",
                json!({"account": "bot", "repositories": ["git.example.com/o/r"]}),
                forgejo("git.example.com"),
            )
            .await;
        let theirs = credentials
            .add_forgejo_client(
                "someone-else",
                json!({"account": "bot", "repositories": ["other.example.org/o/r"]}),
                forgejo("other.example.org"),
            )
            .await;
        let events = Events::default();
        let mut listener = events.listen();
        let about = |page: &str| {
            serde_json::to_vec(&json!({
                "action": "closed",
                "number": 7,
                "repository": {"full_name": "o/r", "html_url": page},
                "pull_request": {"number": 7, "merged": true},
            }))
            .unwrap()
        };
        let body = about("https://git.example.com/o/r");
        let take = |headers: HeaderMap, body: Vec<u8>| {
            let (credentials, db, events) = (&credentials, &db, &events);
            async move { take_forgejo(credentials, db, events, &headers, &body).await }
        };

        assert_eq!(
            status_of(
                take(
                    forgejo_delivery("a", "pull_request", Some(&hex_of(b"hush", &body))),
                    body.clone()
                )
                .await
            ),
            StatusCode::UNAUTHORIZED,
            "no secret set"
        );
        credentials
            .set_webhook_secret("dev", ours, Some("hush"))
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let set = credentials
            .set_webhook_secret("someone-else", theirs, Some("theirs"))
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(set.to_api().config["webhook"], true);
        credentials
            .set_webhook_secret("neighbour", neighbour, Some("next door"))
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(
            credentials
                .set_webhook_secret("dev", theirs, Some("hush"))
                .await
                .unwrap()
                .unwrap()
                .is_none(),
            "only its owner sets it"
        );
        assert!(
            credentials
                .has_forgejo_webhook("dev", "Git.Example.com")
                .await
                .unwrap()
        );
        assert!(
            !credentials
                .has_forgejo_webhook("dev", "other.example.org")
                .await
                .unwrap()
        );

        let signature = hex_of(b"hush", &body);
        assert_eq!(
            status_of(take(forgejo_delivery("a", "pull_request", None), body.clone()).await),
            StatusCode::UNAUTHORIZED,
            "unsigned"
        );
        assert_eq!(
            status_of(
                take(
                    forgejo_delivery("a", "pull_request", Some(&hex_of(b"guess", &body))),
                    body.clone()
                )
                .await
            ),
            StatusCode::UNAUTHORIZED,
            "signed with another secret"
        );
        // Signed with one Forgejo's secret, about another's repository, or GitHub's.
        for page in ["https://other.example.org/o/r", "https://github.com/o/r"] {
            let elsewhere = about(page);
            assert_ne!(
                status_of(
                    take(
                        forgejo_delivery("a", "pull_request", Some(&hex_of(b"hush", &elsewhere))),
                        elsewhere
                    )
                    .await
                ),
                StatusCode::NO_CONTENT,
                "{page}"
            );
        }
        // Nor about a repository on its host that its token doesn't reach.
        let unreached = serde_json::to_vec(&json!({
            "action": "closed",
            "repository": {"full_name": "o/unreached", "html_url": "https://git.example.com/o/unreached"},
            "pull_request": {"number": 7},
        }))
        .unwrap();
        assert_eq!(
            status_of(
                take(
                    forgejo_delivery("a", "pull_request", Some(&hex_of(b"hush", &unreached))),
                    unreached
                )
                .await
            ),
            StatusCode::UNAUTHORIZED,
            "a repository the token doesn't reach"
        );
        // Nor does the GitHub path take a Forgejo's delivery.
        let github = super::take(
            &credentials,
            &db,
            &events,
            &forgejo_delivery("a", "pull_request", Some(&signature)),
            &body,
        )
        .await;
        assert_ne!(github.0, StatusCode::NO_CONTENT);

        let (status, _, taken) = take(
            forgejo_delivery("a", "pull_request", Some(&signature)),
            body.clone(),
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let taken = taken.unwrap();
        assert_eq!(
            (taken.owners, taken.kind.as_str(), taken.repo.as_deref()),
            (
                vec!["dev".to_owned()],
                "pull_request",
                Some("git.example.com/o/r")
            ),
            "only its signer's, not the neighbour's, though their token reaches the repository too"
        );
        match listener.next().await {
            Hints::Events(got) => assert_eq!(
                got,
                [Event {
                    repo: "git.example.com/o/r".into(),
                    about: About::Pull(7)
                }]
            ),
            Hints::Everything => panic!("nothing was missed"),
        }
        // Their own fires theirs alone.
        let (_, _, next_door) = take(
            forgejo_delivery("n", "pull_request", Some(&hex_of(b"next door", &body))),
            body.clone(),
        )
        .await;
        assert_eq!(next_door.unwrap().owners, ["neighbour"]);
        // A Forgejo's deliveries don't slow polling: each watcher still reads through its own token as often.
        assert_eq!(
            events.every("git.example.com/o/r", crate::pulls::POLL),
            crate::pulls::POLL
        );
        assert_eq!(
            status_of(
                take(
                    forgejo_delivery("a", "pull_request", Some(&signature)),
                    body.clone()
                )
                .await
            ),
            StatusCode::CONFLICT,
            "sent again"
        );
        // Another host's delivery of the same id is its own.
        let theirs_body = about("https://other.example.org/o/r");
        assert_eq!(
            status_of(
                take(
                    forgejo_delivery("a", "pull_request", Some(&hex_of(b"theirs", &theirs_body))),
                    theirs_body
                )
                .await
            ),
            StatusCode::NO_CONTENT
        );

        credentials
            .set_webhook_secret("dev", ours, None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            status_of(
                take(
                    forgejo_delivery("b", "pull_request", Some(&signature)),
                    body.clone()
                )
                .await
            ),
            StatusCode::UNAUTHORIZED,
            "cleared"
        );
    }

    fn status_of(taken: Taken) -> StatusCode {
        taken.0
    }
}
