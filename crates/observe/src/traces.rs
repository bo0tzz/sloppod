//! The runtime's traces (#487), exported over OTLP to where the deployment collects traces, the same URL sessions'
//! agents export theirs to. Each turn is a trace: a `sloppod.turn` span, and under it `sloppod.prompt` for the agent
//! working on the prompt, with the proposals made and sub-sessions spawned during it as its children.
//!
//! An agent runs many turns in one process, so the runtime can't hand each its own parent through `TRACEPARENT`.
//! It sends the prompt span's context as `_meta.traceparent` on `session/prompt`, where ACP reserves it, for agents
//! that take it there. Claude Code doesn't, but it sends its own context on its MCP and model requests: the prompt
//! span links to each agent trace it sees there, and the spans for what those requests do join that trace. A model
//! request through `/inference` gets a span of its own, whose context goes on, so LiteLLM's spans join too.
//!
//! What starts later, from a span, links back to it: a sub-session's turns to its spawn, a reviewer's to the proposal
//! it reviews. The proposal's review rounds are its children, written once each has its verdict. Those contexts are
//! kept with the session and the proposal, so they hold across a restart.
//!
//! What lasts longer than the runtime stays up between deploys is written once it ends, from its start as the database
//! has it, rather than held open: an autopilot run, a question to the user, a highlight, a session's active stretch.
//! A run's span has a context worked out from its id, so the sessions it starts link to it before it's written.
//!
//! The agent works outside the runtime's turns too: Claude Code starts work by itself, e.g. when a background task it
//! ran ends. Each such stretch is a `sloppod.agent.background` span of its own, from the agent's first update with no
//! turn running to the result that ends it, linking to the turn it followed and the agent traces seen meanwhile. A
//! turn the agent was running when the runtime restarted or handed the session off goes on under a new `sloppod.turn`
//! with `sloppod.turn.resumed`, linking to the prompt span it was sent under.
//!
//! A session's start or wake is timed a stage at a time, and written once its first turn runs (`start`).
//!
//! What users do is traced too: each request to the API is a server span (`requests`), and a UI's connection on `/acp`
//! is written once it closes, with a context worked out from its id. A turn links to the requests and connections
//! that sent its prompts, and carrying out a proposal to the request that approved it.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use chrono::{DateTime, Utc};
use opentelemetry::propagation::TextMapPropagator;
pub use opentelemetry::trace::SpanContext;
use opentelemetry::trace::{
    Link, Span as _, SpanId, SpanKind, Status, TraceContextExt, TraceFlags, TraceId, TraceState,
    Tracer as _, TracerProvider as _,
};
use opentelemetry::{Context, KeyValue};
use opentelemetry_otlp::WithExportConfig;
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::propagation::TraceContextPropagator;
use opentelemetry_sdk::trace::{IdGenerator, RandomIdGenerator, SdkTracer, SdkTracerProvider};
use sqlx::PgPool;
use uuid::Uuid;

use crate::config::Config;
use crate::events::Events;
use crate::texts::Texts;

pub mod requests;
mod start;

pub use requests::Request;
pub use start::Stage as StartStage;

/// The runtime's tracer, or nothing when the deployment doesn't collect traces, and what's kept either way. Cheap to
/// clone.
#[derive(Clone, Default)]
pub struct Traces(Option<Arc<Inner>>, Arc<Kept>);

/// What's kept whether or not traces are collected, as the events about starts and turns are counted from it too.
#[derive(Default)]
struct Kept {
    /// Each session's start under way (`start`).
    starts: Mutex<HashMap<Uuid, start::Pending>>,
    /// Where starts and turns are counted, once [`Traces::count_in`] says.
    events: OnceLock<Events>,
}

struct Inner {
    tracer: SdkTracer,
    provider: SdkTracerProvider,
    /// Each session's running turn: its prompt span, and the agent traces it links to.
    turns: Mutex<HashMap<Uuid, Running>>,
    /// The span each session was started from, which its turns link to.
    started_from: Mutex<HashMap<Uuid, SpanContext>>,
    /// Each session's agent working with no turn running ([`Traces::agent_working`]).
    unprompted: Mutex<HashMap<Uuid, Unprompted>>,
    /// Each session's last turn, which the agent's work after it links to.
    last_turn: Mutex<HashMap<Uuid, SpanContext>>,
    /// Where the attributes of the session a span is about are read from.
    sessions: OnceLock<(PgPool, Arc<Texts>)>,
}

thread_local! {
    /// The ids the next span built on this thread takes, for a span whose context was worked out before it's written.
    static NEXT_IDS: Cell<Option<(TraceId, SpanId)>> = const { Cell::new(None) };
}

/// Random ids, unless [`NEXT_IDS`] says which.
#[derive(Debug, Default)]
struct Ids(RandomIdGenerator);

impl IdGenerator for Ids {
    fn new_trace_id(&self) -> TraceId {
        NEXT_IDS
            .get()
            .map_or_else(|| self.0.new_trace_id(), |(trace, _)| trace)
    }

    fn new_span_id(&self) -> SpanId {
        NEXT_IDS
            .get()
            .map_or_else(|| self.0.new_span_id(), |(_, span)| span)
    }
}

/// A tracer provider whose spans take the ids [`NEXT_IDS`] says.
fn builder() -> opentelemetry_sdk::trace::TracerProviderBuilder {
    SdkTracerProvider::builder().with_id_generator(Ids::default())
}

