//! Semantic matching for `sessions_search`: the deployment's OpenAI-compatible embeddings endpoint turns the history's
//! messages into vectors, kept with pgvector, so a search also finds related wording ("authentication" finding a
//! message about logging in). Optional twice over: without an endpoint configured, or without the `vector` extension,
//! it's off and search is the text search alone.
//!
//! The extension and the vectors' table are made here at startup rather than by a migration, so a database without
//! pgvector still runs every migration. One endpoint serves the whole install, since vectors from different models
//! can't be compared: a change of model or of dimensions embeds everything again.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, bail};
use chrono::{DateTime, Utc};
use reqwest::StatusCode;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use crate::claims::{self, kinds};
use crate::replicas::{DEAD_AFTER, lapsed};
use sloppod_base::limit_text;

/// The extension that provides the `vector` type: pgvector's, which VectorChord also brings.
const EXTENSION: &str = "vector";

/// The rows worth embedding: what the user and the agent said, not notices or tool call titles, and long enough to say
/// something.
const EMBEDDABLE: &str = "t.role in ('user', 'agent') and char_length(t.body) >= 20";

/// Whether a row worth embedding by `EMBEDDABLE` still says nothing of the work: Claude Code's usage-limit reply, the
/// same few words in every session that hit a limit, which would sit near any short query and take a related match's
/// place.
fn says_nothing(role: &str, body: &str) -> bool {
    role == "agent" && limit_text::is_limit_message(body)
}

/// The vectors of rows that say nothing, from before they were left out: found by the prefix the usage-limit reply
/// starts with, then told apart as the worker does.
async fn forget_saying_nothing(db: &PgPool) -> sqlx::Result<u64> {
    let prefixes: Vec<String> = limit_text::CLAUDE_LIMIT_PREFIXES
        .iter()
        .map(|p| format!("{p}%"))
        .collect();
    let rows: Vec<(Uuid, i64, String, String)> = sqlx::query_as(
        "select t.session_id, t.seq, t.role, t.body from session_text_vectors v \
         join session_text t on t.session_id = v.session_id and t.seq = v.seq \
         where ltrim(t.body) like any($1)",
    )
    .bind(&prefixes)
    .fetch_all(db)
    .await?;
    let (sessions, seqs): (Vec<Uuid>, Vec<i64>) = rows
        .into_iter()
        .filter(|(_, _, role, body)| says_nothing(role, body))
        .map(|(session, seq, _, _)| (session, seq))
        .unzip();
    if seqs.is_empty() {
        return Ok(0);
    }
    Ok(sqlx::query(
        "delete from session_text_vectors \
         where (session_id, seq) in (select * from unnest($1::uuid[], $2::bigint[]))",
    )
    .bind(&sessions)
    .bind(&seqs)
    .execute(db)
    .await?
    .rows_affected())
}

/// How long a row has to have gone unchanged before it's embedded: a message still streaming in grows with every
/// chunk, and would be embedded again each time.
const SETTLED: &str = "interval '1 minute'";

/// How much of a row is embedded: its opening, which is what a semantic hit's snippet shows. Small enough for models
/// with a 512-token window.
const EMBEDDED_CHARS: usize = 2000;
/// How much of a row the endpoint refused is tried again with.
const SHORTENED_CHARS: usize = 500;

/// How many rows one request to the endpoint embeds.
const BATCH: usize = 32;
/// How many rows the worker takes from the database at a time, embedding them `BATCH` at a time.
const ROUND: i64 = 128;
/// The pause between requests, so catching up on a long history doesn't take the endpoint over.
const THROTTLE: Duration = Duration::from_millis(250);
/// How often the worker looks for new rows once it has caught up.
const IDLE: Duration = Duration::from_secs(30);
/// How long a row has to have gone unchanged before search counts it as behind: `SETTLED`, plus `IDLE` for the worker
/// to look again, plus slack for the round it's in. Within that a row is only waiting its turn; past it the worker has
/// a backlog or the endpoint is failing.
const LAGGING: &str = "interval '2 minutes'";
/// How long a replica's claim on messages to embed holds the others back: one whose endpoint keeps failing leaves them
/// to another after this, rather than for as long as it retries (ADR 38). Embedding one twice only costs a call.
const CLAIM_FOR: Duration = Duration::from_secs(600);

/// The embeddings endpoint, from the config.
#[derive(Debug, Clone)]
pub struct Settings {
    /// The API's base, e.g. `http://litellm:4000/v1`: requests go to `{url}/embeddings`.
    pub url: String,
    pub model: String,
    pub dimensions: usize,
    pub key: Option<String>,
}

