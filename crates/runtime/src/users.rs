//! Who a request comes from (ADR 23): the ID token the gateway forwards, once an issuer is set; without one, the
//! authenticating proxy's user header, or the configured default user.

use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use axum::Json;
use axum::extract::{ConnectInfo, FromRequestParts};
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode, header};
use serde_json::json;
use sqlx::PgPool;

use crate::AppState;
use crate::config::Config;
use crate::oidc::{Refusal, Settings, Verifier};

#[derive(Debug, Clone)]
pub struct User(pub String);

/// How the runtime tells who a request is from, decided at startup.
pub struct Auth {
    oidc: Option<Oidc>,
    /// Without an issuer: the header that names the user, and the user for requests without it.
    user_header: String,
    default_user: Option<String>,
}

struct Oidc {
    verifier: Arc<Verifier>,
    token_header: String,
    token_cookie: Option<String>,
    /// Names already checked for rows, so each one without any is logged once.
    seen: Mutex<HashSet<String>>,
}

impl Auth {
    /// The deployment's auth settings, checked: an issuer needs an audience, and can't be set with a default user.
    /// With an issuer, the identity provider's keys are fetched in the background from now on.
    pub fn start(config: &Config) -> anyhow::Result<Self> {
        let oidc = &config.oidc;
        let default_user = config.default_user.as_deref().filter(|u| !u.is_empty());
        let Some(issuer) = oidc.issuer() else {
            match default_user {
                Some(user) => tracing::warn!(
                    "requests aren't authenticated: without auth.oidc.issuer, those without the {} header act as \
                     {user}",
                    config.user_header
                ),
                None => tracing::warn!(
                    "requests aren't authenticated: without auth.oidc.issuer, the {} header says who they're from; \
                     a coming release stops believing it (ADR 23)",
                    config.user_header
                ),
            }
            return Ok(Self {
                oidc: None,
                user_header: config.user_header.clone(),
                default_user: default_user.map(str::to_owned),
            });
        };
        let Some(audience) = oidc.audience.as_deref().filter(|a| !a.is_empty()) else {
            anyhow::bail!(
                "auth.oidc.issuer is set without auth.oidc.audience, the gateway's client id"
            );
        };
        if default_user.is_some() {
            anyhow::bail!(
                "auth.defaultUser is for dev clusters without an issuer; it can't be set with auth.oidc.issuer"
            );
        }
        if !config.user_header.eq_ignore_ascii_case("x-forwarded-user") {
            tracing::warn!(
                "auth.userHeader ({}) is ignored: with auth.oidc.issuer set, only the token says who a request is from",
                config.user_header
            );
        }
        let verifier = Arc::new(Verifier::new(
            Settings {
                issuer: issuer.to_owned(),
                audience: audience.to_owned(),
                user_claim: oidc.user_claim.clone(),
                jwks_url: oidc.jwks_url.clone().filter(|url| !url.is_empty()),
            },
            sloppod_base::proxy::HTTP.clone(),
        ));
        tokio::spawn({
            let verifier = verifier.clone();
            async move { verifier.keep_keys().await }
        });
        Ok(Self {
            oidc: Some(Oidc {
                verifier,
                token_header: oidc.token_header.to_ascii_lowercase(),
                token_cookie: oidc.token_cookie().map(str::to_owned),
                seen: Mutex::default(),
            }),
            user_header: config.user_header.clone(),
            default_user: None,
        })
    }
}

impl Oidc {
    /// The token in the request: from the cookie, if one is configured, or else the header, `Bearer` or bare.
    fn token<'a>(&self, headers: &'a HeaderMap) -> Option<&'a str> {
        let token = match &self.token_cookie {
            Some(name) => cookie(headers, name),
            None => headers
                .get(self.token_header.as_str())
                .and_then(|v| v.to_str().ok())
                .map(|v| bearer(v.trim())),
        };
        token.filter(|t| !t.is_empty())
    }

    /// Logs, once per name, a user with no sessions or credentials, which is how a claim that gives another name than
    /// the header did shows (ADR 23).
    fn note(&self, db: &PgPool, user: &str) {
        if !self.seen.lock().unwrap().insert(user.to_owned()) {
            return;
        }
        let (db, user, claim) = (
            db.clone(),
            user.to_owned(),
            self.verifier.settings().user_claim.clone(),
        );
        tokio::spawn(async move {
            let known: Result<bool, _> = sqlx::query_scalar(
                "select exists (select 1 from sessions where owner = $1)
                     or exists (select 1 from credentials where owner = $1)",
            )
            .bind(&user)
            .fetch_one(&db)
            .await;
            if let Ok(false) = known {
                tracing::info!(
                    user,
                    claim,
                    "a request from a user with no sessions or credentials: new, or the claim names them differently \
                     than before"
                );
            }
        });
    }
}

fn bearer(value: &str) -> &str {
    match value.split_once(' ') {
        Some((scheme, token)) if scheme.eq_ignore_ascii_case("bearer") => token.trim(),
        _ => value,
    }
}

fn cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(n, _)| *n == name)
        .map(|(_, value)| value.trim())
}

type Rejection = (StatusCode, Json<serde_json::Value>);

fn reject(status: StatusCode, error: String) -> Rejection {
    (status, Json(json!({ "error": error })))
}

