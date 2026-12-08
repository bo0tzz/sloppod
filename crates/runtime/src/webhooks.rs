//! GitHub's webhooks (#204). A delivery is only a hint that something changed on a repository: what watches it
//! (pull requests' notices, undecided proposals following their base, stacks and pull requests waiting to merge, the
//! issues and pull requests work items link to) looks again at once, reading GitHub itself, rather than at its next
//! poll. Nothing a delivery says is acted on as true, but for sessions' waits (#72, `waits`): a delivery an owner's App
//! signed ends their sessions' waits for it, and its payload is what the session is told. Polling stays as a backstop,
//! slower for a repository whose deliveries arrive, since a delivery can be lost and GitHub sends none when a pull
//! request comes to conflict with its base.
//!
//! A delivery is taken only signed with the webhook secret of a GitHub App some owner added (`X-Hub-Signature-256`),
//! and only once by its id (`X-GitHub-Delivery`): one sent again is refused.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use hmac::{KeyInit, Mac};
use serde_json::Value;
use sqlx::PgPool;
use tokio::sync::broadcast;

use crate::credentials::Credentials;
use crate::{AppState, db};

pub const PATH: &str = "/webhooks/github";

/// How often what a repository's deliveries cover is polled once they arrive.
pub const BACKSTOP: Duration = Duration::from_secs(300);
/// How long a repository counts as sending deliveries after its last one.
const HEARD_FOR: Duration = Duration::from_secs(6 * 3600);
/// How long a burst of deliveries is gathered before looking: a push, its checks and its review come close together.
const GATHER: Duration = Duration::from_secs(2);
/// How long deliveries are remembered, to refuse one sent again.
const KEEP_DAYS: i32 = 30;

/// What a delivery is about.
#[derive(Debug, Clone, PartialEq)]
pub enum About {
    /// A pull request, by number: it changed, or its checks or reviews did.
    Pull(u64),
    /// An issue, by number: it was closed or reopened.
    Issue(u64),
    /// A push to a branch, which a pull request whose head it is hears of as its own event.
    Branch(String),
    /// Something on the repository whose pull requests aren't named, e.g. a commit status.
    Repo,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Event {
    /// `owner/name`, as GitHub names it.
    pub repo: String,
    pub about: About,
}

impl Event {
    pub fn on(&self, repo: &str) -> bool {
        self.repo.eq_ignore_ascii_case(repo)
    }

    /// Whether it may change any of these pull requests on `repo`, or of these issues: they share its numbers.
    pub fn touches(&self, repo: &str, pulls: &[u64]) -> bool {
        self.on(repo)
            && match &self.about {
                About::Pull(number) | About::Issue(number) => pulls.contains(number),
                About::Branch(_) => false,
                About::Repo => true,
            }
    }
}

/// What a gathered burst of deliveries asks to look at again.
#[derive(Debug)]
pub enum Hints {
    Events(Vec<Event>),
    /// Some were missed, so anything could have changed.
    Everything,
}

impl Hints {
    /// Whether any of them may change pull request `pull` on `repo`; `None` asks about the repository as a whole.
    pub fn touch(&self, repo: &str, pull: Option<u64>) -> bool {
        match self {
            Hints::Everything => true,
            Hints::Events(events) => events.iter().any(|event| match pull {
                Some(pull) => event.touches(repo, &[pull]),
                None => event.on(repo),
            }),
        }
    }
}

/// Where deliveries are passed on to what watches GitHub.
pub struct Events {
    sender: broadcast::Sender<Event>,
    /// When each repository's last delivery arrived, by its lowercased name.
    heard: Mutex<HashMap<String, Instant>>,
}

impl Default for Events {
    fn default() -> Self {
        Self {
            sender: broadcast::channel(1024).0,
            heard: Mutex::default(),
        }
    }
}

impl Events {
    pub fn send(&self, event: Event) {
        self.heard
            .lock()
            .unwrap()
            .insert(event.repo.to_ascii_lowercase(), Instant::now());
        let _ = self.sender.send(event);
    }

