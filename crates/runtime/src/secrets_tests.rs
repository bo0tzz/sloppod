use std::process::Command;
use std::sync::Mutex;

use serde_json::json;
use sloppod_contracts::sealer::DefaultBranchFile;
use sloppod_contracts::{Grant, SessionContext, SessionRole, capability};

use super::*;

/// A value only the secret holds: nothing the runtime keeps, sends or says may contain it.
const VALUE: &str = "hunter2-only-the-secret-holds-this";

fn context(role: SessionRole, access: &str) -> SessionContext {
    SessionContext {
        session_id: Uuid::nil().to_string(),
        owner: "dev".into(),
        grants: vec![Grant::new(
            capability::REPO,
            json!({"repo": "o/r", "access": access, "branch": "sloppod/x"}),
        )],
        role,
    }
}

/// The default branch, as GitHub answers for it; what was read is kept, to check nothing else was.
struct Files {
    config: &'static str,
    read: Mutex<Vec<String>>,
}

#[async_trait]
impl DefaultBranch for Files {
    async fn read(&self, repo: &str, path: &str) -> sloppod_contracts::Result<DefaultBranchFile> {
        self.read.lock().unwrap().push(format!("{repo}:{path}"));
        Ok(DefaultBranchFile {
            branch: "main".into(),
            commit: "c0ffee".into(),
            content: Some(self.config.as_bytes().to_vec()),
        })
    }
}

/// A new age key pair, from the real `age-keygen` (mise.toml): the recipient and the identity.
fn age_key() -> (String, String) {
    let out = Command::new("age-keygen")
        .output()
        .expect("age-keygen; install it with `mise install`");
    let text = String::from_utf8(out.stdout).unwrap();
    let recipient = text
        .lines()
        .find_map(|l| l.strip_prefix("# public key: "))
        .unwrap()
        .to_owned();
    let identity = text
        .lines()
        .find(|l| l.starts_with("AGE-SECRET-KEY-"))
        .unwrap()
        .to_owned();
    (recipient, identity)
}

const TEMPLATE: &str = "apiVersion: v1\nkind: Secret\nmetadata:\n  name: oauth\nstringData:\n  CLIENT_SECRET: '{{secret:CLIENT_SECRET}}'\n";

fn arguments() -> Value {
    json!({
        "sealer": "sops",
        "path": "clusters/main/oauth.sops.yaml",
        "template": TEMPLATE,
        "fields": [{"name": "CLIENT_SECRET", "label": "OAuth client secret"}],
    })
}

fn config(recipient: &str) -> &'static str {
    Box::leak(
        format!(
            "creation_rules:\n  - path_regex: ^clusters/\n    encrypted_regex: ^(data|stringData)$\n    age: {recipient}\n"
        )
        .into_boxed_str(),
    )
}

#[test]
fn only_sessions_that_act_on_a_repository_they_push_to_have_the_tools() {
    assert!(offered(&context(SessionRole::Work, "rw")));
    assert!(offered(&context(
        SessionRole::SubSession { parent: "p".into() },
        "rw"
    )));
    assert!(!offered(&context(SessionRole::Work, "ro")));
    assert!(!offered(&context(SessionRole::Review, "rw")));
    assert!(!offered(&context(SessionRole::Utility, "rw")));
}

