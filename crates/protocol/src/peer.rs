//! The peer link between the runtime's replicas (ADR 38): one WebSocket over mutual TLS from each replica to each other
//! it has calls for, carrying calls on sessions the other owns and their answers, any number at once.
//!
//! The dialling replica opens with [`Frame::Hello`], naming the versions it speaks; the other answers
//! [`Frame::Welcome`] with the one they'll use, the newest both speak, or closes the connection if there's none.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

/// The versions of the peer link this build speaks, oldest first: for a change to its frames. A new `Call` needs none,
/// since an owner on an older release refuses it as a call it doesn't know (`docs/deploy.md`, "What a roll leaves
/// between releases").
pub const VERSIONS: &[u32] = &[1];

/// The name each replica's peer certificate is for, and the dialling replica checks: the replicas reach each other by
/// pod IP, which changes, so the certificate names the role instead. Under `.invalid`, which no real host has.
pub const SERVER_NAME: &str = "peer.sloppod.invalid";

/// The newest version both `ours` and `theirs` speak.
pub fn agree(ours: &[u32], theirs: &[u32]) -> Option<u32> {
    ours.iter().filter(|v| theirs.contains(v)).max().copied()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Frame {
    /// The dialling replica's first frame.
    Hello { replica: Uuid, versions: Vec<u32> },
    /// The answer to [`Frame::Hello`]: the version the link speaks from now on.
    Welcome { replica: Uuid, version: u32 },
    /// A call on session `session`, which the receiving replica owns, numbered by its sender.
    Call { id: u64, session: Uuid, call: Value },
    /// The answer to call `id`: its result, or its error.
    Answer {
        id: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<Value>,
    },
    /// Subscribes to session `session`'s updates, which the receiving replica owns, for a UI on the sender (ADR 38,
    /// "/acp"); numbered with the sender's calls. Answered as a call is, with what the UI is sent besides the log; then
    /// its updates come as [`Frame::Event`]s until [`Frame::Ended`] or [`Frame::Unsubscribe`].
    Subscribe { id: u64, session: Uuid },
    /// One of subscription `id`'s updates.
    Event { id: u64, event: Value },
    /// Subscription `id` has ended at the owner: it lost the session, or the updates came faster than the link took
    /// them (`lagged`).
    Ended {
        id: u64,
        #[serde(default)]
        lagged: bool,
    },
    /// The subscriber is done with subscription `id`.
    Unsubscribe { id: u64 },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_newest_version_both_speak_is_agreed() {
        assert_eq!(agree(&[1, 2], &[1]), Some(1));
        assert_eq!(agree(&[1, 2], &[2, 1, 3]), Some(2));
        assert_eq!(agree(&[1], &[2]), None);
    }
}