/// A span written after the fact, from `start` to `end`.
pub struct Written {
    pub name: &'static str,
    /// The span it's under, as a traceparent; with none, it's the root of a trace of its own.
    pub parent: Option<String>,
    /// Its own context, when that was worked out before it was written ([`autopilot_run`]).
    pub context: Option<SpanContext>,
    pub kind: SpanKind,
    /// The spans it links to.
    pub links: Vec<SpanContext>,
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    pub attributes: Vec<KeyValue>,
    /// What happened meanwhile: name, when, attributes.
    pub events: Vec<(&'static str, DateTime<Utc>, Vec<KeyValue>)>,
    /// Why what it covers failed, as its status; none leaves its status unset.
    pub error: Option<String>,
}

impl Written {
    pub fn new(name: &'static str, start: DateTime<Utc>, end: DateTime<Utc>) -> Self {
        Self {
            name,
            parent: None,
            context: None,
            kind: SpanKind::Internal,
            links: Vec::new(),
            start,
            end,
            attributes: Vec::new(),
            events: Vec::new(),
            error: None,
        }
    }

    pub fn attribute(mut self, key: &'static str, value: impl Into<opentelemetry::Value>) -> Self {
        self.attributes.push(KeyValue::new(key, value));
        self
    }
}

/// The context of autopilot run `run`'s span, worked out from its id: the sessions it starts link to it while it goes,
/// and it's written when the run stops.
pub fn autopilot_run(run: Uuid) -> SpanContext {
    context_of(run)
}

/// The context of UI connection `id`'s span on `/acp`, worked out from its id: the turns its prompts start link to it
/// while it's open, and it's written when it closes.
pub fn acp_connection(id: Uuid) -> SpanContext {
    context_of(id)
}

/// A span context whose ids are `id`'s bytes.
fn context_of(id: Uuid) -> SpanContext {
    let bytes = id.as_bytes();
    let mut span = [0; 8];
    span.copy_from_slice(&bytes[8..]);
    SpanContext::new(
        TraceId::from_bytes(*bytes),
        SpanId::from_bytes(span),
        TraceFlags::SAMPLED,
        false,
        TraceState::NONE,
    )
}

/// A span's context as a W3C `traceparent`.
pub fn traceparent_of(context: &SpanContext) -> Option<String> {
    traceparent(&Context::new().with_remote_span_context(context.clone()))
}

struct Running {
    turn: Context,
    prompt: Context,
    linked: HashSet<TraceId>,
}

/// The agent working without a prompt: since when, the turn it followed, and the agent traces seen meanwhile.
struct Unprompted {
    since: DateTime<Utc>,
    after: Option<SpanContext>,
    linked: Vec<SpanContext>,
}

impl Unprompted {
    fn written(self, how: &'static str, origin: Option<String>) -> Written {
        let end = Utc::now().max(self.since);
        let mut span = Written::new("sloppod.agent.background", self.since, end)
            .attribute("sloppod.agent.background.end", how);
        if let Some(origin) = origin {
            span = span.attribute("sloppod.agent.background.origin", origin);
        }
        span.links = self.after.into_iter().chain(self.linked).collect();
        span
    }
}

impl Traces {
    /// Starts the runtime's traces when the deployment collects traces; otherwise they're off.
    pub fn start(config: &Config) -> Self {
        let Some(url) = config
            .otlp
            .traces
            .as_deref()
            .map(str::trim)
            .filter(|url| !url.is_empty())
        else {
            return Self::default();
        };
        let exporter = match opentelemetry_otlp::SpanExporter::builder()
            .with_http()
            .with_endpoint(url)
            .with_timeout(Duration::from_secs(10))
            .build()
        {
            Ok(exporter) => exporter,
            Err(e) => {
                tracing::warn!(error = %e, "the runtime's traces are off: building their exporter");
                return Self::default();
            }
        };
        let mut resource = Resource::builder()
            .with_service_name("sloppod-runtime")
            .with_attribute(KeyValue::new("service.namespace", "sloppod"));
        if let Some(version) = &config.version {
            resource = resource.with_attribute(KeyValue::new("service.version", version.clone()));
        }
        Self::with_provider(
            builder()
                .with_resource(resource.build())
                .with_batch_exporter(exporter)
                .build(),
        )
    }

    fn with_provider(provider: SdkTracerProvider) -> Self {
        Self(
            Some(Arc::new(Inner {
                tracer: provider.tracer("sloppod"),
                provider,
                turns: Mutex::default(),
                started_from: Mutex::default(),
                unprompted: Mutex::default(),
                last_turn: Mutex::default(),
                sessions: OnceLock::new(),
            })),
            Arc::default(),
        )
    }

    /// Reads the attributes of the session a span is about ([`Traces::finished_about`]) from `db`.
    pub fn read_sessions_from(&self, db: PgPool, texts: Arc<Texts>) {
        if let Some(inner) = &self.0 {
            let _ = inner.sessions.set((db, texts));
        }
    }

    /// Counts sessions' starts and turns' ends in `events` (`sloppod.session.start`, `sloppod.turn.ended`), traces or
    /// not.
    pub fn count_in(&self, events: Events) {
        let _ = self.1.events.set(events);
    }

    fn emit(&self, session: Uuid, event: crate::events::Event) {
        if let Some(events) = self.1.events.get() {
            events.emit(session, event);
        }
    }

    /// Traces kept in memory, for tests to read.
    #[cfg(any(test, feature = "test-util"))]
    pub fn in_memory() -> (Self, opentelemetry_sdk::trace::InMemorySpanExporter) {
        let exporter = opentelemetry_sdk::trace::InMemorySpanExporter::default();
        let provider = builder().with_simple_exporter(exporter.clone()).build();
        (Self::with_provider(provider), exporter)
    }

