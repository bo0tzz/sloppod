use std::sync::Arc;

use async_trait::async_trait;
use sloppod_contracts::{
    Decision, Error, HttpRequest, Manifest, RequestPolicy, Result, SessionContext,
};

use sloppod_accounts::credentials::{Account, CLAUDE, Credentials};
use sloppod_base::capabilities::{Part, Provider, holds};

const INFERENCE: &[&str] = &["/v1/messages", "/v1/messages/count_tokens"];

/// The account's organization policy, which Claude Code reads at start even with nonessential traffic off. Some of its
/// keys fail closed: without an answer, Claude Code leaves WebFetch out of the session's tools (ADR 11, 2026-12-21).
const POLICY_LIMITS: &str = "/api/claude_code/policy_limits";

/// Claude Code's own calls that go out even with nonessential traffic off, and that it gets past when refused (ADR 11).
const TOLERATED: &[&str] = &["/api/claude_code/settings", POLICY_LIMITS];

/// A model grant whose account was deleted: it isn't replaced by another behind the owner's back (ADR 29).
const GONE: &str = "sloppod: the Claude account this session's model grant names was deleted; the user can switch the grant to another account in the session's grants list.\n";

/// The Anthropic API: inference only, with the Claude account the session's grant names (ADR 11 spike results, ADR 29).
pub struct ModelPolicy {
    credentials: Arc<Credentials>,
}

impl ModelPolicy {
    pub fn new(credentials: Arc<Credentials>) -> Self {
        Self { credentials }
    }
}

pub(crate) fn is_inference(request: &HttpRequest) -> bool {
    request.method == "POST" && INFERENCE.contains(&request.path_only())
}

/// What the model policy sends on with the account's credential: inference, and the account's policy limits.
fn is_allowed(request: &HttpRequest) -> bool {
    is_inference(request) || (request.method == "GET" && request.path_only() == POLICY_LIMITS)
}

/// A refusal of `request`: one ADR 11 lists as tolerated is refused as expected, so it doesn't bury the refusals worth
/// a look among `sloppod.egress.denied`.
fn refuse(request: &HttpRequest, message: String) -> Decision {
    if request.method == "GET" && TOLERATED.contains(&request.path_only()) {
        Decision::deny_expected(message)
    } else {
        Decision::deny(message)
    }
}

#[async_trait]
impl RequestPolicy for ModelPolicy {
    fn manifest(&self) -> Manifest {
        Manifest::builtin("model-anthropic")
    }

    fn hosts(&self) -> Vec<String> {
        vec!["api.anthropic.com".into()]
    }

