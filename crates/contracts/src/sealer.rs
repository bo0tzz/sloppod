//! Sealers (ADR 36): what seals a secret the agent asks for so only its destination can open it. The half that sees the
//! values runs in the user's browser, as a module the UI registers under the sealer's name; this is the runtime's half,
//! which finds the keys, checks the agent's template before the user sees it, and checks the sealed result when it
//! arrives. The core dispatches by name and by the manifest's delivery kind, never by which sealer it is.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::Result;

/// Where a sealer seals: in the user's browser, or in the runtime for one the browser can't run.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SealsIn {
    Browser,
    Runtime,
}

/// How a sealed result reaches the session: a file written into its checkout, or an action the runtime carries out.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Delivery {
    File,
    Action,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SealerManifest {
    pub name: String,
    pub version: String,
    /// The file formats its templates may be in, e.g. `yaml` and `json`.
    pub formats: Vec<String>,
    pub seals_in: SealsIn,
    pub delivers: Delivery,
}

/// One value the user types into the form, for the placeholder `{{secret:NAME}}` of the same name.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SecretField {
    pub name: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Whether it takes several lines: a certificate, a key, a kubeconfig.
    #[serde(default)]
    pub multiline: bool,
    /// `plain`, or `base64` where the file holds the value base64-encoded (a Kubernetes Secret's `data`).
    #[serde(default = "plain")]
    pub encoding: String,
}

fn plain() -> String {
    "plain".to_owned()
}

/// What the agent asked to have sealed: where the result goes, and the template whose placeholders take the values.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SealRequest {
    /// The repository the sealed file goes in, `owner/name`.
    pub repo: String,
    /// Where in it, relative to its root.
    pub path: String,
    /// The template's format, e.g. `yaml`.
    pub format: String,
    pub template: String,
}

/// Where a sealer's keys came from, for the form to show and link: never anything the session can write.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct KeySource {
    /// What it is, e.g. "`.sops.yaml` on main, creation rule 2 (`path_regex: ^secrets/`)".
    pub description: String,
    /// Where to see it, at the commit it was read at.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
}

/// The keys to seal to, and the sealer's settings, as `keys` found them. `settings` goes to the browser's module as it
/// is (for sops, the matched creation rule).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SealingKeys {
    pub keys: Vec<String>,
    pub source: KeySource,
    #[serde(default)]
    pub settings: Value,
}

/// A file as it is at the head of a repository's default branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefaultBranchFile {
    pub branch: String,
    pub commit: String,
    /// Its content; none if the file isn't there.
    pub content: Option<Vec<u8>>,
}

/// Reads files from the head of a repository's default branch, which changes only through reviewed pull requests:
/// where a sealer's keys come from, rather than the session's checkout.
#[async_trait]
pub trait DefaultBranch: Send + Sync {
    async fn read(&self, repo: &str, path: &str) -> Result<DefaultBranchFile>;
}

#[async_trait]
pub trait Sealer: Send + Sync {
    fn manifest(&self) -> SealerManifest;

    /// The keys to seal `request` to, read from the sealer's key source.
    async fn keys(&self, request: &SealRequest, files: &dyn DefaultBranch) -> Result<SealingKeys>;

    /// Whether every placeholder in the template sits where the sealer will encrypt it, and the placeholders' names
    /// if so, in order of first appearance.
    fn check(&self, request: &SealRequest, keys: &SealingKeys) -> Result<Vec<String>>;

    /// Whether `sealed` is what the template and keys promised: the template, with everything the keys' settings
    /// select encrypted to exactly those keys, and no plaintext value.
    fn verify(&self, sealed: &str, request: &SealRequest, keys: &SealingKeys) -> Result<()>;
}
