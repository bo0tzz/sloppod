//! The built-in sealers (ADR 36), registered through the `Sealer` contract like a plugin's would be. sops with age seals
//! in the browser, with sops's own code compiled to WebAssembly (`ui/sealers/sops`); this is its runtime half: the
//! recipients from `.sops.yaml` on the repository's default branch, the template's check before the user sees it, and
//! the sealed file's check when it arrives. Both checks compare parsed files: neither searches the text for values.

use std::sync::{Arc, LazyLock};

use async_trait::async_trait;
use regex::Regex;
use serde_json::{Value, json};
use serde_norway::Value as Yaml;
use sloppod_contracts::sealer::{
    DefaultBranch, Delivery, KeySource, SealRequest, Sealer, SealerManifest, SealingKeys, SealsIn,
};
use sloppod_contracts::{Error, Result};

/// The sealers built in, by name.
pub fn builtin() -> Vec<Arc<dyn Sealer>> {
    vec![Arc::new(Sops)]
}

/// The most a template may hold, in bytes: a secret's file, not a document.
pub const TEMPLATE_LIMIT: usize = 64 * 1024;

/// A placeholder, the whole of a string value: `{{secret:NAME}}`.
pub static PLACEHOLDER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\{\{secret:([A-Za-z0-9_.-]{1,64})\}\}$").expect("a regex"));
const MARKER: &str = "{{secret:";

/// A value sops encrypted, with the type it had.
static ENCRYPTED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^ENC\[AES256_GCM,data:[A-Za-z0-9+/=]*,iv:[A-Za-z0-9+/=]+,tag:[A-Za-z0-9+/=]+,type:(str|int|float|bool|bytes|time)\]$")
        .expect("a regex")
});

/// sops with age recipients.
pub struct Sops;

/// Where sops reads its creation rules, at the repository's root.
pub const SOPS_CONFIG: &str = ".sops.yaml";

/// What sops leaves unencrypted when a rule chooses nothing else.
const DEFAULT_UNENCRYPTED_SUFFIX: &str = "_unencrypted";

/// The rule settings that choose what sops encrypts, of which a rule may set one.
const SELECTORS: [&str; 4] = [
    "unencrypted_suffix",
    "encrypted_suffix",
    "unencrypted_regex",
    "encrypted_regex",
];

/// Key sources and settings sops has that this sealer doesn't take yet: a rule that names one is refused, rather than
/// sealed to only some of its keys or with comments it can't check.
const REFUSED: [&str; 10] = [
    "pgp",
    "kms",
    "gcp_kms",
    "azure_keyvault",
    "hc_vault_transit_uri",
    "hckms",
    "key_groups",
    "shamir_threshold",
    "unencrypted_comment_regex",
    "encrypted_comment_regex",
];

/// A `.sops.yaml` creation rule, as the browser's module takes it (`settings`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Rule {
    recipients: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    unencrypted_suffix: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    encrypted_suffix: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    unencrypted_regex: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    encrypted_regex: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    mac_only_encrypted: bool,
}

/// What a rule makes sops encrypt, with its default applied.
enum Selector {
    UnencryptedSuffix(String),
    EncryptedSuffix(String),
    UnencryptedRegex(Regex),
    EncryptedRegex(Regex),
}

impl Rule {
    fn from_settings(settings: &Value) -> Result<Self> {
        let rule: Rule = serde_json::from_value(settings.clone())
            .map_err(|e| Error::new(format!("the sealer's settings aren't a sops rule: {e}")))?;
        rule.selector()?;
        if rule.recipients.is_empty() {
            return Err(Error::new("the rule names no age recipients"));
        }
        Ok(rule)
    }

    /// The setting sops writes into the file's `sops` block, by name, with the default when the rule sets none.
    fn written(&self) -> (&'static str, String) {
        let set = [
            ("unencrypted_suffix", &self.unencrypted_suffix),
            ("encrypted_suffix", &self.encrypted_suffix),
            ("unencrypted_regex", &self.unencrypted_regex),
            ("encrypted_regex", &self.encrypted_regex),
        ];
        set.into_iter()
            .find_map(|(name, value)| value.clone().map(|v| (name, v)))
            .unwrap_or(("unencrypted_suffix", DEFAULT_UNENCRYPTED_SUFFIX.to_owned()))
    }