#[tokio::test]
async fn the_keys_are_read_from_the_default_branch_and_the_template_checked_against_them() {
    let files = Files {
        config: config("age1recipient"),
        read: Mutex::default(),
    };
    let sealers = Sealers::builtin();
    let work = context(SessionRole::Work, "rw");
    let (sealer, request, fields, keys) = ask(&sealers, &files, &work, &arguments()).await.unwrap();
    assert_eq!(sealer, "sops");
    assert_eq!(request.repo, "o/r");
    assert_eq!(request.format, "yaml");
    assert_eq!(fields[0].encoding, "plain");
    assert_eq!(keys.keys, ["age1recipient"]);
    assert_eq!(keys.source.commit.as_deref(), Some("c0ffee"));
    // Only `.sops.yaml` on the default branch: the session's checkout and branch never come into it.
    assert_eq!(*files.read.lock().unwrap(), ["o/r:.sops.yaml"]);

    let refused = |change: fn(&mut Value)| {
        let mut arguments = arguments();
        change(&mut arguments);
        arguments
    };
    for (what, arguments) in [
        (
            "a path outside the repository",
            refused(|a| a["path"] = json!("../x.yaml")),
        ),
        (
            "a path under .git",
            refused(|a| a["path"] = json!(".git/x.yaml")),
        ),
        (
            "a format sops doesn't seal here",
            refused(|a| a["path"] = json!("clusters/x.env")),
        ),
        (
            "a path no rule matches",
            refused(|a| a["path"] = json!("elsewhere/x.yaml")),
        ),
        (
            "no field for a placeholder",
            refused(|a| a["fields"] = json!([])),
        ),
        (
            "a field with no placeholder",
            refused(|a| {
                a["fields"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!({"name": "OTHER", "label": "Other"}))
            }),
        ),
        (
            "a placeholder in plaintext",
            refused(|a| {
                a["template"] = json!(
                    "metadata:\n  name: '{{secret:CLIENT_SECRET}}'\nstringData:\n  X: '{{secret:CLIENT_SECRET}}'\n"
                )
            }),
        ),
        ("another sealer", refused(|a| a["sealer"] = json!("vault"))),
        (
            "another repository",
            refused(|a| a["repo"] = json!("o/other")),
        ),
    ] {
        assert!(
            ask(&sealers, &files, &work, &arguments).await.is_err(),
            "{what}"
        );
    }
}

