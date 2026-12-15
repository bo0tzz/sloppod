//! Changes one replica tells the others of (ADR 38, "Pushes"), over Postgres `LISTEN/NOTIFY`: what its UIs and the
//! agents' tool streams follow that may have changed on another replica. Each replica sends its own through an
//! [`Outbox`] and listens on one connection ([`Listener`]), feeding what it hears into the same in-process channels its
//! own changes go to. Payloads are ids only; what hears one reads the rest again. A notification missed, while the
//! listener reconnects or because an outbox overflowed, is heard as [`Heard::Missed`]: anything may have changed.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use sqlx::postgres::PgListener;
use tokio::sync::{Notify, mpsc};
use uuid::Uuid;

/// The channel the replicas notify each other on.
pub const CHANNEL: &str = "sloppod_fanout";

/// How many signals an outbox holds before it drops them, and tells the others it did.
const OUTBOX: usize = 1024;
/// How many signals go out in one statement.
const BATCH: usize = 256;
/// How long the listener waits before connecting again after it failed to.
const RECONNECT: Duration = Duration::from_secs(1);

/// What changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Signal {
    /// A session's row, or what it waits on: its owner's UIs read it again (the dashboard).
    Session { id: Uuid },
    /// A credential's quota, or its going.
    Quota { owner: String, credential: Uuid },
    /// A user's spend on endpoint models.
    Spend { owner: String },
    /// A session's tools, as a grant changed: its agent's `/mcp` stream is told if its list differs.
    Tools { session: Uuid },
    /// A webhook delivery about a pull request.
    Pull { repo: String, number: u64 },
    /// A webhook delivery about an issue.
    Issue { repo: String, number: u64 },
    /// A webhook delivery about a push to a branch.
    Branch { repo: String, branch: String },
    /// A webhook delivery about a repository as a whole.
    Repo { repo: String },
    /// A proposal changed: the replicas tell their UIs following its session, from its row.
    Proposal { id: Uuid },
    /// A highlight was made, marked seen, snoozed or taken back: the replicas tell their UIs following its session.
    Highlight { session: Uuid, id: Uuid },
    /// A secret request was made, sealed, declined, withdrawn or delivered (ADR 36), as for [`Signal::Highlight`].
    SecretRequest { session: Uuid, id: Uuid },
    /// A replica claimed a session's lease: UIs that follow the session elsewhere subscribe at its new owner.
    Claimed { session: Uuid },
    /// Signals were lost before they went out: anything may have changed.
    Everything,
}

#[derive(Serialize, Deserialize)]
struct Envelope {
    /// The replica it comes from, which doesn't hear its own.
    from: Uuid,
    #[serde(flatten)]
    signal: Signal,
}

/// Where a replica sends what changed, for the others. Sending never waits: a full outbox drops the signal and has
/// [`Signal::Everything`] sent instead. One made by [`Default`] goes nowhere, as for a runtime in tests.
#[derive(Clone, Default)]
pub struct Outbox(Option<Arc<Sending>>);

struct Sending {
    signals: mpsc::Sender<Signal>,
    overflowed: AtomicBool,
    /// Wakes the sender for an overflow, which may come after it has emptied the queue.
    woken: Notify,
}

/// What an [`Outbox`] gathers, for [`send_out`].
pub struct Outgoing {
    signals: mpsc::Receiver<Signal>,
    sending: Arc<Sending>,
}

impl Outbox {
    pub fn new() -> (Self, Outgoing) {
        let (signals, receiver) = mpsc::channel(OUTBOX);
        let sending = Arc::new(Sending {
            signals,
            overflowed: AtomicBool::new(false),
            woken: Notify::new(),
        });
        let outgoing = Outgoing {
            signals: receiver,
            sending: sending.clone(),
        };
        (Self(Some(sending)), outgoing)
    }

    pub fn send(&self, signal: Signal) {
        if let Some(sending) = &self.0
            && let Err(mpsc::error::TrySendError::Full(_)) = sending.signals.try_send(signal)
        {
            sending.overflowed();
        }
    }
}

