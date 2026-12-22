//! Using one of the resets of its limits a ChatGPT login holds, as its owner asks: never an agent's or autopilot's
//! call, since a used reset can't be got back.

use chrono::{DateTime, Utc};
use serde::Deserialize;
use sloppod_protocol::api::ResetOutcome;

use crate::quota::Banked;

/// How often a request that didn't get an answer is sent again. Each carries the same `redeem_request_id`, so ChatGPT
/// uses one reset however many get through.
const ATTEMPTS: u32 = 3;

/// Why a reset couldn't be used, as far as is known: it may have been, if a request got through unanswered.
#[derive(Debug, thiserror::Error)]
pub enum UseFailed {
    /// ChatGPT refused the login.
    #[error("ChatGPT refused the login: {0}")]
    Refused(String),
    #[error("{0}")]
    Failed(String),
}

#[derive(Deserialize)]
struct Answer {
    code: ResetOutcome,
    #[serde(default)]
    windows_reset: i64,
}

/// The reset to use of those kept: the first to expire, as ChatGPT uses one that doesn't expire last.
pub fn earliest_expiring(banked: &Banked, now: DateTime<Utc>) -> Option<&str> {
    banked
        .resets
        .iter()
        .filter(|reset| reset.expires_at.is_none_or(|at| at > now))
        .min_by_key(|reset| (reset.expires_at.is_none(), reset.expires_at))
        .map(|reset| reset.id.as_str())
}

