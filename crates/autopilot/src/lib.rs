//! Graph autopilot (ADR 32): runs that start sessions for a work graph's ready unattended items while its owner is
//! away, how fast they start them (`pace`), the ends a run is offered (`suggest`), the digest a run ends with
//! (`digest`) and their HTTP handlers (`api`). See [`autopilot`].

pub mod autopilot;

// The paths the module had in the runtime, where it was written.
use sloppod_accounts::credentials;
use sloppod_board::pulls;
use sloppod_db::db;
use sloppod_lifecycle::{endpoint, lifecycle, starting, telemetry};
use sloppod_observe::{events, traces};
use sloppod_proposals::proposals;
use sloppod_provisions::{definitions, limits, quota};
use sloppod_session::session;
use sloppod_state::{AppState, users};
use sloppod_work as work;
