//! Work graphs live in `sloppod-work`; their HTTP handlers stay here, with the routes.

pub mod api;
pub mod poll;

pub use sloppod_work::*;
