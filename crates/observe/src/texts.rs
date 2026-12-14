//! Which version of each text sloppod gives agents (#564): the session prompt, the tools, the turn-end judge's prompt
//! and the reviewer's instructions. Each is a short hash of the text as rendered for fixed stand-in values, not of any
//! session's own, so every session on one build shares it and it changes only when that text does. Telemetry carries
//! them, so outcomes can be compared across a change to one text without mixing in another changed in the same
//! release.

use serde_json::json;
use sha2::{Digest, Sha256};
use sloppod_contracts::{Grant, SessionContext, SessionRole, capability};
use sloppod_protocol::api::SessionKind;

/// The repository the sample sessions are about.
pub const SAMPLE_REPO: &str = "owner/repo";

/// A text that only some of the runtime's events are about, named on those.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Text {
    Judge,
    Review,
}

impl Text {
    pub fn key(self) -> &'static str {
        match self {
            Text::Judge => "sloppod.prompt.judge",
            Text::Review => "sloppod.prompt.review",
        }
    }
}

/// Each text's hash, and the runtime's version.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Texts {
    pub session: String,
    pub tools: String,
    pub judge: String,
    pub review: String,
    pub version: Option<String>,
}

impl Texts {
    /// Each text's hash from the texts as rendered for the sample sessions: the session prompt, the tools, the
    /// turn-end judge's prompt and the reviewer's instructions.
    pub fn new(
        session: &[String],
        tools: &[String],
        judge: &[String],
        review: &[String],
        version: Option<String>,
    ) -> Self {
        Self {
            session: hash(session),
            tools: hash(tools),
            judge: hash(judge),
            review: hash(review),
            version,
        }
    }

    pub fn of(&self, text: Text) -> &str {
        match text {
            Text::Judge => &self.judge,
            Text::Review => &self.review,
        }
    }

    /// The attributes for an agent's resource: the texts it's given, and the runtime that gave them.
    pub fn resource(&self) -> Vec<(&'static str, String)> {
        let mut resource = vec![
            ("sloppod.prompt.session", self.session.clone()),
            ("sloppod.prompt.tools", self.tools.clone()),
        ];
        if let Some(version) = &self.version {
            resource.push(("sloppod.version", version.clone()));
        }
        resource
    }
}

/// The first 12 hex digits of a SHA-256 over the texts, each length-prefixed so that moving text from one to the next
/// changes it too.
fn hash(texts: &[String]) -> String {
    let mut hasher = Sha256::new();
    for text in texts {
        hasher.update((text.len() as u64).to_be_bytes());
        hasher.update(text.as_bytes());
    }
    hasher.finalize()[..6]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Sessions with stand-in values whose texts are hashed: a work session with every grant that adds to or words what
/// it's told, one with none of them, a sub-session with none of them, one that may start its own, and a reviewer.
pub fn sample_sessions() -> Vec<(SessionKind, SessionContext)> {
    let repo = |access: &str| {
        Grant::new(
            capability::REPO,
            json!({"repo": SAMPLE_REPO, "access": access, "branch": "sloppod/session"}),
        )
    };
    let session = |role, grants| SessionContext {
        session_id: "session".into(),
        owner: "owner".into(),
        grants,
        role,
    };
    vec![
        (
            SessionKind::Work,
            session(
                SessionRole::Work,
                vec![
                    repo("rw"),
                    Grant::new(
                        capability::REPO,
                        json!({"repo": "owner/other", "access": "rw", "branch": "sloppod/session"}),
                    ),
                    Grant::new(capability::SUBSESSIONS, json!({})),
                    Grant::new(capability::HISTORY, json!({})),
                    Grant::new(
                        capability::WORK,
                        json!({"graph": uuid::Uuid::nil(), "name": "graph", "level": "plan"}),
                    ),
                ],
            ),
        ),
        // A work session as it starts by default, which doesn't start sub-sessions (ADR 27, 2026-12-14).
        (
            SessionKind::Work,
            session(SessionRole::Work, vec![repo("rw")]),
        ),
        (
            SessionKind::Work,
            session(
                SessionRole::SubSession {
                    parent: "parent".into(),
                },
                vec![repo("rw")],
            ),
        ),
        (
            SessionKind::Work,
            session(
                SessionRole::SubSession {
                    parent: "parent".into(),
                },
                vec![repo("rw"), Grant::new(capability::SUBSESSIONS, json!({}))],
            ),
        ),
        (
            SessionKind::Review,
            session(SessionRole::Review, vec![repo("ro")]),
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hash_is_short_and_changes_with_any_text() {
        let base = hash(&["one".into(), "two".into()]);
        assert_eq!(base.len(), 12);
        assert!(base.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(base, hash(&["one".into(), "two".into()]));
        assert_ne!(base, hash(&["one".into(), "two!".into()]));
        assert_ne!(base, hash(&["onet".into(), "wo".into()]));
    }
}