    /// Learns which span each session was started from, as kept with it, e.g. after a restart.
    pub async fn restore(&self, db: &PgPool) {
        let Some(inner) = &self.0 else {
            return;
        };
        match crate::db::session_traces(db).await {
            Ok(rows) => {
                let mut started_from = inner.started_from.lock().unwrap();
                for (session, traceparent) in rows {
                    if let Some(context) = remote(&traceparent) {
                        started_from.insert(session, context);
                    }
                }
            }
            Err(e) => tracing::warn!(error = %e, "reading where sessions' traces start from"),
        }
    }

    /// Sends the spans still waiting to go, and stops the export: for a runtime that's stopping, whose provider
    /// would otherwise never be dropped, as the hub's callbacks hold the state it's in.
    pub async fn shutdown(&self) {
        let Some(inner) = self.0.clone() else {
            return;
        };
        // Turns still running end here, as stopped: a span ended after the provider stops is never sent. Their
        // agents carry on; ending a span again later does nothing.
        for running in inner.turns.lock().unwrap().values() {
            for context in [&running.prompt, &running.turn] {
                let span = context.span();
                span.set_attribute(KeyValue::new("sloppod.turn.end", "stopped"));
                span.end();
            }
        }
        // So does the agent's work without a prompt, with only the session's id: reading the rest takes a query.
        let unprompted: Vec<_> = inner.unprompted.lock().unwrap().drain().collect();
        for (session, stretch) in unprompted {
            self.write(
                stretch
                    .written("stopped", None)
                    .attribute("sloppod.session.id", session.to_string()),
            );
        }
        match tokio::task::spawn_blocking(move || inner.provider.shutdown()).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => tracing::warn!(error = %e, "sending the last of the runtime's traces"),
            Err(e) => tracing::warn!(error = %e, "sending the last of the runtime's traces"),
        }
    }

    /// Whether the deployment collects the runtime's traces.
    pub fn on(&self) -> bool {
        self.0.is_some()
    }

    /// Starts a turn of `session`: its trace, until the returned turn is dropped.
    pub fn turn(&self, session: Uuid) -> Turn {
        self.turn_from(session, Vec::new())
    }

    /// Starts a turn of `session` that its agent was running already when this runtime took the session over: after a
    /// restart, a hand-off or a lost link. It links to `stopped`, the prompt span (as a traceparent) the turn was sent
    /// under, whose turn ended `stopped` or `disconnected` while the agent's went on.
    pub fn resumed_turn(&self, session: Uuid, stopped: Option<&str>) -> Turn {
        let turn = self.turn(session);
        if let Some(context) = &turn.turn {
            let span = context.span();
            span.set_attribute(KeyValue::new("sloppod.turn.resumed", true));
            if let Some(stopped) = stopped.and_then(remote) {
                span.add_link(stopped, vec![KeyValue::new("sloppod.link", "resumed")]);
            }
        }
        turn
    }

    /// `session`'s agent works with no turn of the runtime's running, e.g. on a background task's end: a
    /// `sloppod.agent.background` span starts, unless one has.
    pub fn agent_working(&self, session: Uuid) {
        let Some(inner) = &self.0 else {
            return;
        };
        let after = inner.last_turn.lock().unwrap().get(&session).cloned();
        inner
            .unprompted
            .lock()
            .unwrap()
            .entry(session)
            .or_insert_with(|| Unprompted {
                since: Utc::now(),
                after,
                linked: Vec::new(),
            });
    }

    /// `session`'s agent stopped working without a prompt, `how`: `ended` with a result, which says what started it
    /// (`origin`) when the agent tells; `turn` as a turn starts; or its link or the session going. Writes its
    /// `sloppod.agent.background` span, if one started.
    pub fn agent_idle(&self, session: Uuid, how: &'static str, origin: Option<String>) {
        let Some(inner) = &self.0 else {
            return;
        };
        let stretch = inner.unprompted.lock().unwrap().remove(&session);
        if let Some(stretch) = stretch {
            self.finished_about(session, stretch.written(how, origin));
        }
    }

    /// Starts a turn of `session` that takes the prompts `senders` sent: a user's requests, or their UIs' connections.
    /// It links to each.
    pub fn turn_from(&self, session: Uuid, senders: Vec<SpanContext>) -> Turn {
        let Some(inner) = &self.0 else {
            return Turn {
                traces: self.clone(),
                session,
                turn: None,
                prompt: None,
                stamp: Arc::default(),
            };
        };
        let mut links: Vec<Link> = inner
            .started_from
            .lock()
            .unwrap()
            .get(&session)
            .map(|from| vec![Link::with_context(from.clone())])
            .unwrap_or_default();
        links.extend(
            senders
                .into_iter()
                .map(|from| Link::new(from, vec![KeyValue::new("sloppod.link", "prompt")], 0)),
        );
        let span = inner
            .tracer
            .span_builder("sloppod.turn")
            .with_kind(SpanKind::Internal)
            .with_attributes([KeyValue::new("sloppod.session.id", session.to_string())])
            .with_links(links)
            .start_with_context(&inner.tracer, &Context::new());
        let turn = Context::new().with_span(span);
        let stamp = Arc::new(Mutex::new(Stamp::default()));
        self.stamp_session(session, &turn, &stamp);
        Turn {
            traces: self.clone(),
            session,
            turn: Some(turn),
            prompt: None,
            stamp,
        }
    }

