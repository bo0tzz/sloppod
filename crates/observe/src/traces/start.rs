//! Where a session's start or wake spends its time: from it being asked for (the user's request, a wake) to its first
//! turn being sent, a stage at a time, written as a `sloppod.session.start` span once it's over, with a `sloppod.start.stage` child for each stage
//! and for each part of preparing the pod its supervisor reports. Each stage runs from where the one before it
//! ended, so one whose end wasn't seen (a cluster without the `PodReadyToStartContainers` condition, say) is
//! counted in the next.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use opentelemetry::trace::SpanContext;
use uuid::Uuid;

use super::{Traces, Written, traceparent_of};

/// What a start waits for, in the order it comes; each names the stage that ends with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Stage {
    /// The runtime has got to placing its pod: its rows written and its work item claimed for a new session, what
    /// archiving left removed for one resumed from the archive.
    Placing,
    /// The runtime has applied the pod's placement: its key, its egress policy, its Sandbox.
    Placed,
    /// The pod exists.
    PodCreated,
    /// The scheduler has bound the pod to a node, once its volume, if new, was provisioned.
    Scheduled,
    /// Its volume is attached and mounted and its network set up (`PodReadyToStartContainers`).
    PodReadyToStart,
    /// Its container has started, its image pulled if the node didn't have it.
    ContainerStarted,
    /// Its supervisor has connected to the runtime.
    SupervisorLinked,
    /// The runtime has sent the supervisor what to launch.
    LaunchSent,
    /// The supervisor has prepared the pod and started the agent.
    AgentStarted,
    /// The agent has its session up, new or loaded.
    AgentReady,
    /// The first turn has been sent to the agent.
    TurnStarted,
}

impl Stage {
    pub fn name(self) -> &'static str {
        match self {
            Stage::Placing => "placing",
            Stage::Placed => "placed",
            Stage::PodCreated => "pod_created",
            Stage::Scheduled => "scheduled",
            Stage::PodReadyToStart => "pod_ready_to_start",
            Stage::ContainerStarted => "container_started",
            Stage::SupervisorLinked => "supervisor_linked",
            Stage::LaunchSent => "launch_sent",
            Stage::AgentStarted => "agent_started",
            Stage::AgentReady => "agent_ready",
            Stage::TurnStarted => "turn_started",
        }
    }
}

/// A start under way.
pub(super) struct Pending {
    why: String,
    began: DateTime<Utc>,
    reached: HashMap<Stage, DateTime<Utc>>,
    /// The supervisor's parts of preparing the pod: name, start, end.
    prepared: Vec<(String, DateTime<Utc>, DateTime<Utc>)>,
}

impl Traces {
    /// That `session` was asked at `at` to start or wake (`why`, as the active stretch has it): what follows is timed
    /// until its first turn. A start still under way is written as it stands.
    pub fn start_requested(&self, session: Uuid, why: &str, at: DateTime<Utc>) {
        let pending = Pending {
            why: why.to_owned(),
            began: at,
            reached: HashMap::new(),
            prepared: Vec::new(),
        };
        let earlier = self.1.starts.lock().unwrap().insert(session, pending);
        if let Some(earlier) = earlier {
            self.write_start(session, earlier, "placed_again", None, Utc::now());
        }
    }

    /// That `session`'s pod is being placed: a stage of the start asked for, or a start of its own when none was
    /// (after a restart of the runtime, say).
    pub fn placing(&self, session: Uuid, why: &str) {
        let asked = self
            .1
            .starts
            .lock()
            .unwrap()
            .get(&session)
            .is_some_and(|pending| pending.reached.is_empty());
        if asked {
            self.reached(session, Stage::Placing);
        } else {
            self.start_requested(session, why, Utc::now());
        }
    }

    /// That `session`'s start reached `stage` now.
    pub fn reached(&self, session: Uuid, stage: Stage) {
        self.reached_at(session, stage, Utc::now());
    }

