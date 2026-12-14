//! Streams the runtime asked session pods for (ADR 34), waiting for their supervisors to dial back.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::oneshot;
use uuid::Uuid;

/// How long a request waits for its stream. A dial-back that comes later finds nothing waiting, and is dropped.
pub const CLAIM_WITHIN: Duration = Duration::from_secs(10);

/// Each awaited stream's session, and where its socket goes.
type Awaited<S> = HashMap<Uuid, (Uuid, oneshot::Sender<Result<S, String>>)>;
type Waiting<S> = Arc<Mutex<Awaited<S>>>;

/// Each stream asked for on another replica's behalf, with its session and where a failure to open it goes.
type Relaying = Arc<Mutex<HashMap<Uuid, (Uuid, oneshot::Sender<String>)>>>;

/// The streams awaited from pods, by id, each with the session whose pod is to dial it back; and those the pods were
/// asked for on another replica's behalf, which dial back there (ADR 38), whose failures come here.
pub struct Dialbacks<S> {
    waiting: Waiting<S>,
    relaying: Relaying,
}

impl<S> Default for Dialbacks<S> {
    fn default() -> Self {
        Self {
            waiting: Arc::default(),
            relaying: Arc::default(),
        }
    }
}

/// Why no stream came.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DialbackError {
    /// The supervisor said why it couldn't open it.
    #[error("{0}")]
    Failed(String),
    #[error("the session's pod didn't open the stream in time")]
    TimedOut,
}

impl<S> Dialbacks<S> {
    /// Awaits a new stream from `session`'s pod; ask the pod for it with the id this names.
    pub fn expect(&self, session: Uuid) -> Expected<S> {
        let id = Uuid::new_v4();
        let (tx, rx) = oneshot::channel();
        self.lock().insert(id, (session, tx));
        Expected {
            id,
            rx,
            waiting: self.waiting.clone(),
        }
    }

    /// Whether a stream `id` from `session`'s pod is awaited.
    pub fn awaited(&self, id: Uuid, session: Uuid) -> bool {
        self.lock().get(&id).is_some_and(|(s, _)| *s == session)
    }

    /// Hands a dial-back to the request awaiting it, or gives it back when none does.
    pub fn claim(&self, id: Uuid, session: Uuid, socket: S) -> Result<(), S> {
        match self.take(id, session) {
            Some(tx) => tx
                .send(Ok(socket))
                .map_err(|back| back.expect("sent a stream")),
            None => Err(socket),
        }
    }

    /// Notes that `session`'s pod is asked for stream `id` on behalf of the replica that awaits it (ADR 38): it's
    /// dialled back there, and only a failure to open it comes here, for that replica to hear.
    pub fn relay(&self, session: Uuid, id: Uuid) -> Relayed {
        let (tx, rx) = oneshot::channel();
        self.relaying
            .lock()
            .expect("dialbacks lock")
            .insert(id, (session, tx));
        Relayed {
            id,
            rx,
            relaying: self.relaying.clone(),
        }
    }

    /// The pod couldn't open stream `id`.
    pub fn failed(&self, id: Uuid, session: Uuid, reason: String) {
        if let Some(tx) = self.take(id, session) {
            let _ = tx.send(Err(reason));
            return;
        }
        let mut relaying = self.relaying.lock().expect("dialbacks lock");
        if relaying.get(&id).is_some_and(|(s, _)| *s == session)
            && let Some((_, tx)) = relaying.remove(&id)
        {
            let _ = tx.send(reason);
        }
    }

