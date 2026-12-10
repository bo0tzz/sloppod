//! Checking the ID token the gateway forwards (ADR 23, 2026-12-07): its signature against the issuer's published keys,
//! its issuer, audience and expiry, and the claim that names the user.

use std::time::{Duration, Instant};

use anyhow::Context;
use jsonwebtoken::jwk::JwkSet;
use jsonwebtoken::{Algorithm, DecodingKey, Validation, errors::ErrorKind};
use serde_json::{Map, Value};
use tokio::sync::{Mutex, RwLock};

/// Asymmetric algorithms only: with `HS*` the public key would be a shared secret.
const ALGORITHMS: &[Algorithm] = &[
    Algorithm::RS256,
    Algorithm::RS384,
    Algorithm::RS512,
    Algorithm::PS256,
    Algorithm::PS384,
    Algorithm::PS512,
    Algorithm::ES256,
    Algorithm::ES384,
    Algorithm::EdDSA,
];

/// Leeway on `exp` and `nbf`, for clock skew.
const LEEWAY: u64 = 60;
/// The least time between fetches for a key id not in the cache, so made-up ids can't make the runtime hammer the
/// provider.
const REFETCH_EVERY: Duration = Duration::from_secs(30);
/// How often the key set is fetched again regardless, dropping removed keys.
const REFRESH_EVERY: Duration = Duration::from_secs(3600);

#[derive(Debug, Clone)]
pub struct Settings {
    pub issuer: String,
    pub audience: String,
    pub user_claim: String,
    pub jwks_url: Option<String>,
}

/// Why a token was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// The token is missing or doesn't pass a check, which the reason names: `401`.
    Invalid(String),
    /// The key it was signed with couldn't be fetched: `503`.
    Unavailable,
}

pub struct Verifier {
    settings: Settings,
    http: reqwest::Client,
    validation: Validation,
    keys: RwLock<Option<JwkSet>>,
    /// The last fetch for an unknown key id; held while that fetch runs.
    last_refetch: Mutex<Option<Refetch>>,
}

#[derive(Debug, Clone, Copy)]
struct Refetch {
    at: Instant,
    failed: bool,
}

impl Verifier {
    pub fn new(settings: Settings, http: reqwest::Client) -> Self {
        let mut validation = Validation::new(Algorithm::RS256);
        validation.algorithms = ALGORITHMS.to_vec();
        validation.leeway = LEEWAY;
        validation.validate_nbf = true;
        validation.set_issuer(&[&settings.issuer]);
        validation.set_audience(&[&settings.audience]);
        validation.set_required_spec_claims(&["exp", "iss", "aud"]);
        Self {
            settings,
            http,
            validation,
            keys: RwLock::new(None),
            last_refetch: Mutex::new(None),
        }
    }

    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    /// Fetches the key set until it has it, with backoff, then again every hour; a failed refresh keeps the keys it
    /// has, since a key that was valid stays valid until the provider publishes a set without it.
    pub async fn keep_keys(&self) {
        let mut backoff = Duration::from_secs(1);
        loop {
            match self.fetch().await {
                Ok(set) => {
                    *self.keys.write().await = Some(set);
                    backoff = Duration::from_secs(1);
                    tokio::time::sleep(REFRESH_EVERY).await;
                }
                Err(e) => {
                    tracing::warn!(issuer = %self.settings.issuer, "can't fetch the identity provider's keys: {e:#}");
                    if self.keys.read().await.is_some() {
                        tokio::time::sleep(REFRESH_EVERY.min(backoff * 60)).await;
                    } else {
                        tokio::time::sleep(backoff).await;
                    }
                    backoff = (backoff * 2).min(Duration::from_secs(60));
                }
            }
        }
    }