    /// A span of the runtime's receiving something `parent` sent, e.g. a UI's message under the user's action, that
    /// links to `links`.
    pub fn received(
        &self,
        name: &'static str,
        parent: &SpanContext,
        links: impl IntoIterator<Item = SpanContext>,
        attributes: Vec<KeyValue>,
    ) -> Span {
        let Some(inner) = &self.0 else {
            return Span(None);
        };
        let span = inner
            .tracer
            .span_builder(name)
            .with_kind(SpanKind::Server)
            .with_attributes(attributes)
            .with_links(links.into_iter().map(Link::with_context).collect())
            .start_with_context(
                &inner.tracer,
                &Context::new().with_remote_span_context(parent.clone()),
            );
        Span(Some(span))
    }

    /// The root of a trace of its own, linking to `links`: for work that outlives what started it.
    pub fn linked(
        &self,
        name: &'static str,
        links: impl IntoIterator<Item = SpanContext>,
        attributes: Vec<KeyValue>,
    ) -> Span {
        let Some(inner) = &self.0 else {
            return Span(None);
        };
        let span = inner
            .tracer
            .span_builder(name)
            .with_kind(SpanKind::Internal)
            .with_attributes(attributes)
            .with_links(links.into_iter().map(Link::with_context).collect())
            .start_with_context(&inner.tracer, &Context::new());
        Span(Some(span))
    }

    /// A span for something `session`'s agent asked of the runtime: under its running turn's prompt, linking to
    /// `agent`, the agent's own span that asked, when it said; under that span when no turn of the runtime's is
    /// running, e.g. one it lost track of across a restart.
    pub fn span(
        &self,
        name: &'static str,
        session: Uuid,
        agent: Option<&SpanContext>,
        attributes: Vec<KeyValue>,
    ) -> Span {
        let Some(inner) = &self.0 else {
            return Span(None);
        };
        if let Some(agent) = agent {
            self.agent_seen(session, agent);
        }
        let prompt = inner
            .turns
            .lock()
            .unwrap()
            .get(&session)
            .map(|running| running.prompt.clone());
        let mut attributes = attributes;
        attributes.push(KeyValue::new("sloppod.session.id", session.to_string()));
        let mut builder = inner
            .tracer
            .span_builder(name)
            .with_kind(SpanKind::Internal)
            .with_attributes(attributes);
        let parent = match (prompt, agent) {
            (Some(prompt), agent) => {
                builder = builder.with_links(
                    agent
                        .map(|agent| vec![Link::with_context(agent.clone())])
                        .unwrap_or_default(),
                );
                prompt
            }
            (None, Some(agent)) => Context::new().with_remote_span_context(agent.clone()),
            (None, None) => Context::new(),
        };
        Span(Some(builder.start_with_context(&inner.tracer, &parent)))
    }

    /// Notes that `session`'s agent works in the trace `agent` is in: its running turn's prompt links to it, once.
    pub fn agent_seen(&self, session: Uuid, agent: &SpanContext) {
        let Some(inner) = &self.0 else {
            return;
        };
        let mut turns = inner.turns.lock().unwrap();
        if let Some(running) = turns.get_mut(&session) {
            if running.linked.insert(agent.trace_id()) {
                running
                    .prompt
                    .span()
                    .add_link(agent.clone(), vec![KeyValue::new("sloppod.link", "agent")]);
            }
            return;
        }
        drop(turns);
        if let Some(stretch) = inner.unprompted.lock().unwrap().get_mut(&session)
            && !stretch
                .linked
                .iter()
                .any(|seen| seen.trace_id() == agent.trace_id())
        {
            stretch.linked.push(agent.clone());
        }
    }

    /// That `session` was started from `span`: its turns link to it.
    pub fn started_from(&self, session: Uuid, span: &Span) {
        if let (Some(inner), Some(context)) = (&self.0, span.context()) {
            inner.started_from.lock().unwrap().insert(session, context);
        }
    }

    /// The same, from a span as a traceparent, kept with the session so it holds across a restart.
    pub async fn keep_started_from(&self, db: &PgPool, session: Uuid, traceparent: &str) {
        let (Some(inner), Some(context)) = (&self.0, remote(traceparent)) else {
            return;
        };
        inner.started_from.lock().unwrap().insert(session, context);
        if let Err(e) = crate::db::set_session_trace(db, session, traceparent).await {
            tracing::warn!(%session, error = %e, "keeping the span a session was started from");
        }
    }

    /// A span written after the fact, from `start` to `end`, under the span `parent` names (as a traceparent).
    pub fn finished(
        &self,
        name: &'static str,
        parent: Option<&str>,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
        attributes: Vec<KeyValue>,
    ) {
        let mut span = Written::new(name, start, end);
        span.parent = parent.map(str::to_owned);
        span.attributes = attributes;
        self.write(span);
    }

    /// Writes `span`, which has ended.
    pub fn write(&self, span: Written) {
        let Some(inner) = &self.0 else {
            return;
        };
        let parent = span
            .parent
            .as_deref()
            .and_then(remote)
            .map(|parent| Context::new().with_remote_span_context(parent))
            .unwrap_or_default();
        NEXT_IDS.set(
            span.context
                .as_ref()
                .map(|context| (context.trace_id(), context.span_id())),
        );
        let mut written = inner
            .tracer
            .span_builder(span.name)
            .with_kind(span.kind)
            .with_links(span.links.into_iter().map(Link::with_context).collect())
            .with_start_time(SystemTime::from(span.start))
            .with_attributes(span.attributes)
            .start_with_context(&inner.tracer, &parent);
        NEXT_IDS.set(None);
        for (name, at, attributes) in span.events {
            written.add_event_with_timestamp(name, SystemTime::from(at), attributes);
        }
        if let Some(error) = span.error {
            written.set_status(Status::error(error));
        }
        written.end_with_timestamp(SystemTime::from(span.end));
    }

