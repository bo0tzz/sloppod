//! Where webhook deliveries (#204), GitHub's and Forgejos' (ADR 40), are passed on to what watches the forges, as
//! hints of what to look at again. Taking them stays in the runtime.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use sloppod_contracts::forge::is_hosted;
use sloppod_db::fanout::{Outbox, Signal};
use tokio::sync::broadcast;

/// How often what a repository's deliveries cover is polled once they arrive.
pub const BACKSTOP: Duration = Duration::from_secs(300);
/// How long a repository counts as sending deliveries after its last one.
const HEARD_FOR: Duration = Duration::from_secs(6 * 3600);
/// How long a burst of deliveries is gathered before looking: a push, its checks and its review come close together.
const GATHER: Duration = Duration::from_secs(2);

/// What a delivery is about.
#[derive(Debug, Clone, PartialEq)]
pub enum About {
    /// A pull request, by number: it changed, or its checks or reviews did.
    Pull(u64),
    /// An issue, by number: it was opened, closed, reopened, transferred or unlabelled.
    Issue(u64),
    /// A push to a branch, which a pull request whose head it is hears of as its own event.
    Branch(String),
    /// Something on the repository whose pull requests aren't named, e.g. a commit status.
    Repo,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Event {
    /// Its whole name: `owner/name` on GitHub, `host/owner/name` on a Forgejo.
    pub repo: String,
    pub about: About,
}

impl Event {
    pub fn on(&self, repo: &str) -> bool {
        self.repo.eq_ignore_ascii_case(repo)
    }

    /// How it's told to the other replicas.
    pub fn signal(&self) -> Signal {
        let repo = self.repo.clone();
        match &self.about {
            About::Pull(number) => Signal::Pull {
                repo,
                number: *number,
            },
            About::Issue(number) => Signal::Issue {
                repo,
                number: *number,
            },
            About::Branch(branch) => Signal::Branch {
                repo,
                branch: branch.clone(),
            },
            About::Repo => Signal::Repo { repo },
        }
    }

    /// The delivery another replica told of, if `signal` is one.
    pub fn from_signal(signal: Signal) -> Option<Self> {
        let (repo, about) = match signal {
            Signal::Pull { repo, number } => (repo, About::Pull(number)),
            Signal::Issue { repo, number } => (repo, About::Issue(number)),
            Signal::Branch { repo, branch } => (repo, About::Branch(branch)),
            Signal::Repo { repo } => (repo, About::Repo),
            _ => return None,
        };
        Some(Self { repo, about })
    }

    /// Whether it may change any of these pull requests on `repo`, or of these issues: they share its numbers.
    pub fn touches(&self, repo: &str, pulls: &[u64]) -> bool {
        self.on(repo)
            && match &self.about {
                About::Pull(number) | About::Issue(number) => pulls.contains(number),
                About::Branch(_) => false,
                About::Repo => true,
            }
    }
}

/// What a gathered burst of deliveries asks to look at again.
#[derive(Debug)]
pub enum Hints {
    Events(Vec<Event>),
    /// Some were missed, so anything could have changed.
    Everything,
}

impl Hints {
    /// Whether any of them may change pull request `pull` on `repo`; `None` asks about the repository as a whole.
    pub fn touch(&self, repo: &str, pull: Option<u64>) -> bool {
        match self {
            Hints::Everything => true,
            Hints::Events(events) => events.iter().any(|event| match pull {
                Some(pull) => event.touches(repo, &[pull]),
                None => event.on(repo),
            }),
        }
    }
}

/// Where deliveries are passed on to what watches GitHub.
pub struct Events {
    /// `None` says some may have gone unheard: anything could have changed.
    sender: broadcast::Sender<Option<Event>>,
    fanout: Mutex<Outbox>,
    /// When each repository's last delivery arrived, by its lowercased name.
    delivered: Mutex<HashMap<String, Instant>>,
}

impl Default for Events {
    fn default() -> Self {
        Self {
            sender: broadcast::channel(1024).0,
            fanout: Mutex::default(),
            delivered: Mutex::default(),
        }
    }
}

impl Events {
    /// Tells the other replicas, through `outbox`, of the deliveries taken here (ADR 38).
    pub fn set_fanout(&self, outbox: Outbox) {
        *self.fanout.lock().unwrap() = outbox;
    }

    /// Passes a delivery taken here on, here and to the other replicas.
    pub fn send(&self, event: Event) {
        self.fanout.lock().unwrap().send(event.signal());
        self.heard(event);
    }

    /// Passes a delivery on here, as another replica took it. Only GitHub's deliveries slow polling down: a Forgejo's,
    /// signed with a secret one user set, can't stand for every watcher of its repository hearing of what changes, so
    /// it only has them look again sooner, each through its own token.
    pub fn heard(&self, event: Event) {
        if !is_hosted(&event.repo) {
            self.delivered
                .lock()
                .unwrap()
                .insert(event.repo.to_ascii_lowercase(), Instant::now());
        }
        let _ = self.sender.send(Some(event));
    }

    /// Says deliveries may have gone unheard, as when another replica's went untold: those listening look at everything
    /// again.
    pub fn missed(&self) {
        let _ = self.sender.send(None);
    }

    pub fn listen(&self) -> Listener {
        Listener(self.sender.subscribe())
    }

    /// How often to poll what's on `repo`: `fast` until deliveries from it arrive, then only as a backstop.
    pub fn every(&self, repo: &str, fast: Duration) -> Duration {
        let heard = self
            .delivered
            .lock()
            .unwrap()
            .get(&repo.to_ascii_lowercase())
            .is_some_and(|at| at.elapsed() < HEARD_FOR);
        if heard { BACKSTOP.max(fast) } else { fast }
    }