    async fn fetch(&self) -> anyhow::Result<JwkSet> {
        let url = match &self.settings.jwks_url {
            Some(url) => url.clone(),
            None => {
                let discovery = format!(
                    "{}/.well-known/openid-configuration",
                    self.settings.issuer.trim_end_matches('/')
                );
                let document: Value = self.get(&discovery).await?;
                document["jwks_uri"]
                    .as_str()
                    .context("the discovery document has no jwks_uri")?
                    .to_owned()
            }
        };
        self.get(&url).await
    }

    async fn get<T: serde::de::DeserializeOwned>(&self, url: &str) -> anyhow::Result<T> {
        self.http
            .get(url)
            .timeout(Duration::from_secs(10))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await
            .with_context(|| format!("reading {url}"))
    }

    /// The user a token names, once it passes every check.
    pub async fn verify(&self, token: &str) -> Result<String, Refusal> {
        let header = jsonwebtoken::decode_header(token).map_err(|_| invalid("malformed token"))?;
        if !ALGORITHMS.contains(&header.alg) {
            return Err(invalid("algorithm not allowed"));
        }
        let key = self.key(header.kid.as_deref()).await?;
        // The library wants every algorithm it allows to be of the key's family, so each token allows only its own.
        let mut validation = self.validation.clone();
        validation.algorithms = vec![header.alg];
        let data = jsonwebtoken::decode::<Map<String, Value>>(token, &key, &validation)
            .map_err(|e| invalid(reason(e.kind())))?;
        match data.claims.get(&self.settings.user_claim) {
            Some(Value::String(user)) if !user.trim().is_empty() => Ok(user.trim().to_owned()),
            _ => Err(Refusal::Invalid(format!(
                "no {} claim",
                self.settings.user_claim
            ))),
        }
    }

    /// The key a token names, from the cache, or fetched again when it isn't there.
    async fn key(&self, kid: Option<&str>) -> Result<DecodingKey, Refusal> {
        if let Some(key) = self.cached(kid).await {
            return key;
        }
        let mut last = self.last_refetch.lock().await;
        // Another request may have fetched it while this one waited.
        if let Some(key) = self.cached(kid).await {
            return key;
        }
        if let Some(last) = *last
            && last.at.elapsed() < REFETCH_EVERY
        {
            // Until it can be fetched again, a key missing because the provider was down is still an outage.
            return Err(if last.failed || self.keys.read().await.is_none() {
                Refusal::Unavailable
            } else {
                invalid("unknown signing key")
            });
        }
        let fetched = self.fetch().await;
        *last = Some(Refetch {
            at: Instant::now(),
            failed: fetched.is_err(),
        });
        match fetched {
            Ok(set) => *self.keys.write().await = Some(set),
            Err(e) => {
                tracing::warn!(issuer = %self.settings.issuer, "can't fetch the identity provider's keys: {e:#}");
                return Err(Refusal::Unavailable);
            }
        }
        match self.cached(kid).await {
            Some(key) => key,
            None => Err(invalid("unknown signing key")),
        }
    }

    /// The key `kid` names in the cached set (or its only key, for a token without one); `None` if it isn't there.
    async fn cached(&self, kid: Option<&str>) -> Option<Result<DecodingKey, Refusal>> {
        let keys = self.keys.read().await;
        let set = keys.as_ref()?;
        let jwk = match kid {
            Some(kid) => set.find(kid)?,
            None if set.keys.len() == 1 => &set.keys[0],
            None => return Some(Err(invalid("no key id"))),
        };
        Some(DecodingKey::from_jwk(jwk).map_err(|_| invalid("unusable signing key")))
    }
}

fn invalid(reason: &str) -> Refusal {
    Refusal::Invalid(reason.to_owned())
}

