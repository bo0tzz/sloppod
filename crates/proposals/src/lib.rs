//! Proposals of outward actions (`proposals`: deciding, carrying out and following them, and every kind of them) and
//! the code reviews a proposal can go through before a person sees it (`reviews`). They call each other, so they live
//! together.

pub mod proposals;
pub mod reviews;

// The paths the modules had in the runtime, where they were written.
use sloppod_accounts::credentials;
use sloppod_base::capabilities;
#[cfg(test)]
use sloppod_base::vault;
use sloppod_board::{board, pulls, rebases};
use sloppod_db::{db, tags};
use sloppod_github as github;
use sloppod_lifecycle::{lifecycle, link};
use sloppod_observe::events;
use sloppod_provisions::{grants, skills};
use sloppod_session::session;
use sloppod_state::AppState;
use sloppod_work as work;
