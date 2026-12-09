//! The connections a replica holds open (ADR 38), counted for its gauges.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// How many of a kind of connection are open now.
#[derive(Debug, Default, Clone)]
pub struct Counter(Arc<AtomicUsize>);

impl Counter {
    /// Counts one more open until what it returns is dropped.
    pub fn open(&self) -> Opened {
        self.0.fetch_add(1, Ordering::Relaxed);
        Opened(self.0.clone())
    }

    pub fn get(&self) -> usize {
        self.0.load(Ordering::Relaxed)
    }
}

/// One open connection, counted until it's dropped.
#[derive(Debug)]
pub struct Opened(Arc<AtomicUsize>);

impl Drop for Opened {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// The connections a replica holds open.
#[derive(Debug, Default)]
pub struct Connections {
    /// Supervisor links.
    pub links: Counter,
    /// UIs' `/acp` connections.
    pub acp: Counter,
    /// Sessions' `/mcp` streams of changes to their tools.
    pub mcp_streams: Counter,
    /// Streams from session pods to their ports and files (ADR 34).
    pub pod_streams: Counter,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_connection_counts_until_dropped() {
        let c = Counter::default();
        let a = c.open();
        let b = c.open();
        assert_eq!(c.get(), 2);
        drop(a);
        assert_eq!(c.get(), 1);
        drop(b);
        assert_eq!(c.get(), 0);
    }
}