/// The check a token failed, named without the token.
fn reason(kind: &ErrorKind) -> &'static str {
    match kind {
        ErrorKind::ExpiredSignature => "expired",
        ErrorKind::ImmatureSignature => "not valid yet",
        ErrorKind::InvalidAudience => "audience mismatch",
        ErrorKind::InvalidIssuer => "issuer mismatch",
        ErrorKind::InvalidSignature => "bad signature",
        ErrorKind::InvalidAlgorithm | ErrorKind::MissingAlgorithm => "algorithm not allowed",
        ErrorKind::MissingRequiredClaim(claim) => match claim.as_str() {
            "exp" => "no exp claim",
            "iss" => "no iss claim",
            "aud" => "no aud claim",
            _ => "missing claim",
        },
        _ => "malformed token",
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::Json;
    use axum::extract::State;
    use axum::routing::get;
    use jsonwebtoken::jwk::Jwk;
    use jsonwebtoken::{EncodingKey, Header};
    use serde_json::json;

    use super::*;

    const ISSUER: &str = "https://id.example.com/realms/main";
    const AUDIENCE: &str = "sloppod";

    pub(crate) struct Signer {
        kid: &'static str,
        alg: Algorithm,
        key: EncodingKey,
    }

    impl Signer {
        pub(crate) fn rsa() -> Self {
            Self {
                kid: "rsa-1",
                alg: Algorithm::RS256,
                key: EncodingKey::from_rsa_pem(include_bytes!("oidc/rsa.pem")).unwrap(),
            }
        }

        pub(crate) fn ec() -> Self {
            Self {
                kid: "ec-2",
                alg: Algorithm::ES256,
                key: EncodingKey::from_ec_pem(include_bytes!("oidc/ec.pem")).unwrap(),
            }
        }

        pub(crate) fn jwk(&self) -> Jwk {
            let mut jwk = Jwk::from_encoding_key(&self.key, self.alg).unwrap();
            jwk.common.key_id = Some(self.kid.to_owned());
            jwk
        }

        pub(crate) fn sign(&self, claims: Value) -> String {
            let mut header = Header::new(self.alg);
            header.kid = Some(self.kid.to_owned());
            jsonwebtoken::encode(&header, &claims, &self.key).unwrap()
        }
    }

    pub(crate) fn claims() -> Value {
        let now = jsonwebtoken::get_current_timestamp();
        json!({
            "iss": ISSUER,
            "aud": AUDIENCE,
            "exp": now + 300,
            "iat": now,
            "preferred_username": "alice",
        })
    }

    /// The identity provider: its published key set, and how often it was fetched.
    #[derive(Clone, Default)]
    pub(crate) struct Provider {
        keys: Arc<std::sync::Mutex<Vec<Jwk>>>,
        fetches: Arc<AtomicUsize>,
        down: Arc<std::sync::atomic::AtomicBool>,
    }

    impl Provider {
        pub(crate) fn publish(&self, keys: Vec<Jwk>) {
            *self.keys.lock().unwrap() = keys;
        }

        async fn serve(&self) -> String {
            async fn discovery(State((_, base)): State<(Provider, String)>) -> Json<Value> {
                Json(json!({"issuer": ISSUER, "jwks_uri": format!("{base}/keys")}))
            }
            async fn keys(
                State((provider, _)): State<(Provider, String)>,
            ) -> Result<Json<JwkSet>, axum::http::StatusCode> {
                provider.fetches.fetch_add(1, Ordering::SeqCst);
                if provider.down.load(Ordering::SeqCst) {
                    return Err(axum::http::StatusCode::SERVICE_UNAVAILABLE);
                }
                Ok(Json(JwkSet {
                    keys: provider.keys.lock().unwrap().clone(),
                }))
            }
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let app = axum::Router::new()
                .route("/.well-known/openid-configuration", get(discovery))
                .route("/keys", get(keys))
                .with_state((self.clone(), base.clone()));
            tokio::spawn(async move { axum::serve(listener, app).await });
            base
        }
    }

    fn settings(issuer: &str, jwks_url: Option<String>) -> Settings {
        Settings {
            issuer: issuer.to_owned(),
            audience: AUDIENCE.to_owned(),
            user_claim: "preferred_username".to_owned(),
            jwks_url,
        }
    }

    /// A verifier for tokens from [`ISSUER`], which takes its keys from `provider`.
    pub(crate) async fn verifier(provider: &Provider) -> Verifier {
        let base = provider.serve().await;
        Verifier::new(
            settings(ISSUER, Some(format!("{base}/keys"))),
            reqwest::Client::new(),
        )
    }

    #[tokio::test]
    async fn the_keys_are_found_from_the_issuer() {
        let provider = Provider::default();
        let signer = Signer::rsa();
        provider.publish(vec![signer.jwk()]);
        let base = provider.serve().await;
        let verifier = Verifier::new(settings(&base, None), reqwest::Client::new());
        let mut claims = claims();
        claims["iss"] = json!(base);
        assert_eq!(
            verifier.verify(&signer.sign(claims)).await,
            Ok("alice".to_owned())
        );
    }

    fn refused(reason: &str) -> Result<String, Refusal> {
        Err(Refusal::Invalid(reason.to_owned()))
    }

    #[tokio::test]
    async fn a_valid_token_names_its_user() {
        let provider = Provider::default();
        let signer = Signer::rsa();
        provider.publish(vec![signer.jwk()]);
        let verifier = verifier(&provider).await;
        assert_eq!(
            verifier.verify(&signer.sign(claims())).await,
            Ok("alice".to_owned())
        );
        assert_eq!(
            verifier.verify(&Signer::ec().sign(claims())).await,
            refused("unknown signing key")
        );
    }

    #[tokio::test]
    async fn tokens_that_fail_a_check_are_refused_saying_which() {
        let provider = Provider::default();
        let signer = Signer::rsa();
        provider.publish(vec![signer.jwk()]);
        let verifier = verifier(&provider).await;
        let now = jsonwebtoken::get_current_timestamp();
        let with = |key: &str, value: Value| {
            let mut claims = claims();
            claims[key] = value;
            signer.sign(claims)
        };
        for (token, reason) in [
            (with("exp", json!(now - 120)), "expired"),
            (with("nbf", json!(now + 120)), "not valid yet"),
            (with("aud", json!("someone-else")), "audience mismatch"),
            (with("aud", json!(["a", "b"])), "audience mismatch"),
            (
                with("iss", json!("https://evil.example.com")),
                "issuer mismatch",
            ),
            (
                with("preferred_username", json!("")),
                "no preferred_username claim",
            ),
            (
                with("preferred_username", json!(7)),
                "no preferred_username claim",
            ),
            ("not.a-token".to_owned(), "malformed token"),
        ] {
            assert_eq!(verifier.verify(&token).await, refused(reason), "{reason}");
        }
        // Within the leeway for clock skew, a token just past its expiry still counts.
        assert_eq!(
            verifier.verify(&with("exp", json!(now - 30))).await,
            Ok("alice".to_owned())
        );
        let mut audiences = claims();
        audiences["aud"] = json!(["other", AUDIENCE]);
        assert_eq!(
            verifier.verify(&signer.sign(audiences)).await,
            Ok("alice".to_owned())
        );
    }

    #[tokio::test]
    async fn a_bad_signature_or_a_symmetric_algorithm_is_refused() {
        let provider = Provider::default();
        let signer = Signer::rsa();
        provider.publish(vec![signer.jwk()]);
        let verifier = verifier(&provider).await;
        let token = signer.sign(claims());
        let (rest, _) = token.rsplit_once('.').unwrap();
        let forged = Signer::rsa().sign(json!({"preferred_username": "admin"}));
        let signature = forged.rsplit_once('.').unwrap().1;
        assert_eq!(
            verifier.verify(&format!("{rest}.{signature}")).await,
            refused("bad signature")
        );
        // HS256 keyed with the public key's bytes, as a confused verifier would accept.
        let mut header = Header::new(Algorithm::HS256);
        header.kid = Some(signer.kid.to_owned());
        let key = EncodingKey::from_secret(b"n").unwrap();
        let hmac = jsonwebtoken::encode(&header, &claims(), &key).unwrap();
        assert_eq!(
            verifier.verify(&hmac).await,
            refused("algorithm not allowed")
        );
    }

    #[tokio::test]
    async fn rotated_keys_are_fetched_at_most_every_thirty_seconds() {
        let provider = Provider::default();
        let (old, new) = (Signer::rsa(), Signer::ec());
        provider.publish(vec![old.jwk()]);
        let verifier = verifier(&provider).await;
        assert_eq!(
            verifier.verify(&old.sign(claims())).await,
            Ok("alice".to_owned())
        );
        assert_eq!(provider.fetches.load(Ordering::SeqCst), 1);

        provider.publish(vec![old.jwk(), new.jwk()]);
        // Within 30 seconds of the last fetch, a new key id isn't fetched yet; after, it is.
        assert_eq!(
            verifier.verify(&new.sign(claims())).await,
            refused("unknown signing key")
        );
        assert_eq!(provider.fetches.load(Ordering::SeqCst), 1);
        backdate(&verifier).await;
        assert_eq!(
            verifier.verify(&new.sign(claims())).await,
            Ok("alice".to_owned())
        );
        assert_eq!(provider.fetches.load(Ordering::SeqCst), 2);

        // A made-up key id doesn't fetch again within 30 seconds.
        let mut made_up = Header::new(Algorithm::ES256);
        made_up.kid = Some("made-up".to_owned());
        let token = jsonwebtoken::encode(&made_up, &claims(), &new.key).unwrap();
        for _ in 0..5 {
            assert_eq!(
                verifier.verify(&token).await,
                refused("unknown signing key")
            );
        }
        assert_eq!(provider.fetches.load(Ordering::SeqCst), 2);
        // Known keys keep working meanwhile, from the cache.
        assert_eq!(
            verifier.verify(&old.sign(claims())).await,
            Ok("alice".to_owned())
        );
        assert_eq!(provider.fetches.load(Ordering::SeqCst), 2);
    }

    /// Lets the next unknown key id fetch the key set again, as 30 seconds passing would.
    async fn backdate(verifier: &Verifier) {
        if let Some(last) = verifier.last_refetch.lock().await.as_mut() {
            last.at = Instant::now() - REFETCH_EVERY;
        }
    }

    #[tokio::test]
    async fn a_new_key_while_the_provider_is_down_is_an_outage_until_it_can_be_fetched() {
        let provider = Provider::default();
        let (old, new) = (Signer::rsa(), Signer::ec());
        provider.publish(vec![old.jwk()]);
        let verifier = verifier(&provider).await;
        assert_eq!(
            verifier.verify(&old.sign(claims())).await,
            Ok("alice".to_owned())
        );

        provider.down.store(true, Ordering::SeqCst);
        provider.publish(vec![old.jwk(), new.jwk()]);
        backdate(&verifier).await;
        for _ in 0..3 {
            assert_eq!(
                verifier.verify(&new.sign(claims())).await,
                Err(Refusal::Unavailable)
            );
        }
        assert_eq!(provider.fetches.load(Ordering::SeqCst), 2);
        // The cached key keeps working meanwhile.
        assert_eq!(
            verifier.verify(&old.sign(claims())).await,
            Ok("alice".to_owned())
        );

        provider.down.store(false, Ordering::SeqCst);
        backdate(&verifier).await;
        assert_eq!(
            verifier.verify(&new.sign(claims())).await,
            Ok("alice".to_owned())
        );
    }

    #[tokio::test]
    async fn keys_that_cant_be_fetched_are_an_outage_not_a_bad_token() {
        // Nothing listens on port 9 of loopback.
        let verifier = Verifier::new(
            settings(ISSUER, Some("http://127.0.0.1:9/keys".to_owned())),
            reqwest::Client::new(),
        );
        let token = Signer::rsa().sign(claims());
        assert_eq!(verifier.verify(&token).await, Err(Refusal::Unavailable));
        // Within 30 seconds it doesn't try again, and still has no keys.
        assert_eq!(verifier.verify(&token).await, Err(Refusal::Unavailable));
    }
}
