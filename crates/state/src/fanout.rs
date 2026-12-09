//! What this replica tells the others of and hears from them (ADR 38, "Pushes"): the outbox its own changes go out
//! through besides their in-process channels, and word that something from the others went unheard. Listening and
//! passing what's heard on stays in the runtime (`fanout`).

use sloppod_db::fanout::{Outbox, Signal};
use tokio::sync::broadcast;

pub struct Fanout {
    outbox: Outbox,
    missed: broadcast::Sender<()>,
}

impl Fanout {
    pub fn new(outbox: Outbox) -> Self {
        Self {
            outbox,
            missed: broadcast::channel(1).0,
        }
    }

    /// Tells the other replicas of a change that's sent on no channel of its own.
    pub fn send(&self, signal: Signal) {
        self.outbox.send(signal);
    }

    /// Word that something another replica said went unheard, for those that then read everything again: a UI
    /// connection, which is told to reconnect.
    pub fn missed(&self) -> broadcast::Receiver<()> {
        self.missed.subscribe()
    }

    pub fn tell_missed(&self) {
        let _ = self.missed.send(());
    }
}