    /// That `session`'s start reached `stage` at `at`, as the cluster says. A stage is counted the first time it's
    /// reached, e.g. not again when the supervisor's link drops and comes back, and not from before the start began
    /// (the cluster's times are to the second): that was an earlier pod.
    pub fn reached_at(&self, session: Uuid, stage: Stage, at: DateTime<Utc>) {
        if let Some(pending) = self.1.starts.lock().unwrap().get_mut(&session)
            && at > pending.began - chrono::Duration::seconds(1)
        {
            pending.reached.entry(stage).or_insert(at);
        }
    }

    /// The parts of preparing `session`'s pod its supervisor reports with the agent started.
    pub fn prepared(&self, session: Uuid, stages: &[sloppod_protocol::link::Stage]) {
        let at = |ms: u64| DateTime::from_timestamp_millis(ms as i64);
        if let Some(pending) = self.1.starts.lock().unwrap().get_mut(&session)
            && pending.prepared.is_empty()
        {
            pending.prepared = stages
                .iter()
                .filter_map(|s| Some((s.name.clone(), at(s.start_ms)?, at(s.end_ms)?)))
                .collect();
        }
    }

    /// Ends `session`'s start, if one is under way, as `how`: `ready` for an agent with nothing to run, or how its
    /// pod went before it was (`parked`, `stopped`); a start that failed is [`Traces::start_failed`].
    pub fn start_ended(&self, session: Uuid, how: &'static str) {
        self.end_start(session, how, None);
    }

    /// Ends `session`'s start, if one is under way, as `failed`: starting or waking it failed with `error`, which the
    /// span carries as its status. The failure is counted whether or not a start was under way.
    pub fn start_failed(&self, session: Uuid, error: impl std::fmt::Display) {
        self.emit(session, crate::events::start_failed("runtime"));
        self.end_start(session, "failed", Some(format!("{error:#}")));
    }

    fn end_start(&self, session: Uuid, how: &'static str, error: Option<String>) {
        let pending = self.1.starts.lock().unwrap().remove(&session);
        if let Some(pending) = pending {
            let end = if how == "ready" {
                pending.reached.get(&Stage::AgentReady).copied()
            } else {
                None
            };
            self.write_start(session, pending, how, error, end.unwrap_or_else(Utc::now));
        }
    }

    /// That `session`'s supervisor came back with its agent running. Unless this start launched it (and the link
    /// dropped since), there was no start to make: the placement found the agent as it was, e.g. after a restart of
    /// the runtime, so the start is forgotten.
    pub fn found_running(&self, session: Uuid) {
        let mut starts = self.1.starts.lock().unwrap();
        if starts
            .get(&session)
            .is_some_and(|pending| !pending.reached.contains_key(&Stage::LaunchSent))
        {
            starts.remove(&session);
        }
    }

    /// A turn of `session` is being sent: the end of its start, if it was waiting for one.
    pub(super) fn turn_began(&self, session: Uuid) {
        let pending = self.1.starts.lock().unwrap().remove(&session);
        if let Some(mut pending) = pending {
            let now = Utc::now();
            pending.reached.insert(Stage::TurnStarted, now);
            self.write_start(session, pending, "turn", None, now);
        }
    }

    fn write_start(
        &self,
        session: Uuid,
        pending: Pending,
        how: &'static str,
        error: Option<String>,
        end: DateTime<Utc>,
    ) {
        let end = end.max(pending.began);
        let mut reached: Vec<_> = pending.reached.into_iter().collect();
        reached.sort();
        let mut stages = Vec::new();
        let mut from = pending.began;
        for (stage, at) in reached {
            // The cluster's times are to the second, so may come before the runtime's.
            let at = at.clamp(from, end);
            stages.push((stage.name().to_owned(), "runtime", from, at));
            from = at;
        }
        for (name, start, stop) in pending.prepared {
            stages.push((name, "supervisor", start, stop.max(start)));
        }
        let kind = if pending.why == "started" {
            "new"
        } else {
            "wake"
        };
        let seconds = |from: DateTime<Utc>, to: DateTime<Utc>| {
            (to - from).num_milliseconds().max(0) as f64 / 1000.0
        };
        self.emit(
            session,
            crate::events::session_start(
                kind,
                &pending.why,
                how,
                end - pending.began,
                stages
                    .iter()
                    .map(|(name, by, from, to)| (name.clone(), *by, seconds(*from, *to)))
                    .collect(),
            ),
        );
        if !self.on() {
            return;
        }
        let context = fresh_context();
        let Some(parent) = traceparent_of(&context) else {
            return;
        };
        for (name, by, from, to) in stages {
            self.write(stage_span(&parent, name, by, from, to));
        }
        let mut span = Written::new("sloppod.session.start", pending.began, end)
            .attribute("sloppod.wake.why", pending.why.clone())
            .attribute("sloppod.start.kind", kind)
            .attribute("sloppod.start.end", how);
        span.error = error;
        span.context = Some(context);
        self.finished_about(session, span);
    }
}