    /// Writes `span`, which has ended, under `session`'s running turn's prompt, or as a trace of its own when none is
    /// running here: another replica's turn isn't known to this one.
    pub fn finished_in_turn(&self, session: Uuid, mut span: Written) {
        let Some(inner) = &self.0 else {
            return;
        };
        span.parent = inner
            .turns
            .lock()
            .unwrap()
            .get(&session)
            .and_then(|running| traceparent(&running.prompt));
        span.attributes
            .push(KeyValue::new("sloppod.session.id", session.to_string()));
        self.write(span);
    }

    /// Writes `span`, about `session`: it carries the session's attributes, as events about it do (`crate::events`).
    /// In the background, as reading them takes a query.
    pub fn finished_about(&self, session: Uuid, mut span: Written) {
        let Some(inner) = self.0.clone() else {
            return;
        };
        let traces = self.clone();
        tokio::spawn(async move {
            let attributes = match inner.sessions.get() {
                Some((db, texts)) => crate::telemetry::session_attributes(db, session, texts).await,
                None => vec![("sloppod.session.id".to_owned(), session.to_string())],
            };
            span.attributes.extend(
                attributes
                    .into_iter()
                    .map(|(key, value)| KeyValue::new(key, value)),
            );
            traces.write(span);
        });
    }

    /// Stamps a turn's spans with its session's attributes (kind, agent, model, work items, …), as the spans about the
    /// session have them: read in the background, as that takes a query, and set on the turn and, once it starts or if
    /// it has, its prompt.
    fn stamp_session(&self, session: Uuid, turn: &Context, stamp: &Arc<Mutex<Stamp>>) {
        let Some(inner) = &self.0 else {
            return;
        };
        let (Some((db, texts)), Ok(runtime)) =
            (inner.sessions.get(), tokio::runtime::Handle::try_current())
        else {
            return;
        };
        let (db, texts, turn, stamp) = (db.clone(), texts.clone(), turn.clone(), stamp.clone());
        runtime.spawn(async move {
            let attributes: Vec<KeyValue> =
                crate::telemetry::session_attributes(&db, session, &texts)
                    .await
                    .into_iter()
                    .filter(|(key, _)| key != "sloppod.session.id")
                    .map(|(key, value)| KeyValue::new(key, value))
                    .collect();
            let mut stamp = stamp.lock().unwrap();
            for context in [Some(&turn), stamp.prompt.as_ref()].into_iter().flatten() {
                context.span().set_attributes(attributes.clone());
            }
            stamp.attributes = Some(attributes);
        });
    }

    fn running(&self, session: Uuid, turn: &Context, prompt: &Context) {
        if let Some(inner) = &self.0 {
            inner.turns.lock().unwrap().insert(
                session,
                Running {
                    turn: turn.clone(),
                    prompt: prompt.clone(),
                    linked: HashSet::new(),
                },
            );
        }
    }

    /// Forgets `session`'s running turn, if it's still the one `prompt` is the prompt of.
    fn ran(&self, session: Uuid, prompt: &Context) {
        if let Some(inner) = &self.0 {
            let mut turns = inner.turns.lock().unwrap();
            if turns.get(&session).is_some_and(|running| {
                running.prompt.span().span_context().span_id()
                    == prompt.span().span_context().span_id()
            }) && let Some(running) = turns.remove(&session)
            {
                inner
                    .last_turn
                    .lock()
                    .unwrap()
                    .insert(session, running.turn.span().span_context().clone());
            }
        }
    }
}

/// A turn's trace, which ends when this is dropped.
#[derive(Default)]
pub struct Turn {
    traces: Traces,
    session: Uuid,
    turn: Option<Context>,
    prompt: Option<Context>,
    stamp: Arc<Mutex<Stamp>>,
}

/// The session's attributes for a turn's spans, once read, and its prompt span, once started: kept together, so the
/// prompt gets them whichever comes first.
#[derive(Default)]
struct Stamp {
    attributes: Option<Vec<KeyValue>>,
    prompt: Option<Context>,
}

impl Turn {
    /// Starts the agent's work on the prompt: what's asked of the runtime meanwhile goes under it. Returns its
    /// context, as the `traceparent` to send the agent.
    pub fn send(&mut self) -> Option<String> {
        self.traces.turn_began(self.session);
        self.traces.agent_idle(self.session, "turn", None);
        let (Some(inner), Some(turn)) = (&self.traces.0, &self.turn) else {
            return None;
        };
        let mut stamp = self.stamp.lock().unwrap();
        let mut attributes = vec![KeyValue::new(
            "sloppod.session.id",
            self.session.to_string(),
        )];
        attributes.extend(stamp.attributes.iter().flatten().cloned());
        let span = inner
            .tracer
            .span_builder("sloppod.prompt")
            .with_kind(SpanKind::Client)
            .with_attributes(attributes)
            .start_with_context(&inner.tracer, turn);
        let prompt = turn.with_span(span);
        stamp.prompt = Some(prompt.clone());
        drop(stamp);
        self.traces.running(self.session, turn, &prompt);
        let traceparent = traceparent(&prompt);
        self.prompt = Some(prompt);
        traceparent
    }

    /// How the turn ended: `ended`, `cancelled`, `limited`, `failed` (with the error) or `unsent`.
    pub fn end(&mut self, how: &str, error: Option<&str>) {
        self.traces
            .emit(self.session, crate::events::turn_ended(how));
        for context in [&self.prompt, &self.turn].into_iter().flatten() {
            let span = context.span();
            span.set_attribute(KeyValue::new("sloppod.turn.end", how.to_owned()));
            if let Some(error) = error {
                span.set_status(Status::error(error.to_owned()));
            }
        }
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        if let Some(prompt) = self.prompt.take() {
            self.traces.ran(self.session, &prompt);
            prompt.span().end();
        }
        if let Some(turn) = self.turn.take() {
            turn.span().end();
        }
    }
}