    fn take(&self, id: Uuid, session: Uuid) -> Option<oneshot::Sender<Result<S, String>>> {
        let mut waiting = self.lock();
        match waiting.get(&id) {
            Some((s, _)) if *s == session => waiting.remove(&id).map(|(_, tx)| tx),
            _ => None,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Awaited<S>> {
        self.waiting.lock().expect("dialbacks lock")
    }
}

/// A stream asked for on another replica's behalf ([`Dialbacks::relay`]); its failure isn't awaited once this is
/// dropped.
pub struct Relayed {
    pub id: Uuid,
    rx: oneshot::Receiver<String>,
    relaying: Relaying,
}

impl Relayed {
    /// Why the pod couldn't open the stream, if it says so within [`CLAIM_WITHIN`]; `None` if it doesn't, as when it
    /// dialled the stream back.
    pub async fn failure(mut self) -> Option<String> {
        tokio::time::timeout(CLAIM_WITHIN, &mut self.rx)
            .await
            .ok()
            .and_then(Result::ok)
    }
}

impl Drop for Relayed {
    fn drop(&mut self) {
        self.relaying
            .lock()
            .expect("dialbacks lock")
            .remove(&self.id);
    }
}

/// A stream awaited from a pod; it's no longer awaited once this is dropped.
pub struct Expected<S> {
    pub id: Uuid,
    rx: oneshot::Receiver<Result<S, String>>,
    waiting: Waiting<S>,
}

impl<S> Expected<S> {
    /// The stream, once the pod dials it back, for at most [`CLAIM_WITHIN`].
    pub async fn arrive(mut self) -> Result<S, DialbackError> {
        match tokio::time::timeout(CLAIM_WITHIN, &mut self.rx).await {
            Ok(Ok(Ok(socket))) => Ok(socket),
            Ok(Ok(Err(reason))) => Err(DialbackError::Failed(reason)),
            Ok(Err(_)) | Err(_) => Err(DialbackError::TimedOut),
        }
    }
}

impl<S> Drop for Expected<S> {
    fn drop(&mut self) {
        self.waiting
            .lock()
            .expect("dialbacks lock")
            .remove(&self.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_dialback_reaches_the_request_awaiting_it_from_that_session_only() {
        let dialbacks = Dialbacks::<&str>::default();
        let (session, other) = (Uuid::new_v4(), Uuid::new_v4());
        let expected = dialbacks.expect(session);
        let id = expected.id;
        assert!(!dialbacks.awaited(id, other));
        assert_eq!(dialbacks.claim(id, other, "theirs"), Err("theirs"));
        assert_eq!(
            dialbacks.claim(Uuid::new_v4(), session, "unknown"),
            Err("unknown")
        );
        assert!(dialbacks.awaited(id, session));
        assert_eq!(dialbacks.claim(id, session, "ours"), Ok(()));
        assert_eq!(expected.arrive().await, Ok("ours"));
        // Claimed once: a second dial-back with the id is refused.
        assert!(!dialbacks.awaited(id, session));
        assert_eq!(dialbacks.claim(id, session, "again"), Err("again"));
    }

    #[tokio::test]
    async fn a_failure_reaches_the_request() {
        let dialbacks = Dialbacks::<()>::default();
        let session = Uuid::new_v4();
        let expected = dialbacks.expect(session);
        dialbacks.failed(expected.id, Uuid::new_v4(), "not theirs to fail".into());
        dialbacks.failed(expected.id, session, "nothing listens on port 3000".into());
        assert_eq!(
            expected.arrive().await,
            Err(DialbackError::Failed("nothing listens on port 3000".into()))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_stream_asked_for_elsewhere_is_never_claimed_here_but_its_failure_is_heard() {
        let dialbacks = Dialbacks::<&str>::default();
        let session = Uuid::new_v4();
        let relayed = dialbacks.relay(session, Uuid::new_v4());
        let id = relayed.id;
        // It's dialled back to the replica that asked, so one that comes here is no stream of this replica's.
        assert!(!dialbacks.awaited(id, session));
        assert_eq!(dialbacks.claim(id, session, "stray"), Err("stray"));
        dialbacks.failed(id, Uuid::new_v4(), "not theirs to fail".into());
        dialbacks.failed(id, session, "nothing listens on port 3000".into());
        assert_eq!(
            relayed.failure().await.as_deref(),
            Some("nothing listens on port 3000")
        );

        // One that's dialled back says nothing here.
        let relayed = dialbacks.relay(session, Uuid::new_v4());
        assert_eq!(relayed.failure().await, None);
    }

    #[tokio::test(start_paused = true)]
    async fn a_stream_not_claimed_in_time_is_dropped() {
        let dialbacks = Dialbacks::<&str>::default();
        let session = Uuid::new_v4();
        let expected = dialbacks.expect(session);
        let id = expected.id;
        assert_eq!(expected.arrive().await, Err(DialbackError::TimedOut));
        assert!(!dialbacks.awaited(id, session));
        assert_eq!(dialbacks.claim(id, session, "late"), Err("late"));

        // A request that gives up before then stops awaiting it too.
        let expected = dialbacks.expect(session);
        let id = expected.id;
        drop(expected);
        assert_eq!(dialbacks.claim(id, session, "late"), Err("late"));
    }
}