/// Uses a reset of a login's limits (`POST {url}` as the Codex CLI does, `url` ChatGPT's
/// `/wham/rate-limit-reset-credits/consume`), trying again with the same `redeem_request_id` while it gets no answer.
pub async fn use_chatgpt_reset(
    http: &reqwest::Client,
    url: &str,
    access_token: &str,
    account_id: &str,
    redeem_request_id: &str,
    credit_id: Option<&str>,
) -> Result<(ResetOutcome, i64), UseFailed> {
    let mut body = serde_json::json!({ "redeem_request_id": redeem_request_id });
    if let Some(credit_id) = credit_id {
        body["credit_id"] = credit_id.into();
    }
    let mut last = String::new();
    for attempt in 0..ATTEMPTS {
        if attempt > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(500 * u64::from(attempt))).await;
        }
        let response = match http
            .post(url)
            .bearer_auth(access_token)
            .header("chatgpt-account-id", account_id)
            .json(&body)
            .send()
            .await
        {
            Ok(response) => response,
            Err(e) => {
                last = format!("ChatGPT didn't answer: {e}");
                continue;
            }
        };
        let status = response.status();
        if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
            return Err(UseFailed::Refused(
                crate::credentials::refusal(response).await,
            ));
        }
        if status.is_server_error() || status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            last = format!("ChatGPT answered {status}");
            continue;
        }
        if !status.is_success() {
            return Err(UseFailed::Failed(format!("ChatGPT answered {status}")));
        }
        let answer: Answer = match response.json().await {
            Ok(answer) => answer,
            // An answer cut off may still have used it: the same id is sent again, which says so.
            Err(e) if e.is_body() || e.is_timeout() => {
                last = format!("ChatGPT's answer was cut off: {e}");
                continue;
            }
            Err(e) => {
                return Err(UseFailed::Failed(format!(
                    "ChatGPT's answer wasn't as expected: {e}"
                )));
            }
        };
        return Ok((answer.code, answer.windows_reset));
    }
    Err(UseFailed::Failed(last))
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::Json;
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use serde_json::{Value, json};

    use super::*;
    use crate::quota::BankedReset;

    fn reset(id: &str, expires_at: Option<&str>) -> BankedReset {
        BankedReset {
            id: id.into(),
            kind: "codex_rate_limits".into(),
            label: None,
            count: 1,
            expires_at: expires_at.map(|at| at.parse().unwrap()),
            clears: None,
            usable_now: None,
            use_requires_limit: None,
        }
    }

    #[test]
    fn the_first_to_expire_is_used() {
        let now = "2030-01-10T00:00:00Z".parse().unwrap();
        let banked = Banked {
            count: 4,
            resets: vec![
                reset("never", None),
                reset("later", Some("2030-02-01T00:00:00Z")),
                reset("gone", Some("2030-01-01T00:00:00Z")),
                reset("first", Some("2030-01-17T00:00:00Z")),
            ],
        };
        assert_eq!(earliest_expiring(&banked, now), Some("first"));
        let banked = Banked {
            count: 1,
            resets: vec![reset("never", None)],
        };
        assert_eq!(earliest_expiring(&banked, now), Some("never"));
        assert_eq!(earliest_expiring(&Banked::default(), now), None);
    }

    /// A fake ChatGPT's consume endpoint: it fails the first `fail` requests with a 503 *after* using the reset, as a
    /// lost answer would, and answers a request id it has seen with `already_redeemed`. It holds `credits` resets.
    struct Fake {
        fail: usize,
        credits: usize,
        seen: Vec<Value>,
        redeemed: Vec<String>,
        limited: bool,
    }

    async fn fake(fake: Fake) -> (String, Arc<Mutex<Fake>>) {
        let fake = Arc::new(Mutex::new(fake));
        let state = fake.clone();
        let router = axum::Router::new().route(
            "/wham/rate-limit-reset-credits/consume",
            axum::routing::post(
                move |headers: axum::http::HeaderMap, Json(body): Json<Value>| {
                    let state = state.clone();
                    async move {
                        let mut fake = state.lock().unwrap();
                        assert_eq!(headers["chatgpt-account-id"], "acct");
                        if headers["authorization"] != "Bearer a" {
                            return (
                                StatusCode::UNAUTHORIZED,
                                r#"{"error": {"code": "token_expired"}}"#,
                            )
                                .into_response();
                        }
                        fake.seen.push(body.clone());
                        let id = body["redeem_request_id"].as_str().unwrap().to_owned();
                        let answer = if fake.redeemed.contains(&id) {
                            json!({"code": "already_redeemed", "windows_reset": 0})
                        } else if !fake.limited {
                            json!({"code": "nothing_to_reset", "windows_reset": 0})
                        } else if fake.credits == 0 {
                            json!({"code": "no_credit", "windows_reset": 0})
                        } else {
                            fake.credits -= 1;
                            fake.redeemed.push(id);
                            json!({"code": "reset", "windows_reset": 2})
                        };
                        if fake.fail > 0 {
                            fake.fail -= 1;
                            return StatusCode::SERVICE_UNAVAILABLE.into_response();
                        }
                        Json(answer).into_response()
                    }
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://{}/wham/rate-limit-reset-credits/consume",
            listener.local_addr().unwrap()
        );
        tokio::spawn(async move { axum::serve(listener, router).await });
        (url, fake)
    }

    fn holding(credits: usize, fail: usize) -> Fake {
        Fake {
            fail,
            credits,
            seen: Vec::new(),
            redeemed: Vec::new(),
            limited: true,
        }
    }

    #[tokio::test]
    async fn a_reset_is_used_with_the_credit_named() {
        let (url, fake) = fake(holding(2, 0)).await;
        let http = reqwest::Client::new();
        let used = use_chatgpt_reset(&http, &url, "a", "acct", "r-1", Some("c-1"))
            .await
            .unwrap();
        assert_eq!(used, (ResetOutcome::Reset, 2));
        let fake = fake.lock().unwrap();
        assert_eq!(
            fake.seen,
            vec![json!({"redeem_request_id": "r-1", "credit_id": "c-1"})]
        );
        assert_eq!(fake.credits, 1);
    }

    #[tokio::test]
    async fn a_retry_never_uses_a_second_reset() {
        // The reset is used but its answer is lost twice: each retry sends the same id and spends nothing more.
        let (url, fake) = fake(holding(3, 2)).await;
        let http = reqwest::Client::new();
        let used = use_chatgpt_reset(&http, &url, "a", "acct", "r-1", None)
            .await
            .unwrap();
        assert_eq!(used.0, ResetOutcome::AlreadyRedeemed);
        {
            let fake = fake.lock().unwrap();
            assert_eq!(fake.seen.len(), 3);
            assert!(
                fake.seen
                    .iter()
                    .all(|body| body == &json!({"redeem_request_id": "r-1"}))
            );
            assert_eq!(fake.credits, 2);
        }
        // The owner trying again with the same id, after the runtime gave up, spends nothing either.
        let again = use_chatgpt_reset(&http, &url, "a", "acct", "r-1", None)
            .await
            .unwrap();
        assert_eq!(again.0, ResetOutcome::AlreadyRedeemed);
    }

    #[tokio::test]
    async fn every_try_failing_is_an_error() {
        let (url, fake) = fake(holding(5, 10)).await;
        let http = reqwest::Client::new();
        let failed = use_chatgpt_reset(&http, &url, "a", "acct", "r-1", None).await;
        assert!(matches!(failed, Err(UseFailed::Failed(why)) if why.contains("503")));
        assert_eq!(fake.lock().unwrap().seen.len(), ATTEMPTS as usize);
    }

    #[tokio::test]
    async fn what_chatgpt_says_against_using_one_is_passed_on() {
        let (url, fake) = fake(Fake {
            limited: false,
            ..holding(1, 0)
        })
        .await;
        let http = reqwest::Client::new();
        let used = use_chatgpt_reset(&http, &url, "a", "acct", "r-1", None).await;
        assert_eq!(used.unwrap().0, ResetOutcome::NothingToReset);
        fake.lock().unwrap().limited = true;
        fake.lock().unwrap().credits = 0;
        let used = use_chatgpt_reset(&http, &url, "a", "acct", "r-2", None).await;
        assert_eq!(used.unwrap().0, ResetOutcome::NoCredit);
        let refused = use_chatgpt_reset(&http, &url, "stale", "acct", "r-3", None).await;
        assert!(
            matches!(&refused, Err(UseFailed::Refused(why)) if why.contains("token_expired")),
            "{refused:?}"
        );
        assert_eq!(fake.lock().unwrap().seen.len(), 2);
    }
}