fn stage_span(
    parent: &str,
    name: impl Into<opentelemetry::Value>,
    by: &'static str,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
) -> Written {
    let mut span = Written::new("sloppod.start.stage", start, end)
        .attribute("sloppod.start.stage", name)
        .attribute("sloppod.start.by", by);
    span.parent = Some(parent.to_owned());
    span
}

fn fresh_context() -> SpanContext {
    super::context_of(Uuid::new_v4())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use opentelemetry::KeyValue;
    use opentelemetry_sdk::trace::{InMemorySpanExporter, SpanData};

    use super::*;

    /// The start written for a session, once it's been sent, and its stages, as name and who timed it.
    async fn written(exporter: &InMemorySpanExporter) -> (SpanData, Vec<(String, String)>) {
        for _ in 0..100 {
            let spans = exporter.get_finished_spans().unwrap();
            if let Some(start) = spans.iter().find(|s| s.name == "sloppod.session.start") {
                let attribute = |span: &SpanData, key: &str| {
                    span.attributes
                        .iter()
                        .find(|kv| kv.key.as_str() == key)
                        .map(|kv| kv.value.to_string())
                        .unwrap_or_default()
                };
                let stages = spans
                    .iter()
                    .filter(|s| s.parent_span_id == start.span_context.span_id())
                    .map(|s| {
                        (
                            attribute(s, "sloppod.start.stage"),
                            attribute(s, "sloppod.start.by"),
                        )
                    })
                    .collect();
                return (start.clone(), stages);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("no start was written");
    }

    fn pair(stage: &str, by: &str) -> (String, String) {
        (stage.to_owned(), by.to_owned())
    }

    #[tokio::test]
    async fn a_start_is_written_with_its_stages_once_its_first_turn_is_sent() {
        let (traces, exporter) = Traces::in_memory();
        let session = Uuid::now_v7();
        // Asked for before its pod is placed: the start runs from then.
        let requested = Utc::now() - chrono::Duration::seconds(2);
        traces.start_requested(session, "started", requested);
        traces.placing(session, "started");
        traces.reached(session, Stage::Placed);
        // Reached again as the link comes back: counted once, and in order whatever order they're heard in.
        traces.reached(session, Stage::SupervisorLinked);
        traces.reached_at(session, Stage::Scheduled, Utc::now());
        traces.reached(session, Stage::SupervisorLinked);
        let now = Utc::now().timestamp_millis() as u64;
        traces.prepared(
            session,
            &[sloppod_protocol::link::Stage {
                name: "clone".into(),
                start_ms: now,
                end_ms: now + 5,
            }],
        );
        traces.reached(session, Stage::AgentStarted);
        traces.reached(session, Stage::AgentReady);
        // A turn that isn't sent, as its link dropped, doesn't end it.
        drop(traces.turn(session));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            exporter
                .get_finished_spans()
                .unwrap()
                .iter()
                .all(|s| s.name != "sloppod.session.start")
        );
        traces.turn(session).send();

        let (start, stages) = written(&exporter).await;
        assert!(
            start
                .attributes
                .contains(&KeyValue::new("sloppod.start.kind", "new"))
        );
        assert!(
            start
                .attributes
                .contains(&KeyValue::new("sloppod.start.end", "turn"))
        );
        assert!(
            start
                .attributes
                .contains(&KeyValue::new("sloppod.session.id", session.to_string()))
        );
        assert_eq!(
            stages,
            [
                pair("placing", "runtime"),
                pair("placed", "runtime"),
                pair("scheduled", "runtime"),
                pair("supervisor_linked", "runtime"),
                pair("agent_started", "runtime"),
                pair("agent_ready", "runtime"),
                pair("turn_started", "runtime"),
                pair("clone", "supervisor"),
            ]
        );
        // Written once: the next turn isn't part of it.
        traces.turn(session).send();
        tokio::time::sleep(Duration::from_millis(50)).await;
        let starts = exporter
            .get_finished_spans()
            .unwrap()
            .into_iter()
            .filter(|s| s.name == "sloppod.session.start")
            .count();
        assert_eq!(starts, 1);
    }

    #[tokio::test]
    async fn a_wake_with_nothing_to_run_ends_once_the_agent_is_ready() {
        let (traces, exporter) = Traces::in_memory();
        let session = Uuid::now_v7();
        traces.placing(session, "user_spoke");
        // The pod the session had before: not part of this start.
        traces.reached_at(
            session,
            Stage::PodCreated,
            Utc::now() - chrono::Duration::minutes(5),
        );
        traces.reached(session, Stage::AgentReady);
        traces.start_ended(session, "ready");

        let (start, stages) = written(&exporter).await;
        assert!(
            start
                .attributes
                .contains(&KeyValue::new("sloppod.start.kind", "wake"))
        );
        assert!(
            start
                .attributes
                .contains(&KeyValue::new("sloppod.wake.why", "user_spoke"))
        );
        assert!(
            start
                .attributes
                .contains(&KeyValue::new("sloppod.start.end", "ready"))
        );
        assert_eq!(stages, [pair("agent_ready", "runtime")]);
    }

    /// A start that failed says why as its status, so a trace shows what keeps a session from starting.
    #[tokio::test]
    async fn a_failed_start_carries_its_error() {
        let (traces, exporter) = Traces::in_memory();
        let session = Uuid::now_v7();
        traces.start_requested(session, "news it has to act on", Utc::now());
        traces.start_failed(
            session,
            anyhow::anyhow!("volumeClaimTemplates is immutable").context("placing the session"),
        );

        let (start, _) = written(&exporter).await;
        assert!(
            start
                .attributes
                .contains(&KeyValue::new("sloppod.start.end", "failed"))
        );
        assert_eq!(
            start.status,
            opentelemetry::trace::Status::error(
                "placing the session: volumeClaimTemplates is immutable"
            )
        );
    }

    #[tokio::test]
    async fn a_start_whose_link_comes_back_before_its_first_turn_ends_with_it_however_late() {
        let (traces, exporter) = Traces::in_memory();
        let session = Uuid::now_v7();
        traces.start_requested(
            session,
            "user_spoke",
            Utc::now() - chrono::Duration::minutes(5),
        );
        traces.reached(session, Stage::LaunchSent);
        traces.reached_at(
            session,
            Stage::AgentReady,
            Utc::now() - chrono::Duration::minutes(2),
        );
        // The link dropped, and the supervisor came back with the agent this start launched.
        traces.found_running(session);
        traces.turn(session).send();

        let (start, stages) = written(&exporter).await;
        assert!(
            start
                .attributes
                .contains(&KeyValue::new("sloppod.start.end", "turn"))
        );
        assert_eq!(
            stages,
            [
                pair("launch_sent", "runtime"),
                pair("agent_ready", "runtime"),
                pair("turn_started", "runtime"),
            ]
        );
    }

    #[tokio::test]
    async fn a_running_agent_found_again_is_no_start() {
        let (traces, exporter) = Traces::in_memory();
        let session = Uuid::now_v7();
        traces.placing(session, "runtime_restarted");
        traces.found_running(session);
        traces.reached(session, Stage::AgentReady);
        traces.turn(session).send();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            exporter
                .get_finished_spans()
                .unwrap()
                .iter()
                .all(|s| s.name != "sloppod.session.start")
        );
    }
}