impl Settings {
    /// The settings from the config's parts, or none when no endpoint is set. An endpoint without its model or
    /// dimensions is a mistake, said once at startup.
    pub fn from_parts(
        url: Option<&str>,
        model: Option<&str>,
        dimensions: Option<usize>,
        key: Option<&str>,
    ) -> Option<Self> {
        let url = url.map(str::trim).filter(|u| !u.is_empty())?;
        let model = model.map(str::trim).filter(|m| !m.is_empty());
        let (Some(model), Some(dimensions)) = (model, dimensions.filter(|d| *d > 0)) else {
            tracing::error!(
                "an embeddings endpoint is set without its model and dimensions; semantic search is off"
            );
            return None;
        };
        Some(Self {
            url: url.trim_end_matches('/').to_owned(),
            model: model.to_owned(),
            dimensions,
            key: key
                .map(str::trim)
                .filter(|k| !k.is_empty())
                .map(str::to_owned),
        })
    }
}

/// What turns text into vectors, one for each text in order.
#[async_trait::async_trait]
pub trait Embedder: Send + Sync {
    async fn embed(&self, texts: &[String]) -> anyhow::Result<Vec<Vec<f32>>>;
}

/// An endpoint's refusal of what it was given, which trying again won't change: a text too long for the model, say.
#[derive(Debug)]
pub struct Refused(pub String);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

/// An OpenAI-compatible embeddings endpoint: LiteLLM, vLLM, Ollama, text-embeddings-inference and OpenAI itself.
pub struct Endpoint {
    http: reqwest::Client,
    url: String,
    model: String,
    key: Option<String>,
}

impl Endpoint {
    pub fn new(settings: &Settings) -> anyhow::Result<Self> {
        Ok(Self {
            http: reqwest::Client::builder()
                .user_agent("sloppod")
                .timeout(Duration::from_secs(60))
                .build()?,
            url: format!("{}/embeddings", settings.url),
            model: settings.model.clone(),
            key: settings.key.clone(),
        })
    }
}

#[async_trait::async_trait]
impl Embedder for Endpoint {
    async fn embed(&self, texts: &[String]) -> anyhow::Result<Vec<Vec<f32>>> {
        let mut request = self.http.post(&self.url).json(&json!({
            "model": self.model,
            "input": texts,
            "encoding_format": "float",
        }));
        if let Some(key) = &self.key {
            request = request.bearer_auth(key);
        }
        let response = request.send().await.context("reaching the endpoint")?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            let message = format!(
                "the endpoint answered {status}: {}",
                body.chars().take(300).collect::<String>()
            );
            // Only what's about the input: a key that's wrong or a model that's missing is the deployment's to fix, and
            // the same texts go through once it is.
            let input = [
                StatusCode::BAD_REQUEST,
                StatusCode::PAYLOAD_TOO_LARGE,
                StatusCode::UNPROCESSABLE_ENTITY,
            ];
            if input.contains(&status) {
                return Err(Refused(message).into());
            }
            bail!(message);
        }
        let body: Value = response.json().await.context("reading the answer")?;
        let mut data: Vec<(u64, Vec<f32>)> = body["data"]
            .as_array()
            .context("an answer without `data`")?
            .iter()
            .enumerate()
            .map(|(i, d)| {
                let vector = d["embedding"]
                    .as_array()
                    .context("an answer without an `embedding`")?
                    .iter()
                    .map(|x| x.as_f64().map(|x| x as f32))
                    .collect::<Option<Vec<f32>>>()
                    .context("an embedding that isn't numbers")?;
                Ok((d["index"].as_u64().unwrap_or(i as u64), vector))
            })
            .collect::<anyhow::Result<_>>()?;
        data.sort_by_key(|(i, _)| *i);
        if data.len() != texts.len() {
            bail!(
                "the endpoint gave {} embeddings for {} texts",
                data.len(),
                texts.len()
            );
        }
        Ok(data.into_iter().map(|(_, v)| v).collect())
    }
}

/// Semantic matching, once it's ready: the endpoint and the table its vectors are kept in.
pub struct Semantic {
    embedder: Arc<dyn Embedder>,
    model: String,
    dimensions: usize,
    /// Whether pgvector scans its index until enough rows pass a search's filters (0.8 and later).
    iterative: bool,
    /// The rows the endpoint refused, and the ones that say nothing of the work (`says_nothing`), by seq.
    skipped: Mutex<HashSet<i64>>,
}

impl Semantic {
    /// Semantic matching for these settings, or none: when no endpoint is configured, or the database can't have the
    /// `vector` extension, which is said once.
    pub async fn start(db: &PgPool, settings: Option<Settings>) -> Option<Arc<Self>> {
        let settings = settings?;
        let embedder = match Endpoint::new(&settings) {
            Ok(endpoint) => Arc::new(endpoint),
            Err(e) => {
                tracing::error!(error = %e, "making the embeddings client; semantic search is off");
                return None;
            }
        };
        Self::prepare(
            db,
            embedder,
            &settings.model,
            settings.dimensions,
            EXTENSION,
        )
        .await
    }

