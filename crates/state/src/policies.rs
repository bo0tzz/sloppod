//! The request policies registered (ADR 2); the policies themselves stay in the runtime.

use std::sync::Arc;

use sloppod_base::capabilities::{Part, holds};
use sloppod_contracts::{RequestPolicy, SessionContext};

/// The request policies the authorizer applies, each to the hosts it names, and the part each is the behaviour of
/// (ADR 2), if it's one's.
#[derive(Default, Clone)]
pub struct Policies {
    policies: Vec<(Option<Part>, Arc<dyn RequestPolicy>)>,
}

impl Policies {
    /// Registers `policy` as what a part of kind `serves` does: only a session holding one has its hosts sent to it.
    pub fn register(&mut self, serves: Part, policy: Arc<dyn RequestPolicy>) {
        self.policies.push((Some(serves), policy));
    }

    /// Registers a policy that's no part's behaviour: a session has the hosts sent to it that the policy finds in its
    /// grants ([`RequestPolicy::session_hosts`], ADR 40).
    pub fn register_by_grants(&mut self, policy: Arc<dyn RequestPolicy>) {
        self.policies.push((None, policy));
    }

    /// The policy that decides for `host`, and whether it does so in this session: a policy whose host it is in every
    /// session, or else one that finds it in this session's grants. One that doesn't still keeps the host from being
    /// reached any other way.
    pub fn deciding(
        &self,
        session: &SessionContext,
        host: &str,
    ) -> Option<(&Arc<dyn RequestPolicy>, bool)> {
        let everywhere = || {
            self.policies
                .iter()
                .filter(|(_, policy)| names(&policy.hosts(), host))
        };
        let decides = |(serves, policy): &&(Option<Part>, Arc<dyn RequestPolicy>)| {
            serves.as_ref().is_none_or(|part| holds(session, part))
                && names(&policy.session_hosts(session), host)
        };
        if let Some(fixed) = everywhere().next() {
            return Some(match everywhere().find(decides) {
                Some((_, policy)) => (policy, true),
                None => (&fixed.1, false),
            });
        }
        self.policies
            .iter()
            .find(decides)
            .map(|(_, policy)| (policy, true))
    }

    /// Every policy's hosts, which the listeners' certificate covers.
    pub fn hosts(&self) -> Vec<String> {
        sorted(self.policies.iter().flat_map(|(_, p)| p.hosts()))
    }

    /// The hosts a session's egress sends through its listener: those of the policies behind parts it holds, and those
    /// its own grants name, but for one that's another policy's in every session. It can't look up or reach the others
    /// at all.
    pub fn hosts_for(&self, session: &SessionContext) -> Vec<String> {
        sorted(
            self.policies
                .iter()
                .flat_map(|(_, policy)| policy.session_hosts(session))
                .filter(|host| matches!(self.deciding(session, host), Some((_, true)))),
        )
    }
}

fn names(hosts: &[String], host: &str) -> bool {
    hosts.iter().any(|h| h.eq_ignore_ascii_case(host))
}

fn sorted(hosts: impl Iterator<Item = String>) -> Vec<String> {
    let mut hosts: Vec<String> = hosts.collect();
    hosts.sort();
    hosts.dedup();
    hosts
}