    pub fn listen(&self) -> Listener {
        Listener(self.sender.subscribe())
    }

    /// How often to poll what's on `repo`: `fast` until deliveries from it arrive, then only as a backstop.
    pub fn every(&self, repo: &str, fast: Duration) -> Duration {
        let heard = self
            .heard
            .lock()
            .unwrap()
            .get(&repo.to_ascii_lowercase())
            .is_some_and(|at| at.elapsed() < HEARD_FOR);
        if heard { BACKSTOP.max(fast) } else { fast }
    }

    /// Whether to look again now at what's on `repo` (pull request `pull`, or anything there), last looked at
    /// `last`: at a delivery that may have changed it (`hints`), or, on a tick of `fast` (`None`), when a poll of it
    /// is due.
    pub fn due(
        &self,
        hints: Option<&Hints>,
        repo: &str,
        pull: Option<u64>,
        last: Option<Instant>,
        fast: Duration,
    ) -> bool {
        match hints {
            Some(hints) => hints.touch(repo, pull),
            // Half a tick early is near enough: the next one is a whole tick later.
            None => last.is_none_or(|at| at.elapsed() + fast / 2 >= self.every(repo, fast)),
        }
    }
}

pub struct Listener(broadcast::Receiver<Event>);

impl Listener {
    /// The next burst of deliveries, gathered for a moment after the first.
    pub async fn next(&mut self) -> Hints {
        let first = self.first().await;
        self.gather(first).await
    }

    /// Waits for the first delivery of a burst. Unlike [`Self::next`], it loses nothing when it's raced and loses.
    pub async fn first(&mut self) -> Result<Event, broadcast::error::RecvError> {
        self.0.recv().await
    }

    /// The burst `first` began, gathered for a moment.
    pub async fn gather(&mut self, first: Result<Event, broadcast::error::RecvError>) -> Hints {
        use broadcast::error::{RecvError, TryRecvError};
        if let Err(RecvError::Closed) = first {
            // The sender lives as long as the runtime.
            std::future::pending::<()>().await;
        }
        tokio::time::sleep(GATHER).await;
        let mut missed = matches!(first, Err(RecvError::Lagged(_)));
        let mut events: Vec<Event> = first.into_iter().collect();
        loop {
            match self.0.try_recv() {
                Ok(event) if !events.contains(&event) => events.push(event),
                Ok(_) => {}
                Err(TryRecvError::Lagged(_)) => missed = true,
                Err(TryRecvError::Empty | TryRecvError::Closed) => break,
            }
        }
        if missed {
            Hints::Everything
        } else {
            Hints::Events(events)
        }
    }