    /// Creates `extension` and the vectors' table for `dimensions` (again, when they changed), and forgets the vectors
    /// of any other model.
    async fn prepare(
        db: &PgPool,
        embedder: Arc<dyn Embedder>,
        model: &str,
        dimensions: usize,
        extension: &str,
    ) -> Option<Arc<Self>> {
        match prepare_table(db, model, dimensions, extension).await {
            Ok(iterative) => {
                tracing::info!(model, dimensions, "semantic search is on");
                Some(Arc::new(Self {
                    embedder,
                    model: model.to_owned(),
                    dimensions,
                    iterative,
                    skipped: Mutex::default(),
                }))
            }
            Err(e) => {
                tracing::warn!(error = %e, "semantic search is off: the database can't keep vectors (it needs pgvector, or VectorChord)");
                None
            }
        }
    }

    /// What turns text into vectors, for other uses of the endpoint than the history's (work items' anchors, ADR 37).
    pub fn embedder(&self) -> Arc<dyn Embedder> {
        self.embedder.clone()
    }

    /// The endpoint's model.
    pub fn model(&self) -> &str {
        &self.model
    }

    /// The size of the endpoint's vectors, as configured.
    pub fn dimensions(&self) -> usize {
        self.dimensions
    }

    /// `text` as a vector, in pgvector's text form for a query to cast with `::vector`.
    pub async fn embed_query(&self, text: &str) -> anyhow::Result<String> {
        let mut vectors = self.embedder.embed(&[opening(text).to_owned()]).await?;
        let vector = vectors.pop().context("no embedding for the query")?;
        self.check(&vector)?;
        Ok(literal(&vector))
    }

    /// Sets how pgvector searches its index within `db`'s transaction: on, until enough rows pass the filters, where
    /// it can.
    pub async fn tune(&self, db: &mut sqlx::PgConnection) -> sqlx::Result<()> {
        sqlx::query("select set_config('hnsw.ef_search', '100', true)")
            .execute(&mut *db)
            .await?;
        if self.iterative {
            sqlx::query("select set_config('hnsw.iterative_scan', 'relaxed_order', true)")
                .execute(&mut *db)
                .await?;
        }
        Ok(())
    }

    fn check(&self, vector: &[f32]) -> anyhow::Result<()> {
        if vector.len() != self.dimensions {
            bail!(
                "the endpoint's vectors have {} dimensions, not the {} configured",
                vector.len(),
                self.dimensions
            );
        }
        Ok(())
    }

    /// Embeds the rows that need it, newest first, until there are none, then looks again every so often. Errors from
    /// the endpoint are retried with backoff; nothing waits on this, and search says when it's behind.
    pub async fn run(self: Arc<Self>, db: PgPool, replica: Uuid) {
        let mut backoff = Backoff::new(Duration::from_secs(5), Duration::from_secs(600));
        loop {
            match self.embed_pending(&db, replica, &mut backoff).await {
                Ok(0) => tokio::time::sleep(IDLE).await,
                Ok(_) => {}
                Err(e) => {
                    tracing::warn!(error = %e, "embedding histories for search");
                    tokio::time::sleep(IDLE).await;
                }
            }
        }
    }

