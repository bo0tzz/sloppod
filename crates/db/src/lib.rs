//! The runtime's database layer: its queries and migrations, the sessions' histories as tools and their semantic
//! search, the session store, tags, the agents' raw transcript files (`transcripts`), sessions' waits, carrying
//! proposals out once across replicas (`executions`), the leases of jobs that run once across them (`jobs`) and the
//! sessions each replica owns (`owners`).

pub mod autopilot;
pub mod claims;
pub mod dashboard;
#[cfg(test)]
mod dashboard_tests;
pub mod db;
#[cfg(test)]
mod db_tests;
pub mod executions;
pub mod fanout;
pub mod history;
pub mod jobs;
pub mod kube;
pub mod memory_moves;
pub mod notices;
pub mod open_handlers;
pub mod outbox;
pub mod owners;
pub mod presets;
pub mod previews;
pub mod publications;
pub mod pushes;
pub mod replicas;
pub mod secrets;
pub mod semantic;
pub mod shown;
pub mod store;
pub mod tags;
#[cfg(any(test, feature = "test-util"))]
pub mod test_util;
pub mod transcripts;
pub mod uploads;
pub mod waits;

pub use db::MIGRATOR;

use sloppod_base::{capabilities, paging};
