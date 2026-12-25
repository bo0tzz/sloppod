//! Sessions' lifecycle: starting, parking, waking and archiving them (`lifecycle`, with what a new session starts with
//! in `starting` and its sub-sessions in `subsessions`), the supervisor link to their pods (`link`, with the sealed
//! files it delivers in `sealed`), the model endpoints they reach through the runtime (`endpoint`, `litellm`), their
//! storage, their pods' memory and the cluster's room for them (`storage`, `resize`, `room`), the links sent to them (`sent_links`), the runtime's
//! own model calls about them (`inference`), their telemetry (`telemetry`) and their agents' raw transcript files, across
//! the database and the blob store (`transcripts`).

pub mod endpoint;
pub mod inference;
pub mod kube;
pub mod lifecycle;
pub mod link;
pub mod litellm;
pub mod moves;
pub mod presets;
pub mod resize;
pub mod reviewer;
pub mod room;
pub mod sealed;
pub mod sent_links;
pub mod starting;
pub mod storage;
pub mod subsessions;
pub mod telemetry;
pub mod tool_store;
pub mod transcripts;

// The paths the modules had in the runtime, where they were written.
use sloppod_accounts::credentials;
#[cfg(test)]
use sloppod_base::vault;
use sloppod_base::{capabilities, memini, paging, placement, pods, proxy, watches};
use sloppod_board::{board, policies};
use sloppod_db::db;
#[cfg(test)]
use sloppod_db::store;
use sloppod_github as github;
use sloppod_observe::{config, events, traces};
use sloppod_provisions::{adapter, checkouts, definitions, fetch, grants, memory, skills, spend};
use sloppod_session::session;
use sloppod_state::{AppState, identity};
use sloppod_work as work;