    fn selector(&self) -> Result<Selector> {
        let set = [
            &self.unencrypted_suffix,
            &self.encrypted_suffix,
            &self.unencrypted_regex,
            &self.encrypted_regex,
        ];
        if set.iter().filter(|s| s.is_some()).count() > 1 {
            return Err(Error::new(
                "the rule sets more than one of the suffixes and regexes, which sops refuses",
            ));
        }
        let regex = |r: &str| {
            Regex::new(r)
                .map_err(|e| Error::new(format!("the rule's regex {r:?} doesn't compile: {e}")))
        };
        let (name, value) = self.written();
        Ok(match name {
            "encrypted_suffix" => Selector::EncryptedSuffix(value),
            "unencrypted_regex" => Selector::UnencryptedRegex(regex(&value)?),
            "encrypted_regex" => Selector::EncryptedRegex(regex(&value)?),
            _ => Selector::UnencryptedSuffix(value),
        })
    }
}

impl Selector {
    /// Whether sops encrypts a value at `path`, the keys leading to it (lists add none): sops's `shouldBeEncrypted`,
    /// without the comment regexes this sealer refuses.
    fn encrypts(&self, path: &[String]) -> bool {
        match self {
            Selector::UnencryptedSuffix(s) => !path.iter().any(|k| k.ends_with(s.as_str())),
            Selector::EncryptedSuffix(s) => path.iter().any(|k| k.ends_with(s.as_str())),
            Selector::UnencryptedRegex(r) => !path.iter().any(|k| r.is_match(k)),
            Selector::EncryptedRegex(r) => path.iter().any(|k| r.is_match(k)),
        }
    }
}

/// The creation rule `.sops.yaml` applies to `path`: the first whose `path_regex` matches it, or has none, as sops
/// picks. Its index counts from 1, for people.
fn creation_rule(config: &str, path: &str) -> Result<(usize, Option<String>, Rule)> {
    let config: Yaml = serde_norway::from_str(config)
        .map_err(|e| Error::new(format!("{SOPS_CONFIG} isn't YAML: {e}")))?;
    let rules = config["creation_rules"]
        .as_sequence()
        .ok_or_else(|| Error::new(format!("{SOPS_CONFIG} has no creation_rules")))?;
    for (index, rule) in rules.iter().enumerate() {
        let path_regex = rule["path_regex"].as_str().filter(|r| !r.is_empty());
        if let Some(r) = path_regex {
            let regex = Regex::new(r).map_err(|e| {
                Error::new(format!(
                    "creation rule {}'s path_regex doesn't compile: {e}",
                    index + 1
                ))
            })?;
            if !regex.is_match(path) {
                continue;
            }
        }
        let n = index + 1;
        for refused in REFUSED {
            let set = match &rule[refused] {
                Yaml::Null => false,
                Yaml::String(s) => !s.trim().is_empty(),
                Yaml::Sequence(s) => !s.is_empty(),
                Yaml::Number(n) => n.as_u64() != Some(0),
                _ => true,
            };
            if set {
                return Err(Error::new(format!(
                    "creation rule {n} sets `{refused}`; sealing in sloppod takes age recipients only, without \
                     comment regexes, for now"
                )));
            }
        }
        let recipients: Vec<String> = match &rule["age"] {
            Yaml::String(s) => vec![s.clone()],
            Yaml::Sequence(list) => list
                .iter()
                .map(|r| r.as_str().map(str::to_owned))
                .collect::<Option<_>>()
                .ok_or_else(|| {
                    Error::new(format!("creation rule {n}'s age recipients aren't strings"))
                })?,
            Yaml::Null => Vec::new(),
            _ => {
                return Err(Error::new(format!(
                    "creation rule {n}'s `age` isn't a list of recipients"
                )));
            }
        }
        .iter()
        .flat_map(|r| r.split(','))
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .map(str::to_owned)
        .collect();
        if recipients.is_empty() {
            return Err(Error::new(format!(
                "creation rule {n} names no age recipients"
            )));
        }
        if let Some(bad) = recipients
            .iter()
            .find(|r| !(r.starts_with("age1") || r.starts_with("ssh-")))
        {
            return Err(Error::new(format!(
                "creation rule {n} has a recipient that isn't an age recipient: {bad}"
            )));
        }
        let setting = |name: &str| -> Result<Option<String>> {
            match &rule[name] {
                Yaml::Null => Ok(None),
                Yaml::String(s) if s.is_empty() => Ok(None),
                Yaml::String(s) => Ok(Some(s.clone())),
                _ => Err(Error::new(format!(
                    "creation rule {n}'s `{name}` isn't a string"
                ))),
            }
        };
        let rule = Rule {
            recipients,
            unencrypted_suffix: setting(SELECTORS[0])?,
            encrypted_suffix: setting(SELECTORS[1])?,
            unencrypted_regex: setting(SELECTORS[2])?,
            encrypted_regex: setting(SELECTORS[3])?,
            mac_only_encrypted: rule["mac_only_encrypted"].as_bool().unwrap_or(false),
        };
        rule.selector()?;
        return Ok((n, path_regex.map(str::to_owned), rule));
    }
    Err(Error::new(format!(
        "no creation rule in {SOPS_CONFIG} matches {path}"
    )))
}