    /// Embeds one round of the rows that need it, and says how many it took on. Each row is claimed for `replica`
    /// first (ADR 38). Rows another live replica claimed less than [`CLAIM_FOR`] ago are left to it, so replicas
    /// embedding at the same time embed different rows; this replica's own, left by a round that couldn't let them go, it takes again. One another
    /// replica stored between this one's reading it and claiming it is embedded again, which only costs a call:
    /// storing it is an upsert.
    pub async fn embed_pending(
        &self,
        db: &PgPool,
        replica: Uuid,
        backoff: &mut Backoff,
    ) -> anyhow::Result<usize> {
        let mut rows: Vec<Pending> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "select t.session_id, t.seq, t.last_seq, t.role, e.created_at as at, t.body \
             {} and not exists (select 1 from row_claims c \
               where c.kind = $3 and c.key = {KEY} and c.claimed_by <> $5 \
                 and c.claimed_at > now() - make_interval(secs => $6) and not {}) \
             order by t.seq desc limit $1",
            pending("join session_events e on e.seq = t.seq"),
            lapsed("c.claimed_by", "$4"),
        )))
        .bind(ROUND)
        .bind(self.skipped())
        .bind(kinds::EMBED)
        .bind(DEAD_AFTER.as_secs_f64())
        .bind(replica)
        .bind(CLAIM_FOR.as_secs_f64())
        .fetch_all(db)
        .await?;
        let taken = rows.len();
        if taken == 0 {
            return Ok(0);
        }
        rows.retain(|row| {
            let limit = says_nothing(&row.role, &row.body);
            if limit {
                self.skipped.lock().unwrap().insert(row.seq);
            }
            !limit
        });
        let said_nothing = taken - rows.len();
        let key = |row: &Pending| format!("{}:{}", row.session_id, row.seq);
        let keys: Vec<String> = rows.iter().map(key).collect();
        let claimed = claims::take_expiring(db, kinds::EMBED, &keys, replica, CLAIM_FOR).await?;
        rows.retain(|row| claimed.contains_key(&key(row)));
        let embedded = self.embed_claimed(db, &rows, backoff).await;
        claims::release_all(db, kinds::EMBED, &claimed).await?;
        embedded?;
        Ok(rows.len() + said_nothing)
    }

    async fn embed_claimed(
        &self,
        db: &PgPool,
        rows: &[Pending],
        backoff: &mut Backoff,
    ) -> anyhow::Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let texts: Vec<String> = rows.iter().map(|r| opening(&r.body).to_owned()).collect();
        let vectors = self.embed_round(&texts, backoff).await?;
        let mut embedded = Vec::new();
        for (row, vector) in rows.iter().zip(vectors) {
            match vector {
                Some(vector) => embedded.push((row, literal(&vector))),
                None => {
                    tracing::warn!(session = %row.session_id, seq = row.seq, "the embeddings endpoint refused a message; it's left out of semantic search");
                    self.skipped.lock().unwrap().insert(row.seq);
                }
            }
        }
        self.store(db, &embedded).await?;
        Ok(())
    }

    /// The rows the endpoint refused or that say nothing, which aren't taken again until the runtime restarts.
    fn skipped(&self) -> Vec<i64> {
        self.skipped.lock().unwrap().iter().copied().collect()
    }

    /// `texts` embedded `BATCH` at a time, with a pause between batches: none for each the endpoint refused.
    async fn embed_round(
        &self,
        texts: &[String],
        backoff: &mut Backoff,
    ) -> anyhow::Result<Vec<Option<Vec<f32>>>> {
        let mut vectors = Vec::with_capacity(texts.len());
        for (i, batch) in texts.chunks(BATCH).enumerate() {
            if i > 0 {
                tokio::time::sleep(THROTTLE).await;
            }
            for vector in embed_retrying(self.embedder.as_ref(), batch, backoff).await {
                if let Some(vector) = &vector {
                    self.check(vector)?;
                }
                vectors.push(vector);
            }
        }
        Ok(vectors)
    }

    async fn store(&self, db: &PgPool, rows: &[(&Pending, String)]) -> sqlx::Result<()> {
        let sessions: Vec<Uuid> = rows.iter().map(|(r, _)| r.session_id).collect();
        let seqs: Vec<i64> = rows.iter().map(|(r, _)| r.seq).collect();
        let lasts: Vec<i64> = rows.iter().map(|(r, _)| r.last_seq).collect();
        let roles: Vec<&str> = rows.iter().map(|(r, _)| r.role.as_str()).collect();
        let ats: Vec<DateTime<Utc>> = rows.iter().map(|(r, _)| r.at).collect();
        let vectors: Vec<&str> = rows.iter().map(|(_, v)| v.as_str()).collect();
        // A row deleted meanwhile is left out, rather than failing the foreign key, as is one whose message grew since it
        // was read: its newer text is embedded next. A vector of a newer revision, stored by another replica while this one
        // paused, isn't replaced with this older one.
        sqlx::query(
            "insert into session_text_vectors (session_id, seq, last_seq, role, at, model, embedding) \
             select x.s, x.q, x.l, x.r, x.a, $7, x.e::vector \
             from unnest($1::uuid[], $2::bigint[], $3::bigint[], $4::text[], $5::timestamptz[], $6::text[]) \
                  as x(s, q, l, r, a, e) \
             where exists (select 1 from session_text t where t.session_id = x.s and t.seq = x.q and t.last_seq = x.l) \
             on conflict (session_id, seq) do update \
             set last_seq = excluded.last_seq, model = excluded.model, embedding = excluded.embedding \
             where session_text_vectors.last_seq < excluded.last_seq or session_text_vectors.model <> excluded.model",
        )
        .bind(&sessions)
        .bind(&seqs)
        .bind(&lasts)
        .bind(&roles)
        .bind(&ats)
        .bind(&vectors)
        .bind(&self.model)
        .execute(db)
        .await?;
        Ok(())
    }

    /// How many of these sessions have messages that aren't embedded yet though they've waited longer than the worker
    /// normally takes (`LAGGING`), besides the ones the endpoint refused.
    pub async fn behind(&self, db: &PgPool, ids: &[Uuid]) -> sqlx::Result<i64> {
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "select count(distinct t.session_id) {} and t.session_id = any($1) \
             and last.created_at < now() - {LAGGING}",
            pending("")
        )))
        .bind(ids)
        .bind(self.skipped())
        .fetch_one(db)
        .await
    }
}

/// A pending row's key, as its claim names it.
const KEY: &str = "(t.session_id::text || ':' || t.seq)";

/// A row that needs embedding.
#[derive(sqlx::FromRow)]
struct Pending {
    session_id: Uuid,
    seq: i64,
    last_seq: i64,
    role: String,
    at: DateTime<Utc>,
    body: String,
}

/// The rows that need embedding, as `t`, as the `from` and `where` of a query, with `join` added to the `from`: rows
/// worth embedding that have settled, without a vector of what they hold now, and not among the seqs in `$2`, which
/// the endpoint refused.
fn pending(join: &str) -> String {
    format!(
        "from session_text t {join} join session_events last on last.seq = t.last_seq \
         left join session_text_vectors v \
           on v.session_id = t.session_id and v.seq = t.seq and v.last_seq = t.last_seq \
         where v.seq is null and {EMBEDDABLE} and last.created_at < now() - {SETTLED} \
           and not t.seq = any($2)"
    )
}

