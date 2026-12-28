//! What the runtime keeps of the user's sessions on each repository and their pull requests: the board ([`board`],
//! ADR 33), following pull requests ([`pulls`]), keeping auto-merge on through rebases ([`rebases`]), what a session's
//! work came to ([`work_done`]), and the policies that decide sessions' egress ([`policies`]), among them the push
//! authorizer that feeds the board and rebases.

pub mod board;
pub mod ci;
pub mod policies;
pub mod pulls;
pub mod rebases;
pub mod work_done;