/// What starts a YAML comment (`#`), tag (`!`), anchor (`&`) or alias (`*`) when it begins a line or follows a space.
/// Refused wherever it is, even inside a quoted string where it's none of these: sops may leave comments in plaintext,
/// an alias can carry a value somewhere else, and a check this blunt can't be wrong in the unsafe direction.
static UNPLAIN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(^|\s)[#!&*]").expect("a regex"));

/// The one document of a template or sealed file, as a mapping, refusing what would make it harder to be sure of:
/// comments, tags, more than one document, keys that aren't strings.
fn document(format: &str, text: &str, what: &str) -> Result<Vec<(String, Yaml)>> {
    if !matches!(format, "yaml" | "json") {
        return Err(Error::new(format!(
            "sops seals yaml or json here, not {format}"
        )));
    }
    if format == "yaml" && UNPLAIN.is_match(text) {
        return Err(Error::new(format!(
            "{what} has a comment, a tag, an anchor or an alias (or a `#`, `!`, `&` or `*` after a space); leave them out"
        )));
    }
    let mut documents = serde_norway::Deserializer::from_str(text);
    let first = documents
        .next()
        .ok_or_else(|| Error::new(format!("{what} is empty")))?;
    let value: Yaml = serde::Deserialize::deserialize(first)
        .map_err(|e| Error::new(format!("{what} isn't {format}: {e}")))?;
    if documents.next().is_some() {
        return Err(Error::new(format!(
            "{what} has more than one document; seal one per file"
        )));
    }
    let Yaml::Mapping(map) = value else {
        return Err(Error::new(format!("{what} isn't a mapping at its top")));
    };
    let mut entries = Vec::new();
    for (key, value) in map {
        let Yaml::String(key) = key else {
            return Err(Error::new(format!("{what} has a key that isn't a string")));
        };
        no_tags(&value, what)?;
        entries.push((key, value));
    }
    Ok(entries)
}

fn no_tags(value: &Yaml, what: &str) -> Result<()> {
    match value {
        Yaml::Tagged(_) => Err(Error::new(format!("{what} has a YAML tag; leave tags out"))),
        Yaml::Sequence(items) => items.iter().try_for_each(|v| no_tags(v, what)),
        Yaml::Mapping(map) => map.iter().try_for_each(|(k, v)| {
            if !k.is_string() {
                return Err(Error::new(format!("{what} has a key that isn't a string")));
            }
            no_tags(v, what)
        }),
        _ => Ok(()),
    }
}

/// Every value under `entries`, with the keys leading to it, in sops's walking order; and every key, to `key`.
fn leaves<'a>(
    entries: impl Iterator<Item = (&'a str, &'a Yaml)>,
    path: &mut Vec<String>,
    out: &mut Vec<(Vec<String>, &'a Yaml)>,
    keys: &mut Vec<&'a str>,
) {
    for (key, value) in entries {
        keys.push(key);
        path.push(key.to_owned());
        leaf(value, path, out, keys);
        path.pop();
    }
}

fn leaf<'a>(
    value: &'a Yaml,
    path: &mut Vec<String>,
    out: &mut Vec<(Vec<String>, &'a Yaml)>,
    keys: &mut Vec<&'a str>,
) {
    match value {
        Yaml::Mapping(map) => leaves(
            map.iter().filter_map(|(k, v)| Some((k.as_str()?, v))),
            path,
            out,
            keys,
        ),
        Yaml::Sequence(items) => items.iter().for_each(|v| leaf(v, path, out, keys)),
        _ => out.push((path.clone(), value)),
    }
}

fn walk(entries: &[(String, Yaml)]) -> (Vec<(Vec<String>, &Yaml)>, Vec<&str>) {
    let (mut out, mut keys) = (Vec::new(), Vec::new());
    leaves(
        entries.iter().map(|(k, v)| (k.as_str(), v)),
        &mut Vec::new(),
        &mut out,
        &mut keys,
    );
    (out, keys)
}

/// Whether sops encrypts the value: one it walks to and the rule selects. A null it leaves as it is.
fn selected(selector: &Selector, path: &[String], value: &Yaml) -> bool {
    !value.is_null() && selector.encrypts(path)
}

fn check_template(request: &SealRequest, rule: &Rule) -> Result<Vec<String>> {
    if request.template.len() > TEMPLATE_LIMIT {
        return Err(Error::new(format!(
            "the template is over {TEMPLATE_LIMIT} bytes; a secret's file is smaller"
        )));
    }
    let selector = rule.selector()?;
    let entries = document(&request.format, &request.template, "the template")?;
    if entries.iter().any(|(k, _)| k == "sops") {
        return Err(Error::new(
            "the template has a top-level `sops` key, which is where sops keeps its own",
        ));
    }
    let (values, keys) = walk(&entries);
    if keys.iter().any(|k| k.contains(MARKER)) {
        return Err(Error::new(
            "a key holds a placeholder; sops leaves keys in plaintext",
        ));
    }
    let mut names = Vec::new();
    for (path, value) in values {
        let Some(text) = value.as_str() else { continue };
        let Some(captures) = PLACEHOLDER.captures(text) else {
            if text.contains(MARKER) {
                return Err(Error::new(format!(
                    "the value at {} has a placeholder that isn't the whole value",
                    path.join(".")
                )));
            }
            continue;
        };
        let name = &captures[1];
        if !selected(&selector, &path, value) {
            return Err(Error::new(format!(
                "the placeholder {{{{secret:{name}}}}} at {} is where the rule leaves values in plaintext",
                path.join(".")
            )));
        }
        if !names.iter().any(|n| n == name) {
            names.push(name.to_owned());
        }
    }
    if names.is_empty() {
        return Err(Error::new("the template has no placeholders"));
    }
    Ok(names)
}

/// Whether two values have the same keys in the same places and lists of the same lengths.
fn same_shape(template: &Yaml, sealed: &Yaml) -> bool {
    match (template, sealed) {
        (Yaml::Mapping(t), Yaml::Mapping(s)) => {
            t.len() == s.len()
                && t.iter()
                    .zip(s.iter())
                    .all(|((tk, tv), (sk, sv))| tk == sk && same_shape(tv, sv))
        }
        (Yaml::Sequence(t), Yaml::Sequence(s)) => {
            t.len() == s.len() && t.iter().zip(s).all(|(t, s)| same_shape(t, s))
        }
        (Yaml::Mapping(_) | Yaml::Sequence(_), _) | (_, Yaml::Mapping(_) | Yaml::Sequence(_)) => {
            false
        }
        _ => true,
    }
}

fn verify_sealed(sealed: &str, request: &SealRequest, rule: &Rule) -> Result<()> {
    let refused = |why: &str| {
        Err(Error::new(format!(
            "the sealed file isn't safe to deliver: {why}"
        )))
    };
    let selector = rule.selector()?;
    let template = document(&request.format, &request.template, "the template")?;
    let mut sealed = document(&request.format, sealed, "the sealed file")?;
    let Some(at) = sealed.iter().position(|(k, _)| k == "sops") else {
        return refused("it has no sops block");
    };
    let (_, block) = sealed.remove(at);
    let as_mapping = |entries: &[(String, Yaml)]| {
        Yaml::Mapping(
            entries
                .iter()
                .map(|(k, v)| (Yaml::String(k.clone()), v.clone()))
                .collect(),
        )
    };
    if !same_shape(&as_mapping(&template), &as_mapping(&sealed)) {
        return refused("its keys aren't the template's");
    }
    let (template_values, _) = walk(&template);
    let (sealed_values, _) = walk(&sealed);
    for ((path, t), (_, s)) in template_values.iter().zip(&sealed_values) {
        if selected(&selector, path, t) {
            let encrypted = s
                .as_str()
                .is_some_and(|s| s.is_empty() || ENCRYPTED.is_match(s));
            if !encrypted {
                return refused(&format!("the value at {} isn't encrypted", path.join(".")));
            }
        } else if t != s {
            return refused(&format!(
                "the value at {} isn't the template's",
                path.join(".")
            ));
        }
    }
    verify_block(&block, rule).or_else(|e| refused(&e.0))
}

/// The version sops writes into a file.
static SOPS_VERSION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[0-9]+\.[0-9]+\.[0-9]+$").expect("a regex"));

/// An age-encrypted data key, all of it: the armor and base64 lines, nothing else.
static AGE_ARMOR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^-----BEGIN AGE ENCRYPTED FILE-----\n(?:[A-Za-z0-9+/=]+\n)+-----END AGE ENCRYPTED FILE-----\n?$",
    )
    .expect("a regex")
});

