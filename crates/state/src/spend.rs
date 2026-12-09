//! Telling an owner's UIs their spend on endpoint models changed (#461); keeping it stays in the runtime.

use sloppod_db::fanout::{Outbox, Signal};
use tokio::sync::broadcast;

/// A user's spend changed, for their UIs (`_sloppod/spend`).
pub struct Spending {
    changed: broadcast::Sender<String>,
    fanout: std::sync::Mutex<Outbox>,
}

impl Default for Spending {
    fn default() -> Self {
        Self {
            changed: broadcast::channel(64).0,
            fanout: Default::default(),
        }
    }
}

impl Spending {
    /// The owners whose spend changes, as it does.
    pub fn subscribe(&self) -> broadcast::Receiver<String> {
        self.changed.subscribe()
    }

    /// Tells the other replicas, through `outbox`, of the spend that changes here (ADR 38).
    pub fn set_fanout(&self, outbox: Outbox) {
        *self.fanout.lock().unwrap() = outbox;
    }

    /// Tells `owner`'s UIs, here and on the other replicas, that their spend changed.
    pub fn send(&self, owner: String) {
        self.fanout.lock().unwrap().send(Signal::Spend {
            owner: owner.clone(),
        });
        self.heard(owner);
    }

    /// Tells `owner`'s UIs here that their spend changed, as another replica said.
    pub fn heard(&self, owner: String) {
        let _ = self.changed.send(owner);
    }
}