/// Makes the extension and the table, and says whether pgvector can scan its index iteratively.
async fn prepare_table(
    db: &PgPool,
    model: &str,
    dimensions: usize,
    extension: &str,
) -> anyhow::Result<bool> {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "create extension if not exists \"{}\"",
        extension.replace('"', "")
    )))
    .execute(db)
    .await
    .with_context(|| format!("creating the {extension} extension"))?;
    let version: String =
        sqlx::query_scalar("select extversion from pg_extension where extname = 'vector'")
            .fetch_optional(db)
            .await?
            .context("the vector extension isn't there")?;
    // `vector(n)`'s type modifier is n.
    let existing: Option<i32> = sqlx::query_scalar(
        "select a.atttypmod from pg_attribute a \
         where a.attrelid = to_regclass('session_text_vectors') and a.attname = 'embedding'",
    )
    .fetch_optional(db)
    .await?;
    if existing.is_some_and(|d| d != dimensions as i32) {
        tracing::info!(
            dimensions,
            "the embeddings' dimensions changed; embedding the histories again"
        );
        sqlx::query("drop table session_text_vectors")
            .execute(db)
            .await?;
    }
    // The role and time are copied from the row they embed, so a search's filters apply in the index scan, not after
    // it, which would leave fewer matches than asked for.
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "create table if not exists session_text_vectors ( \
             session_id uuid not null, \
             seq bigint not null, \
             last_seq bigint not null, \
             role text not null, \
             at timestamptz not null, \
             model text not null, \
             embedding vector({dimensions}) not null, \
             primary key (session_id, seq), \
             foreign key (session_id, seq) references session_text on delete cascade)"
    )))
    .execute(db)
    .await?;
    // pgvector's HNSW index takes vectors of up to 2,000 dimensions; larger ones are searched exactly.
    if dimensions <= 2000 {
        sqlx::query(
            "create index if not exists session_text_vectors_by_embedding \
             on session_text_vectors using hnsw (embedding vector_cosine_ops)",
        )
        .execute(db)
        .await?;
    }
    let other = sqlx::query("delete from session_text_vectors where model <> $1")
        .bind(model)
        .execute(db)
        .await?
        .rows_affected();
    if other > 0 {
        tracing::info!(
            model,
            forgotten = other,
            "the embeddings' model changed; embedding the histories again"
        );
    }
    let nothing = forget_saying_nothing(db).await?;
    if nothing > 0 {
        tracing::info!(
            forgotten = nothing,
            "forgot the vectors of usage-limit replies"
        );
    }
    Ok(at_least(&version, (0, 8)))
}

/// Whether a version like `0.8.0` is at least `(major, minor)`.
fn at_least(version: &str, (major, minor): (u32, u32)) -> bool {
    let mut parts = version.split('.').map(|p| p.parse::<u32>().unwrap_or(0));
    let found = (parts.next().unwrap_or(0), parts.next().unwrap_or(0));
    found >= (major, minor)
}

/// The part of a row that's embedded.
fn opening(text: &str) -> &str {
    match text.char_indices().nth(EMBEDDED_CHARS) {
        Some((at, _)) => &text[..at],
        None => text,
    }
}

/// A vector in pgvector's text form, `[1,2,3]`.
fn literal(vector: &[f32]) -> String {
    let parts: Vec<String> = vector.iter().map(f32::to_string).collect();
    format!("[{}]", parts.join(","))
}

/// Delays that double after each failure, up to a cap, and start over after a success.
pub struct Backoff {
    first: Duration,
    max: Duration,
    next: Duration,
}

impl Backoff {
    pub fn new(first: Duration, max: Duration) -> Self {
        Self {
            first,
            max,
            next: first,
        }
    }

    fn failed(&mut self) -> Duration {
        let delay = self.next;
        self.next = (self.next * 2).min(self.max);
        delay
    }

    fn succeeded(&mut self) {
        self.next = self.first;
    }
}

/// `texts` embedded, trying again with backoff until the endpoint answers. When it refuses them, each is tried alone,
/// and one refused alone tried again shortened, since the usual reason is a text too long for the model; none for one
/// refused even so, which would otherwise hold up everything after it.
async fn embed_retrying(
    embedder: &dyn Embedder,
    texts: &[String],
    backoff: &mut Backoff,
) -> Vec<Option<Vec<f32>>> {
    if let Ok(vectors) = embed_until_answered(embedder, texts, backoff).await {
        return vectors.into_iter().map(Some).collect();
    }
    let mut vectors = Vec::with_capacity(texts.len());
    for text in texts {
        let alone = if texts.len() > 1 {
            embed_until_answered(embedder, std::slice::from_ref(text), backoff).await
        } else {
            Err(())
        };
        let vector = match alone {
            Ok(mut vector) => vector.pop(),
            Err(()) => match text.char_indices().nth(SHORTENED_CHARS) {
                Some((at, _)) => embed_until_answered(embedder, &[text[..at].to_owned()], backoff)
                    .await
                    .ok()
                    .and_then(|mut v| v.pop()),
                None => None,
            },
        };
        vectors.push(vector);
    }
    vectors
}

