//! The runtime's modules that need nothing of it: what the crates above it (and the runtime) build on.

pub mod api_error;
pub mod capabilities;
pub mod credential_kinds;
pub mod kube_access;
pub mod limit_text;
pub mod locks;
pub mod memini;
pub mod namespaces;
pub mod paging;
pub mod placement;
pub mod pods;
pub mod proxy;
pub mod questions;
pub mod sealers;
pub mod tool_store;
pub mod toolhive;
pub mod vault;
pub mod watches;
