//! Which version of each text sloppod gives agents (#564): the session prompt, the tools, the turn-end judge's prompt
//! and the reviewer's instructions. Each is a short hash of the text as rendered for fixed stand-in values, not of any
//! session's own, so every session on one build shares it and it changes only when that text does. Telemetry carries
//! them, so outcomes can be compared across a change to one text without mixing in another changed in the same
//! release.

use serde_json::json;
use sha2::{Digest, Sha256};
use sloppod_contracts::{Grant, SessionContext, SessionRole, capability};
use sloppod_protocol::api::SessionKind;

use crate::proposals::ProposalKinds;

/// The repository the sample sessions are about.
pub(crate) const SAMPLE_REPO: &str = "owner/repo";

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
    pub fn new(proposals: &ProposalKinds, version: Option<String>) -> Self {
        Self {
            session: hash(&crate::adapter::prompt_texts()),
            tools: hash(&crate::mcp::tool_texts(proposals)),
            judge: hash(&crate::inference::judge_texts()),
            review: hash(&crate::reviews::review_texts()),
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
/// it's told, a sub-session with none of them, one that may start its own, and a reviewer.
pub(crate) fn sample_sessions() -> Vec<(SessionKind, SessionContext)> {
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

    #[test]
    fn the_samples_cover_each_part_of_the_texts() {
        let prompts = crate::adapter::prompt_texts().join("\n");
        for part in [
            "# You're a sub-session",
            "You can start sub-sessions of your own",
            "If your work should be split, ask your parent",
            "# Highlighting for the user",
            "# Work items",
            "# Short sessions",
            "Messages that start with `sloppod:` come from the runtime, not the user: the start of a review round",
            "You can also push to owner/other",
            "This session isn't about a repository",
            "Your built-in subagents",
            "  - memory: decisions",
        ] {
            assert!(
                prompts.contains(part),
                "the session prompt samples lack {part:?}"
            );
        }
        let proposals = ProposalKinds::default();
        let tools = crate::mcp::tool_texts(&proposals).join("\n");
        for tool in [
            "submit_review",
            "spawn_session",
            "highlight",
            "copy_to_clipboard",
            "retract_clipboard",
            "name_session",
            "add_tag",
            "remove_tag",
            "ask_user",
            "list_work",
            "update_work",
            "sessions_search",
        ] {
            assert!(
                tools.contains(&format!("\"name\":\"{tool}\"")),
                "the tool samples lack {tool}"
            );
        }
        assert!(tools.contains("The user's own endpoints serve these"));
        let judge = crate::inference::judge_texts().join("\n");
        assert!(judge.contains("You check a sub-session's message"));
        assert!(judge.contains("- Sub-session \"title\": doing."));
        let review = crate::reviews::review_texts().join("\n");
        assert!(review.starts_with(crate::reviews::INSTRUCTIONS));
        assert!(review.contains("Review the code on owner/repo as it is"));
        assert!(review.contains("round 2 of"));
    }

    #[test]
    fn each_text_has_its_own_hash() {
        let texts = Texts::new(&ProposalKinds::default(), Some("0.1.2".into()));
        // Rendered from stand-ins, so the same every time.
        assert_eq!(
            texts,
            Texts::new(&ProposalKinds::default(), Some("0.1.2".into()))
        );
        let hashes = [&texts.session, &texts.tools, &texts.judge, &texts.review];
        for (i, a) in hashes.iter().enumerate() {
            for b in &hashes[i + 1..] {
                assert_ne!(a, b);
            }
        }
        let resource: std::collections::HashMap<_, _> = texts.resource().into_iter().collect();
        assert_eq!(resource["sloppod.prompt.session"], texts.session);
        assert_eq!(resource["sloppod.prompt.tools"], texts.tools);
        assert_eq!(resource["sloppod.version"], "0.1.2");
        assert!(!resource.contains_key("sloppod.prompt.judge"));
    }
}