/// `texts` embedded, trying again with backoff until the endpoint answers, or an error if it refused them.
async fn embed_until_answered(
    embedder: &dyn Embedder,
    texts: &[String],
    backoff: &mut Backoff,
) -> Result<Vec<Vec<f32>>, ()> {
    loop {
        match embedder.embed(texts).await {
            Ok(vectors) => {
                backoff.succeeded();
                return Ok(vectors);
            }
            Err(e) if e.is::<Refused>() => {
                backoff.succeeded();
                tracing::debug!(error = %e, texts = texts.len(), "the embeddings endpoint refused a batch");
                return Err(());
            }
            Err(e) => {
                let delay = backoff.failed();
                tracing::warn!(error = %e, retry_in = ?delay, "embedding histories for search");
                tokio::time::sleep(delay).await;
            }
        }
    }
}

#[cfg(test)]
pub mod tests {
    use std::sync::Mutex;

    use axum::Json;
    use axum::http::StatusCode;
    use axum::routing::post;

    use super::*;

    /// A stand-in for a model: each dimension counts the words of one topic, plus one that's always there, so no
    /// vector is zero.
    pub struct Topics;

    pub const TOPICS: [&[&str]; 4] = [
        &[
            "authentication",
            "login",
            "logging",
            "password",
            "sign",
            "signing",
            "credentials",
        ],
        &["database", "postgres", "sql", "table", "migration"],
        &["helm", "chart", "deploy", "kubernetes", "values"],
        &["costs", "cheaper", "spend"],
    ];

    #[async_trait::async_trait]
    impl Embedder for Topics {
        async fn embed(&self, texts: &[String]) -> anyhow::Result<Vec<Vec<f32>>> {
            Ok(texts
                .iter()
                .map(|text| {
                    let words: Vec<String> = text
                        .split(|c: char| !c.is_alphanumeric())
                        .map(str::to_lowercase)
                        .collect();
                    let mut vector: Vec<f32> = TOPICS
                        .iter()
                        .map(|topic| {
                            words.iter().filter(|w| topic.contains(&w.as_str())).count() as f32
                        })
                        .collect();
                    vector.push(0.1);
                    vector
                })
                .collect())
        }
    }

    /// Semantic matching on `Topics`, or none where the database has no pgvector: unless `SLOPPOD_TEST_PGVECTOR` is
    /// set, which makes that a failure.
    pub async fn on_topics(db: &PgPool) -> Option<Arc<Semantic>> {
        let available: bool = sqlx::query_scalar(
            "select exists (select 1 from pg_available_extensions where name = 'vector')",
        )
        .fetch_one(db)
        .await
        .unwrap();
        if !available {
            // CI builds pgvector in (dev/pgvector.sh) and says so, so there the test can't pass by skipping.
            assert!(
                std::env::var_os("SLOPPOD_TEST_PGVECTOR").is_none(),
                "SLOPPOD_TEST_PGVECTOR is set, but the database has no pgvector"
            );
            eprintln!("skipped: the database has no pgvector (dev/pgvector.sh builds it in)");
            return None;
        }
        Some(
            Semantic::prepare(db, Arc::new(Topics), "topics", TOPICS.len() + 1, EXTENSION)
                .await
                .expect("pgvector is available"),
        )
    }

