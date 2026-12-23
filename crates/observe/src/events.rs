//! What only sloppod knows, as it happens (#487): turn-end judgements, proposals and their reviews, pull requests'
//! checks and merges, sub-sessions' reports, and sessions parking, waking, restarting, waiting for room and growing
//! their volumes, starting and waking and where that spent its time, turns ending, autopilot's pacing at each pass, and
//! accounts' quota windows starting over and their limits starting and ending, accounts their providers came to refuse
//! or take again, requests from sessions the authorizer refused, sessions' calls to sloppod's own tools, and the
//! runtime starting. Each is an OTel log event to where the deployment collects logs, carrying the attributes of the
//! session it's about (the same keys its agent's telemetry has), and a count in `sloppod.events` to where it collects
//! metrics, by the event's name and its few-valued attributes. Postgres keeps proposals, reviews and transcripts
//! already, so nothing here is stored twice.

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use opentelemetry::logs::{AnyValue, LogRecord, Logger, LoggerProvider, Severity};
use opentelemetry::metrics::{Counter, Histogram, MeterProvider};
use opentelemetry::{KeyValue, Value};
use opentelemetry_otlp::WithExportConfig;
use opentelemetry_sdk::logs::{SdkLogger, SdkLoggerProvider};
use opentelemetry_sdk::metrics::SdkMeterProvider;
use serde_json::Value as Json;
use sqlx::PgPool;
use uuid::Uuid;

use crate::config::Config;
use crate::telemetry::Signal;
use crate::texts::{Text, Texts};

/// The session attributes that have few values, which the count carries too. The session's id, parent and work items
/// stay in the log event.
const COUNTED: [&str; 4] = [
    "sloppod.session.owner",
    "sloppod.session.kind",
    "sloppod.agent",
    "sloppod.model",
];

/// One thing that happened to a session.
#[derive(Debug, Clone)]
pub struct Event {
    name: &'static str,
    /// Attributes with few values, on the count as well as the event.
    labels: Vec<KeyValue>,
    /// The rest, on the event only.
    details: Vec<KeyValue>,
    /// How long what it ends took, recorded in `sloppod.event.duration` too.
    seconds: Option<f64>,
    /// The text whose version it says something about, named on it as a label.
    text: Option<Text>,
    /// The stages of a session's start, each by who timed it and in seconds, recorded in
    /// `sloppod.session.start.stage`.
    stages: Vec<(String, &'static str, f64)>,
    /// Counted by its session too, in `sloppod.session.start_failures`, whose many series stay out of
    /// `sloppod.events`'s.
    by_session: bool,
}

impl Event {
    pub fn new(name: &'static str) -> Self {
        Self {
            name,
            labels: Vec::new(),
            details: Vec::new(),
            seconds: None,
            text: None,
            stages: Vec::new(),
            by_session: false,
        }
    }

    pub fn label(mut self, key: &'static str, value: impl Into<Value>) -> Self {
        self.labels.push(KeyValue::new(key, value));
        self
    }

    pub fn detail(mut self, key: &'static str, value: impl Into<Value>) -> Self {
        self.details.push(KeyValue::new(key, value));
        self
    }

    /// Its labels and details, by key.
    #[cfg(any(test, feature = "test-util"))]
    pub fn attributes(&self) -> std::collections::HashMap<String, Value> {
        self.labels
            .iter()
            .chain(&self.details)
            .map(|kv| (kv.key.to_string(), kv.value.clone()))
            .collect()
    }

    /// A detail that's left out when there's none.
    pub fn maybe(self, key: &'static str, value: Option<impl Into<Value>>) -> Self {
        match value {
            Some(value) => self.detail(key, value),
            None => self,
        }
    }

    fn about(mut self, text: Text) -> Self {
        self.text = Some(text);
        self
    }

