//! The kinds an agent can propose (ADR 3), by kind and by tool. The kinds themselves are the runtime's.

use std::collections::HashMap;
use std::sync::Arc;

use sloppod_contracts::{ProposalKind, ToolSpec};
use sloppod_protocol::api::Proposal;

/// A sub-session's report to its parent that its task is done (ADR 27); the kind is the runtime's `proposals::report`.
pub const REPORT: &str = "sloppod.session.report";

#[derive(Default, Clone)]
pub struct ProposalKinds {
    by_kind: HashMap<String, Arc<dyn ProposalKind>>,
}

impl ProposalKinds {
    pub fn register(&mut self, kind: Arc<dyn ProposalKind>) {
        self.by_kind.insert(kind.kind(), kind);
    }

    pub fn get(&self, kind: &str) -> Option<&Arc<dyn ProposalKind>> {
        self.by_kind.get(kind)
    }

    pub fn by_tool(&self, tool: &str) -> Option<&Arc<dyn ProposalKind>> {
        self.by_kind.values().find(|k| k.tool().name == tool)
    }

    /// `proposal` with its kind's summary, as UIs get it.
    pub fn summarized(&self, mut proposal: Proposal) -> Proposal {
        proposal.summary = self
            .get(&proposal.kind)
            .map(|k| k.summary(&proposal.payload));
        proposal
    }

    pub fn tools(&self) -> Vec<ToolSpec> {
        let mut tools: Vec<ToolSpec> = self.by_kind.values().map(|k| k.tool()).collect();
        tools.sort_by(|a, b| a.name.cmp(&b.name));
        tools
    }
}