/// The `sops` block holds only what sops writes there for this rule: an `age` entry for exactly each recipient, the
/// rule's setting, `lastmodified`, an encrypted `mac` and `version`.
fn verify_block(block: &Yaml, rule: &Rule) -> Result<()> {
    let block = block
        .as_mapping()
        .ok_or_else(|| Error::new("its sops block isn't a mapping"))?;
    let (setting, value) = rule.written();
    let mut seen = Vec::new();
    for (key, entry) in block {
        let key = key.as_str().unwrap_or_default();
        seen.push(key);
        let ok = match key {
            "age" => true,
            "version" => entry.as_str().is_some_and(|v| SOPS_VERSION.is_match(v)),
            "lastmodified" => entry
                .as_str()
                .is_some_and(|t| chrono::DateTime::parse_from_rfc3339(t).is_ok()),
            "mac" => entry.as_str().is_some_and(|m| ENCRYPTED.is_match(m)),
            "mac_only_encrypted" => rule.mac_only_encrypted && entry.as_bool() == Some(true),
            k if k == setting => entry.as_str() == Some(value.as_str()),
            _ => false,
        };
        if !ok {
            return Err(Error::new(format!(
                "its sops block's `{key}` isn't what the rule makes"
            )));
        }
    }
    for needed in ["age", "lastmodified", "mac", "version", setting] {
        if !seen.contains(&needed) {
            return Err(Error::new(format!("its sops block has no `{needed}`")));
        }
    }
    if rule.mac_only_encrypted && !seen.contains(&"mac_only_encrypted") {
        return Err(Error::new("its sops block has no `mac_only_encrypted`"));
    }
    let mut recipients = Vec::new();
    for key in block[&Yaml::from("age")]
        .as_sequence()
        .into_iter()
        .flatten()
    {
        let key = key
            .as_mapping()
            .ok_or_else(|| Error::new("an age key isn't a mapping"))?;
        let recipient = key.get("recipient").and_then(Yaml::as_str);
        let enc = key.get("enc").and_then(Yaml::as_str);
        match (recipient, enc, key.len()) {
            (Some(r), Some(enc), 2) if AGE_ARMOR.is_match(enc) => {
                recipients.push(r.to_owned());
            }
            _ => {
                return Err(Error::new(
                    "an age key isn't a recipient and its encrypted data key",
                ));
            }
        }
    }
    let mut wanted = rule.recipients.clone();
    recipients.sort();
    wanted.sort();
    if recipients != wanted {
        return Err(Error::new(
            "it's encrypted to other recipients than the rule's",
        ));
    }
    Ok(())
}