impl Sending {
    fn overflowed(&self) {
        self.overflowed.store(true, Ordering::SeqCst);
        self.woken.notify_one();
    }
}

/// Sends what `outgoing` gathers to the other replicas as `from`, in batches, for as long as the runtime runs. A batch
/// that fails to go out is replaced by [`Signal::Everything`], once the database takes it.
pub async fn send_out(db: PgPool, from: Uuid, mut outgoing: Outgoing) {
    let mut lost = false;
    let mut batch = Vec::with_capacity(BATCH);
    loop {
        if !lost {
            tokio::select! {
                received = outgoing.signals.recv_many(&mut batch, BATCH) => if received == 0 {
                    return;
                },
                () = outgoing.sending.woken.notified() => {}
            }
        }
        if lost || outgoing.sending.overflowed.swap(false, Ordering::SeqCst) {
            batch.clear();
            batch.push(Signal::Everything);
        }
        // Woken for an overflow already told of.
        if batch.is_empty() {
            continue;
        }
        match notify(&db, from, &batch).await {
            Ok(()) => lost = false,
            Err(e) => {
                tracing::warn!(error = %e, "telling the other replicas what changed");
                lost = true;
                tokio::time::sleep(RECONNECT).await;
            }
        }
        batch.clear();
    }
}

/// Tells the other replicas of `signals`, as `from`.
pub async fn notify(db: &PgPool, from: Uuid, signals: &[Signal]) -> sqlx::Result<()> {
    let payloads: Vec<String> = signals
        .iter()
        .map(|signal| {
            serde_json::to_string(&Envelope {
                from,
                signal: signal.clone(),
            })
            .expect("a signal serializes")
        })
        .collect();
    sqlx::query("select pg_notify($1, payload) from unnest($2::text[]) as payload")
        .bind(CHANNEL)
        .bind(payloads)
        .execute(db)
        .await?;
    Ok(())
}

/// What a [`Listener`] hears.
#[derive(Debug, PartialEq, Eq)]
pub enum Heard {
    Signal(Signal),
    /// Something may have gone unheard: anything may have changed.
    Missed,
}

/// A replica's one connection listening for what the others tell it.
pub struct Listener {
    listener: PgListener,
    db: PgPool,
    me: Uuid,
}

impl Listener {
    /// Starts listening as replica `me`, which doesn't hear its own signals.
    pub async fn connect(db: &PgPool, me: Uuid) -> sqlx::Result<Self> {
        let mut listener = PgListener::connect_with(db).await?;
        listener.listen(CHANNEL).await?;
        Ok(Self {
            listener,
            db: db.clone(),
            me,
        })
    }

    /// The next thing another replica tells this one. Once the connection is lost, [`Heard::Missed`] comes as soon as
    /// it's listening again, so what changed meanwhile is read again with nothing more going unheard.
    pub async fn next(&mut self) -> Heard {
        loop {
            match self.listener.try_recv().await {
                Ok(Some(notification)) => {
                    match serde_json::from_str::<Envelope>(notification.payload()) {
                        Ok(envelope) if envelope.from == self.me => {}
                        Ok(Envelope {
                            signal: Signal::Everything,
                            ..
                        }) => return Heard::Missed,
                        Ok(envelope) => return Heard::Signal(envelope.signal),
                        Err(e) => {
                            tracing::warn!(error = %e, payload = notification.payload(), "an unknown signal from another replica");
                        }
                    }
                }
                // Lost, and listening again already.
                Ok(None) => return Heard::Missed,
                Err(e) => {
                    tracing::warn!(error = %e, "listening to the other replicas");
                    self.relisten().await;
                    return Heard::Missed;
                }
            }
        }
    }

