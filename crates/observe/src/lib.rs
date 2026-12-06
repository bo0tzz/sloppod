//! What the runtime observes and reports: its settings, the events and traces it emits, the versions of the texts it
//! gives agents, and the core of sessions' telemetry.

pub mod config;
pub mod events;
pub mod telemetry;
pub mod texts;
pub mod traces;

use sloppod_db::{db, semantic};
