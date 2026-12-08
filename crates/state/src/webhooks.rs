//! Where GitHub's webhook deliveries (#204) are passed on to what watches GitHub, as hints of what to look at again.
//! Taking them stays in the runtime.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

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
    /// An issue, by number: it was closed or reopened.
    Issue(u64),
    /// A push to a branch, which a pull request whose head it is hears of as its own event.
    Branch(String),
    /// Something on the repository whose pull requests aren't named, e.g. a commit status.
    Repo,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Event {
    /// `owner/name`, as GitHub names it.
    pub repo: String,
    pub about: About,
}

impl Event {
    pub fn on(&self, repo: &str) -> bool {
        self.repo.eq_ignore_ascii_case(repo)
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
    sender: broadcast::Sender<Event>,
    /// When each repository's last delivery arrived, by its lowercased name.
    heard: Mutex<HashMap<String, Instant>>,
}

impl Default for Events {
    fn default() -> Self {
        Self {
            sender: broadcast::channel(1024).0,
            heard: Mutex::default(),
        }
    }
}

impl Events {
    pub fn send(&self, event: Event) {
        self.heard
            .lock()
            .unwrap()
            .insert(event.repo.to_ascii_lowercase(), Instant::now());
        let _ = self.sender.send(event);
    }

    pub fn listen(&self) -> Listener {
        Listener(self.sender.subscribe())
    }

    /// How often to poll what's on `repo`: `fast` until deliveries from it arrive, then only as a backstop.
    pub fn every(&self, repo: &str, fast: Duration) -> Duration {
        let heard = self
            .heard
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

pub struct Listener(broadcast::Receiver<Event>);

impl Listener {
    /// The next burst of deliveries, gathered for a moment after the first.
    pub async fn next(&mut self) -> Hints {
        let first = self.first().await;
        self.gather(first).await
    }

    /// Waits for the first delivery of a burst. Unlike [`Self::next`], it loses nothing when it's raced and loses.
    pub async fn first(&mut self) -> Result<Event, broadcast::error::RecvError> {
        self.0.recv().await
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
                Ok(event) if !events.contains(&event) => events.push(event),
                Ok(_) => {}
                Err(TryRecvError::Lagged(_)) => missed = true,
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
