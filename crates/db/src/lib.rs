//! The runtime's database layer: its queries and migrations, the sessions' histories as tools and their semantic
//! search, the session store and tags.

pub mod dashboard;
#[cfg(test)]
mod dashboard_tests;
pub mod db;
#[cfg(test)]
mod db_tests;
pub mod history;
pub mod secrets;
pub mod semantic;
pub mod store;
pub mod tags;
#[cfg(any(test, feature = "test-util"))]
pub mod test_util;

pub use db::MIGRATOR;

use sloppod_base::{capabilities, paging};
