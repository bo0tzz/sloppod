//! The session hub: live session state between the agent, over the supervisor link, and the UIs, with JSON-RPC to the
//! agent, the pure half of usage limits and the registry of proposal kinds it needs.

pub mod agent;
pub mod background;
pub mod handle;
pub mod limits;
pub mod proposal_kinds;
pub mod session;
#[cfg(test)]
mod session_tests;

use sloppod_base::{pods, questions};
use sloppod_db::{db, store};
use sloppod_observe::traces;