    /// On the live runtime (2026-12-06), "authentication" found Claude Code's usage-limit reply as a related match three
    /// times: a short message in every session that hit a limit, near any short query.
    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn usage_limit_replies_arent_related_matches(db: PgPool) {
        use crate::history::{
            self,
            db_tests::{date, make, say},
        };
        let Some(semantic) = on_topics(&db).await else {
            return;
        };
        let history = sloppod_contracts::Grant::new("history", json!({}));
        let reader = make(&db, "alice", "reader", Some("a/one"), vec![history]).await;
        let one = make(&db, "alice", "one", Some("a/one"), vec![]).await;
        let two = make(&db, "alice", "two", Some("a/one"), vec![]).await;
        let settled = (Utc::now() - chrono::Duration::minutes(5)).to_rfc3339();
        let limit = "You've hit your session limit · resets 1pm (Europe/Amsterdam)";
        let login = say(
            &db,
            &one,
            "user",
            "the login page rejects my password again",
        )
        .await;
        let old = say(&db, &one, "agent", limit).await;
        let new = say(&db, &two, "agent", limit).await;
        // A message of its own.
        crate::db::append_event(
            &db,
            two.id,
            &json!({"sessionUpdate": "tool_call", "toolCallId": "t", "title": "Read"}),
        )
        .await
        .unwrap();
        // The agent's own prose that starts the same way is still embedded.
        let prose = say(
            &db,
            &two,
            "agent",
            "You've hit your quota on the database table",
        )
        .await;
        for seq in [login, old, new, prose] {
            date(&db, seq, &settled).await;
        }
        // One embedded before they were left out.
        sqlx::query(
            "insert into session_text_vectors (session_id, seq, last_seq, role, at, model, embedding) \
             select session_id, seq, last_seq, role, now(), 'topics', '[0,0,0,0,0.1]'::vector \
             from session_text where seq = $1",
        )
        .bind(old)
        .execute(&db)
        .await
        .unwrap();
        let semantic_now = semantic.clone();
        let search = async |semantic: &Semantic| {
            let fresh = crate::db::get_session(&db, reader.id)
                .await
                .unwrap()
                .unwrap();
            history::call(
                &db,
                Some(semantic),
                &fresh,
                history::SEARCH,
                &json!({"query": "authentication", "limit": 25}),
            )
            .await
            .unwrap()
        };
        let mut backoff = Backoff::new(Duration::from_millis(1), Duration::from_millis(1));
        // The new reply is taken on, so the worker carries on, but isn't embedded.
        assert_eq!(
            semantic
                .embed_pending(&db, Uuid::now_v7(), &mut backoff)
                .await
                .unwrap(),
            3
        );
        assert_eq!(
            semantic
                .embed_pending(&db, Uuid::now_v7(), &mut backoff)
                .await
                .unwrap(),
            0
        );
        let embedded: Vec<i64> =
            sqlx::query_scalar("select seq from session_text_vectors order by seq")
                .fetch_all(&db)
                .await
                .unwrap();
        assert_eq!(embedded, [login, old, prose]);
        let found = search(&semantic_now).await;
        assert!(found.contains(&format!(", #{login} ")), "{found}");
        assert!(found.contains(&format!(", #{old} ")), "{found}");
        assert!(!found.contains(&format!(", #{new} ")), "{found}");

        // At the next start, the one embedded before is forgotten.
        let restarted = on_topics(&db).await.unwrap();
        let found = search(&restarted).await;
        assert!(found.contains(&format!(", #{login} ")), "{found}");
        assert!(found.contains(&format!(", #{prose} ")), "{found}");
        assert!(!found.contains("You've hit your session limit"), "{found}");
        assert_eq!(
            restarted
                .embed_pending(&db, Uuid::now_v7(), &mut backoff)
                .await
                .unwrap(),
            2
        );
        let found = search(&restarted).await;
        assert!(!found.contains("You've hit your session limit"), "{found}");
    }

    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn it_stays_off_without_an_endpoint_or_the_extension(db: PgPool) {
        assert!(Semantic::start(&db, None).await.is_none());
        assert!(Settings::from_parts(None, Some("m"), Some(3), None).is_none());
        assert!(Settings::from_parts(Some(" "), Some("m"), Some(3), None).is_none());
        // An endpoint without its model or dimensions isn't enough.
        assert!(Settings::from_parts(Some("http://e/v1"), None, Some(3), None).is_none());
        assert!(Settings::from_parts(Some("http://e/v1"), Some("m"), None, None).is_none());
        let settings =
            Settings::from_parts(Some("http://e/v1/"), Some("m"), Some(3), Some("")).unwrap();
        assert_eq!(settings.url, "http://e/v1");
        assert!(settings.key.is_none());

        // A database that can't have the extension: off, and the database is left as it was.
        let off = Semantic::prepare(
            &db,
            Arc::new(Topics),
            "topics",
            4,
            "sloppod_no_such_extension",
        )
        .await;
        assert!(off.is_none());
        let table: Option<String> =
            sqlx::query_scalar("select to_regclass('session_text_vectors')::text")
                .fetch_one(&db)
                .await
                .unwrap();
        assert!(table.is_none());
    }

    #[test]
    fn versions_and_vectors_read_as_pgvector_has_them() {
        assert!(at_least("0.8.0", (0, 8)));
        assert!(at_least("0.10.1", (0, 8)));
        assert!(!at_least("0.7.4", (0, 8)));
        assert_eq!(literal(&[1.0, -0.5, 0.25]), "[1,-0.5,0.25]");
        let long = "é".repeat(EMBEDDED_CHARS + 5);
        assert_eq!(opening(&long).chars().count(), EMBEDDED_CHARS);
    }