    /// Whether to look again now at what's on `repo` (pull request `pull`, or anything there), last looked at
    /// `last`: at a delivery that may have changed it (`hints`), or, on a tick of `fast` (`None`), when a poll of it
    /// is due.
    pub fn due(
        &self,
        hints: Option<&Hints>,
        repo: &str,
        pull: Option<u64>,
        last: Option<Instant>,
        fast: Duration,
    ) -> bool {
        match hints {
            Some(hints) => hints.touch(repo, pull),
            // Half a tick early is near enough: the next one is a whole tick later.
            None => last.is_none_or(|at| at.elapsed() + fast / 2 >= self.every(repo, fast)),
        }
    }
}

pub struct Listener(broadcast::Receiver<Option<Event>>);

impl Listener {
    /// The next burst of deliveries, gathered for a moment after the first.
    pub async fn next(&mut self) -> Hints {
        let first = self.first().await;
        self.gather(first).await
    }

    /// Waits for the first delivery of a burst. Unlike [`Self::next`], it loses nothing when it's raced and loses.
    pub async fn first(&mut self) -> Result<Event, broadcast::error::RecvError> {
        match self.0.recv().await {
            Ok(Some(event)) => Ok(event),
            Ok(None) => Err(broadcast::error::RecvError::Lagged(0)),
            Err(e) => Err(e),
        }
    }

    /// The burst `first` began, gathered for a moment.
    pub async fn gather(&mut self, first: Result<Event, broadcast::error::RecvError>) -> Hints {
        use broadcast::error::{RecvError, TryRecvError};
        if let Err(RecvError::Closed) = first {
            // The sender lives as long as the runtime.
            std::future::pending::<()>().await;
        }
        tokio::time::sleep(GATHER).await;
        let mut missed = matches!(first, Err(RecvError::Lagged(_)));
        let mut events: Vec<Event> = first.into_iter().collect();
        loop {
            match self.0.try_recv() {
                Ok(Some(event)) if !events.contains(&event) => events.push(event),
                Ok(Some(_)) => {}
                Ok(None) | Err(TryRecvError::Lagged(_)) => missed = true,
                Err(TryRecvError::Empty | TryRecvError::Closed) => break,
            }
        }
        if missed {
            Hints::Everything
        } else {
            Hints::Events(events)
        }
    }

    /// Waits until a delivery may change one of `pulls` on `repo`, or until it's time to poll anyway.
    pub async fn until(&mut self, events: &Events, repo: &str, pulls: &[u64], fast: Duration) {
        let poll = tokio::time::sleep(events.every(repo, fast));
        tokio::pin!(poll);
        loop {
            tokio::select! {
                () = &mut poll => return,
                hints = self.next() => match hints {
                    Hints::Everything => return,
                    Hints::Events(events) if events.iter().any(|e| e.touches(repo, pulls)) => return,
                    Hints::Events(_) => {}
                },
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use sloppod_db::fanout::{Heard, Listener, Outbox, send_out};
    use sqlx::PgPool;
    use uuid::Uuid;

    use super::*;

    /// A replica's webhook deliveries as another hears them (ADR 38): what one takes, what watches GitHub on the other
    /// hears of, and all of it once the other's listener reconnects.
    #[sqlx::test(migrator = "sloppod_db::MIGRATOR")]
    async fn another_replica_hears_a_delivery_and_everything_once_it_reconnects(db: PgPool) {
        let (a, b) = (Uuid::now_v7(), Uuid::now_v7());
        let other = PgPool::connect_with(db.connect_options().as_ref().clone())
            .await
            .unwrap();
        let taking = Events::default();
        let (outbox, outgoing) = Outbox::new();
        taking.set_fanout(outbox);
        let sending = tokio::spawn(send_out(db.clone(), a, outgoing));

        let hearing = std::sync::Arc::new(Events::default());
        let mut watching = hearing.listen();
        let mut listener = Listener::connect(&other, b).await.unwrap();
        let passing = tokio::spawn({
            let hearing = hearing.clone();
            async move {
                loop {
                    match listener.next().await {
                        Heard::Signal(signal) => {
                            if let Some(event) = Event::from_signal(signal) {
                                hearing.heard(event);
                            }
                        }
                        Heard::Missed => hearing.missed(),
                    }
                }
            }
        });
        let next = async |watching: &mut super::Listener| {
            tokio::time::timeout(Duration::from_secs(10), watching.next())
                .await
                .expect("heard in time")
        };

        let delivery = Event {
            repo: "o/r".into(),
            about: About::Pull(7),
        };
        taking.send(delivery.clone());
        match next(&mut watching).await {
            Hints::Events(events) => assert_eq!(events, [delivery]),
            Hints::Everything => panic!("one delivery, not everything"),
        }
        assert_eq!(
            hearing.every("O/R", Duration::from_secs(60)),
            BACKSTOP,
            "heard from the repository"
        );

        let terminated: Vec<bool> = sqlx::query_scalar(
            "select pg_terminate_backend(pid) from pg_stat_activity
             where datname = current_database() and query like 'LISTEN%'",
        )
        .fetch_all(&db)
        .await
        .unwrap();
        assert_eq!(terminated, [true]);
        assert!(matches!(next(&mut watching).await, Hints::Everything));
        sending.abort();
        passing.abort();
    }

    #[test]
    fn a_delivery_is_told_as_a_signal_and_back() {
        for about in [
            About::Pull(1),
            About::Issue(2),
            About::Branch("sloppod/x".into()),
            About::Repo,
        ] {
            let event = Event {
                repo: "o/r".into(),
                about,
            };
            assert_eq!(Event::from_signal(event.signal()), Some(event));
        }
        assert_eq!(Event::from_signal(Signal::Everything), None);
    }
}
