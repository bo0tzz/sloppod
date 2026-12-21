//! What a session is given and spends: the agents it runs (`adapter`), the MCP servers its owner defines and where
//! they find them (`definitions`, `sources`), what its grants let it do (`grants`), its owner's skills (`skills`),
//! what's left of its accounts' usage limits and carrying on when one runs out (`quota`, `limits`), what it spends on
//! endpoint models (`spend`, priced by `prices`), the work only in its workspace (`checkouts`), memini through the runtime (`memory`), and
//! the runtime's own fetches of URLs a user gives it (`fetch`).

pub mod adapter;
pub mod checkouts;
pub mod definitions;
pub mod fetch;
pub mod grants;
pub mod limits;
pub mod memory;
pub mod prices;
pub mod quota;
pub mod skills;
pub mod sources;
pub mod spend;

use sloppod_accounts::credentials;
use sloppod_base::api_error as api;
use sloppod_base::{capabilities, placement, proxy};
use sloppod_db::db;
use sloppod_github as github;
use sloppod_observe::{events, texts};
use sloppod_state::{AppState, endpoint, identity, users};
use sloppod_work as work;
