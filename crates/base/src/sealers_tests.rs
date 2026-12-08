use std::path::Path;
use std::process::Command;
use std::sync::Mutex;

use sloppod_contracts::sealer::DefaultBranchFile;

use super::*;

/// The real `sops` and `age-keygen` (mise.toml), so the checks here are held to what sops actually writes.
fn tool(name: &str) -> Command {
    let found = Command::new(name).arg("--version").output().is_ok();
    assert!(
        found,
        "these tests use the real {name}; install it with `mise install` in the repository"
    );
    Command::new(name)
}

/// A new age recipient, classic or post-quantum.
fn recipient(pq: bool) -> String {
    let mut keygen = tool("age-keygen");
    if pq {
        keygen.arg("-pq");
    }
    let out = keygen.output().expect("age-keygen");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8(out.stdout).unwrap() + &String::from_utf8(out.stderr).unwrap();
    text.lines()
        .find_map(|l| l.split("public key: ").nth(1))
        .expect("a public key")
        .trim()
        .to_owned()
}

/// What `sops encrypt` makes of `plain` under the rule, in a directory with no `.sops.yaml`.
fn sops_encrypt(format: &str, plain: &str, rule: &Rule) -> String {
    let dir = std::env::temp_dir().join(format!("sloppod-sops-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join(format!("secret.{format}"));
    std::fs::write(&file, plain).unwrap();
    // The rule as `.sops.yaml` has it, which sops finds beside the file.
    let mut config = json!(rule);
    config["age"] = json!(rule.recipients.join(","));
    config.as_object_mut().unwrap().remove("recipients");
    let config = json!({"creation_rules": [config]});
    std::fs::write(dir.join(".sops.yaml"), config.to_string()).unwrap();
    let out = tool("sops")
        .current_dir(&dir)
        .arg("encrypt")
        .arg(Path::new(&file))
        .output()
        .expect("sops");
    std::fs::remove_dir_all(&dir).unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

const TEMPLATE: &str = "apiVersion: v1
kind: Secret
metadata:
  name: oauth
  namespace: admin
stringData:
  USERNAME: admin
  PASSWORD: '{{secret:PASSWORD}}'
data:
  TOKEN: '{{secret:TOKEN}}'
";

fn kubernetes(recipients: Vec<String>) -> Rule {
    Rule {
        recipients,
        unencrypted_suffix: None,
        encrypted_suffix: None,
        unencrypted_regex: None,
        encrypted_regex: Some("^(data|stringData)$".to_owned()),
        mac_only_encrypted: false,
    }
}

fn request(template: &str) -> SealRequest {
    SealRequest {
        repo: "o/r".to_owned(),
        path: "secrets/oauth.yaml".to_owned(),
        format: "yaml".to_owned(),
        template: template.to_owned(),
    }
}

fn keys(rule: &Rule) -> SealingKeys {
    SealingKeys {
        keys: rule.recipients.clone(),
        source: KeySource {
            description: String::new(),
            url: None,
            commit: None,
        },
        settings: json!(rule),
    }
}

/// The template filled in as the browser's module would: each placeholder's value in place, as a string.
fn filled(template: &str, values: &[(&str, &str)]) -> String {
    values.iter().fold(template.to_owned(), |t, (name, value)| {
        t.replace(
            &format!("'{{{{secret:{name}}}}}'"),
            &json!(value).to_string(),
        )
    })
}

#[test]
fn what_sops_writes_passes_with_classic_and_post_quantum_recipients() {
    for pq in [false, true] {
        let rule = kubernetes(vec![recipient(pq), recipient(false)]);
        let plain = filled(TEMPLATE, &[("PASSWORD", "admin"), ("TOKEN", "dG9rZW4=")]);
        let sealed = sops_encrypt("yaml", &plain, &rule);
        Sops.verify(&sealed, &request(TEMPLATE), &keys(&rule))
            .unwrap_or_else(|e| panic!("{e}\n{sealed}"));
        // Every value the rule selects is encrypted, the ordinary USERNAME too.
        assert!(!sealed.contains("USERNAME: admin"), "{sealed}");
        assert!(sealed.contains("namespace: admin"), "{sealed}");
    }
}

#[test]
fn what_sops_writes_passes_under_each_setting() {
    let r = recipient(false);
    let rule = |f: fn(&mut Rule)| {
        let mut rule = kubernetes(vec![r.clone()]);
        rule.encrypted_regex = None;
        f(&mut rule);
        rule
    };
    let cases = [
        (
            rule(|_| {}),
            "user_unencrypted: alice\npassword: '{{secret:P}}'\n",
        ),
        (
            rule(|r| r.unencrypted_suffix = Some("_public".into())),
            "user_public: alice\npassword: '{{secret:P}}'\n",
        ),
        (
            rule(|r| r.encrypted_suffix = Some("_secret".into())),
            "user: alice\npassword_secret: '{{secret:P}}'\n",
        ),
        (
            rule(|r| r.unencrypted_regex = Some("^public$".into())),
            "public: alice\npassword: '{{secret:P}}'\nn: null\n",
        ),
        (
            rule(|r| {
                r.encrypted_regex = Some("^password$".into());
                r.mac_only_encrypted = true;
            }),
            "user: alice\nlist: [1, true]\npassword: ['{{secret:P}}', '']\n",
        ),
    ];
    for (rule, template) in cases {
        for value in ["hunter2", "", "multi\nline"] {
            let sealed = sops_encrypt("yaml", &filled(template, &[("P", value)]), &rule);
            Sops.verify(&sealed, &request(template), &keys(&rule))
                .unwrap_or_else(|e| panic!("{template}: {e}\n{sealed}"));
        }
    }
}

#[test]
fn json_too() {
    let rule = kubernetes(vec![recipient(false)]);
    let mut rule = rule;
    rule.encrypted_regex = Some("^password$".into());
    let template = r#"{"name": "db", "password": "{{secret:P}}"}"#;
    let sealed = sops_encrypt("json", &template.replace("{{secret:P}}", "s3cret"), &rule);
    let mut req = request(template);
    req.format = "json".into();
    req.path = "x.json".into();
    Sops.verify(&sealed, &req, &keys(&rule))
        .unwrap_or_else(|e| panic!("{e}\n{sealed}"));
    assert_eq!(Sops.check(&req, &keys(&rule)).unwrap(), ["P"]);
}

#[test]
fn a_sealed_file_that_isnt_the_template_sealed_is_refused() {
    let me = recipient(false);
    let rule = kubernetes(vec![me.clone()]);
    let plain = filled(TEMPLATE, &[("PASSWORD", "hunter2"), ("TOKEN", "dA==")]);
    let sealed = sops_encrypt("yaml", &plain, &rule);
    let password = sealed
        .lines()
        .find(|l| l.trim_start().starts_with("PASSWORD: ENC["))
        .unwrap();
    let tampered = [
        (
            "a value in plaintext",
            sealed.replace(password, "    PASSWORD: hunter2"),
        ),
        (
            "a public value changed",
            sealed.replace("namespace: admin", "namespace: hunter2"),
        ),
        (
            "a key added",
            sealed.replace(
                "    namespace: admin\n",
                "    namespace: admin\n    leak: hunter2\n",
            ),
        ),
        (
            "a comment added",
            sealed.replace("    namespace: admin\n", "    namespace: admin # hunter2\n"),
        ),
        // The value carried in what sops writes about the file.
        (
            "in the version",
            replace_line(&sealed, "    version: ", "    version: hunter2"),
        ),
        (
            "in lastmodified",
            replace_line(
                &sealed,
                "    lastmodified: ",
                "    lastmodified: \"hunter2\"",
            ),
        ),
        (
            "after the age armor",
            sealed.replacen(
                "-----END AGE ENCRYPTED FILE-----",
                "-----END AGE ENCRYPTED FILE-----\n            hunter2",
                1,
            ),
        ),
        ("the plaintext file", plain.clone()),
    ];
    for (what, file) in tampered {
        assert_ne!(file, sealed, "{what}: the tampering didn't apply");
        assert!(
            Sops.verify(&file, &request(TEMPLATE), &keys(&rule))
                .is_err(),
            "{what}: accepted"
        );
    }
    // A recipient missing, or one added.
    let two = kubernetes(vec![me.clone(), recipient(false)]);
    assert!(
        Sops.verify(&sealed, &request(TEMPLATE), &keys(&two))
            .is_err()
    );
    let to_two = sops_encrypt("yaml", &plain, &two);
    assert!(
        Sops.verify(&to_two, &request(TEMPLATE), &keys(&rule))
            .is_err()
    );
    // Another rule's settings.
    let mut looser = rule.clone();
    looser.encrypted_regex = Some("^stringData$".into());
    assert!(
        Sops.verify(&sealed, &request(TEMPLATE), &keys(&looser))
            .is_err()
    );
}

#[test]
fn placeholders_only_where_sops_encrypts() {
    let rule = kubernetes(vec![recipient(false)]);
    let refused = [
        (
            "in an annotation",
            "metadata:\n  annotations:\n    a: '{{secret:A}}'\nstringData:\n  B: '{{secret:B}}'\n",
        ),
        ("in a key", "stringData:\n  '{{secret:A}}': x\n"),
        (
            "in a comment",
            "stringData:\n  A: '{{secret:A}}' # {{secret:B}}\n",
        ),
        (
            "a comment at all",
            "# a comment\nstringData:\n  A: '{{secret:A}}'\n",
        ),
        (
            "part of a value",
            "stringData:\n  A: 'Bearer {{secret:A}}'\n",
        ),
        (
            "an alias into plaintext",
            "stringData:\n  A: &a '{{secret:A}}'\nmetadata:\n  name: *a\n",
        ),
        ("a tag", "stringData:\n  A: !!binary '{{secret:A}}'\n"),
        (
            "two documents",
            "stringData:\n  A: '{{secret:A}}'\n---\nx: 1\n",
        ),
        ("no placeholders", "stringData:\n  A: x\n"),
        ("a sops key", "sops: x\nstringData:\n  A: '{{secret:A}}'\n"),
        ("a list at the top", "- '{{secret:A}}'\n"),
    ];
    for (what, template) in refused {
        assert!(
            Sops.check(&request(template), &keys(&rule)).is_err(),
            "{what}: accepted"
        );
    }
    let default = Rule {
        encrypted_regex: None,
        ..rule.clone()
    };
    assert!(
        Sops.check(&request("a_unencrypted: '{{secret:A}}'\n"), &keys(&default))
            .is_err()
    );
    assert_eq!(
        Sops.check(&request(TEMPLATE), &keys(&rule)).unwrap(),
        ["PASSWORD", "TOKEN"]
    );
}

struct Files {
    config: Option<&'static str>,
    read: Mutex<Vec<String>>,
}

#[async_trait]
impl DefaultBranch for Files {
    async fn read(&self, repo: &str, path: &str) -> Result<DefaultBranchFile> {
        self.read.lock().unwrap().push(format!("{repo}:{path}"));
        Ok(DefaultBranchFile {
            branch: "main".to_owned(),
            commit: "abc123".to_owned(),
            content: self.config.map(|c| c.as_bytes().to_vec()),
        })
    }
}

#[tokio::test]
async fn keys_are_the_first_matching_rules_from_the_default_branch() {
    let files = Files {
        config: Some(
            "creation_rules:\n  - path_regex: ^other/\n    age: age1other\n  - path_regex: ^secrets/.*\\.yaml$\n    \
             encrypted_regex: ^(data|stringData)$\n    age: >-\n      age1one,\n      age1two\n  - age: age1last\n",
        ),
        read: Mutex::default(),
    };
    let keys = Sops.keys(&request(TEMPLATE), &files).await.unwrap();
    assert_eq!(keys.keys, ["age1one", "age1two"]);
    assert_eq!(
        keys.settings,
        json!({"recipients": ["age1one", "age1two"], "encrypted_regex": "^(data|stringData)$"})
    );
    assert_eq!(keys.source.commit.as_deref(), Some("abc123"));
    assert_eq!(
        keys.source.url.as_deref(),
        Some("https://github.com/o/r/blob/abc123/.sops.yaml")
    );
    assert!(
        keys.source.description.contains("creation rule 2"),
        "{}",
        keys.source.description
    );
    assert_eq!(*files.read.lock().unwrap(), ["o/r:.sops.yaml"]);

    let mut elsewhere = request(TEMPLATE);
    elsewhere.path = "x.yaml".into();
    assert_eq!(
        Sops.keys(&elsewhere, &files).await.unwrap().keys,
        ["age1last"]
    );
}

#[tokio::test]
async fn rules_it_cant_seal_to_all_of_are_refused() {
    for config in [
        "creation_rules:\n  - age: age1x\n    pgp: ABCDEF\n",
        "creation_rules:\n  - key_groups:\n    - age: [age1x]\n",
        "creation_rules:\n  - age: age1x\n    encrypted_comment_regex: sops:enc\n",
        "creation_rules:\n  - age: age1x\n    encrypted_regex: a\n    encrypted_suffix: b\n",
        "creation_rules:\n  - path_regex: ^nowhere/\n    age: age1x\n",
        "creation_rules:\n  - kms: arn:aws:kms:x\n",
        "creation_rules:\n  - age: not-a-recipient\n",
    ] {
        let files = Files {
            config: Some(config),
            read: Mutex::default(),
        };
        assert!(
            Sops.keys(&request(TEMPLATE), &files).await.is_err(),
            "{config}"
        );
    }
    let none = Files {
        config: None,
        read: Mutex::default(),
    };
    let e = Sops.keys(&request(TEMPLATE), &none).await.unwrap_err();
    assert!(
        e.0.contains("no .sops.yaml on its default branch (main)"),
        "{e}"
    );
}

/// `text` with its line starting `prefix` replaced by `line`.
fn replace_line(text: &str, prefix: &str, line: &str) -> String {
    text.lines()
        .map(|l| if l.starts_with(prefix) { line } else { l })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n"
}