    /// Listens again on a new connection: the one that failed may still be held, dead, by the old listener.
    async fn relisten(&mut self) {
        loop {
            tokio::time::sleep(RECONNECT).await;
            match Self::connect(&self.db, self.me).await {
                Ok(fresh) => {
                    *self = fresh;
                    return;
                }
                Err(e) => tracing::warn!(error = %e, "listening to the other replicas again"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn hears(listener: &mut Listener) -> Heard {
        tokio::time::timeout(Duration::from_secs(10), listener.next())
            .await
            .expect("heard in time")
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_replica_hears_what_another_sends_and_not_its_own(db: PgPool) {
        let (a, b) = (Uuid::now_v7(), Uuid::now_v7());
        // Each replica has its own pool.
        let other = PgPool::connect_with(db.connect_options().as_ref().clone())
            .await
            .unwrap();
        let mut hearing = Listener::connect(&db, b).await.unwrap();
        let (outbox, outgoing) = Outbox::new();
        let sending = tokio::spawn(send_out(other.clone(), a, outgoing));

        let session = Uuid::now_v7();
        notify(
            &db,
            b,
            &[Signal::Spend {
                owner: "own".into(),
            }],
        )
        .await
        .unwrap();
        outbox.send(Signal::Session { id: session });
        outbox.send(Signal::Branch {
            repo: "o/r".into(),
            branch: "sloppod/x".into(),
        });
        assert_eq!(
            hears(&mut hearing).await,
            Heard::Signal(Signal::Session { id: session })
        );
        assert_eq!(
            hears(&mut hearing).await,
            Heard::Signal(Signal::Branch {
                repo: "o/r".into(),
                branch: "sloppod/x".into()
            })
        );

        notify(&other, a, &[Signal::Everything]).await.unwrap();
        assert_eq!(hears(&mut hearing).await, Heard::Missed);
        sending.abort();
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_listener_that_reconnects_hears_that_it_missed_something(db: PgPool) {
        let me = Uuid::now_v7();
        let mut hearing = Listener::connect(&db, me).await.unwrap();
        let terminated: Vec<bool> = sqlx::query_scalar(
            "select pg_terminate_backend(pid) from pg_stat_activity
             where datname = current_database() and query like 'LISTEN%' and pid <> pg_backend_pid()",
        )
        .fetch_all(&db)
        .await
        .unwrap();
        assert_eq!(terminated, [true]);
        assert_eq!(hears(&mut hearing).await, Heard::Missed);

        // Listening again: what's sent after is heard.
        let session = Uuid::now_v7();
        notify(&db, Uuid::now_v7(), &[Signal::Tools { session }])
            .await
            .unwrap();
        assert_eq!(
            hears(&mut hearing).await,
            Heard::Signal(Signal::Tools { session })
        );
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn an_overflow_after_the_queue_emptied_is_told_without_another_signal(db: PgPool) {
        let mut hearing = Listener::connect(&db, Uuid::now_v7()).await.unwrap();
        let (outbox, outgoing) = Outbox::new();
        let sending = tokio::spawn(send_out(db.clone(), Uuid::now_v7(), outgoing));
        outbox.send(Signal::Spend { owner: "o".into() });
        assert_eq!(
            hears(&mut hearing).await,
            Heard::Signal(Signal::Spend { owner: "o".into() })
        );
        // As a producer that found the queue full sets it only after the sender emptied the queue.
        outbox.0.as_ref().unwrap().overflowed();
        assert_eq!(hears(&mut hearing).await, Heard::Missed);
        sending.abort();
    }

    #[tokio::test]
    async fn an_outbox_that_overflows_sends_everything_instead() {
        let (outbox, mut outgoing) = Outbox::new();
        for _ in 0..=OUTBOX {
            outbox.send(Signal::Spend { owner: "o".into() });
        }
        assert!(outgoing.sending.overflowed.load(Ordering::SeqCst));
        let mut batch = Vec::new();
        outgoing.signals.recv_many(&mut batch, BATCH).await;
        assert_eq!(batch.len(), BATCH);
        // A default one goes nowhere.
        Outbox::default().send(Signal::Everything);
    }
}