    fn took(mut self, took: chrono::Duration) -> Self {
        self.seconds = Some(took.num_milliseconds().max(0) as f64 / 1000.0);
        self
    }
}

/// A work session's turn-end judgement (ADR 26): `ok` is whether its last message stands, `None` when the judgement
/// failed; `nudged`, whether a notice went out for it.
pub fn judged(ok: Option<bool>, nudged: bool, sub_session_task: bool) -> Event {
    let verdict = match ok {
        Some(true) => "ok",
        Some(false) => "nothing_running",
        None => "failed",
    };
    Event::new("sloppod.turn_end.judged")
        .about(Text::Judge)
        .label("sloppod.judgement.verdict", verdict)
        .label("sloppod.judgement.nudged", nudged)
        .detail("sloppod.judgement.sub_session_task", sub_session_task)
}

/// The runtime cancelled a turn because it stayed silent after its last model call (#633), the agent never having
/// answered it: `cancel` is `answered`, the turn having ended with it, or `unanswered` a minute on.
pub fn turn_force_settled(silent: std::time::Duration, cancel: &'static str) -> Event {
    Event::new("sloppod.turn.force_settled")
        .label("sloppod.turn.cancel", cancel)
        .detail("sloppod.turn.silent_seconds", silent.as_secs() as i64)
}

/// How the agent answered a turn-end notice: whether the turn that answered it left commands running.
pub fn answered(started: bool) -> Event {
    Event::new("sloppod.turn_end.answered")
        .about(Text::Judge)
        .label(
            "sloppod.judgement.answer",
            if started {
                "started"
            } else {
                "nothing_started"
            },
        )
}

/// A work session reminded at a turn's end to check that its undecided proposals still stand, after the turn pushed or
/// proposed something else (`because`: `pushed`, `proposed`).
pub fn proposals_reminded(because: &'static str, proposals: usize) -> Event {
    Event::new("sloppod.turn_end.proposals_reminded")
        .about(Text::Judge)
        .label("sloppod.reminder.because", because)
        .detail("sloppod.reminder.proposals", proposals as i64)
}

/// A proposal made, and whether it goes to review first.
pub fn proposal_made(id: Uuid, kind: &str, reviewed: bool) -> Event {
    Event::new("sloppod.proposal.made")
        .label("sloppod.proposal.kind", kind.to_owned())
        .label("sloppod.proposal.reviewed", reviewed)
        .detail("sloppod.proposal.id", id.to_string())
}

/// A review round's verdict (`pass`, `changes`, or `stalled` for one given up on), with its findings by severity.
pub fn proposal_reviewed(
    id: Uuid,
    kind: &str,
    round: i32,
    verdict: &str,
    findings: &[Json],
) -> Event {
    let count = |severity: &str| {
        findings
            .iter()
            .filter(|f| f["severity"] == severity)
            .count() as i64
    };
    Event::new("sloppod.proposal.reviewed")
        .about(Text::Review)
        .label("sloppod.proposal.kind", kind.to_owned())
        .label("sloppod.review.verdict", verdict.to_owned())
        .label("sloppod.review.round", i64::from(round))
        .detail("sloppod.proposal.id", id.to_string())
        .detail("sloppod.review.findings.p0", count("p0"))
        .detail("sloppod.review.findings.p1", count("p1"))
        .detail("sloppod.review.findings.p2", count("p2"))
}

/// A proposal decided, by whom (`user`, `standing_approval` or `sloppod`), `took` after it was made.
pub fn proposal_decided(
    id: Uuid,
    kind: &str,
    approved: bool,
    decided_by: &str,
    took: chrono::Duration,
) -> Event {
    let by = if decided_by == "sloppod" {
        "sloppod"
    } else if decided_by.starts_with("standing-approval:") {
        "standing_approval"
    } else {
        "user"
    };
    Event::new("sloppod.proposal.decided")
        .label("sloppod.proposal.kind", kind.to_owned())
        .label(
            "sloppod.proposal.decision",
            if approved { "approved" } else { "rejected" },
        )
        .label("sloppod.proposal.decided_by", by)
        .detail("sloppod.proposal.id", id.to_string())
        .took(took)
}

/// An approved proposal carried out, or failing to be.
pub fn proposal_carried_out(id: Uuid, kind: &str, ok: bool) -> Event {
    Event::new("sloppod.proposal.carried_out")
        .label("sloppod.proposal.kind", kind.to_owned())
        .label(
            "sloppod.proposal.outcome",
            if ok { "executed" } else { "failed" },
        )
        .detail("sloppod.proposal.id", id.to_string())
}

/// A pull request's checks settled: `passed`, `failed`, or `flaky` for passing on the commit they failed on.
pub fn checks(repo: &str, number: i64, result: &'static str) -> Event {
    Event::new("sloppod.pull_request.checks")
        .label("sloppod.checks.result", result)
        .label("sloppod.repo", repo.to_owned())
        .detail("sloppod.pull_request.number", number)
}

/// A pull request merged or closed, `took` after it was proposed.
pub fn pull_request_ended(repo: &str, number: i64, merged: bool, took: chrono::Duration) -> Event {
    let name = if merged {
        "sloppod.pull_request.merged"
    } else {
        "sloppod.pull_request.closed"
    };
    Event::new(name)
        .label("sloppod.repo", repo.to_owned())
        .detail("sloppod.pull_request.number", number)
        .took(took)
}

/// A sub-session reported its task done, `took` after it was spawned: how its review ended (`pass`, `changes`,
/// `stalled` or `none`) after how many rounds, and whether it has commits to hand over.
pub fn sub_session_reported(
    verdict: &str,
    rounds: usize,
    has_commits: bool,
    took: chrono::Duration,
) -> Event {
    Event::new("sloppod.sub_session.reported")
        .about(Text::Review)
        .label("sloppod.review.verdict", verdict.to_owned())
        .label("sloppod.report.has_commits", has_commits)
        .detail("sloppod.review.rounds", rounds as i64)
        .took(took)
}

/// A session parked: its pod ended.
pub fn parked(why: &str) -> Event {
    Event::new("sloppod.session.parked").label("sloppod.park.why", why.to_owned())
}

/// A parked session archived (ADR 25): its pod, volume, keys and policy removed.
pub fn archived() -> Event {
    Event::new("sloppod.session.archived")
}

/// A parked session woken; `news` when it's for news it has to act on, to park again once it has.
pub fn woken(why: &str, news: bool) -> Event {
    Event::new("sloppod.session.woken")
        .label("sloppod.wake.why", why.to_owned())
        .label("sloppod.wake.news", news)
}

/// A session's start or wake ended, `took` after it was asked for: `kind` is `new` or `wake`, `why` what it was
/// for (`started`, or why it was woken), `end` how it ended (`turn` as its first turn was sent, `ready` with nothing to
/// run, `failed`, `parked` or `stopped` first, `placed_again` by another start), and `stages` where it spent its time:
/// each stage's name, who timed it (`runtime`, `supervisor`) and its seconds.
pub fn session_start(
    kind: &'static str,
    why: &str,
    end: &'static str,
    took: chrono::Duration,
    stages: Vec<(String, &'static str, f64)>,
) -> Event {
    let mut event = Event::new("sloppod.session.start")
        .label("sloppod.start.kind", kind)
        .label("sloppod.wake.why", why.to_owned())
        .label("sloppod.start.end", end)
        .took(took);
    event.stages = stages;
    event
}

/// Starting or waking a session failed `at`: `runtime` (before its pod came up: what it was asked with, waking it from
/// the archive, or placing its pod; it ends the start), or in the pod, where it
/// may be tried again: `supervisor` (preparing the pod or spawning the agent), `launch` (what to launch), `agent` (the
/// agent's session). Each failure is counted, retries too, and by its session as well, so one that keeps failing stands
/// out.
pub fn start_failed(at: &'static str) -> Event {
    let mut event = Event::new("sloppod.session.start_failed").label("sloppod.start.failed_at", at);
    event.by_session = true;
    event
}

/// A turn ended, `how`: `ended`, `cancelled`, `limited`, `failed`, `force_settled`, `disconnected` or `unsent`.
pub fn turn_ended(how: &str) -> Event {
    Event::new("sloppod.turn.ended").label("sloppod.turn.end", how.to_owned())
}

/// A session's wait (#72): `set`, how it ended (`time`, `event`, `check`, `check_failed`, `stopped`, `ended`, `archived`), or a
/// run of its check (`check_ran`, `check_failed_run`).
pub fn wait(what: &str) -> Event {
    Event::new("sloppod.session.wait").label("sloppod.wait.what", what.to_owned())
}

/// A session's agent or pod started again: `what` is `agent` or `pod`.
pub fn restarted(what: &'static str, why: &'static str) -> Event {
    Event::new("sloppod.session.restarted")
        .label("sloppod.restart.what", what)
        .label("sloppod.restart.why", why)
}

/// A session's pod the cluster can't place, now long enough to say so: `short_of` the resources it waits for room
/// of, none when it waits for something else, said in `reason`.
pub fn unschedulable(short_of: &[String], reason: String) -> Event {
    Event::new("sloppod.session.unschedulable")
        .label("sloppod.room.short_of", short_of.join(","))
        .detail("sloppod.room.reason", reason)
}

/// The kernel ran out of memory in a session's pod (ADR 39): `kind` is `memory.events`' `oom` (it hit its limit with
/// nothing left to reclaim) or `oom_kill` (it killed a process for it), `count` how many since the last reading; or
/// `container`, once, for the kubelet's report of the whole container OOM-killed, which its supervisor didn't outlive.
pub fn out_of_memory(kind: &'static str, count: u64) -> Event {
    Event::new("sloppod.session.out_of_memory")
        .label("sloppod.memory.kind", kind)
        .detail("sloppod.memory.count", count as i64)
}

/// A resize of a session pod's memory (ADR 39), from and to in bytes: `direction` is `grow`, `shrink` or `withdraw`
/// (a growth the node couldn't fit given up as the session went idle); `outcome` is `asked`, `done`, `deferred`,
/// `infeasible`, `error` (the kubelet failed to apply it, and tries again) or `refused` (the cluster refused the ask).
pub fn memory_resized(direction: &'static str, outcome: &'static str, from: u64, to: u64) -> Event {
    Event::new("sloppod.session.memory_resized")
        .label("sloppod.memory.direction", direction)
        .label("sloppod.memory.outcome", outcome)
        .detail("sloppod.memory.from", from as i64)
        .detail("sloppod.memory.to", to as i64)
}

/// A session's workspace volume grown, in bytes.
pub fn volume_grown(from: u64, to: u64) -> Event {
    Event::new("sloppod.session.volume_grown")
        .detail("sloppod.volume.from", from as i64)
        .detail("sloppod.volume.to", to as i64)
}

/// An event about an account's quota rather than a session, labelled by the account.
fn about_account(name: &'static str, owner: &str, id: Uuid, kind: &str, account: &str) -> Event {
    Event::new(name)
        .label("sloppod.credential.id", id.to_string())
        .label("sloppod.credential.kind", kind.to_owned())
        .label("sloppod.credential.owner", owner.to_owned())
        .label("sloppod.credential.name", account.to_owned())
}

/// One of an account's quota windows started over: `due` as its reset passed, or `early`, before it, as a report
/// showed its use fall.
pub fn quota_reset(
    owner: &str,
    id: Uuid,
    kind: &str,
    account: &str,
    window: &str,
    why: &'static str,
) -> Event {
    about_account("sloppod.quota.reset", owner, id, kind, account)
        .label("sloppod.quota.window", window.to_owned())
        .label("sloppod.quota.why", why)
}

/// The provider started (`limited`) or stopped refusing an account, as seen `why`: `reported` by a usage report,
/// `failed_turn` for a turn that failed on it, or `reset` at the limit's end.
pub fn quota_limited(
    owner: &str,
    id: Uuid,
    kind: &str,
    account: &str,
    limited: bool,
    why: &'static str,
    resets_at: Option<chrono::DateTime<chrono::Utc>>,
) -> Event {
    let name = if limited {
        "sloppod.quota.limited"
    } else {
        "sloppod.quota.unlimited"
    };
    about_account(name, owner, id, kind, account)
        .label("sloppod.quota.why", why)
        .maybe(
            "sloppod.quota.resets_at",
            resets_at.map(|at| at.to_rfc3339()),
        )
}

/// The owner used one of the resets of an account's limits it holds: `outcome` is what the provider said
/// (`reset`, `already_redeemed`, `nothing_to_reset`, `no_credit`), or `failed` when it said nothing that's known.
pub fn quota_reset_used(
    owner: &str,
    id: Uuid,
    kind: &str,
    account: &str,
    outcome: &'static str,
    windows_reset: i64,
) -> Event {
    about_account("sloppod.quota.reset_used", owner, id, kind, account)
        .label("sloppod.quota.outcome", outcome)
        .label("sloppod.quota.windows_reset", windows_reset.to_string())
}

/// An account's provider came to refuse it (`sloppod.credential.rejected`, with what it said), so it needs signing in
/// again, or took it again (`sloppod.credential.accepted`). Each is told once, as the change is kept.
pub fn credential_standing(
    owner: &str,
    id: Uuid,
    kind: &str,
    account: &str,
    rejected: Option<&str>,
) -> Event {
    match rejected {
        Some(reason) => about_account("sloppod.credential.rejected", owner, id, kind, account)
            .detail("sloppod.credential.reason", reason.to_owned()),
        None => about_account("sloppod.credential.accepted", owner, id, kind, account),
    }
}

/// A session moved to another of its accounts because its own hit the usage limit.
pub fn fell_back(kind: &str, from: Uuid, to: Uuid) -> Event {
    Event::new("sloppod.quota.fell_back")
        .label("sloppod.credential.kind", kind.to_owned())
        .label("sloppod.credential.from", from.to_string())
        .label("sloppod.credential.to", to.to_string())
}

/// The runtime started: a deploy marker, about no session, labelled by its version and the versions of the texts it
/// gives agents. Each start is a replica of its own (ADR 38), so its count is a series of its own, which a start of the same
/// build beside another replica, or soon after the last, still shows as an increase.
pub fn runtime_started(replica: Uuid, texts: &Texts) -> Event {
    let mut event = Event::new("sloppod.runtime.started")
        .label("sloppod.replica.id", replica.to_string())
        .label("sloppod.prompt.judge", texts.judge.clone())
        .label("sloppod.prompt.review", texts.review.clone());
    for (key, value) in texts.resource() {
        event = event.label(key, value);
    }
    event
}

/// A request from a session that the authorizer refused, with the status it answered and why. The path and the reason
/// stay off the count.
pub fn egress_denied(host: &str, method: &str, path: &str, status: u16, reason: &str) -> Event {
    Event::new("sloppod.egress.denied")
        .label("sloppod.egress.host", host.to_owned())
        .label("sloppod.egress.method", method.to_owned())
        .label("sloppod.egress.status", i64::from(status))
        .detail("sloppod.egress.path", path.to_owned())
        .detail("sloppod.egress.reason", reason.trim().to_owned())
}

/// A call to one of sloppod's own MCP tools, `took` to answer: `ok`; `error` when the tool answered with an error (a
/// refusal, a bad argument or a failure, which it doesn't tell apart); `unlisted` for a tool the session hasn't; or
/// `no_session` when the session couldn't be read. Only the tool's name is kept, none of its arguments or answer.
pub fn tool_called(tool: &str, outcome: &'static str, took: Duration) -> Event {
    Event::new("sloppod.tool.called")
        .label("sloppod.tool.name", tool.to_owned())
        .label("sloppod.tool.outcome", outcome)
        .took(chrono::Duration::from_std(took).unwrap_or_default())
}

/// Where events go: nowhere when the deployment collects neither logs nor metrics. Cheap to clone.
#[derive(Clone, Default)]
pub struct Events(Option<Arc<Sink>>);

struct Sink {
    db: PgPool,
    texts: Arc<Texts>,
    logger: Option<SdkLogger>,
    count: Option<Counter<u64>>,
    duration: Option<Histogram<f64>>,
    stage: Option<Histogram<f64>>,
    start_failures: Option<Counter<u64>>,
    /// Held so their export goes on.
    _providers: (Option<SdkLoggerProvider>, Option<SdkMeterProvider>),
}

impl Events {
    /// Events to the deployment's logs, and counts on `meters`, the runtime's meter provider.
    pub fn new(
        db: PgPool,
        texts: Arc<Texts>,
        config: &Config,
        meters: Option<SdkMeterProvider>,
    ) -> Self {
        Self::with(db, texts, logger_provider(config), meters)
    }

    fn with(
        db: PgPool,
        texts: Arc<Texts>,
        logs: Option<SdkLoggerProvider>,
        meters: Option<SdkMeterProvider>,
    ) -> Self {
        if logs.is_none() && meters.is_none() {
            return Self(None);
        }
        let meter = meters.as_ref().map(|provider| provider.meter("sloppod"));
        Self(Some(Arc::new(Sink {
            db,
            texts,
            logger: logs.as_ref().map(|provider| provider.logger("sloppod")),
            count: meter.as_ref().map(|meter| {
                meter
                    .u64_counter("sloppod.events")
                    .with_description("What happened to sessions, by event name")
                    .with_unit("{event}")
                    .build()
            }),
            duration: meter.as_ref().map(|meter| {
                meter
                    .f64_histogram("sloppod.event.duration")
                    .with_description(
                        "How long what an event ends took: a proposal to its decision or merge, a sub-session to its report",
                    )
                    .with_unit("s")
                    .build()
            }),
            stage: meter.as_ref().map(|meter| {
                meter
                    .f64_histogram("sloppod.session.start.stage")
                    .with_description("How long each stage of a session's start or wake took")
                    .with_unit("s")
                    .with_boundaries(vec![
                        0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 20.0, 30.0, 60.0, 120.0, 300.0, 600.0,
                    ])
                    .build()
            }),
            start_failures: meter.as_ref().map(|meter| {
                meter
                    .u64_counter("sloppod.session.start_failures")
                    .with_description("Sessions' failures to start or wake, by session")
                    .with_unit("{failure}")
                    .build()
            }),
            _providers: (logs, meters),
        })))
    }

    /// Records `event` about session `session`, in the background: reading the session's attributes takes a query.
    pub fn emit(&self, session: Uuid, event: Event) {
        let Some(sink) = self.0.clone() else {
            return;
        };
        tokio::spawn(async move { sink.record(session, event).await });
    }

    /// Records `event`, which isn't about a session: autopilot's pacing, an account's quota.
    pub fn emit_unattached(&self, event: Event) {
        if let Some(sink) = &self.0 {
            sink.write(&[], event);
        }
    }

    #[cfg(any(test, feature = "test-util"))]
    async fn record(&self, session: Uuid, event: Event) {
        if let Some(sink) = &self.0 {
            sink.record(session, event).await;
        }
    }
}

impl Sink {
    async fn record(&self, session: Uuid, mut event: Event) {
        if let Some(text) = event.text {
            event
                .labels
                .push(KeyValue::new(text.key(), self.texts.of(text).to_owned()));
        }
        let attributes = crate::telemetry::session_attributes(&self.db, session, &self.texts).await;
        self.write(&attributes, event);
    }

    fn write(&self, session: &[(String, String)], event: Event) {
        if let Some(logger) = &self.logger {
            let mut record = logger.create_log_record();
            record.set_event_name(event.name);
            record.set_timestamp(SystemTime::now());
            record.set_severity_number(Severity::Info);
            record.set_severity_text("INFO");
            record.set_body(AnyValue::from(event.name));
            for (key, value) in session {
                record.add_attribute(key.clone(), value.clone());
            }
            for kv in event.labels.iter().chain(&event.details) {
                record.add_attribute(kv.key.clone(), any(&kv.value));
            }
            if let Some(seconds) = event.seconds {
                record.add_attribute("sloppod.event.seconds", seconds);
            }
            logger.emit(record);
        }
        let mut labels = vec![KeyValue::new("event.name", event.name)];
        labels.extend(
            session
                .iter()
                .filter(|(key, _)| COUNTED.contains(&key.as_str()))
                .map(|(key, value)| KeyValue::new(key.clone(), value.clone())),
        );
        labels.extend(event.labels);
        if let (Some(failures), true) = (&self.start_failures, event.by_session) {
            let mut by_session: Vec<KeyValue> = labels
                .iter()
                .filter(|kv| kv.key.as_str() != "event.name")
                .cloned()
                .collect();
            by_session.extend(
                session
                    .iter()
                    .filter(|(key, _)| key == "sloppod.session.id")
                    .map(|(key, value)| KeyValue::new(key.clone(), value.clone())),
            );
            failures.add(1, &by_session);
        }
        if let Some(stage) = &self.stage {
            for (name, by, seconds) in event.stages {
                let mut stage_labels: Vec<KeyValue> = labels
                    .iter()
                    .filter(|kv| {
                        COUNTED.contains(&kv.key.as_str())
                            || kv.key.as_str() == "sloppod.start.kind"
                    })
                    .cloned()
                    .collect();
                stage_labels.push(KeyValue::new("sloppod.start.stage", name));
                stage_labels.push(KeyValue::new("sloppod.start.by", by));
                stage.record(seconds, &stage_labels);
            }
        }
        if let Some(count) = &self.count {
            count.add(1, &labels);
        }
        if let (Some(duration), Some(seconds)) = (&self.duration, event.seconds) {
            duration.record(seconds, &labels);
        }
    }
}

fn any(value: &Value) -> AnyValue {
    match value {
        Value::Bool(b) => AnyValue::Boolean(*b),
        Value::I64(i) => AnyValue::Int(*i),
        Value::F64(f) => AnyValue::Double(*f),
        other => AnyValue::from(other.to_string()),
    }
}

/// The runtime's logger provider, when the deployment collects logs.
fn logger_provider(config: &Config) -> Option<SdkLoggerProvider> {
    let url = Signal::Logs.upstream(&config.otlp)?;
    let exporter = match opentelemetry_otlp::LogExporter::builder()
        .with_http()
        .with_endpoint(url)
        .with_timeout(Duration::from_secs(10))
        .build()
    {
        Ok(exporter) => exporter,
        Err(e) => {
            tracing::warn!(error = %e, "the runtime's events are off: building their exporter");
            return None;
        }
    };
    Some(
        SdkLoggerProvider::builder()
            .with_resource(crate::telemetry::runtime_resource(config))
            .with_batch_exporter(exporter)
            .build(),
    )
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use opentelemetry_sdk::logs::InMemoryLogExporter;
    use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData};
    use opentelemetry_sdk::metrics::{InMemoryMetricExporter, PeriodicReader};

    use super::test_util::{exported, session_on_an_item};
    use super::*;
    use crate::db;

    /// Each count of `sloppod.events`, by its attributes.
    fn counted(exporter: &InMemoryMetricExporter) -> Vec<(HashMap<String, String>, u64)> {
        let mut counts = Vec::new();
        for resource in exporter.get_finished_metrics().unwrap() {
            for scope in resource.scope_metrics() {
                for metric in scope.metrics().filter(|m| m.name() == "sloppod.events") {
                    let AggregatedMetrics::U64(MetricData::Sum(sum)) = metric.data() else {
                        panic!("sloppod.events isn't a sum");
                    };
                    for point in sum.data_points() {
                        let attributes = point
                            .attributes()
                            .map(|kv| (kv.key.to_string(), kv.value.to_string()))
                            .collect();
                        counts.push((attributes, point.value()));
                    }
                }
            }
        }
        counts
    }

    #[sqlx::test(migrator = "db::MIGRATOR")]
    async fn a_judgement_and_a_decision_come_out_with_the_sessions_attributes(db: PgPool) {
        let (session, item) = session_on_an_item(&db).await;

        let logs = InMemoryLogExporter::default();
        let metrics = InMemoryMetricExporter::default();
        let logger_provider = SdkLoggerProvider::builder()
            .with_simple_exporter(logs.clone())
            .build();
        let meter_provider = SdkMeterProvider::builder()
            .with_reader(PeriodicReader::builder(metrics.clone()).build())
            .build();
        let texts = Arc::new(Texts {
            judge: "1a1a".into(),
            ..Texts::default()
        });
        let events = Events::with(
            db,
            texts,
            Some(logger_provider),
            Some(meter_provider.clone()),
        );

        events
            .record(session, judged(Some(false), true, false))
            .await;
        let proposal = Uuid::now_v7();
        events
            .record(
                session,
                proposal_decided(
                    proposal,
                    "github.pr.create",
                    true,
                    "standing-approval:x",
                    chrono::Duration::seconds(90),
                ),
            )
            .await;

        let exported = exported(&logs);
        let names: Vec<&str> = exported.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(
            names,
            ["sloppod.turn_end.judged", "sloppod.proposal.decided"]
        );
        for (_, attributes) in &exported {
            assert_eq!(attributes["sloppod.session.id"], session.to_string());
            assert_eq!(attributes["sloppod.session.owner"], "dev");
            assert_eq!(attributes["sloppod.session.kind"], "work");
            assert_eq!(attributes["sloppod.agent"], "claude-code");
            assert_eq!(attributes["sloppod.model"], "claude-opus");
            assert_eq!(attributes["sloppod.work_items"], item.to_string());
        }
        let (_, judgement) = &exported[0];
        assert_eq!(judgement["sloppod.judgement.verdict"], "nothing_running");
        assert_eq!(judgement["sloppod.judgement.nudged"], "true");
        assert_eq!(judgement["sloppod.prompt.judge"], "1a1a");
        assert!(!exported[1].1.contains_key("sloppod.prompt.judge"));
        let (_, decision) = &exported[1];
        assert_eq!(decision["sloppod.proposal.id"], proposal.to_string());
        assert_eq!(decision["sloppod.proposal.decision"], "approved");
        assert_eq!(decision["sloppod.proposal.decided_by"], "standing_approval");
        assert_eq!(decision["sloppod.event.seconds"], "90");

        // Counted by what has few values: not the session's id or its work items.
        meter_provider.force_flush().unwrap();
        let counted = counted(&metrics);
        let decided = counted
            .iter()
            .find(|(attributes, _)| attributes["event.name"] == "sloppod.proposal.decided")
            .expect("the decision is counted");
        assert_eq!(decided.1, 1);
        assert_eq!(decided.0["sloppod.session.owner"], "dev");
        assert_eq!(decided.0["sloppod.proposal.kind"], "github.pr.create");
        assert!(!decided.0.contains_key("sloppod.session.id"));
        assert!(!decided.0.contains_key("sloppod.work_items"));
        // A judgement is counted by the judge's version, so a change to its prompt can be compared.
        let judged = counted
            .iter()
            .find(|(attributes, _)| attributes["event.name"] == "sloppod.turn_end.judged")
            .expect("the judgement is counted");
        assert_eq!(judged.0["sloppod.prompt.judge"], "1a1a");
    }

    #[sqlx::test(migrator = "db::MIGRATOR")]
    async fn a_tool_call_is_counted_by_tool_and_outcome_with_how_long_it_took(db: PgPool) {
        let (session, _) = session_on_an_item(&db).await;
        let metrics = InMemoryMetricExporter::default();
        let meter_provider = SdkMeterProvider::builder()
            .with_reader(PeriodicReader::builder(metrics.clone()).build())
            .build();
        let events = Events::with(db, Arc::default(), None, Some(meter_provider.clone()));

        for (tool, outcome) in [
            ("set_status", "ok"),
            ("set_status", "ok"),
            ("ask_user", "error"),
        ] {
            events
                .record(
                    session,
                    tool_called(tool, outcome, Duration::from_millis(1500)),
                )
                .await;
        }
        meter_provider.force_flush().unwrap();

        let mut calls: Vec<(String, String, String, u64)> = counted(&metrics)
            .into_iter()
            .map(|(attributes, count)| {
                assert_eq!(attributes["event.name"], "sloppod.tool.called");
                (
                    attributes["sloppod.agent"].clone(),
                    attributes["sloppod.tool.name"].clone(),
                    attributes["sloppod.tool.outcome"].clone(),
                    count,
                )
            })
            .collect();
        calls.sort();
        assert_eq!(
            calls,
            [
                ("claude-code", "ask_user", "error", 1),
                ("claude-code", "set_status", "ok", 2),
            ]
            .map(|(a, t, o, n)| (a.to_owned(), t.to_owned(), o.to_owned(), n))
        );

        let mut durations = Vec::new();
        for resource in metrics.get_finished_metrics().unwrap() {
            for scope in resource.scope_metrics() {
                for metric in scope
                    .metrics()
                    .filter(|m| m.name() == "sloppod.event.duration")
                {
                    let AggregatedMetrics::F64(MetricData::Histogram(histogram)) = metric.data()
                    else {
                        panic!("sloppod.event.duration isn't a histogram");
                    };
                    durations.extend(histogram.data_points().map(|p| (p.count(), p.sum())));
                }
            }
        }
        durations.sort_by(|a, b| a.partial_cmp(b).unwrap());
        assert_eq!(durations, [(1, 1.5), (2, 3.0)]);
    }

    #[sqlx::test(migrator = "db::MIGRATOR")]
    async fn starts_and_turn_ends_are_counted_without_traces(db: PgPool) {
        let (session, _) = session_on_an_item(&db).await;
        let metrics = InMemoryMetricExporter::default();
        let meter_provider = SdkMeterProvider::builder()
            .with_reader(PeriodicReader::builder(metrics.clone()).build())
            .build();
        let events = Events::with(db, Arc::default(), None, Some(meter_provider.clone()));
        let traces = crate::traces::Traces::default();
        traces.count_in(events);

        let requested = chrono::Utc::now() - chrono::Duration::seconds(3);
        traces.start_requested(session, "user_spoke", requested);
        traces.placing(session, "user_spoke");
        traces.reached(session, crate::traces::StartStage::Placed);
        traces.start_failed(session, "no room");
        traces.turn(session).end("ended", None);

        let wanted = |counted: &[(HashMap<String, String>, u64)]| {
            let of = |name: &str| {
                counted
                    .iter()
                    .find(|(a, _)| a["event.name"] == name)
                    .map(|(a, _)| a.clone())
            };
            Some((
                of("sloppod.session.start")?,
                of("sloppod.session.start_failed")?,
                of("sloppod.turn.ended")?,
            ))
        };
        let mut found = None;
        for _ in 0..100 {
            meter_provider.force_flush().unwrap();
            found = wanted(&counted(&metrics));
            if found.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let (start, failed, turn) = found.expect("the start, its failure and the turn are counted");
        assert_eq!(start["sloppod.start.kind"], "wake");
        assert_eq!(start["sloppod.wake.why"], "user_spoke");
        assert_eq!(start["sloppod.start.end"], "failed");
        assert_eq!(start["sloppod.session.owner"], "dev");
        assert_eq!(failed["sloppod.start.failed_at"], "runtime");
        // Nothing in `sloppod.events` is counted by session: its series are shared by every event.
        assert!(!start.contains_key("sloppod.session.id"));
        assert!(!failed.contains_key("sloppod.session.id"));
        assert_eq!(turn["sloppod.turn.end"], "ended");

        // The last export is cumulative: it has everything recorded, once.
        let last = metrics.get_finished_metrics().unwrap().pop().unwrap();
        let metric = |name: &str| {
            last.scope_metrics()
                .flat_map(|scope| scope.metrics())
                .find(|m| m.name() == name)
                .unwrap_or_else(|| panic!("{name} wasn't exported"))
        };
        let attributes = |kvs: &mut dyn Iterator<Item = &KeyValue>| -> HashMap<String, String> {
            kvs.map(|kv| (kv.key.to_string(), kv.value.to_string()))
                .collect()
        };

        // A failure is counted by its session in an instrument of its own, so one that keeps failing can be alerted on.
        let AggregatedMetrics::U64(MetricData::Sum(failures)) =
            metric("sloppod.session.start_failures").data()
        else {
            panic!("sloppod.session.start_failures isn't a sum");
        };
        let failures: Vec<_> = failures
            .data_points()
            .map(|p| (attributes(&mut p.attributes()), p.value()))
            .collect();
        assert_eq!(failures.len(), 1, "{failures:?}");
        assert_eq!(failures[0].1, 1);
        assert_eq!(failures[0].0["sloppod.session.id"], session.to_string());
        assert_eq!(failures[0].0["sloppod.start.failed_at"], "runtime");
        assert_eq!(failures[0].0["sloppod.session.owner"], "dev");

        let AggregatedMetrics::F64(MetricData::Histogram(histogram)) =
            metric("sloppod.session.start.stage").data()
        else {
            panic!("sloppod.session.start.stage isn't a histogram");
        };
        let mut stages = Vec::new();
        for point in histogram.data_points() {
            let attributes = attributes(&mut point.attributes());
            assert_eq!(attributes["sloppod.start.kind"], "wake");
            assert!(!attributes.contains_key("sloppod.session.id"));
            stages.push((attributes["sloppod.start.stage"].clone(), point.sum()));
        }
        stages.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(stages.len(), 2, "{stages:?}");
        assert_eq!(stages[0].0, "placed");
        assert_eq!(stages[1].0, "placing");
        // The start was asked for three seconds before its pod was placed.
        assert!(stages[1].1 >= 3.0, "{stages:?}");
    }

    #[test]
    fn a_runtime_start_carries_its_version_and_texts_and_a_denial_keeps_its_path_off_the_count() {
        let texts = Texts {
            session: "5e55".into(),
            tools: "7001".into(),
            judge: "1a1a".into(),
            review: "2b2b".into(),
            version: Some("v1.0.0".into()),
        };
        let started = runtime_started(Uuid::nil(), &texts);
        let labels: HashMap<String, String> = started
            .labels
            .iter()
            .map(|kv| (kv.key.to_string(), kv.value.to_string()))
            .collect();
        assert_eq!(
            labels,
            HashMap::from(
                [
                    ("sloppod.replica.id", "00000000-0000-0000-0000-000000000000"),
                    ("sloppod.version", "v1.0.0"),
                    ("sloppod.prompt.session", "5e55"),
                    ("sloppod.prompt.tools", "7001"),
                    ("sloppod.prompt.judge", "1a1a"),
                    ("sloppod.prompt.review", "2b2b"),
                ]
                .map(|(k, v)| (k.to_owned(), v.to_owned()))
            )
        );
        let unversioned = runtime_started(Uuid::nil(), &Texts::default()).attributes();
        assert!(!unversioned.contains_key("sloppod.version"));

        let denied = egress_denied("example.com", "POST", "/a/b", 403, "no grant\n");
        let labels: Vec<_> = denied.labels.iter().map(|kv| kv.key.as_str()).collect();
        assert_eq!(
            labels,
            [
                "sloppod.egress.host",
                "sloppod.egress.method",
                "sloppod.egress.status"
            ]
        );
        assert_eq!(
            denied.attributes()["sloppod.egress.path"],
            Value::from("/a/b")
        );
        assert_eq!(
            denied.attributes()["sloppod.egress.status"],
            Value::I64(403)
        );
        assert_eq!(
            denied.attributes()["sloppod.egress.reason"],
            Value::from("no grant")
        );
    }
}

#[cfg(any(test, feature = "test-util"))]
pub mod test_util {
    use std::collections::HashMap;

    use opentelemetry_sdk::logs::InMemoryLogExporter;
    use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData};
    use opentelemetry_sdk::metrics::{InMemoryMetricExporter, PeriodicReader};
    use sloppod_protocol::api::{ReviewPolicy, SessionKind};

    use super::*;
    use crate::db;
    use crate::db::NewSessionRow;

    /// Each event's name and attributes, as they were exported.
    pub fn exported(exporter: &InMemoryLogExporter) -> Vec<(String, HashMap<String, String>)> {
        exporter
            .get_emitted_logs()
            .unwrap()
            .into_iter()
            .map(|log| {
                let attributes = log
                    .record
                    .attributes_iter()
                    .map(|(key, value)| {
                        let value = match value {
                            AnyValue::String(s) => s.to_string(),
                            AnyValue::Boolean(b) => b.to_string(),
                            AnyValue::Int(i) => i.to_string(),
                            AnyValue::Double(d) => d.to_string(),
                            other => format!("{other:?}"),
                        };
                        (key.to_string(), value)
                    })
                    .collect();
                (
                    log.record.event_name().unwrap_or_default().to_owned(),
                    attributes,
                )
            })
            .collect()
    }

    /// A work session on a model, linked to a work item: its id and the item's.
    pub async fn session_on_an_item(db: &PgPool) -> (Uuid, Uuid) {
        let session = Uuid::now_v7();
        db::insert_session(
            db,
            NewSessionRow {
                id: session,
                owner: "dev",
                title: "test",
                custom_title: false,
                pending_prompt: "",
                agent: "claude-code",
                kind: SessionKind::Work,
                review: ReviewPolicy::Off,
                model: Some("claude-opus"),
                repo: None,
                grants: &[],
            },
        )
        .await
        .unwrap();
        let (graph, item) = (Uuid::now_v7(), Uuid::now_v7());
        sqlx::query("insert into work_graphs (id, owner, name) values ($1, 'dev', 'plan')")
            .bind(graph)
            .execute(db)
            .await
            .unwrap();
        sqlx::query(
            "insert into work_items (id, graph_id, title, rank) values ($1, $2, 'the item', 1)",
        )
        .bind(item)
        .bind(graph)
        .execute(db)
        .await
        .unwrap();
        sqlx::query(
            "insert into work_links (id, item_id, kind, target, role) values ($1, $2, 'session', $3, 'completes')",
        )
        .bind(Uuid::now_v7())
        .bind(item)
        .bind(session.to_string())
        .execute(db)
        .await
        .unwrap();
        (session, item)
    }

    /// What the runtime emits: each event's name and attribute keys, and each metric's, for checking what the chart's
    /// dashboards and alert rules query (#563).
    pub struct Emitted {
        pub events: Vec<(String, Vec<String>)>,
        pub metrics: Vec<(String, Vec<String>)>,
    }

    /// Records one of every event, about a session with every attribute, and the `unattached` events the runtime
    /// builds itself (autopilot's pacing), and returns what came out.
    pub async fn emitted(db: PgPool, unattached: impl IntoIterator<Item = Event>) -> Emitted {
        let (session, _) = session_on_an_item(&db).await;
        let logs = InMemoryLogExporter::default();
        let metrics = InMemoryMetricExporter::default();
        let meter_provider = SdkMeterProvider::builder()
            .with_reader(PeriodicReader::builder(metrics.clone()).build())
            .build();
        let texts = Arc::new(Texts {
            session: "5e55".into(),
            tools: "7001".into(),
            judge: "1a1a".into(),
            review: "2b2b".into(),
            version: Some("v1.0.0".into()),
        });
        let started = runtime_started(Uuid::nil(), &texts);
        let events = Events::with(
            db,
            texts,
            Some(
                SdkLoggerProvider::builder()
                    .with_simple_exporter(logs.clone())
                    .build(),
            ),
            Some(meter_provider.clone()),
        );
        let took = chrono::Duration::seconds(1);
        let id = Uuid::now_v7();
        for event in [
            judged(Some(true), false, false),
            answered(true),
            turn_force_settled(std::time::Duration::from_secs(180), "answered"),
            proposal_made(id, "github.pr.create", true),
            proposal_reviewed(id, "github.pr.create", 1, "pass", &[]),
            proposal_decided(id, "github.pr.create", true, "user", took),
            proposal_carried_out(id, "github.pr.create", true),
            checks("o/r", 1, "passed"),
            pull_request_ended("o/r", 1, true, took),
            pull_request_ended("o/r", 1, false, took),
            sub_session_reported("pass", 1, true, took),
            parked("user"),
            woken("user", false),
            restarted("agent", "agent_exited"),
            unschedulable(&["cpu".to_owned()], "short of cpu".to_owned()),
            volume_grown(1, 2),
            fell_back("claude", id, id),
            egress_denied("example.com", "GET", "/x", 403, "no grant"),
            tool_called("set_status", "ok", std::time::Duration::from_millis(40)),
            start_failed("supervisor"),
            session_start(
                "wake",
                "user_spoke",
                "failed",
                took,
                vec![("placing".to_owned(), "runtime", 0.5)],
            ),
            turn_ended("ended"),
        ] {
            events.record(session, event).await;
        }
        for event in unattached {
            events.emit_unattached(event);
        }
        events.emit_unattached(started);
        events.emit_unattached(quota_reset(
            "dev",
            id,
            "claude",
            "Work",
            "five_hour",
            "early",
        ));
        events.emit_unattached(quota_limited(
            "dev",
            id,
            "claude",
            "Work",
            true,
            "reported",
            Some(chrono::Utc::now()),
        ));
        events.emit_unattached(quota_limited(
            "dev", id, "claude", "Work", false, "reset", None,
        ));
        meter_provider.force_flush().unwrap();

        let events = exported(&logs)
            .into_iter()
            .map(|(name, attributes)| (name, attributes.into_keys().collect()))
            .collect();
        let mut emitted = Vec::new();
        for resource in metrics.get_finished_metrics().unwrap() {
            for scope in resource.scope_metrics() {
                for metric in scope.metrics() {
                    let keys = match metric.data() {
                        AggregatedMetrics::U64(MetricData::Sum(sum)) => sum
                            .data_points()
                            .flat_map(|p| p.attributes().map(|kv| kv.key.to_string()))
                            .collect(),
                        AggregatedMetrics::F64(MetricData::Histogram(histogram)) => histogram
                            .data_points()
                            .flat_map(|p| p.attributes().map(|kv| kv.key.to_string()))
                            .collect(),
                        _ => panic!("{} is neither a count nor a histogram", metric.name()),
                    };
                    emitted.push((metric.name().to_owned(), keys));
                }
            }
        }
        Emitted {
            events,
            metrics: emitted,
        }
    }
}