impl FromRequestParts<AppState> for User {
    type Rejection = Rejection;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        // Session pods only get the sessions port, but never let them act as a user even if they got through.
        if let Some(ConnectInfo(peer)) = parts.extensions.get::<ConnectInfo<SocketAddr>>()
            && state.pods.is_session_ip(&peer.ip().to_string())
        {
            return Err(reject(
                StatusCode::FORBIDDEN,
                "session pods can't use the API".to_owned(),
            ));
        }
        state.auth.user(&parts.headers, &state.db).await.map(User)
    }
}

impl Auth {
    /// Who a request with `headers` is from.
    async fn user(&self, headers: &HeaderMap, db: &PgPool) -> Result<String, Rejection> {
        let Some(oidc) = &self.oidc else {
            let from_header = headers
                .get(self.user_header.as_str())
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|v| !v.is_empty());
            return match from_header.or(self.default_user.as_deref()) {
                Some(user) => Ok(user.to_owned()),
                None => Err(reject(
                    StatusCode::UNAUTHORIZED,
                    format!("no user: the request has no {} header", self.user_header),
                )),
            };
        };
        let refusal = match oidc.token(headers) {
            None => Refusal::Invalid("no token".to_owned()),
            Some(token) => match oidc.verifier.verify(token).await {
                Ok(user) => {
                    oidc.note(db, &user);
                    return Ok(user);
                }
                Err(refusal) => refusal,
            },
        };
        let settings = oidc.verifier.settings();
        Err(match refusal {
            Refusal::Invalid(reason) => {
                tracing::info!(
                    reason,
                    issuer = settings.issuer,
                    audience = settings.audience,
                    claim = settings.user_claim,
                    "refused a request's token"
                );
                reject(StatusCode::UNAUTHORIZED, format!("not signed in: {reason}"))
            }
            Refusal::Unavailable => reject(
                StatusCode::SERVICE_UNAVAILABLE,
                "can't reach the identity provider".to_owned(),
            ),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::oidc::tests::{Provider, Signer, claims, verifier};

    fn oidc(verifier: Verifier, token_header: &str, token_cookie: Option<&str>) -> Oidc {
        Oidc {
            verifier: Arc::new(verifier),
            token_header: token_header.to_owned(),
            token_cookie: token_cookie.map(str::to_owned),
            seen: Mutex::default(),
        }
    }

    fn unchecked() -> Verifier {
        Verifier::new(
            Settings {
                issuer: "https://id.example.com".to_owned(),
                audience: "sloppod".to_owned(),
                user_claim: "preferred_username".to_owned(),
                jwks_url: None,
            },
            reqwest::Client::new(),
        )
    }

    #[test]
    fn the_token_is_read_from_its_header_or_cookie() {
        let mut headers = HeaderMap::new();
        headers.insert(header::AUTHORIZATION, "Bearer a.b.c".parse().unwrap());
        headers.insert("x-id-token", "d.e.f".parse().unwrap());
        headers.append(header::COOKIE, "theme=dark".parse().unwrap());
        headers.append(
            header::COOKIE,
            "OauthHMAC-x=1; IdToken-sloppod=g.h.i".parse().unwrap(),
        );
        let token = |token_header: &str, token_cookie: Option<&str>| {
            oidc(unchecked(), token_header, token_cookie)
                .token(&headers)
                .map(str::to_owned)
        };
        assert_eq!(token("authorization", None).as_deref(), Some("a.b.c"));
        assert_eq!(token("x-id-token", None).as_deref(), Some("d.e.f"));
        assert_eq!(
            token("authorization", Some("IdToken-sloppod")).as_deref(),
            Some("g.h.i")
        );
        assert_eq!(token("authorization", Some("IdToken-other")), None);
        assert_eq!(token("x-absent", None), None);
    }

    #[tokio::test]
    async fn with_an_issuer_only_the_token_names_the_user() {
        let provider = Provider::default();
        let signer = Signer::rsa();
        provider.publish(vec![signer.jwk()]);
        let auth = Auth {
            oidc: Some(oidc(verifier(&provider).await, "authorization", None)),
            user_header: "x-forwarded-user".to_owned(),
            default_user: None,
        };
        let db = PgPool::connect_lazy("postgres://localhost/unused").unwrap();

        let mut forged = HeaderMap::new();
        forged.insert("x-forwarded-user", "admin".parse().unwrap());
        let (status, body) = auth.user(&forged, &db).await.unwrap_err();
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body.0["error"], "not signed in: no token");

        let mut signed = forged.clone();
        signed.insert(
            header::AUTHORIZATION,
            format!("Bearer {}", signer.sign(claims())).parse().unwrap(),
        );
        assert_eq!(auth.user(&signed, &db).await.unwrap(), "alice");
    }

    #[tokio::test]
    async fn without_an_issuer_the_header_or_default_user_does() {
        let db = PgPool::connect_lazy("postgres://localhost/unused").unwrap();
        let auth = |default_user: Option<&str>| Auth {
            oidc: None,
            user_header: "x-forwarded-user".to_owned(),
            default_user: default_user.map(str::to_owned),
        };
        let mut named = HeaderMap::new();
        named.insert("x-forwarded-user", "bob".parse().unwrap());
        assert_eq!(auth(None).user(&named, &db).await.unwrap(), "bob");
        assert_eq!(
            auth(Some("dev"))
                .user(&HeaderMap::new(), &db)
                .await
                .unwrap(),
            "dev"
        );
        let (status, _) = auth(None).user(&HeaderMap::new(), &db).await.unwrap_err();
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }
}