/// A span of the runtime's, or nothing when traces are off; it ends when dropped.
pub struct Span(Option<opentelemetry_sdk::trace::Span>);

impl Span {
    pub fn set_attribute(&mut self, attribute: KeyValue) {
        if let Some(span) = &mut self.0 {
            span.set_attribute(attribute);
        }
    }

    pub fn fail(&mut self, error: impl Into<String>) {
        if let Some(span) = &mut self.0 {
            span.set_status(Status::error(error.into()));
        }
    }

    fn context(&self) -> Option<SpanContext> {
        self.0.as_ref().map(|span| span.span_context().clone())
    }

    /// Its context as a W3C `traceparent`, to keep or to send on.
    pub fn traceparent(&self) -> Option<String> {
        traceparent(&Context::new().with_remote_span_context(self.context()?))
    }
}

/// `context`'s span as a W3C `traceparent`.
fn traceparent(context: &Context) -> Option<String> {
    let mut carrier = HashMap::new();
    TraceContextPropagator::new().inject_context(context, &mut carrier);
    carrier.remove("traceparent")
}

/// The span a W3C `traceparent` names, if it's a valid one.
pub fn remote(traceparent: &str) -> Option<SpanContext> {
    let carrier = HashMap::from([("traceparent".to_owned(), traceparent.trim().to_owned())]);
    let context = TraceContextPropagator::new().extract(&carrier);
    let span = context.span().span_context().clone();
    span.is_valid().then_some(span)
}

/// The caller's span, from a request's `traceparent` header.
pub fn from_headers(headers: &axum::http::HeaderMap) -> Option<SpanContext> {
    headers
        .get("traceparent")
        .and_then(|value| value.to_str().ok())
        .and_then(remote)
}

#[cfg(test)]
mod tests {
    use opentelemetry_sdk::trace::SpanData;

    use super::*;