/// What sops makes of the template filled in, as the browser's module makes it with sops's own code.
fn sops_encrypt(recipient: &str, value: &str) -> String {
    let dir = std::env::temp_dir().join(format!("sloppod-secret-{}", Uuid::new_v4()));
    std::fs::create_dir_all(dir.join("clusters")).unwrap();
    std::fs::write(dir.join(".sops.yaml"), config(recipient)).unwrap();
    let file = dir.join("clusters/oauth.sops.yaml");
    std::fs::write(
        &file,
        TEMPLATE.replace("'{{secret:CLIENT_SECRET}}'", &json!(value).to_string()),
    )
    .unwrap();
    let out = Command::new("sops")
        .current_dir(&dir)
        .args(["encrypt", "clusters/oauth.sops.yaml"])
        .output()
        .expect("sops; install it with `mise install`");
    std::fs::remove_dir_all(&dir).unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

/// The hard line (ADR 36): from the sealed result the runtime receives to the file the pod writes and what the agent is
/// told, nothing holds the secret's value; and a result that would carry it in plaintext is refused.
#[sqlx::test(migrator = "sloppod_db::MIGRATOR")]
async fn nothing_the_runtime_keeps_sends_or_says_holds_the_value(pool: sqlx::PgPool) {
    let (recipient, identity) = age_key();
    let files = Files {
        config: config(&recipient),
        read: Mutex::default(),
    };
    let sealers = Sealers::builtin();
    let session = sloppod_db::test_util::session(&pool, "dev").await;
    let (sealer, request, fields, keys) = ask(
        &sealers,
        &files,
        &context(SessionRole::Work, "rw"),
        &arguments(),
    )
    .await
    .unwrap();
    let row = secrets::insert(
        &pool,
        NewSecretRequest {
            session,
            sealer: &sealer,
            repo: &request.repo,
            path: &request.path,
            format: &request.format,
            template: &request.template,
            fields: json!(fields),
            keys: json!(keys),
        },
    )
    .await
    .unwrap();

    // A result with the value in plaintext, as a broken module might send it, is refused, and nothing is kept.
    let plaintext = TEMPLATE.replace("'{{secret:CLIENT_SECRET}}'", VALUE);
    assert!(verify(&sealers, &row, &plaintext).is_err());
    let sealed = sops_encrypt(&recipient, VALUE);
    verify(&sealers, &row, &sealed).unwrap();
    // To another key than the default branch's: refused.
    let (elsewhere, _) = age_key();
    assert!(verify(&sealers, &row, &sops_encrypt(&elsewhere, VALUE)).is_err());

    let row = secrets::seal(&pool, session, row.id, &sealed)
        .await
        .unwrap()
        .unwrap();
    // What the pod is sent is the sealed file, which opens to the value with the key it was sealed to.
    let pending = secrets::undelivered(&pool, session).await.unwrap();
    let sent = serde_json::to_string(&sloppod_protocol::link::ToSupervisor::WriteFile {
        id: row.id,
        dir: "/workspace/repo".into(),
        path: row.path.clone(),
        content: pending[0].sealed.clone().unwrap(),
    })
    .unwrap();
    assert!(!sent.contains(VALUE), "{sent}");
    assert!(decrypts_to(&sealed, &identity).contains(VALUE));

    // A write that fails keeps the sealed file for the next try, and only the first failure is told.
    let missing = "there's no checkout at /workspace/repos/o/r; clone the repository there first";
    let (failed, first) = secrets::write_failed(&pool, session, row.id, missing)
        .await
        .unwrap()
        .unwrap();
    assert!(first && failed.sealed.is_some());
    assert!(written_notice(&failed).contains("The sealed file is kept"));
    let (_, again) = secrets::write_failed(&pool, session, row.id, missing)
        .await
        .unwrap()
        .unwrap();
    assert!(!again, "a failure told once isn't told again");
    assert_eq!(secrets::undelivered(&pool, session).await.unwrap().len(), 1);
    let written = secrets::written(&pool, session, row.id, false)
        .await
        .unwrap()
        .unwrap();
    assert!(written.delivery_error.is_none() && written.delivered_at.is_some());
    assert!(
        written.sealed.is_none(),
        "the stored copy goes once it's written"
    );
    assert!(
        secrets::written(&pool, session, row.id, false)
            .await
            .unwrap()
            .is_none()
    );
    let notice = written_notice(&written);
    assert!(
        notice.contains("CLIENT_SECRET") && notice.contains(&row.path),
        "{notice}"
    );
    let api = serde_json::to_string(&written.to_api()).unwrap();
    for said in [&notice, &api] {
        assert!(!said.contains(VALUE), "{said}");
    }
    assert_eq!(secrets::open_count(&pool, session).await.unwrap(), 0);
}

fn decrypts_to(sealed: &str, identity: &str) -> String {
    let dir = std::env::temp_dir().join(format!("sloppod-open-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("s.yaml"), sealed).unwrap();
    let out = Command::new("sops")
        .current_dir(&dir)
        .env("SOPS_AGE_KEY", identity)
        .args(["decrypt", "s.yaml"])
        .output()
        .unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    String::from_utf8(out.stdout).unwrap()
}

#[sqlx::test(migrator = "sloppod_db::MIGRATOR")]
async fn an_open_request_waits_on_the_user_until_it_closes(pool: sqlx::PgPool) {
    let session = sloppod_db::test_util::session(&pool, "dev").await;
    let new = || NewSecretRequest {
        session,
        sealer: "sops",
        repo: "o/r",
        path: "x.yaml",
        format: "yaml",
        template: "a: '{{secret:A}}'\n",
        fields: json!([]),
        keys: json!({"keys": [], "source": {"description": ""}, "settings": {}}),
    };
    let first = secrets::insert(&pool, new()).await.unwrap();
    let second = secrets::insert(&pool, new()).await.unwrap();
    assert_eq!(secrets::open_count(&pool, session).await.unwrap(), 2);
    let declined = secrets::close(&pool, session, first.id, "declined", "not now")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (declined.state.as_str(), declined.reason.as_deref()),
        ("declined", Some("not now"))
    );
    // Closed, it can't be sealed or closed again.
    assert!(
        secrets::seal(&pool, session, first.id, "x")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        secrets::close(&pool, session, first.id, "withdrawn", "x")
            .await
            .unwrap()
            .is_none()
    );
    // Another session's request isn't this one's to close.
    let other = sloppod_db::test_util::session(&pool, "dev").await;
    assert!(
        secrets::close(&pool, other, second.id, "withdrawn", "x")
            .await
            .unwrap()
            .is_none()
    );
    secrets::close(&pool, session, second.id, "withdrawn", "done")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(secrets::open_count(&pool, session).await.unwrap(), 0);
}