    /// Waits until a delivery may change one of `pulls` on `repo`, or until it's time to poll anyway.
    pub async fn until(&mut self, events: &Events, repo: &str, pulls: &[u64], fast: Duration) {
        let poll = tokio::time::sleep(events.every(repo, fast));
        tokio::pin!(poll);
        loop {
            tokio::select! {
                () = &mut poll => return,
                hints = self.next() => match hints {
                    Hints::Everything => return,
                    Hints::Events(events) if events.iter().any(|e| e.touches(repo, pulls)) => return,
                    Hints::Events(_) => {}
                },
            }
        }
    }
}

/// Whether `signature` (`sha256=<hex>`) is `body`'s HMAC with `secret`.
fn signed(secret: &[u8], body: &[u8], signature: &str) -> bool {
    let Some(hex) = signature.strip_prefix("sha256=") else {
        return false;
    };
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
    let event = |about| Event {
        repo: repo.to_owned(),
        about,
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
        | "pull_request_review_thread" => payload["pull_request"]["number"]
            .as_u64()
            .map(About::Pull)
            .into_iter()
            .collect(),
        "issue_comment" if payload["issue"]["pull_request"].is_object() => {
            payload["issue"]["number"]
                .as_u64()
                .map(About::Pull)
                .into_iter()
                .collect()
        }
        "issues" if matches!(payload["action"].as_str(), Some("closed" | "reopened")) => {
            payload["issue"]["number"]
                .as_u64()
                .map(About::Issue)
                .into_iter()
                .collect()
        }
        "check_suite" if payload["action"] == "completed" => {
            numbers(&payload["check_suite"]["pull_requests"])
        }
        "status" if payload["state"] != "pending" => vec![About::Repo],
        "push" => payload["ref"]
            .as_str()
            .and_then(|r| r.strip_prefix("refs/heads/"))
            .map(|branch| About::Branch(branch.to_owned()))
            .into_iter()
            .collect(),
        _ => Vec::new(),
    };
    about.into_iter().map(event).collect()
}

fn header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

/// `POST /webhooks/github`, which the authenticating proxy lets through without a user: the signature is what
/// authenticates it. What it delivers may also end sessions' waits (#72), looked at once it's answered.
pub async fn receive(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    let (status, text, delivery) = take(
        &state.credentials,
        &state.db,
        &state.github_events,
        &headers,
        &body,
    )
    .await;
    if let Some(delivery) = delivery {
        let state = state.clone();
        tokio::spawn(async move { crate::waits::delivered(&state, &delivery).await });
    }
    (status, text).into_response()
}

/// A delivery taken: what it is, and whose GitHub Apps' secrets it was signed with.
#[derive(Debug)]
pub struct Delivery {
    /// The owners of the GitHub Apps whose webhook secret signed it.
    pub owners: Vec<String>,
    /// Its event, e.g. `pull_request`.
    pub kind: String,
    pub payload: Value,
}

async fn take(
    credentials: &Credentials,
    db: &PgPool,
    events: &Events,
    headers: &HeaderMap,
    body: &[u8],
) -> (StatusCode, &'static str, Option<Delivery>) {
    let Some(signature) = header(headers, "x-hub-signature-256") else {
        return (StatusCode::UNAUTHORIZED, "unsigned", None);
    };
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
    let mut owners: Vec<String> = secrets
        .into_iter()
        .filter(|(_, secret)| signed(secret, body, signature))
        .map(|(owner, _)| owner)
        .collect();
    owners.sort();
    owners.dedup();
    if owners.is_empty() {
        tracing::debug!(app = ?app_id, "refused a GitHub delivery whose signature doesn't match");
        return (StatusCode::UNAUTHORIZED, "bad signature", None);
    }
    let Some(delivery) = header(headers, "x-github-delivery").filter(|d| !d.is_empty()) else {
        return (StatusCode::BAD_REQUEST, "no delivery id", None);
    };
    match db::take_delivery(db, delivery).await {
        Ok(true) => {}
        Ok(false) => return (StatusCode::CONFLICT, "already delivered", None),
        Err(e) => {
            tracing::warn!(error = %e, "recording a GitHub delivery");
            return (StatusCode::INTERNAL_SERVER_ERROR, "", None);
        }
    }
    let kind = header(headers, "x-github-event").unwrap_or_default();
    let Ok(payload) = serde_json::from_slice::<Value>(body) else {
        return (StatusCode::BAD_REQUEST, "not JSON", None);
    };
    let about = self::events(kind, &payload);
    tracing::debug!(delivery, kind, events = ?about, "GitHub delivery");
    for event in about {
        events.send(event);
    }
    let delivery = Delivery {
        owners,
        kind: kind.to_owned(),
        payload,
    };
    (StatusCode::NO_CONTENT, "", Some(delivery))
}

pub async fn purge(state: &AppState) {
    if let Err(e) = db::purge_deliveries(&state.db, KEEP_DAYS).await {
        tracing::warn!(error = %e, "forgetting old GitHub deliveries");
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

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
}