    #[tokio::test]
    async fn only_a_rejection_of_the_input_is_a_refusal() {
        let app = axum::Router::new().route(
            "/v1/embeddings",
            post(|Json(body): Json<Value>| async move {
                let status = body["input"][0]
                    .as_str()
                    .unwrap_or("")
                    .parse::<u16>()
                    .unwrap();
                StatusCode::from_u16(status).unwrap()
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let endpoint = Endpoint::new(&Settings {
            url: format!("http://{addr}/v1"),
            model: "m".into(),
            dimensions: 2,
            key: None,
        })
        .unwrap();
        for (status, refused) in [
            (400, true),
            (413, true),
            (422, true),
            (401, false),
            (403, false),
            (404, false),
            (429, false),
        ] {
            let e = endpoint.embed(&[status.to_string()]).await.unwrap_err();
            assert_eq!(e.is::<Refused>(), refused, "{status}");
        }
    }

    /// An endpoint that fails its first `failures` requests, refuses any that has a text containing "refuse", and
    /// records the size of each request. Each vector is the text's length and 1.
    async fn fake_endpoint(failures: usize) -> (String, Arc<Mutex<Vec<usize>>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let recorded = seen.clone();
        let app = axum::Router::new().route(
            "/v1/embeddings",
            post(move |Json(body): Json<Value>| {
                let seen = recorded.clone();
                async move {
                    let input = body["input"].as_array().cloned().unwrap_or_default();
                    let attempt = {
                        let mut seen = seen.lock().unwrap();
                        seen.push(input.len());
                        seen.len()
                    };
                    if attempt <= failures {
                        return Err(StatusCode::SERVICE_UNAVAILABLE);
                    }
                    if input
                        .iter()
                        .any(|t| t.as_str().unwrap_or("").contains("refuse"))
                    {
                        return Err(StatusCode::PAYLOAD_TOO_LARGE);
                    }
                    // Out of order, as an endpoint may answer: `index` says which is which.
                    let data: Vec<Value> = input
                        .iter()
                        .enumerate()
                        .rev()
                        .map(|(i, text)| {
                            json!({"index": i, "embedding": [text.as_str().unwrap_or("").len() as f64, 1.0]})
                        })
                        .collect();
                    Ok(Json(json!({"data": data})))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{addr}/v1"), seen)
    }

    async fn on_fake_endpoint(failures: usize) -> (Semantic, Arc<Mutex<Vec<usize>>>) {
        let (url, seen) = fake_endpoint(failures).await;
        let settings = Settings::from_parts(Some(&url), Some("m"), Some(2), Some("k")).unwrap();
        let semantic = Semantic {
            embedder: Arc::new(Endpoint::new(&settings).unwrap()),
            model: "m".into(),
            dimensions: 2,
            iterative: true,
            skipped: Mutex::default(),
        };
        (semantic, seen)
    }

    fn lengths(vectors: &[Option<Vec<f32>>]) -> Vec<Option<usize>> {
        vectors
            .iter()
            .map(|v| v.as_ref().map(|v| v[0] as usize))
            .collect()
    }

    #[tokio::test]
    async fn the_worker_embeds_in_batches_and_retries_with_backoff() {
        let (semantic, seen) = on_fake_endpoint(2).await;
        let texts: Vec<String> = (0..BATCH + 3).map(|i| "x".repeat(i + 1)).collect();
        let mut backoff = Backoff::new(Duration::from_millis(1), Duration::from_millis(4));
        let vectors = semantic.embed_round(&texts, &mut backoff).await.unwrap();
        // Two failures of the first batch, tried again whole, then the rest.
        assert_eq!(*seen.lock().unwrap(), [BATCH, BATCH, BATCH, 3]);
        let expected: Vec<Option<usize>> = (0..BATCH + 3).map(|i| Some(i + 1)).collect();
        assert_eq!(lengths(&vectors), expected);
        // A success starts the delays over.
        assert_eq!(backoff.next, Duration::from_millis(1));
    }

    #[tokio::test]
    async fn what_the_endpoint_refuses_is_tried_alone_then_shortened_then_left_out() {
        let (semantic, seen) = on_fake_endpoint(0).await;
        let long = format!("{}refuse", "x".repeat(SHORTENED_CHARS));
        let texts: Vec<String> = ["a", "refuse me", "bb", &long].map(str::to_owned).to_vec();
        let mut backoff = Backoff::new(Duration::from_millis(1), Duration::from_millis(4));
        let vectors = semantic.embed_round(&texts, &mut backoff).await.unwrap();
        // The batch, then each alone, and the long one again shortened, which leaves out what was refused.
        assert_eq!(*seen.lock().unwrap(), [4, 1, 1, 1, 1, 1]);
        assert_eq!(
            lengths(&vectors),
            [Some(1), None, Some(2), Some(SHORTENED_CHARS)]
        );
    }

    #[tokio::test]
    async fn vectors_of_the_wrong_size_are_an_error() {
        let (mut semantic, _) = on_fake_endpoint(0).await;
        semantic.dimensions = 3;
        let mut backoff = Backoff::new(Duration::from_millis(1), Duration::from_millis(4));
        let error = semantic
            .embed_round(&["a".to_owned()], &mut backoff)
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("2 dimensions, not the 3"),
            "{error}"
        );
        assert!(semantic.embed_query("a").await.is_err());
    }

    #[test]
    fn backoff_doubles_up_to_its_cap() {
        let mut backoff = Backoff::new(Duration::from_secs(5), Duration::from_secs(600));
        let delays: Vec<u64> = (0..9).map(|_| backoff.failed().as_secs()).collect();
        assert_eq!(delays, [5, 10, 20, 40, 80, 160, 320, 600, 600]);
        backoff.succeeded();
        assert_eq!(backoff.failed().as_secs(), 5);
    }
}