    fn named<'a>(spans: &'a [SpanData], name: &str) -> &'a SpanData {
        spans
            .iter()
            .find(|span| span.name == name)
            .unwrap_or_else(|| panic!("no {name} span"))
    }

    fn value_of(span: &SpanData, key: &str) -> Option<String> {
        span.attributes
            .iter()
            .find(|kv| kv.key.as_str() == key)
            .map(|kv| kv.value.to_string())
    }

    /// A turn's spans say which session they're of, as the spans about it do: its kind, agent, model and work items,
    /// read in the background, whether that's done before the prompt starts or after.
    #[sqlx::test(migrator = "crate::db::MIGRATOR")]
    async fn a_turn_says_which_kind_of_session_agent_and_model_it_is(db: PgPool) {
        let (session, item) = crate::events::test_util::session_on_an_item(&db).await;
        let (traces, exporter) = Traces::in_memory();
        traces.read_sessions_from(db, Arc::new(Texts::default()));
        for wait in [true, false] {
            let mut turn = traces.turn(session);
            if wait {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            turn.send();
            tokio::time::sleep(Duration::from_millis(200)).await;
            drop(turn);
        }
        let spans = exporter.get_finished_spans().unwrap();
        let stamped: Vec<_> = spans
            .iter()
            .filter(|s| s.name == "sloppod.turn" || s.name == "sloppod.prompt")
            .collect();
        assert_eq!(stamped.len(), 4);
        for span in stamped {
            let attributes: Vec<_> = span
                .attributes
                .iter()
                .filter(|kv| kv.key.as_str() == "sloppod.session.id")
                .collect();
            assert_eq!(attributes.len(), 1, "{}: the id once", span.name);
            assert_eq!(
                value_of(span, "sloppod.session.kind").as_deref(),
                Some("work")
            );
            assert_eq!(
                value_of(span, "sloppod.agent").as_deref(),
                Some("claude-code")
            );
            assert_eq!(
                value_of(span, "sloppod.model").as_deref(),
                Some("claude-opus")
            );
            assert_eq!(
                value_of(span, "sloppod.work_items"),
                Some(item.to_string()),
                "{}",
                span.name
            );
        }
    }

    #[test]
    fn a_turn_is_a_trace_with_what_the_agent_asked_for_under_its_prompt() {
        let (traces, exporter) = Traces::in_memory();
        let session = Uuid::now_v7();
        let agent = remote("00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01").unwrap();
        let mut turn = traces.turn(session);
        let sent = turn.send().unwrap();
        let mut proposal = traces.span(
            "sloppod.proposal",
            session,
            Some(&agent),
            vec![KeyValue::new("sloppod.proposal.kind", "github.pr.create")],
        );
        proposal.set_attribute(KeyValue::new("sloppod.proposal.id", "p"));
        drop(proposal);
        // Seen again, it's linked once.
        traces.agent_seen(session, &agent);
        turn.end("ended", None);
        drop(turn);

        let spans = exporter.get_finished_spans().unwrap();
        let (root, prompt, proposal) = (
            named(&spans, "sloppod.turn"),
            named(&spans, "sloppod.prompt"),
            named(&spans, "sloppod.proposal"),
        );
        assert_eq!(root.parent_span_id, opentelemetry::trace::SpanId::INVALID);
        assert_eq!(prompt.parent_span_id, root.span_context.span_id());
        assert_eq!(proposal.parent_span_id, prompt.span_context.span_id());
        for span in [prompt, proposal] {
            assert_eq!(span.span_context.trace_id(), root.span_context.trace_id());
        }
        assert_eq!(
            sent,
            format!(
                "00-{}-{}-01",
                prompt.span_context.trace_id(),
                prompt.span_context.span_id()
            )
        );
        let linked: Vec<_> = prompt
            .links
            .iter()
            .map(|link| link.span_context.trace_id())
            .collect();
        assert_eq!(linked, [agent.trace_id()]);
        assert_eq!(proposal.links.links[0].span_context, agent);
        assert!(
            root.attributes
                .contains(&KeyValue::new("sloppod.turn.end", "ended"))
        );
        // The turn is over: what the agent asks now isn't under it.
        let after = traces.span("sloppod.proposal", session, None, vec![]);
        assert_ne!(
            after.context().unwrap().trace_id(),
            root.span_context.trace_id()
        );
    }

    #[test]
    fn a_span_written_in_a_turn_is_under_its_prompt() {
        let (traces, exporter) = Traces::in_memory();
        let session = Uuid::now_v7();
        let mut turn = traces.turn(session);
        turn.send();
        let now = Utc::now();
        traces.finished_in_turn(session, Written::new("sloppod.authz.check", now, now));
        turn.end("ended", None);
        drop(turn);
        // With no turn running, it's a trace of its own.
        traces.finished_in_turn(session, Written::new("sloppod.later", now, now));

        let spans = exporter.get_finished_spans().unwrap();
        let (prompt, check, later) = (
            named(&spans, "sloppod.prompt"),
            named(&spans, "sloppod.authz.check"),
            named(&spans, "sloppod.later"),
        );
        assert_eq!(check.parent_span_id, prompt.span_context.span_id());
        assert_eq!(
            check.span_context.trace_id(),
            prompt.span_context.trace_id()
        );
        assert!(
            check
                .attributes
                .contains(&KeyValue::new("sloppod.session.id", session.to_string()))
        );
        assert_eq!(later.parent_span_id, opentelemetry::trace::SpanId::INVALID);
    }

    #[test]
    fn a_sub_sessions_turns_link_to_its_spawn() {
        let (traces, exporter) = Traces::in_memory();
        let (parent, child) = (Uuid::now_v7(), Uuid::now_v7());
        let mut turn = traces.turn(parent);
        turn.send();
        let spawn = traces.span("sloppod.spawn", parent, None, vec![]);
        traces.started_from(child, &spawn);
        let spawned = spawn.context().unwrap();
        drop(spawn);
        drop(turn);
        drop(traces.turn(child));

        let spans = exporter.get_finished_spans().unwrap();
        let child_turn = spans
            .iter()
            .find(|span| {
                span.name == "sloppod.turn"
                    && span
                        .attributes
                        .contains(&KeyValue::new("sloppod.session.id", child.to_string()))
            })
            .unwrap();
        assert_ne!(child_turn.span_context.trace_id(), spawned.trace_id());
        assert_eq!(child_turn.links.links[0].span_context, spawned);
    }

    #[test]
    fn a_review_round_is_written_under_its_proposal() {
        let (traces, exporter) = Traces::in_memory();
        let parent = "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01";
        let start = Utc::now() - chrono::Duration::minutes(5);
        traces.finished(
            "sloppod.review_round",
            Some(parent),
            start,
            Utc::now(),
            vec![],
        );
        let spans = exporter.get_finished_spans().unwrap();
        let round = named(&spans, "sloppod.review_round");
        assert_eq!(round.parent_span_id, remote(parent).unwrap().span_id());
        assert_eq!(round.start_time, SystemTime::from(start));
    }

    #[test]
    fn a_run_is_written_with_the_context_its_sessions_link_to() {
        let (traces, exporter) = Traces::in_memory();
        let run = Uuid::now_v7();
        let context = autopilot_run(run);
        let session = Uuid::now_v7();
        // As `keep_started_from` has it, less the database.
        let started_from = remote(&traceparent_of(&context).unwrap()).unwrap();
        traces
            .0
            .as_ref()
            .unwrap()
            .started_from
            .lock()
            .unwrap()
            .insert(session, started_from);
        drop(traces.turn(session));
        let start = Utc::now() - chrono::Duration::hours(3);
        let mut span = Written::new("sloppod.autopilot.run", start, Utc::now())
            .attribute("sloppod.autopilot.end", "done");
        span.context = Some(context.clone());
        span.events.push((
            "sloppod.autopilot.session",
            start + chrono::Duration::minutes(1),
            vec![KeyValue::new("sloppod.session.id", session.to_string())],
        ));
        traces.write(span);
        // What's built next has ids of its own again.
        drop(traces.turn(Uuid::now_v7()));

        let spans = exporter.get_finished_spans().unwrap();
        let written = named(&spans, "sloppod.autopilot.run");
        assert_eq!(written.span_context.trace_id(), context.trace_id());
        assert_eq!(written.span_context.span_id(), context.span_id());
        assert_eq!(written.parent_span_id, SpanId::INVALID);
        assert_eq!(written.start_time, SystemTime::from(start));
        assert_eq!(written.events.events[0].name, "sloppod.autopilot.session");
        let turns: Vec<_> = spans
            .iter()
            .filter(|span| span.name == "sloppod.turn")
            .collect();
        assert_eq!(
            turns[0].links.links[0].span_context.span_id(),
            context.span_id()
        );
        assert_ne!(turns[1].span_context.trace_id(), context.trace_id());
        assert_ne!(turns[1].span_context.span_id(), context.span_id());
    }

    #[tokio::test]
    async fn a_span_about_a_session_carries_its_id() {
        let (traces, exporter) = Traces::in_memory();
        let session = Uuid::now_v7();
        traces.finished_about(
            session,
            Written::new("sloppod.question", Utc::now(), Utc::now())
                .attribute("sloppod.question.end", "answered"),
        );
        for _ in 0..100 {
            if !exporter.get_finished_spans().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let spans = exporter.get_finished_spans().unwrap();
        let question = named(&spans, "sloppod.question");
        assert!(
            question
                .attributes
                .contains(&KeyValue::new("sloppod.session.id", session.to_string()))
        );
    }

    /// Waits for the span named `name` that `finished_about` writes in the background.
    async fn written(
        exporter: &opentelemetry_sdk::trace::InMemorySpanExporter,
        name: &str,
    ) -> Vec<SpanData> {
        for _ in 0..100 {
            let spans = exporter.get_finished_spans().unwrap();
            if spans.iter().any(|span| span.name == name) {
                return spans;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("no {name} span");
    }

    #[tokio::test]
    async fn the_agent_working_without_a_prompt_is_a_span_after_its_turn() {
        let (traces, exporter) = Traces::in_memory();
        let session = Uuid::now_v7();
        let agent = remote("00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01").unwrap();
        // With no work since, a result ends nothing.
        traces.agent_idle(session, "ended", None);
        let mut turn = traces.turn(session);
        turn.send();
        turn.end("ended", None);
        drop(turn);
        traces.agent_working(session);
        traces.agent_working(session);
        traces.agent_seen(session, &agent);
        traces.agent_seen(session, &agent);
        traces.agent_idle(session, "ended", Some("task-notification".into()));

        let spans = written(&exporter, "sloppod.agent.background").await;
        let background: Vec<_> = spans
            .iter()
            .filter(|span| span.name == "sloppod.agent.background")
            .collect();
        assert_eq!(background.len(), 1);
        let (background, turn) = (background[0], named(&spans, "sloppod.turn"));
        assert_ne!(
            background.span_context.trace_id(),
            turn.span_context.trace_id()
        );
        let linked: Vec<_> = background
            .links
            .links
            .iter()
            .map(|link| link.span_context.clone())
            .collect();
        assert_eq!(linked, [turn.span_context.clone(), agent]);
        for attribute in [
            KeyValue::new("sloppod.agent.background.end", "ended"),
            KeyValue::new("sloppod.agent.background.origin", "task-notification"),
            KeyValue::new("sloppod.session.id", session.to_string()),
        ] {
            assert!(background.attributes.contains(&attribute), "{attribute:?}");
        }
    }

    #[tokio::test]
    async fn a_turn_starting_ends_the_agents_work_without_a_prompt() {
        let (traces, exporter) = Traces::in_memory();
        let session = Uuid::now_v7();
        traces.agent_working(session);
        let mut turn = traces.turn(session);
        turn.send();
        let spans = written(&exporter, "sloppod.agent.background").await;
        assert!(
            named(&spans, "sloppod.agent.background")
                .attributes
                .contains(&KeyValue::new("sloppod.agent.background.end", "turn"))
        );
    }

    #[test]
    fn a_resumed_turn_links_to_the_prompt_it_was_sent_under() {
        let (traces, exporter) = Traces::in_memory();
        let session = Uuid::now_v7();
        let stopped = "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01";
        let mut turn = traces.resumed_turn(session, Some(stopped));
        turn.send();
        turn.end("ended", None);
        drop(turn);
        let spans = exporter.get_finished_spans().unwrap();
        let turn = named(&spans, "sloppod.turn");
        assert!(
            turn.attributes
                .contains(&KeyValue::new("sloppod.turn.resumed", true))
        );
        assert_eq!(turn.links.links[0].span_context, remote(stopped).unwrap());
        assert!(
            turn.links.links[0]
                .attributes
                .contains(&KeyValue::new("sloppod.link", "resumed"))
        );
    }

    /// Keeps the names of the spans exported, which the in-memory exporter forgets on shutdown.
    #[derive(Debug, Clone, Default)]
    struct Names(Arc<Mutex<Vec<String>>>);

    impl opentelemetry_sdk::trace::SpanExporter for Names {
        async fn export(&self, batch: Vec<SpanData>) -> opentelemetry_sdk::error::OTelSdkResult {
            let mut names = self.0.lock().unwrap();
            names.extend(batch.into_iter().map(|span| span.name.into_owned()));
            Ok(())
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn spans_still_waiting_go_when_the_runtime_stops() {
        let names = Names::default();
        let traces = Traces::with_provider(
            SdkTracerProvider::builder()
                .with_batch_exporter(names.clone())
                .build(),
        );
        let mut ended = traces.turn(Uuid::now_v7());
        ended.send();
        drop(ended);
        // Its agent is still at work when the runtime stops.
        let mut running = traces.turn(Uuid::now_v7());
        running.send();
        // So is another agent working without a prompt.
        traces.agent_working(Uuid::now_v7());
        // A batch goes every few seconds; these haven't yet.
        assert!(names.0.lock().unwrap().is_empty());
        traces.shutdown().await;
        let mut sent = names.0.lock().unwrap().clone();
        sent.sort();
        assert_eq!(
            sent,
            [
                "sloppod.agent.background",
                "sloppod.prompt",
                "sloppod.prompt",
                "sloppod.turn",
                "sloppod.turn"
            ]
        );
        running.end("ended", None);
        drop(running);
    }

    #[test]
    fn nothing_is_traced_when_traces_are_off() {
        let traces = Traces::default();
        let mut turn = traces.turn(Uuid::now_v7());
        assert_eq!(turn.send(), None);
        assert_eq!(
            traces
                .span("sloppod.proposal", Uuid::now_v7(), None, vec![])
                .traceparent(),
            None
        );
    }
}
