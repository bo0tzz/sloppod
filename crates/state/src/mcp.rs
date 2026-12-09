//! What each session's agent was last told its tools are (#323); serving MCP stays in the runtime.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex as StdMutex};

use serde_json::Value;
use tokio::sync::broadcast;
use uuid::Uuid;

use crate::AppState;

/// What each session's agent was last told its tools are, and the streams it listens on for a change to them (#323).
/// An agent's MCP client fetches the tool list when it connects; a grant that changes the list mid-session would
/// otherwise reach it only at its next start.
#[derive(Default)]
pub struct ToolStreams(
    StdMutex<HashMap<Uuid, Listed>>,
    StdMutex<Option<ToolsChanged>>,
);

/// Works out a session's tools again and tells its agent if they changed: the runtime's `mcp::tools_changed`, which
/// needs all of MCP's tools, so what sits below the runtime calls it through [`ToolStreams::tools_changed`].
pub type ToolsChanged =
    Arc<dyn Fn(AppState, Uuid) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

struct Listed {
    /// A digest of the tool list the session was last given, if it's known. It isn't when the client hasn't listed
    /// them since the runtime started: a client that listed them before a restart keeps its list and only opens its
    /// stream again, so what it holds can't be told from what it should.
    tools: Option<u64>,
    changed: broadcast::Sender<()>,
}

impl Listed {
    fn new() -> Self {
        Self {
            tools: None,
            changed: broadcast::channel(4).0,
        }
    }
}

fn digest(tools: &[Value]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    Value::Array(tools.to_vec()).to_string().hash(&mut hasher);
    hasher.finish()
}

impl ToolStreams {
    pub fn set_tools_changed(&self, hook: ToolsChanged) {
        *self.1.lock().unwrap() = Some(hook);
    }

    /// Tells the session's agent its tools changed, if they did, through the hook the runtime set (#323).
    pub async fn tools_changed(&self, state: &AppState, session: Uuid) {
        let hook = self.1.lock().unwrap().clone();
        if let Some(hook) = hook {
            hook(state.clone(), session).await;
        }
    }

    pub fn listed(&self, session: Uuid, tools: &[Value]) {
        let mut sessions = self.0.lock().unwrap();
        sessions.entry(session).or_insert_with(Listed::new).tools = Some(digest(tools));
    }

    pub fn subscribe(&self, session: Uuid) -> broadcast::Receiver<()> {
        let mut sessions = self.0.lock().unwrap();
        sessions
            .entry(session)
            .or_insert_with(Listed::new)
            .changed
            .subscribe()
    }

    /// Whether the session's client may have a list other than `tools`: a change it missed while it had no stream
    /// open, which it hears of when it opens one. A list that isn't known may be stale (#323): being told once too
    /// often costs the client a `tools/list`, and once too few leaves it without its tools until its next start.
    pub fn stale(&self, session: Uuid, tools: &[Value]) -> bool {
        let sessions = self.0.lock().unwrap();
        sessions
            .get(&session)
            .and_then(|listed| listed.tools)
            .is_none_or(|given| given != digest(tools))
    }

    /// The sessions it keeps a list or a stream for.
    pub fn sessions(&self) -> Vec<Uuid> {
        self.0.lock().unwrap().keys().copied().collect()
    }

    /// Whether it keeps a list or a stream for the session.
    pub fn knows(&self, session: Uuid) -> bool {
        self.0.lock().unwrap().contains_key(&session)
    }

    /// Forgets a session that's gone.
    pub fn forget(&self, session: Uuid) {
        self.0.lock().unwrap().remove(&session);
    }

    /// Tells the session's agent its tools changed, if they differ from what it was last given or that isn't known.
    /// Says whether it did.
    pub fn changed(&self, session: Uuid, tools: &[Value]) -> bool {
        let mut sessions = self.0.lock().unwrap();
        let Some(listed) = sessions.get_mut(&session) else {
            return false;
        };
        let now = Some(digest(tools));
        if listed.tools == now {
            return false;
        }
        // An agent with no stream open doesn't hear of it, and still has the list it was given.
        let sent = listed.changed.send(()).is_ok();
        if sent {
            listed.tools = now;
        }
        sent
    }
}
