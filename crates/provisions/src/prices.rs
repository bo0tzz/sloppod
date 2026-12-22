//! What endpoint models cost per token. Claude Code prices a model it doesn't know at Opus's rates, so its cost counter
//! says nothing of what a session on an endpoint model spent; what it spent there is its tokens of each type times the
//! model's price for that type, as the endpoint publishes it. LiteLLM does in its model info (`GET /v1/model/info`, which
//! a key reads for the models it may use), so the spend poll reads it with each session's key and keeps it per model
//! (`endpoint_prices`). The work items' costs and the runtime's price gauge go by what it keeps.

use chrono::{DateTime, Utc};
use serde_json::Value;
use sloppod_contracts::ModelTarget;
use sqlx::PgPool;

/// A model's prices, in dollars per token. One it doesn't publish is `None`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Prices {
    pub input: Option<f64>,
    pub output: Option<f64>,
    pub cache_read: Option<f64>,
    pub cache_creation: Option<f64>,
}

impl Prices {
    /// The price of one token of a type of Claude Code's token counter, or `None` for a model that's unpriced, or a type
    /// it doesn't know. A model with no cache prices of its own is charged its input price for cached tokens.
    pub fn of(&self, kind: &str) -> Option<f64> {
        let (input, output) = (self.input?, self.output?);
        match kind {
            "input" => Some(input),
            "output" => Some(output),
            "cacheRead" => Some(self.cache_read.unwrap_or(input)),
            "cacheCreation" => Some(self.cache_creation.unwrap_or(input)),
            _ => None,
        }
    }
}

/// The token types of Claude Code's counter, as its `type` label has them.
pub const KINDS: [&str; 4] = ["input", "output", "cacheRead", "cacheCreation"];

/// `model`'s prices in LiteLLM's model info (`{data: [{model_name, model_info: {input_cost_per_token, ...}}]}`):
/// `None` for an answer that isn't model info or doesn't list the model.
pub fn from_model_info(answer: &Value, model: &str) -> Option<Prices> {
    let info = answer["data"]
        .as_array()?
        .iter()
        .find(|entry| entry["model_name"].as_str() == Some(model))?
        .get("model_info")?;
    let price = |name: &str| info[name].as_f64();
    Some(Prices {
        input: price("input_cost_per_token"),
        output: price("output_cost_per_token"),
        cache_read: price("cache_read_input_token_cost"),
        cache_creation: price("cache_creation_input_token_cost"),
    })
}

/// Reads `model`'s prices from its endpoint with a session's key (`target`) and keeps them under its id (`id`,
/// `endpoint:<location>:<model>`). Says whether the endpoint answered with them; an endpoint that isn't LiteLLM keeps
/// nothing, and its model stays unpriced.
pub async fn record(
    db: &PgPool,
    reach: &crate::proxy::Reach,
    target: &ModelTarget,
    id: &str,
    model: &str,
) -> anyhow::Result<bool> {
    let url = format!("{}/v1/model/info", target.base_url.trim_end_matches('/'));
    let answer = reach.get_json(&url, &target.key).await?;
    let Some(prices) = from_model_info(&answer, model) else {
        return Ok(false);
    };
    store(db, id, &prices, Utc::now()).await?;
    Ok(true)
}

/// [`record`], unless the model has an input and an output price kept already. A session that starts and stops, or
/// moves to another model, between two spend polls would otherwise leave its model unpriced, so its endpoint's first
/// use and its key's release read the prices with this. Says whether it read them (`None`: they were kept).
pub async fn record_missing(
    db: &PgPool,
    reach: &crate::proxy::Reach,
    target: &ModelTarget,
    id: &str,
    model: &str,
) -> anyhow::Result<Option<bool>> {
    let kept: bool = sqlx::query_scalar(
        "select exists (select 1 from endpoint_prices where model = $1 \
           and input is not null and output is not null)",
    )
    .bind(id)
    .fetch_one(db)
    .await?;
    if kept {
        return Ok(None);
    }
    Ok(Some(record(db, reach, target, id, model).await?))
}

/// Keeps a model's prices as read at `at`.
pub async fn store(db: &PgPool, id: &str, prices: &Prices, at: DateTime<Utc>) -> sqlx::Result<()> {
    sqlx::query(
        "insert into endpoint_prices (model, input, output, cache_read, cache_creation, fetched_at) \
         values ($1, $2, $3, $4, $5, $6) \
         on conflict (model) do update set input = excluded.input, output = excluded.output, \
           cache_read = excluded.cache_read, cache_creation = excluded.cache_creation, fetched_at = excluded.fetched_at \
         where endpoint_prices.fetched_at <= excluded.fetched_at",
    )
    .bind(id)
    .bind(prices.input)
    .bind(prices.output)
    .bind(prices.cache_read)
    .bind(prices.cache_creation)
    .bind(at)
    .execute(db)
    .await?;
    Ok(())
}

