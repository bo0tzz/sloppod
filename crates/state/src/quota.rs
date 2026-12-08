//! Following what's left of each inference credential's usage limits (#140): who needs to know at once hears of a
//! change through [`Quotas`]. Reading the reports stays in the runtime.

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
}

impl Quotas {
    pub fn new() -> anyhow::Result<Self> {
        Ok(Self {
            http: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(10))
                .build()?,
            changed: broadcast::channel(64).0,
        })
    }

    /// Every credential's quota as it changes.
    pub fn subscribe(&self) -> broadcast::Receiver<Change> {
        self.changed.subscribe()
    }

    /// Tells whoever follows quotas that a credential's quota is `quota` now, or gone.
    pub fn send(&self, owner: &str, credential_id: Uuid, quota: Option<Quota>) {
        let _ = self.changed.send(Change {
            owner: owner.to_owned(),
            credential_id,
            quota,
        });
    }
}