#[async_trait]
impl Sealer for Sops {
    fn manifest(&self) -> SealerManifest {
        SealerManifest {
            name: "sops".to_owned(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            formats: vec!["yaml".to_owned(), "json".to_owned()],
            seals_in: SealsIn::Browser,
            delivers: Delivery::File,
        }
    }

    async fn keys(&self, request: &SealRequest, files: &dyn DefaultBranch) -> Result<SealingKeys> {
        let file = files.read(&request.repo, SOPS_CONFIG).await?;
        let content = file.content.ok_or_else(|| {
            Error::new(format!(
                "{} has no {SOPS_CONFIG} on its default branch ({}): propose one with the age recipients the \
                 cluster decrypts with, and ask again once it has merged",
                request.repo, file.branch
            ))
        })?;
        let config = String::from_utf8(content)
            .map_err(|_| Error::new(format!("{SOPS_CONFIG} isn't text")))?;
        let (n, path_regex, rule) = creation_rule(&config, &request.path)?;
        let matched = match &path_regex {
            Some(r) => format!("creation rule {n} (path_regex {r})"),
            None => format!("creation rule {n} (every path)"),
        };
        Ok(SealingKeys {
            keys: rule.recipients.clone(),
            source: KeySource {
                description: format!("{SOPS_CONFIG} on {}, {matched}", file.branch),
                url: Some(format!(
                    "https://github.com/{}/blob/{}/{SOPS_CONFIG}",
                    request.repo, file.commit
                )),
                commit: Some(file.commit),
            },
            settings: json!(rule),
        })
    }

    fn check(&self, request: &SealRequest, keys: &SealingKeys) -> Result<Vec<String>> {
        check_template(request, &Rule::from_settings(&keys.settings)?)
    }

    fn verify(&self, sealed: &str, request: &SealRequest, keys: &SealingKeys) -> Result<()> {
        verify_sealed(sealed, request, &Rule::from_settings(&keys.settings)?)
    }
}

#[cfg(test)]
#[path = "sealers_tests.rs"]
mod tests;
