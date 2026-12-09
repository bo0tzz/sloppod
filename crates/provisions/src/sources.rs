//! The definition sources registered (ADR 7), and what the API shows of the servers they offer.

use sloppod_contracts::OfferedServer;
use sloppod_protocol::api;

#[cfg(any(test, feature = "test-util"))]
pub use sloppod_state::sources::Fake;
pub use sloppod_state::sources::Sources;

/// An offered server as the API shows it.
pub fn shown(server: OfferedServer) -> api::OfferedServer {
    let OfferedServer {
        reference,
        name,
        kind,
        object,
        url,
        available,
        headers,
    } = server;
    api::OfferedServer {
        reference,
        grant_as: crate::definitions::suggested_name(&name),
        name,
        kind,
        object,
        url,
        available,
        headers,
    }
}