/// Every model's prices as kept, by id.
pub async fn all(db: &PgPool) -> sqlx::Result<Vec<(String, Prices)>> {
    type Row = (String, Option<f64>, Option<f64>, Option<f64>, Option<f64>);
    let rows: Vec<Row> = sqlx::query_as(
        "select model, input, output, cache_read, cache_creation from endpoint_prices order by model",
    )
    .fetch_all(db)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(model, input, output, cache_read, cache_creation)| {
            (
                model,
                Prices {
                    input,
                    output,
                    cache_read,
                    cache_creation,
                },
            )
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn model_info_gives_a_model_s_prices() {
        let answer = json!({"data": [
            {"model_name": "glm-5.2", "model_info": {"input_cost_per_token": 6e-7, "output_cost_per_token": 2.2e-6}},
            {"model_name": "deepseek-v4.1-flash", "litellm_params": {"model": "deepseek/deepseek-v4.1-flash"},
             "model_info": {"key": "deepseek/deepseek-v4.1-flash", "input_cost_per_token": 2.7e-7,
                            "output_cost_per_token": 1.1e-6, "cache_read_input_token_cost": 7e-8,
                            "cache_creation_input_token_cost": null}},
        ]});
        let prices = from_model_info(&answer, "deepseek-v4.1-flash").unwrap();
        assert_eq!(
            prices,
            Prices {
                input: Some(2.7e-7),
                output: Some(1.1e-6),
                cache_read: Some(7e-8),
                cache_creation: None,
            }
        );
        assert_eq!(prices.of("cacheRead"), Some(7e-8));
        // No cache-write price of its own: its input price.
        assert_eq!(prices.of("cacheCreation"), Some(2.7e-7));
        assert_eq!(prices.of("something else"), None);
        assert_eq!(from_model_info(&answer, "qwen3-coder"), None);
        assert_eq!(
            from_model_info(&json!({"info": {"spend": 1.0}}), "glm-5.2"),
            None
        );
    }

    #[test]
    fn a_model_without_an_input_or_output_price_is_unpriced() {
        let answer =
            json!({"data": [{"model_name": "free", "model_info": {"input_cost_per_token": null}}]});
        let prices = from_model_info(&answer, "free").unwrap();
        for kind in KINDS {
            assert_eq!(prices.of(kind), None);
        }
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_models_missing_prices_are_read_once(db: PgPool) {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let asked = Arc::new(AtomicUsize::new(0));
        let counter = asked.clone();
        let app = axum::Router::new().route(
            "/v1/model/info",
            axum::routing::get(move || {
                counter.fetch_add(1, Ordering::SeqCst);
                async {
                    axum::Json(json!({"data": [{"model_name": "glm-5.2", "model_info": {
                        "input_cost_per_token": 6e-7, "output_cost_per_token": 2.2e-6}}]}))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let reach = crate::proxy::Reach::local(std::time::Duration::from_secs(5));
        let target = ModelTarget {
            base_url,
            key: "sk-session".into(),
            key_id: "litellm:k".into(),
            shared: None,
        };
        let id = "endpoint:litellm/ai/main:glm-5.2";
        assert_eq!(
            record_missing(&db, &reach, &target, id, "glm-5.2")
                .await
                .unwrap(),
            Some(true)
        );
        let priced = Prices {
            input: Some(6e-7),
            output: Some(2.2e-6),
            ..Default::default()
        };
        assert_eq!(all(&db).await.unwrap(), vec![(id.to_owned(), priced)]);
        // Kept now: not read again until a poll does.
        assert_eq!(
            record_missing(&db, &reach, &target, id, "glm-5.2")
                .await
                .unwrap(),
            None
        );
        assert_eq!(asked.load(Ordering::SeqCst), 1);
        // One its endpoint published without prices is read again.
        let free = "endpoint:litellm/ai/main:free";
        store(&db, free, &Prices::default(), Utc::now())
            .await
            .unwrap();
        assert_eq!(
            record_missing(&db, &reach, &target, free, "free")
                .await
                .unwrap(),
            Some(false)
        );
        assert_eq!(asked.load(Ordering::SeqCst), 2);
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn prices_kept_are_replaced_by_newer_ones(db: PgPool) {
        let id = "endpoint:litellm/ai/main:glm-5.2";
        let now = Utc::now();
        let old = Prices {
            input: Some(1e-6),
            output: Some(2e-6),
            ..Default::default()
        };
        let new = Prices {
            input: Some(5e-7),
            output: Some(1e-6),
            cache_read: Some(1e-7),
            ..Default::default()
        };
        store(&db, id, &new, now).await.unwrap();
        store(&db, id, &old, now - chrono::Duration::minutes(5))
            .await
            .unwrap();
        assert_eq!(all(&db).await.unwrap(), vec![(id.to_owned(), new)]);
    }
}
