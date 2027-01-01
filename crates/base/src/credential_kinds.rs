//! The kinds of credential the runtime stores (ADR 21).

pub const CLAUDE: &str = "claude";
pub const GITHUB_APP: &str = "github-app";
pub const MEMINI: &str = "memini";
/// A ChatGPT subscription's Codex login, for review sessions (ADR 24).
pub const CHATGPT: &str = "chatgpt";
/// A user's fine-grained GitHub token, for acting as them where they grant it (ADR 28). Nothing uses it yet.
pub const GITHUB_USER: &str = "github-user";
/// A token an owner-defined capability's server takes (ADR 2, 2026-10-29): sent as `Authorization: Bearer <token>`,
/// or as the value of the header its config names.
pub const TOKEN: &str = "token";
/// An Anthropic-compatible endpoint the owner runs or uses, e.g. a LiteLLM proxy (#461): its base URL and the models
/// it serves in the config, its key as the secret. Sessions on one of its models reach it through the runtime.
pub const ENDPOINT: &str = "endpoint";
/// The owner's sign-in to an MCP server that only takes OAuth, with the runtime as the OAuth client (ADR 21,
/// 2026-12-08): made only by signing in, for one definition. Its secret is the tokens; the runtime attaches a fresh
/// access token to sessions' requests to the server.
pub const OAUTH: &str = "oauth";
/// An access token of an account on a Forgejo (ADR 40): its host, whose the account is (`account`, `bot` or `personal`)
/// and what the token reaches in the config.
pub const FORGEJO: &str = "forgejo";