    async fn decide(&self, session: &SessionContext, request: &HttpRequest) -> Result<Decision> {
        if !holds(session, &Part::Model(Provider::Anthropic)) {
            return Ok(refuse(
                request,
                "sloppod: this session has no model access.\n".into(),
            ));
        }
        if !is_allowed(request) {
            return Ok(refuse(
                request,
                format!(
                    "sloppod: sessions may only call the model API's inference endpoint (POST /v1/messages) and read their account's policy limits (GET {POLICY_LIMITS}); {} {} was refused.\n",
                    request.method,
                    request.path_only()
                ),
            ));
        }
        let account = match self
            .credentials
            .attach(session, CLAUDE)
            .await
            .map_err(|e| Error::new(e.to_string()))?
        {
            Account::Found(row) => row,
            Account::Gone => return Ok(Decision::deny(GONE)),
            Account::None => {
                return Ok(Decision::deny(format!(
                    "sloppod: {} has no Claude account configured; add one in sloppod's settings.\n",
                    session.owner
                )));
            }
        };
        let token = self
            .credentials
            .reveal(&account)
            .map_err(|e| Error::new(e.to_string()))?;
        Ok(Decision::allow_with(
            vec![("authorization".into(), format!("Bearer {token}"))],
            Vec::new(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn request(method: &str, path: &str) -> HttpRequest {
        HttpRequest {
            method: method.into(),
            host: "api.anthropic.com".into(),
            path: path.into(),
            headers: BTreeMap::new(),
            body: Vec::new(),
            body_truncated: false,
        }
    }

    #[test]
    fn only_inference_is_allowed() {
        assert!(is_inference(&request("POST", "/v1/messages?beta=true")));
        assert!(is_inference(&request("POST", "/v1/messages/count_tokens")));
        for (method, path) in [
            ("GET", "/api/claude_code/settings"),
            ("POST", "/api/event_logging/v2/batch"),
            ("GET", "/v1/messages"),
        ] {
            assert!(!is_inference(&request(method, path)), "{method} {path}");
        }
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn refuses_the_calls_adr_11_tolerates_as_expected(db: sqlx::PgPool) {
        use base64::Engine;
        use sloppod_contracts::Grant;
        let key = base64::engine::general_purpose::STANDARD.encode([7u8; 32]);
        let credentials = Arc::new(
            Credentials::new(db, sloppod_base::vault::Vault::from_base64(&key).unwrap())
                .await
                .unwrap(),
        );
        let policy = ModelPolicy::new(credentials);
        let session = |grants| SessionContext {
            session_id: "s".into(),
            owner: "dev".into(),
            grants,
            role: Default::default(),
        };
        let with_model = session(vec![Grant::new("model", serde_json::json!({}))]);
        let without = session(Vec::new());
        let decision = policy
            .decide(
                &without,
                &request("GET", "/api/claude_code/policy_limits?x=1"),
            )
            .await
            .unwrap();
        assert!(
            matches!(decision, Decision::Deny { expected: true, .. }),
            "{decision:?}"
        );
        for context in [&with_model, &without] {
            for (method, path, expected) in [
                ("GET", "/api/claude_code/settings", true),
                ("POST", "/api/claude_code/settings", false),
                ("GET", "/api/claude_cli/bootstrap", false),
                ("POST", "/api/event_logging/v2/batch", false),
            ] {
                let decision = policy
                    .decide(context, &request(method, path))
                    .await
                    .unwrap();
                assert!(
                    matches!(decision, Decision::Deny { expected: e, .. } if e == expected),
                    "{method} {path}: {decision:?}"
                );
            }
        }
    }

    #[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
    async fn attaches_the_account_the_grant_names_and_refuses_one_deleted(db: sqlx::PgPool) {
        use base64::Engine;
        use sloppod_contracts::Grant;
        use sloppod_protocol::api::NewCredential;
        let key = base64::engine::general_purpose::STANDARD.encode([7u8; 32]);
        let credentials = Arc::new(
            Credentials::new(db, sloppod_base::vault::Vault::from_base64(&key).unwrap())
                .await
                .unwrap(),
        );
        let add = async |name: &str| {
            let new = NewCredential {
                kind: CLAUDE.into(),
                name: name.into(),
                config: Default::default(),
                secret: format!("sk-{name}"),
            };
            credentials.create("dev", new).await.unwrap().unwrap().id
        };
        let _default = add("personal").await;
        let work = add("work").await;
        let policy = ModelPolicy::new(credentials.clone());
        let session = SessionContext {
            session_id: "s".into(),
            owner: "dev".into(),
            grants: vec![Grant::new(
                "model",
                serde_json::json!({"credentials": [work.to_string()]}),
            )],
            role: Default::default(),
        };
        let decision = policy
            .decide(&session, &request("POST", "/v1/messages"))
            .await
            .unwrap();
        assert_eq!(
            decision,
            Decision::allow_with(
                vec![("authorization".into(), "Bearer sk-work".into())],
                Vec::new()
            )
        );
        // The account's own policy limits, without which Claude Code leaves WebFetch out (ADR 11, 2026-12-21).
        let decision = policy
            .decide(
                &session,
                &request("GET", "/api/claude_code/policy_limits?b=1"),
            )
            .await
            .unwrap();
        assert_eq!(
            decision,
            Decision::allow_with(
                vec![("authorization".into(), "Bearer sk-work".into())],
                Vec::new()
            )
        );
        for (method, path) in [
            ("POST", "/api/claude_code/policy_limits"),
            ("GET", "/api/claude_code/policy_limits/x"),
            ("GET", "/api/claude_code/policy_limit"),
        ] {
            let decision = policy
                .decide(&session, &request(method, path))
                .await
                .unwrap();
            assert!(
                matches!(&decision, Decision::Deny { .. }),
                "{method} {path}: {decision:?}"
            );
        }
        credentials.delete("dev", work).await.unwrap();
        let decision = policy
            .decide(&session, &request("POST", "/v1/messages"))
            .await
            .unwrap();
        assert!(
            matches!(&decision, Decision::Deny { message, .. } if message.contains("was deleted")),
            "{decision:?}"
        );
    }
}
