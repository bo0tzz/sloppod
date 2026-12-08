//! Telling an owner's UIs their spend on endpoint models changed (#461); keeping it stays in the runtime.

use tokio::sync::broadcast;

/// A user's spend changed, for their UIs (`_sloppod/spend`).
pub struct Spending {
    pub changed: broadcast::Sender<String>,
}

impl Default for Spending {
    fn default() -> Self {
        Self {
            changed: broadcast::channel(64).0,
        }
    }
}

impl Spending {
    /// The owners whose spend changes, as it does.
    pub fn subscribe(&self) -> broadcast::Receiver<String> {
        self.changed.subscribe()
    }
}
