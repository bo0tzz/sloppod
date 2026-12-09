//! Following what's left of each inference credential's usage limits (#140): who needs to know at once hears of a
//! change through [`Quotas`]. Reading the reports stays in the runtime.

use sloppod_db::fanout::{Outbox, Signal};
use sloppod_protocol::api::Quota;
use tokio::sync::broadcast;
use uuid::Uuid;

/// A credential's quota changed, for whoever needs to know at once: the session waits on usage limits, and the
/// owner's UIs (`_sloppod/quota`).
#[derive(Debug, Clone)]
pub struct Change {
    pub owner: String,
    pub credential_id: Uuid,
    /// As it stands now; `None` once the credential is gone.
    pub quota: Option<Quota>,
}

pub struct Quotas {
    pub http: reqwest::Client,
    changed: broadcast::Sender<Change>,
    fanout: std::sync::Mutex<Outbox>,
}

impl Quotas {
    pub fn new() -> anyhow::Result<Self> {
        Ok(Self {
            http: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(10))
                .build()?,
            changed: broadcast::channel(64).0,
            fanout: Default::default(),
        })
    }

    /// Every credential's quota as it changes.
    pub fn subscribe(&self) -> broadcast::Receiver<Change> {
        self.changed.subscribe()
    }

    /// Tells the other replicas, through `outbox`, of the quotas that change here (ADR 38).
    pub fn set_fanout(&self, outbox: Outbox) {
        *self.fanout.lock().unwrap() = outbox;
    }

    /// Tells whoever follows quotas, here and on the other replicas, that a credential's quota is `quota` now, or
    /// gone.
    pub fn send(&self, owner: &str, credential_id: Uuid, quota: Option<Quota>) {
        self.fanout.lock().unwrap().send(Signal::Quota {
            owner: owner.to_owned(),
            credential: credential_id,
        });
        self.heard(owner, credential_id, quota);
    }

    /// Tells whoever follows quotas here that a credential's quota is `quota` now, or gone, as another replica said.
    pub fn heard(&self, owner: &str, credential_id: Uuid, quota: Option<Quota>) {
        let _ = self.changed.send(Change {
            owner: owner.to_owned(),
            credential_id,
            quota,
        });
    }
}
