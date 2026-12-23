//! The hub against an in-memory store and a scripted agent: what a turn, a queue, a steer and a notice send to the
//! agent and record in the session's log.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use serde_json::{Value, json};
use sloppod_contracts::blob::{BlobKey, BlobStore};
use sloppod_protocol::api::Phase;
use sloppod_protocol::link::{AgentReady, RunningAgent, ToSupervisor};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::agent::{AgentConn, RpcError, from_agent};
use crate::db::SessionRow;
use crate::limits;
use crate::session::{
    CONTAINER_END_NEWS_FOR, Hub, NEWS_RETRY_SAME_FOR, TurnEnd, UiEvent, WakeFor, event_time,
};
use crate::store::SessionStore;
use crate::store::memory::MemoryStore;

/// What the harness's clock says, and when its session was last active.
const START: &str = "2026-10-27T15:40:00Z";

struct Harness {
    hub: Arc<Hub>,
    store: Arc<MemoryStore>,
    id: Uuid,
    agent: Arc<AgentConn>,
    to_agent: mpsc::UnboundedReceiver<ToSupervisor>,
}

impl Harness {
    /// A session whose agent is attached but hasn't finished starting.
    async fn starting() -> Self {
        let store = Arc::new(MemoryStore::default());
        let id = Uuid::new_v4();
        let mut row = SessionRow::for_test(id, "dev");
        row.active_at = START.parse().unwrap();
        store.add_session(row);
        let hub = Arc::new(Hub::new(store.clone()));
        hub.set_now(START.parse().unwrap());
        let (tx, to_agent) = mpsc::unbounded_channel();
        let agent = Arc::new(AgentConn::new(tx));
        hub.attach_agent(id, agent.clone()).await;
        Self {
            hub,
            store,
            id,
            agent,
            to_agent,
        }
    }

    /// A session whose agent is up and idle.
    async fn ready() -> Self {
        let harness = Self::starting().await;
        harness.agent_ready().await;
        harness
    }

    /// A session whose agent outlived an earlier link, with the requests still open in each direction.
    async fn adopted(open: Vec<Value>, waiting: Vec<Value>) -> Self {
        let harness = Self::starting().await;
        harness
            .hub
            .adopt_agent(
                harness.id,
                &harness.agent,
                RunningAgent {
                    ready: AgentReady {
                        agent_session_id: "agent-session".into(),
                        capabilities: json!({}),
                        mcp_servers: None,
                        missing: Vec::new(),
                    },
                    open,
                    waiting,
                },
            )
            .await;
        harness
    }

    async fn agent_ready(&self) {
        self.hub
            .agent_ready(
                self.id,
                &self.agent,
                "agent-session".into(),
                json!({"agentInfo": {"name": "@agentclientprotocol/claude-agent-acp"}}),
                None,
            )
            .await;
    }

    /// The next ACP message the hub sends the agent.
    async fn next(&mut self) -> Value {
        loop {
            let message = tokio::time::timeout(Duration::from_secs(5), self.to_agent.recv())
                .await
                .expect("the hub sent the agent nothing")
                .expect("the link closed");
            if let ToSupervisor::Acp { message } = message {
                return message;
            }
        }
    }

    /// Answers a request the agent was sent.
    async fn respond(&self, request: &Value, result: Value) {
        let response = json!({"jsonrpc": "2.0", "id": request["id"], "result": result});
        from_agent(&self.hub, self.id, &self.agent, response).await;
    }

    fn prompt(&self, text: &str) -> JoinHandle<Result<Value, RpcError>> {
        let (hub, id) = (self.hub.clone(), self.id);
        let params = json!({"sessionId": id, "prompt": [{"type": "text", "text": text}]});
        tokio::spawn(async move { hub.prompt(id, params).await })
    }

    /// The text of the user messages recorded so far, with whether each was steered in.
    fn user_messages(&self) -> Vec<(String, bool)> {
        self.store
            .updates(self.id)
            .iter()
            .filter(|u| u["sessionUpdate"] == "user_message_chunk")
            .map(|u| {
                (
                    u["content"]["text"].as_str().unwrap_or_default().to_owned(),
                    u["_meta"]["sloppod"]["steering"] == true,
                )
            })
            .collect()
    }

    async fn phase(&self) -> &'static str {
        self.store
            .get_session(self.id)
            .await
            .unwrap()
            .expect("session")
            .phase
            .as_str()
    }

    /// The ids of the messages waiting behind the running turn.
    async fn queued(&self) -> Vec<String> {
        let replay = self.hub.replay(self.id).await.unwrap();
        replay.queue["params"]["messages"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|m| m["id"].as_str().unwrap_or_default().to_owned())
            .collect()
    }

    /// The ids of the user's steers on their way to the agent, as UIs are shown them.
    async fn steering(&self) -> Vec<String> {
        steering_of(&self.hub, self.id).await
    }
}

/// The ids of the user's steers `hub` holds for the agent, as `_sloppod/queue` shows them.
async fn steering_of(hub: &Hub, id: Uuid) -> Vec<String> {
    queue_ids(&hub.replay(id).await.unwrap().queue, "steering")
}

/// The ids in one of a `_sloppod/queue` notification's lists.
fn queue_ids(queue: &Value, list: &str) -> Vec<String> {
    queue["params"][list]
        .as_array()
        .into_iter()
        .flatten()
        .map(|m| m["id"].as_str().unwrap_or_default().to_owned())
        .collect()
}

/// The steers each `_sloppod/queue` notification sent so far showed, in order.
fn steering_sent(events: &mut tokio::sync::broadcast::Receiver<UiEvent>) -> Vec<Vec<String>> {
    std::iter::from_fn(|| events.try_recv().ok())
        .filter_map(|event| match event {
            UiEvent::Notification { message, .. } if message["method"] == "_sloppod/queue" => {
                Some(queue_ids(&message, "steering"))
            }
            _ => None,
        })
        .collect()
}

/// The text of what a request sent the agent, without the line telling it the time.
fn prompt_text(request: &Value) -> Vec<String> {
    let mut text = all_text(request);
    if time_line(request).is_some() {
        text.remove(0);
    }
    text
}

fn all_text(request: &Value) -> Vec<String> {
    request["params"]["prompt"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|block| block["text"].as_str().unwrap_or_default().to_owned())
        .collect()
}

/// The line telling the agent the time that a request leads with, if it does.
fn time_line(request: &Value) -> Option<String> {
    all_text(request)
        .into_iter()
        .next()
        .filter(|text| text.starts_with("[sloppod: it's "))
}

/// Waits until the hub has queued `n` messages; prompting happens on another task.
async fn wait_for_queue(harness: &Harness, n: usize) -> Vec<String> {
    for _ in 0..100 {
        let queued = harness.queued().await;
        if queued.len() == n {
            return queued;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the queue never reached {n}");
}

#[tokio::test]
async fn a_prompt_runs_a_turn() {
    let mut h = Harness::ready().await;
    let turn = h.prompt("Fix the build");
    let request = h.next().await;
    assert_eq!(request["method"], "session/prompt");
    assert_eq!(request["params"]["sessionId"], "agent-session");
    assert_eq!(prompt_text(&request), ["Fix the build"]);
    assert_eq!(h.phase().await, "working");
    assert_eq!(h.user_messages(), [("Fix the build".to_owned(), false)]);

    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    let result = turn.await.unwrap().unwrap();
    assert_eq!(result["stopReason"], "end_turn");
    assert_eq!(h.phase().await, "idle");
}

#[tokio::test]
async fn a_turn_yields_a_trace_with_its_prompt_and_its_proposals() {
    let mut h = Harness::ready().await;
    let (traces, exporter) = crate::traces::Traces::in_memory();
    h.hub.set_traces(traces.clone());
    let turn = h.prompt("Open a pull request");
    let request = h.next().await;
    let sent = request["params"]["_meta"]["traceparent"]
        .as_str()
        .expect("the prompt carries its trace")
        .to_owned();
    // The agent proposes, saying which of its spans asked.
    let agent =
        crate::traces::remote("00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01").unwrap();
    drop(traces.span("sloppod.proposal", h.id, Some(&agent), vec![]));
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    turn.await.unwrap().unwrap();

    let spans = exporter.get_finished_spans().unwrap();
    let span = |name: &str| spans.iter().find(|s| s.name == name).unwrap();
    let (root, prompt, proposal) = (
        span("sloppod.turn"),
        span("sloppod.prompt"),
        span("sloppod.proposal"),
    );
    assert_eq!(prompt.parent_span_id, root.span_context.span_id());
    assert_eq!(proposal.parent_span_id, prompt.span_context.span_id());
    assert_eq!(
        sent,
        format!(
            "00-{}-{}-01",
            prompt.span_context.trace_id(),
            prompt.span_context.span_id()
        )
    );
    assert_eq!(prompt.links.links[0].span_context, agent);
    assert!(
        root.attributes
            .contains(&opentelemetry::KeyValue::new("sloppod.turn.end", "ended"))
    );
}

#[tokio::test]
async fn the_agent_working_by_itself_after_a_turn_is_traced() {
    let mut h = Harness::ready().await;
    let (traces, exporter) = crate::traces::Traces::in_memory();
    h.hub.set_traces(traces.clone());
    let turn = h.prompt("Run the tests in the background");
    let request = h.next().await;
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    turn.await.unwrap().unwrap();
    // Bookkeeping outside a turn isn't work: with a result after it, no span.
    let commands = json!({"sessionUpdate": "available_commands_update", "availableCommands": []});
    from_agent(&h.hub, h.id, &h.agent, agent_update(commands)).await;
    let cost = json!({"amount": 0.1, "currency": "USD"});
    let bare = json!({"sessionUpdate": "usage_update", "used": 1, "size": 2, "cost": cost});
    from_agent(&h.hub, h.id, &h.agent, agent_update(bare)).await;
    // The background task's end starts Claude Code on its own, until its result.
    let say = json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Tests pass."}});
    from_agent(&h.hub, h.id, &h.agent, agent_update(say)).await;
    let result = json!({"sessionUpdate": "usage_update", "used": 1, "size": 2, "cost": cost,
        "_meta": {"_claude/origin": {"kind": "task-notification"}}});
    from_agent(&h.hub, h.id, &h.agent, agent_update(result)).await;

    let background = background_spans(&exporter).await;
    assert_eq!(background.len(), 1, "{background:?}");
    let spans = exporter.get_finished_spans().unwrap();
    let turn = spans.iter().find(|s| s.name == "sloppod.turn").unwrap();
    assert_eq!(background[0].links.links[0].span_context, turn.span_context);
    for attribute in [
        ("sloppod.agent.background.end", "ended"),
        ("sloppod.agent.background.origin", "task-notification"),
    ] {
        assert!(
            background[0]
                .attributes
                .contains(&opentelemetry::KeyValue::new(attribute.0, attribute.1)),
            "{attribute:?}"
        );
    }
}

/// The `sloppod.agent.background` spans written, which the hub writes in the background: once one is, a little
/// longer, so one too many shows.
async fn background_spans(
    exporter: &opentelemetry_sdk::trace::InMemorySpanExporter,
) -> Vec<opentelemetry_sdk::trace::SpanData> {
    let background = || {
        exporter
            .get_finished_spans()
            .unwrap()
            .into_iter()
            .filter(|s| s.name == "sloppod.agent.background")
            .collect::<Vec<_>>()
    };
    for _ in 0..100 {
        if !background().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    background()
}

#[tokio::test]
async fn a_turn_taken_over_from_a_link_that_went_is_traced_as_resumed() {
    let stopped = "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01";
    let turn = json!({"jsonrpc": "2.0", "id": 7, "method": "session/prompt",
        "params": {"sessionId": "agent-session", "_meta": {"traceparent": stopped}}});
    let h = Harness::starting().await;
    let (traces, exporter) = crate::traces::Traces::in_memory();
    h.hub.set_traces(traces);
    h.hub
        .adopt_agent(h.id, &h.agent, running(vec![turn.clone()]))
        .await;
    h.respond(&turn, json!({"stopReason": "end_turn"})).await;
    let mut spans = Vec::new();
    for _ in 0..100 {
        spans = exporter.get_finished_spans().unwrap();
        if spans.iter().any(|s| s.name == "sloppod.turn") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let turn = spans.iter().find(|s| s.name == "sloppod.turn").unwrap();
    assert!(
        turn.attributes
            .contains(&opentelemetry::KeyValue::new("sloppod.turn.resumed", true))
    );
    assert!(
        turn.attributes
            .contains(&opentelemetry::KeyValue::new("sloppod.turn.end", "ended"))
    );
    assert_eq!(
        turn.links.links[0].span_context,
        crate::traces::remote(stopped).unwrap()
    );
}

/// What the user's request sent the prompt from, with its span named as a UI or the API names it.
fn prompt_from(id: Uuid, text: &str, traceparent: &str) -> Value {
    json!({
        "sessionId": id,
        "prompt": [{"type": "text", "text": text}],
        "_meta": {"traceparent": traceparent},
    })
}

#[tokio::test]
async fn a_turn_links_to_the_requests_that_sent_its_prompts() {
    let mut h = Harness::ready().await;
    let (traces, exporter) = crate::traces::Traces::in_memory();
    h.hub.set_traces(traces.clone());
    let first = "00-11111111111111111111111111111111-1111111111111111-01";
    let (hub, id) = (h.hub.clone(), h.id);
    let turn = tokio::spawn({
        let hub = hub.clone();
        async move { hub.prompt(id, prompt_from(id, "Fix it", first)).await }
    });
    let request = h.next().await;
    // The agent gets the runtime's prompt span, not the user's.
    assert_ne!(request["params"]["_meta"]["traceparent"], first);
    // More, queued behind it, run together as the next turn; one taken back first runs in none.
    let send = |n: &str| {
        let traceparent = format!("00-{}-{}-01", n.repeat(16), n.repeat(8));
        let (hub, n) = (hub.clone(), n.to_owned());
        tokio::spawn(async move { hub.prompt(id, prompt_from(id, &n, &traceparent)).await })
    };
    let mut queued = vec![send("22")];
    wait_for_queue(&h, 1).await;
    let taken_back = send("44");
    let ids = wait_for_queue(&h, 2).await;
    hub.remove_queued(id, json!({"id": ids[1]})).await.unwrap();
    taken_back.await.unwrap().unwrap();
    queued.push(send("33"));
    wait_for_queue(&h, 2).await;
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    turn.await.unwrap().unwrap();
    let next = h.next().await;
    h.respond(&next, json!({"stopReason": "end_turn"})).await;
    for queued in queued {
        queued.await.unwrap().unwrap();
    }

    let spans = exporter.get_finished_spans().unwrap();
    let mut turns: Vec<_> = spans.iter().filter(|s| s.name == "sloppod.turn").collect();
    turns.sort_by_key(|s| s.start_time);
    let linked: Vec<Vec<String>> = turns
        .iter()
        .map(|turn| {
            let mut traces: Vec<String> = turn
                .links
                .links
                .iter()
                .map(|link| link.span_context.trace_id().to_string())
                .collect();
            traces.sort();
            traces
        })
        .collect();
    assert_eq!(
        linked,
        [vec!["1".repeat(32)], vec!["2".repeat(32), "3".repeat(32)]]
    );
}

#[tokio::test]
async fn a_message_sent_during_a_turn_waits_and_runs_next() {
    let mut h = Harness::ready().await;
    let first = h.prompt("First");
    let first_request = h.next().await;

    let second = h.prompt("Second");
    wait_for_queue(&h, 1).await;
    // Waiting messages aren't in the log until they run.
    assert_eq!(h.user_messages(), [("First".to_owned(), false)]);

    h.respond(&first_request, json!({"stopReason": "end_turn"}))
        .await;
    first.await.unwrap().unwrap();
    let second_request = h.next().await;
    assert_eq!(second_request["method"], "session/prompt");
    assert_eq!(prompt_text(&second_request), ["Second"]);
    assert!(h.queued().await.is_empty());
    assert_eq!(
        h.user_messages(),
        [("First".to_owned(), false), ("Second".to_owned(), false)]
    );

    h.respond(&second_request, json!({"stopReason": "end_turn"}))
        .await;
    second.await.unwrap().unwrap();
    assert_eq!(h.phase().await, "idle");
}

#[tokio::test]
async fn a_queued_message_can_be_steered_into_the_turn() {
    let mut h = Harness::ready().await;
    let first = h.prompt("First");
    let first_request = h.next().await;
    let second = h.prompt("Actually, use the other approach");
    let queued = wait_for_queue(&h, 1).await;

    let (hub, id) = (h.hub.clone(), h.id);
    let qid = queued[0].clone();
    let steer = tokio::spawn(async move { hub.steer_queued(id, json!({"id": qid})).await });
    let steering = h.next().await;
    assert_eq!(steering["method"], "_session/steering");
    assert_eq!(prompt_text(&steering), ["Actually, use the other approach"]);
    h.respond(&steering, json!({"outcome": "injected"})).await;
    steer.await.unwrap().unwrap();

    // The steered message is in the log as a steer, and its own prompt is answered.
    assert!(h.queued().await.is_empty());
    assert_eq!(
        h.user_messages(),
        [
            ("First".to_owned(), false),
            ("Actually, use the other approach".to_owned(), true)
        ]
    );
    second.await.unwrap().unwrap();

    h.respond(&first_request, json!({"stopReason": "end_turn"}))
        .await;
    first.await.unwrap().unwrap();
    assert_eq!(h.phase().await, "idle");
}

#[tokio::test]
async fn a_steered_message_is_kept_until_the_agent_takes_it() {
    let mut h = Harness::ready().await;
    let first = h.prompt("First");
    let first_request = h.next().await;
    let second = h.prompt("Steered");
    let queued = wait_for_queue(&h, 1).await;
    let (hub, id, qid) = (h.hub.clone(), h.id, queued[0].clone());
    let steer = tokio::spawn(async move { hub.steer_queued(id, json!({"id": qid})).await });
    let steering = h.next().await;
    assert_eq!(steering["method"], "_session/steering");

    // Sent, but only in the runtime's hands until the agent answers: kept, and not in the log yet, but shown as steered
    // in rather than not at all.
    assert_eq!(kept_texts(&h).await, ["First", "Steered"]);
    assert_eq!(h.user_messages(), [("First".to_owned(), false)]);
    assert_eq!(h.steering().await, [queued[0].clone()]);
    // A UI that lost its connection meanwhile sends it again: it's had, and isn't queued twice.
    let resent = h
        .hub
        .prompt(
            h.id,
            json!({"sessionId": h.id, "prompt": [{"type": "text", "text": "Steered"}],
                "_meta": {"sloppod": {"messageId": queued[0]}}}),
        )
        .await
        .unwrap();
    assert_eq!(resent["_meta"]["sloppod"]["alreadyReceived"], true);
    assert!(h.queued().await.is_empty());

    h.respond(&steering, json!({"outcome": "injected"})).await;
    steer.await.unwrap().unwrap();
    second.await.unwrap().unwrap();
    assert_eq!(kept_texts(&h).await, ["First"], "only the running turn's");
    assert!(h.steering().await.is_empty(), "it's in the log now");
    assert_eq!(
        h.user_messages(),
        [("First".to_owned(), false), ("Steered".to_owned(), true)]
    );
    h.respond(&first_request, json!({"stopReason": "end_turn"}))
        .await;
    first.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_steered_message_the_agent_never_got_goes_back_to_its_place_in_the_queue() {
    let mut h = Harness::ready().await;
    let first = h.prompt("First");
    let first_request = h.next().await;
    let a = h.prompt("A");
    wait_for_queue(&h, 1).await;
    let b = h.prompt("B");
    wait_for_queue(&h, 2).await;
    let c = h.prompt("C");
    let queued = wait_for_queue(&h, 3).await;

    let (hub, id, qid) = (h.hub.clone(), h.id, queued[1].clone());
    let steer = tokio::spawn(async move { hub.steer_queued(id, json!({"id": qid})).await });
    let steering = h.next().await;
    let failed = json!({"jsonrpc": "2.0", "id": steering["id"], "error": {"code": -32603, "message": "boom"}});
    from_agent(&h.hub, h.id, &h.agent, failed).await;
    let error = steer.await.unwrap().unwrap_err();
    assert!(error.message.contains("queue"), "{}", error.message);

    // Back where it was, waiting, and not shown as received.
    assert_eq!(h.queued().await, queued);
    assert!(h.steering().await.is_empty());
    assert_eq!(kept_texts(&h).await, ["First", "A", "B", "C"]);
    assert_eq!(h.user_messages(), [("First".to_owned(), false)]);

    // It runs with the rest when the turn ends, and its own prompt is answered then.
    h.respond(&first_request, json!({"stopReason": "end_turn"}))
        .await;
    first.await.unwrap().unwrap();
    let next = h.next().await;
    assert_eq!(prompt_text(&next), ["A", "B", "C"]);
    h.respond(&next, json!({"stopReason": "end_turn"})).await;
    for message in [a, b, c] {
        assert_eq!(message.await.unwrap().unwrap()["stopReason"], "end_turn");
    }
    assert_eq!(
        h.user_messages(),
        [
            ("First".to_owned(), false),
            ("A".to_owned(), false),
            ("B".to_owned(), false),
            ("C".to_owned(), false)
        ]
    );
}

#[tokio::test]
async fn steers_that_fail_together_go_back_in_their_order() {
    let mut h = Harness::ready().await;
    let first = h.prompt("First");
    let first_request = h.next().await;
    let _a = h.prompt("A");
    wait_for_queue(&h, 1).await;
    let _b = h.prompt("B");
    let queued = wait_for_queue(&h, 2).await;

    let (hub, id) = (h.hub.clone(), h.id);
    let steer = |qid: String| {
        let hub = hub.clone();
        tokio::spawn(async move { hub.steer_queued(id, json!({"id": qid})).await })
    };
    let steer_a = steer(queued[0].clone());
    let steering_a = h.next().await;
    let steer_b = steer(queued[1].clone());
    let steering_b = h.next().await;
    for steering in [&steering_a, &steering_b] {
        let failed = json!({"jsonrpc": "2.0", "id": steering["id"], "error": {"code": -32603, "message": "boom"}});
        from_agent(&h.hub, h.id, &h.agent, failed).await;
    }
    assert!(steer_a.await.unwrap().is_err());
    assert!(steer_b.await.unwrap().is_err());
    assert_eq!(h.queued().await, queued);

    h.respond(&first_request, json!({"stopReason": "end_turn"}))
        .await;
    first.await.unwrap().unwrap();
    assert_eq!(prompt_text(&h.next().await), ["A", "B"]);
}

#[tokio::test]
async fn a_failed_steer_of_a_restored_message_goes_back_in_its_place() {
    let mut h = Harness::ready().await;
    let _first = h.prompt("First");
    let turn = next_prompt(&mut h.to_agent).await;
    let _a = h.prompt("A");
    wait_for_queue(&h, 1).await;
    let _b = h.prompt("B");
    let queued = wait_for_queue(&h, 2).await;

    // The runtime restarts; the agent still has its turn open, with A and B waiting behind it.
    let (hub, agent, mut to_agent) = restarted(&h).await;
    hub.adopt_agent(h.id, &agent, running(vec![turn.clone()]))
        .await;
    let waiting = |hub: Arc<Hub>| async move {
        let replay = hub.replay(h.id).await.unwrap();
        replay.queue["params"]["messages"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|m| m["id"].as_str().unwrap_or_default().to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(waiting(hub.clone()).await, queued);

    let steer = {
        let (hub, id, qid) = (hub.clone(), h.id, queued[0].clone());
        tokio::spawn(async move { hub.steer_queued(id, json!({"id": qid})).await })
    };
    let steering = loop {
        if let Some(ToSupervisor::Acp { message }) = to_agent.recv().await {
            break message;
        }
    };
    assert_eq!(steering["method"], "_session/steering");
    let failed = json!({"jsonrpc": "2.0", "id": steering["id"], "error": {"code": -32603, "message": "boom"}});
    from_agent(&hub, h.id, &agent, failed).await;
    assert!(steer.await.unwrap().is_err());
    assert_eq!(waiting(hub.clone()).await, queued);

    let answer = json!({"jsonrpc": "2.0", "id": turn["id"], "result": {"stopReason": "end_turn"}});
    from_agent(&hub, h.id, &agent, answer).await;
    assert_eq!(prompt_text(&next_prompt(&mut to_agent).await), ["A", "B"]);
}

#[tokio::test]
async fn steering_a_message_while_the_agent_is_down_leaves_it_queued() {
    let mut h = Harness::ready().await;
    let _first = h.prompt("First");
    h.next().await;
    let second = h.prompt("Steered");
    let queued = wait_for_queue(&h, 1).await;
    h.hub.detach_agent(h.id, &h.agent).await;

    assert!(
        h.hub
            .steer_queued(h.id, json!({"id": queued[0]}))
            .await
            .is_err()
    );
    assert_eq!(h.queued().await, queued);
    assert_eq!(kept_texts(&h).await, ["First", "Steered"]);
    // With the turn its link cut off, which the agent never answered.
    assert_eq!(h.user_messages(), [("First".to_owned(), false)]);

    // The agent that comes back gets it.
    h.replace_agent().await;
    let request = h.next().await;
    assert_eq!(
        prompt_text(&request),
        ["First", "Steered", crate::session::CUT_OFF_NOTICE]
    );
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    second.await.unwrap().unwrap();
    assert_eq!(
        h.user_messages(),
        [
            ("First".to_owned(), false),
            (crate::session::CUT_OFF_NOTICE.to_owned(), false),
            ("Steered".to_owned(), false)
        ]
    );
}

#[tokio::test]
async fn the_uis_hear_the_queue_empty_when_an_agent_coming_up_runs_it() {
    let mut h = Harness::ready().await;
    let _first = h.prompt("First");
    h.next().await;
    let second = h.prompt("Queued");
    wait_for_queue(&h, 1).await;
    // Its agent restarts, for new MCP servers say, with the message still shown as queued.
    h.hub.detach_agent(h.id, &h.agent).await;
    let mut events = h.hub.subscribe(h.id);

    h.replace_agent().await;
    let request = h.next().await;
    assert_eq!(
        prompt_text(&request),
        ["First", "Queued", crate::session::CUT_OFF_NOTICE]
    );
    let mut told = None;
    while let Ok(event) = events.try_recv() {
        if let UiEvent::Notification { message, .. } = event
            && message["method"] == "_sloppod/queue"
        {
            told = Some(message["params"]["messages"].clone());
        }
    }
    assert_eq!(told, Some(json!([])), "the UIs are told it ran");
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    second.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_queued_message_can_be_taken_back() {
    let mut h = Harness::ready().await;
    let first = h.prompt("First");
    let first_request = h.next().await;
    let kept = h.prompt("Kept");
    wait_for_queue(&h, 1).await;
    let taken = h.prompt("Taken back");
    let queued = wait_for_queue(&h, 2).await;

    let removed = h
        .hub
        .remove_queued(h.id, json!({"id": queued[1]}))
        .await
        .unwrap();
    assert_eq!(removed["prompt"][0]["text"], "Taken back");
    assert_eq!(taken.await.unwrap().unwrap()["stopReason"], "cancelled");
    assert_eq!(h.queued().await, [queued[0].clone()]);
    let stored = h.store.queues().await.unwrap();
    let texts: Vec<&str> = stored[0]
        .1
        .iter()
        .filter_map(|m| m["blocks"][0]["text"].as_str())
        .collect();
    // The running turn's message is kept too, until the agent answers it.
    assert_eq!(texts, ["First", "Kept"]);
    assert!(
        h.hub
            .remove_queued(h.id, json!({"id": queued[1]}))
            .await
            .is_err()
    );
    // A UI that didn't hear it was taken back sends it again; it doesn't run.
    let resend = |id: &String| json!({"sessionId": h.id, "prompt": [], "_meta": {"sloppod": {"messageId": id}}});
    assert!(
        !h.hub
            .is_new_prompt(h.id, &resend(&queued[1]))
            .await
            .unwrap()
    );
    assert!(
        !h.hub
            .is_new_prompt(h.id, &resend(&queued[0]))
            .await
            .unwrap(),
        "still queued"
    );
    let resent = h
        .hub
        .prompt(
            h.id,
            json!({"sessionId": h.id, "prompt": [{"type": "text", "text": "Taken back"}],
                "_meta": {"sloppod": {"messageId": queued[1]}}}),
        )
        .await
        .unwrap();
    assert_eq!(resent["stopReason"], "cancelled");
    assert_eq!(h.queued().await, [queued[0].clone()]);

    // It never runs; the rest of the queue still does.
    h.respond(&first_request, json!({"stopReason": "end_turn"}))
        .await;
    first.await.unwrap().unwrap();
    let next = h.next().await;
    assert_eq!(prompt_text(&next), ["Kept"]);
    h.respond(&next, json!({"stopReason": "end_turn"})).await;
    kept.await.unwrap().unwrap();
    assert_eq!(
        h.user_messages(),
        [("First".to_owned(), false), ("Kept".to_owned(), false)]
    );
}

/// A highlight of the session's, as the store keeps one.
fn highlight(id: Uuid, session: Uuid, text: &str) -> crate::db::HighlightRow {
    crate::db::HighlightRow {
        id,
        session_id: session,
        text: text.to_owned(),
        created_at: START.parse().unwrap(),
        seen_at: Some(START.parse().unwrap()),
        snoozed_until: None,
        retracted_at: None,
        retraction_reason: None,
    }
}

/// A highlight the user has just marked seen, as the store reports it to the route: the one outcome the agent hears
/// about (#462).
fn seen_highlight(id: Uuid, session: Uuid, text: &str) -> crate::db::Marked {
    crate::db::Marked::Seen(highlight(id, session, text))
}

/// A highlight the agent has taken back, so marking it seen changes nothing.
fn retracted_highlight(id: Uuid, session: Uuid, text: &str) -> crate::db::HighlightRow {
    crate::db::HighlightRow {
        seen_at: None,
        retracted_at: Some(START.parse().unwrap()),
        retraction_reason: Some("wrong".into()),
        ..highlight(id, session, text)
    }
}

#[tokio::test]
async fn a_seen_highlight_is_told_with_the_next_turn_and_starts_no_turn() {
    let mut h = Harness::ready().await;
    let id = Uuid::new_v4();
    h.hub
        .note_highlight_seen(
            h.id,
            &seen_highlight(id, h.id, "The build is green\nand the tag is pushed"),
        )
        .await;

    // Nothing goes to the agent for it, and it waits in the queue, where a restart would find it (#462).
    assert!(h.to_agent.try_recv().is_err());
    assert_eq!(
        kept_texts(&h).await,
        [format!(
            "sloppod: the user has seen your highlight {id}: The build is green"
        )]
    );

    // The user's next message carries it, with the highlight's id and what it said.
    let turn = h.prompt("Carry on");
    let request = h.next().await;
    assert_eq!(
        prompt_text(&request),
        [
            format!("sloppod: the user has seen your highlight {id}: The build is green"),
            "Carry on".to_owned(),
        ]
    );
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    turn.await.unwrap().unwrap();

    // Told once: the message after it carries nothing.
    let turn = h.prompt("And again");
    let request = h.next().await;
    assert_eq!(prompt_text(&request), ["And again"]);
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    turn.await.unwrap().unwrap();
}

#[tokio::test]
async fn two_seen_highlights_make_one_note() {
    let mut h = Harness::ready().await;
    let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
    h.hub
        .note_highlight_seen(h.id, &seen_highlight(first, h.id, "It's done"))
        .await;
    h.hub
        .note_highlight_seen(h.id, &seen_highlight(second, h.id, "Re-run the job"))
        .await;

    // One note, with a line for each: the agent gets it all in one prompt rather than one per highlight.
    assert_eq!(
        kept_texts(&h).await,
        [format!(
            "sloppod: the user has seen your highlight {first}: It's done\n\
             sloppod: the user has seen your highlight {second}: Re-run the job"
        )]
    );
    let turn = h.prompt("Carry on");
    let request = h.next().await;
    assert_eq!(prompt_text(&request).len(), 2);
    assert!(prompt_text(&request)[0].contains(&first.to_string()));
    assert!(prompt_text(&request)[0].contains(&second.to_string()));
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    turn.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_note_leads_a_message_that_was_already_waiting() {
    let mut h = Harness::ready().await;
    let id = Uuid::new_v4();
    let busy = h.prompt("Busy");
    let busy_request = h.next().await;

    // The user's message queues behind the turn, and they mark a highlight seen after that: the note still leads it,
    // whatever order the two joined the queue in (#462).
    let later = h.prompt("Later");
    tokio::time::sleep(Duration::from_millis(50)).await;
    h.hub
        .note_highlight_seen(h.id, &seen_highlight(id, h.id, "It's done"))
        .await;

    h.respond(&busy_request, json!({"stopReason": "end_turn"}))
        .await;
    busy.await.unwrap().unwrap();
    let next = h.next().await;
    assert_eq!(
        prompt_text(&next),
        [
            format!("sloppod: the user has seen your highlight {id}: It's done"),
            "Later".to_owned(),
        ]
    );
    h.respond(&next, json!({"stopReason": "end_turn"})).await;
    later.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_steer_the_agent_turns_into_a_prompt_still_carries_the_note() {
    let mut h = Harness::ready().await;
    let id = Uuid::new_v4();
    h.hub
        .note_highlight_seen(h.id, &seen_highlight(id, h.id, "It's done"))
        .await;

    // A steer on an agent whose turn it won't take: it asks for a prompt instead, and the note goes with that rather
    // than being lost with the steer (#462).
    let steer = {
        let (hub, session) = (h.hub.clone(), h.id);
        tokio::spawn(async move {
            hub.steer(
                session,
                json!({"sessionId": session, "prompt": [{"type": "text", "text": "Also this"}]}),
            )
            .await
        })
    };
    let steering = h.next().await;
    assert_eq!(steering["method"], "_session/steering");
    h.respond(&steering, json!({"outcome": "promptRequired"}))
        .await;
    let turn = h.next().await;
    assert_eq!(turn["method"], "session/prompt");
    assert_eq!(
        prompt_text(&turn),
        [
            format!("sloppod: the user has seen your highlight {id}: It's done"),
            "Also this".to_owned(),
        ]
    );
    // A turn of its own, in the log like any other, rather than a steer still waiting.
    assert!(h.steering().await.is_empty());
    assert_eq!(h.user_messages(), [("Also this".to_owned(), false)]);
    h.respond(&turn, json!({"stopReason": "end_turn"})).await;
    steer.await.unwrap().unwrap();
}

#[tokio::test]
async fn only_a_highlight_that_was_open_is_heard_about() {
    let mut h = Harness::ready().await;
    let id = Uuid::new_v4();
    // What the route passes on is what the store said came of the request: a second Seen, and one the agent took back
    // first, are both nothing the agent should be told the user has seen (#462).
    h.hub
        .note_highlight_seen(
            h.id,
            &crate::db::Marked::AlreadySeen(highlight(id, h.id, "It's done")),
        )
        .await;
    h.hub
        .note_highlight_seen(
            h.id,
            &crate::db::Marked::Retracted(retracted_highlight(id, h.id, "It's done")),
        )
        .await;
    assert!(h.store.queues().await.unwrap().is_empty());

    let turn = h.prompt("Carry on");
    let request = h.next().await;
    assert_eq!(prompt_text(&request), ["Carry on"]);
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    turn.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_seen_highlight_wakes_no_parked_session_not_even_after_a_restart() {
    let mut h = Harness::starting().await;
    h.store.set_phase(h.id, Phase::Parked, None).await.unwrap();
    let id = Uuid::new_v4();
    h.hub
        .note_highlight_seen(h.id, &seen_highlight(id, h.id, "It's done"))
        .await;
    assert!(h.to_agent.try_recv().is_err());
    assert_eq!(kept_texts(&h).await.len(), 1);

    // A restart restores the queue and wakes a session for anything in it that asks for one: a note doesn't (#462).
    let hub = Arc::new(Hub::new(h.store.clone()));
    hub.set_now(START.parse().unwrap());
    let woken = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = woken.clone();
    hub.set_waker(Arc::new(move |id, _| {
        seen.lock().unwrap().push(id);
        Box::pin(async { Ok(()) })
    }));
    hub.restore_queues().await.unwrap();
    assert!(woken.lock().unwrap().is_empty());

    // It's still waiting, and goes with the turn the user's next message starts, once the session is up again.
    let (tx, mut to_agent) = mpsc::unbounded_channel();
    let agent = Arc::new(AgentConn::new(tx));
    hub.attach_agent(h.id, agent.clone()).await;
    h.store.set_phase(h.id, Phase::Idle, None).await.unwrap();
    hub.agent_ready(h.id, &agent, "agent-session".into(), json!({}), None)
        .await;
    let params = json!({"sessionId": h.id, "prompt": [{"type": "text", "text": "Carry on"}]});
    tokio::spawn({
        let hub = hub.clone();
        async move { hub.prompt(h.id, params).await }
    });
    let request = next_prompt(&mut to_agent).await;
    assert_eq!(
        prompt_text(&request),
        [
            format!("sloppod: the user has seen your highlight {id}: It's done"),
            "Carry on".to_owned(),
        ]
    );
}

#[tokio::test]
async fn a_snoozed_highlight_leaves_the_agent_untold() {
    let mut h = Harness::ready().await;
    // A snooze is the store's and the UI's: the route queues nothing for the agent (#467), and what it hears about
    // with its next turn is the ones the user has seen (#462).
    h.hub
        .broadcast_highlight(&sloppod_protocol::api::Highlight {
            id: Uuid::new_v4(),
            session_id: h.id,
            text: "Put off until later".into(),
            created_at: START.into(),
            seen_at: None,
            snoozed_until: Some(START.into()),
            retracted_at: None,
            retraction_reason: None,
        });
    let turn = h.prompt("Carry on");
    let request = h.next().await;
    assert_eq!(prompt_text(&request), ["Carry on"]);
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    turn.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_notice_starts_a_turn_when_the_agent_is_idle() {
    let mut h = Harness::ready().await;
    h.hub
        .notify(h.id, "sloppod: your proposal was approved.".into())
        .await;
    let request = h.next().await;
    assert_eq!(request["method"], "session/prompt");
    assert_eq!(
        prompt_text(&request),
        ["sloppod: your proposal was approved."]
    );
    let notices: Vec<Value> = h
        .store
        .updates(h.id)
        .into_iter()
        .filter(|u| u["_meta"]["sloppod"]["notice"] == true)
        .collect();
    assert_eq!(notices.len(), 1);
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
}

#[tokio::test]
async fn a_notice_waits_for_a_compaction_to_end() {
    let mut h = Harness::ready().await;
    let turn = h.prompt("First");
    let turn_request = h.next().await;
    let compaction = |status: &str| {
        json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "agent-session", "update": {
            "sessionUpdate": "compaction_update", "compactionId": "c1", "status": status,
        }}})
    };
    from_agent(&h.hub, h.id, &h.agent, compaction("in_progress")).await;

    h.hub
        .notify(h.id, "sloppod: your proposal was approved.".into())
        .await;
    // Steering it in now would cut the compaction off.
    tokio::time::sleep(Duration::from_millis(200)).await;
    h.agent_sent_nothing();

    from_agent(&h.hub, h.id, &h.agent, compaction("completed")).await;
    let steering = h.next().await;
    assert_eq!(steering["method"], "_session/steering");
    assert_eq!(
        prompt_text(&steering),
        ["sloppod: your proposal was approved."]
    );
    h.respond(&steering, json!({"outcome": "injected"})).await;
    h.respond(&turn_request, json!({"stopReason": "end_turn"}))
        .await;
    turn.await.unwrap().unwrap();
}

fn tool_update(kind: &str, status: &str) -> Value {
    json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "agent-session", "update": {
        "sessionUpdate": kind, "toolCallId": "t1", "title": "cargo test", "status": status,
    }}})
}

#[tokio::test]
async fn a_notice_waits_for_a_tool_call_to_end() {
    let mut h = Harness::ready().await;
    let turn = h.prompt("First");
    let turn_request = h.next().await;
    from_agent(&h.hub, h.id, &h.agent, tool_update("tool_call", "pending")).await;
    from_agent(
        &h.hub,
        h.id,
        &h.agent,
        tool_update("tool_call_update", "in_progress"),
    )
    .await;

    h.hub
        .notify(h.id, "sloppod: your proposal was approved.".into())
        .await;
    // Steering it in now would cancel the tool call, which the agent reads as the user telling it to stop.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(h.to_agent.try_recv().is_err());
    assert_eq!(
        kept_texts(&h).await,
        ["First", "sloppod: your proposal was approved."],
        "kept while it waits"
    );

    from_agent(
        &h.hub,
        h.id,
        &h.agent,
        tool_update("tool_call_update", "completed"),
    )
    .await;
    let steering = h.next().await;
    assert_eq!(steering["method"], "_session/steering");
    assert_eq!(
        prompt_text(&steering),
        ["sloppod: your proposal was approved."]
    );
    h.respond(&steering, json!({"outcome": "injected"})).await;
    h.respond(&turn_request, json!({"stopReason": "end_turn"}))
        .await;
    turn.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_notice_waits_for_a_permission_request_to_be_answered() {
    let mut h = Harness::ready().await;
    let turn = h.prompt("First");
    let turn_request = h.next().await;
    let request = json!({"jsonrpc": "2.0", "id": "p-1", "method": "session/request_permission", "params": {
        "sessionId": "agent-session", "toolCall": {"toolCallId": "t1"},
        "options": [{"optionId": "allow", "name": "Allow", "kind": "allow_once"}],
    }});
    from_agent(&h.hub, h.id, &h.agent, request).await;

    h.hub
        .notify(h.id, "sloppod: your proposal was approved.".into())
        .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(h.to_agent.try_recv().is_err());

    let (pid, _, _) = h.hub.replay(h.id).await.unwrap().permissions[0].clone();
    let allow = json!({"outcome": {"outcome": "selected", "optionId": "allow"}});
    h.hub
        .answer_permission(h.id, pid, Ok(allow), "a test")
        .await;
    assert_eq!(h.next().await["id"], "p-1");
    let steering = h.next().await;
    assert_eq!(steering["method"], "_session/steering");
    h.respond(&steering, json!({"outcome": "injected"})).await;
    h.respond(&turn_request, json!({"stopReason": "end_turn"}))
        .await;
    turn.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_relinked_agents_permission_request_holds_a_notice_only_until_it_is_answered() {
    let mut h = Harness::ready().await;
    let _turn = h.prompt("First");
    let turn_request = h.next().await;
    let request = json!({"jsonrpc": "2.0", "id": "p-1", "method": "session/request_permission", "params": {
        "sessionId": "agent-session", "toolCall": {"toolCallId": "t1"},
        "options": [{"optionId": "allow", "name": "Allow", "kind": "allow_once"}],
    }});
    from_agent(&h.hub, h.id, &h.agent, request.clone()).await;
    h.hub
        .notify(h.id, "sloppod: your proposal was approved.".into())
        .await;

    // The supervisor links again before the runtime noticed the old link was gone, and reports the request still
    // open; the old link is never detached.
    let (tx, to_agent) = mpsc::unbounded_channel();
    h.agent = Arc::new(AgentConn::new(tx));
    h.to_agent = to_agent;
    h.hub.attach_agent(h.id, h.agent.clone()).await;
    let mut relinked = running(vec![turn_request]);
    relinked.waiting = vec![request];
    h.hub.adopt_agent(h.id, &h.agent, relinked).await;

    let permissions = h.hub.replay(h.id).await.unwrap().permissions;
    assert_eq!(permissions.len(), 1, "asked once, under the new link");
    let allow = json!({"outcome": {"outcome": "selected", "optionId": "allow"}});
    h.hub
        .answer_permission(h.id, permissions[0].0, Ok(allow), "a test")
        .await;
    assert_eq!(h.next().await["id"], "p-1");
    let steering = h.next().await;
    assert_eq!(steering["method"], "_session/steering");
    assert_eq!(
        prompt_text(&steering),
        ["sloppod: your proposal was approved."]
    );
}

#[tokio::test]
async fn a_direct_steer_is_logged_once_the_agent_takes_it_and_not_if_it_fails() {
    let mut h = Harness::ready().await;
    let first = h.prompt("First");
    let first_request = h.next().await;
    let (hub, id) = (h.hub.clone(), h.id);
    let steer = |text: &str| {
        let hub = hub.clone();
        let params = json!({"sessionId": id, "prompt": [{"type": "text", "text": text}],
            "_meta": {"sloppod": {"messageId": Uuid::new_v4()}}});
        tokio::spawn(async move { hub.steer(id, params).await })
    };

    // Kept while it's on its way, shown to UIs as steered in, and logged once the agent has it.
    let mut events = h.hub.subscribe(h.id);
    let taken = steer("Taken");
    let steering = h.next().await;
    assert_eq!(kept_texts(&h).await, ["First", "Taken"]);
    assert_eq!(h.user_messages(), [("First".to_owned(), false)]);
    let shown = h.steering().await;
    assert_eq!(shown.len(), 1);
    assert_eq!(steering_sent(&mut events), [shown]);
    h.respond(&steering, json!({"outcome": "injected"})).await;
    taken.await.unwrap().unwrap();
    assert_eq!(kept_texts(&h).await, ["First"], "only the running turn's");
    assert_eq!(steering_sent(&mut events), [Vec::<String>::new()]);

    // One the agent never got errors, isn't logged, and isn't kept: the client has it to send again.
    let lost = steer("Lost");
    let steering = h.next().await;
    let failed = json!({"jsonrpc": "2.0", "id": steering["id"], "error": {"code": -32603, "message": "boom"}});
    from_agent(&h.hub, h.id, &h.agent, failed).await;
    assert!(lost.await.unwrap().is_err());
    assert_eq!(kept_texts(&h).await, ["First"], "only the running turn's");
    assert!(h.queued().await.is_empty());
    assert!(h.steering().await.is_empty());
    assert_eq!(steering_sent(&mut events).last(), Some(&Vec::new()));
    assert_eq!(
        h.user_messages(),
        [("First".to_owned(), false), ("Taken".to_owned(), true)]
    );

    h.respond(&first_request, json!({"stopReason": "end_turn"}))
        .await;
    first.await.unwrap().unwrap();
}

#[tokio::test]
async fn the_users_steer_goes_in_during_a_tool_call() {
    let mut h = Harness::ready().await;
    let _turn = h.prompt("First");
    h.next().await;
    from_agent(
        &h.hub,
        h.id,
        &h.agent,
        tool_update("tool_call", "in_progress"),
    )
    .await;
    let (hub, id) = (h.hub.clone(), h.id);
    tokio::spawn(async move {
        hub.steer(
            id,
            json!({"sessionId": id, "prompt": [{"type": "text", "text": "Also this"}]}),
        )
        .await
    });
    let steering = h.next().await;
    assert_eq!(steering["method"], "_session/steering");
    assert_eq!(prompt_text(&steering), ["Also this"]);
}

#[tokio::test]
async fn a_turn_that_ends_mid_compaction_lets_waiting_steers_go() {
    let mut h = Harness::ready().await;
    let turn = h.prompt("First");
    let turn_request = h.next().await;
    let compacting = json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "agent-session", "update": {
        "sessionUpdate": "compaction_update", "compactionId": "c1", "status": "in_progress",
    }}});
    from_agent(&h.hub, h.id, &h.agent, compacting).await;
    h.hub
        .notify(h.id, "sloppod: your proposal was approved.".into())
        .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    h.agent_sent_nothing();

    // The compaction's own end never comes; the turn's does.
    h.respond(&turn_request, json!({"stopReason": "end_turn"}))
        .await;
    turn.await.unwrap().unwrap();
    let steering = h.next().await;
    assert_eq!(steering["method"], "_session/steering");
    h.respond(&steering, json!({"outcome": "promptRequired"}))
        .await;
    let notice_turn = h.next().await;
    assert_eq!(notice_turn["method"], "session/prompt");
    assert_eq!(
        prompt_text(&notice_turn),
        ["sloppod: your proposal was approved."]
    );
    h.respond(&notice_turn, json!({"stopReason": "end_turn"}))
        .await;
}

#[tokio::test]
async fn stopping_a_session_mid_compaction_fails_waiting_steers() {
    let mut h = Harness::ready().await;
    let _turn = h.prompt("First");
    h.next().await;
    let compacting = json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "agent-session", "update": {
        "sessionUpdate": "compaction_update", "compactionId": "c1", "status": "in_progress",
    }}});
    from_agent(&h.hub, h.id, &h.agent, compacting).await;
    let (hub, id) = (h.hub.clone(), h.id);
    let steer = tokio::spawn(async move {
        hub.steer(
            id,
            json!({"sessionId": id, "prompt": [{"type": "text", "text": "Also this"}]}),
        )
        .await
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!steer.is_finished());

    h.hub.stop(h.id).await.unwrap();
    let result = tokio::time::timeout(Duration::from_secs(5), steer)
        .await
        .expect("the steer is still waiting")
        .unwrap();
    assert!(result.is_err());
}

#[tokio::test]
async fn a_message_sent_again_does_not_run_twice() {
    let mut h = Harness::ready().await;
    let message_id = Uuid::new_v4();
    let params = json!({"sessionId": h.id, "prompt": [{"type": "text", "text": "Once"}],
        "_meta": {"sloppod": {"messageId": message_id}}});
    let first = {
        let (hub, id, params) = (h.hub.clone(), h.id, params.clone());
        tokio::spawn(async move { hub.prompt(id, params).await })
    };
    let request = h.next().await;
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    first.await.unwrap().unwrap();

    // The UI couldn't tell it arrived, e.g. it only loaded the latest of a long history, and sends it again. It
    // isn't a new message, so a model the user picked isn't moved onto for it.
    assert!(!h.hub.is_new_prompt(h.id, &params).await.unwrap());
    let other = json!({"sessionId": h.id, "prompt": [], "_meta": {"sloppod": {"messageId": Uuid::new_v4()}}});
    assert!(h.hub.is_new_prompt(h.id, &other).await.unwrap());
    let again = h.hub.prompt(h.id, params).await.unwrap();
    assert_eq!(again["_meta"]["sloppod"]["alreadyReceived"], true);
    while let Ok(message) = h.to_agent.try_recv() {
        assert!(
            !matches!(message, ToSupervisor::Acp { .. }),
            "the agent was sent {message:?}"
        );
    }
    assert_eq!(h.user_messages(), [("Once".to_owned(), false)]);
}

impl Harness {
    /// Nothing but non-ACP messages (transcript syncs) went to the agent.
    fn agent_sent_nothing(&mut self) {
        while let Ok(message) = self.to_agent.try_recv() {
            assert!(
                !matches!(message, ToSupervisor::Acp { .. }),
                "the agent was sent {message:?}"
            );
        }
    }

    /// The agent's pod went away and a new one came up.
    async fn replace_agent(&mut self) {
        self.hub.detach_agent(self.id, &self.agent).await;
        let (tx, to_agent) = mpsc::unbounded_channel();
        self.agent = Arc::new(AgentConn::new(tx));
        self.to_agent = to_agent;
        self.hub.attach_agent(self.id, self.agent.clone()).await;
        self.agent_ready().await;
    }
}

const STOPPED: &str = "sloppod: your pod was stopped.";

#[tokio::test]
async fn a_retired_agent_gets_no_more_work_and_its_replacement_gets_the_notice() {
    let mut h = Harness::ready().await;
    // Its pod is going away with the agent idle.
    h.hub.retire_agent(h.id, &h.agent).await;
    h.hub.notify(h.id, STOPPED.into()).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    h.agent_sent_nothing();
    assert_eq!(
        h.store.queues().await.unwrap().len(),
        1,
        "kept through the restart"
    );

    h.replace_agent().await;
    assert_eq!(prompt_text(&h.next().await), [STOPPED]);
}

#[tokio::test]
async fn a_turn_that_ends_after_its_agent_retired_hands_nothing_on_to_it() {
    let mut h = Harness::ready().await;
    let turn = h.prompt("Busy");
    let request = h.next().await;
    // The report arrives during the turn, and the turn then ends before the link goes.
    h.hub.retire_agent(h.id, &h.agent).await;
    h.hub.notify(h.id, STOPPED.into()).await;
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    turn.await.unwrap().unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    h.agent_sent_nothing();

    h.replace_agent().await;
    assert_eq!(prompt_text(&h.next().await), [STOPPED]);
}

#[tokio::test]
async fn a_replaced_links_updates_are_neither_recorded_nor_hold_notices() {
    let mut h = Harness::ready().await;
    let old = h.agent.clone();
    h.replace_agent().await;
    let turn = h.prompt("First");
    let turn_request = h.next().await;

    // The old link, half-open, still says a tool call started.
    from_agent(&h.hub, h.id, &old, tool_update("tool_call", "pending")).await;
    assert!(
        !h.store
            .updates(h.id)
            .iter()
            .any(|u| u["toolCallId"] == "t1"),
        "not recorded"
    );

    // Nothing runs on the current link, so a notice goes straight in.
    h.hub
        .notify(h.id, "sloppod: your proposal was approved.".into())
        .await;
    let steering = h.next().await;
    assert_eq!(steering["method"], "_session/steering");
    h.respond(&steering, json!({"outcome": "injected"})).await;
    h.respond(&turn_request, json!({"stopReason": "end_turn"}))
        .await;
    turn.await.unwrap().unwrap();
}

#[tokio::test]
async fn running_commands_are_known_from_the_current_agent_only() {
    let h = Harness::ready().await;
    assert_eq!(
        h.hub.commands(h.id).await,
        None,
        "unknown until the supervisor says"
    );
    h.hub.set_commands(h.id, &h.agent, 2, Vec::new()).await;
    assert_eq!(h.hub.commands(h.id).await, Some(2));

    // A new agent starts unknown, and an old one's word no longer counts.
    let (tx, _rx) = mpsc::unbounded_channel();
    let newer = Arc::new(AgentConn::new(tx));
    h.hub.attach_agent(h.id, newer.clone()).await;
    assert_eq!(h.hub.commands(h.id).await, None);
    h.hub.set_commands(h.id, &h.agent, 5, Vec::new()).await;
    assert_eq!(h.hub.commands(h.id).await, None);
    h.hub.set_commands(h.id, &newer, 0, Vec::new()).await;
    assert_eq!(h.hub.commands(h.id).await, Some(0));
}

#[tokio::test(start_paused = true)]
async fn the_session_shows_its_running_commands_and_its_uis_hear_when_they_change() {
    let h = Harness::ready().await;
    let first = shown(&h).await;
    assert_eq!((first.commands, first.command_lines.len()), (None, 0));

    let mut events = h.hub.subscribe(h.id);
    let lines = vec!["cargo test".to_owned(), "npm run build".to_owned()];
    // A second on, so what was stored last doesn't hold this back.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    h.hub.set_commands(h.id, &h.agent, 2, lines.clone()).await;
    // Served from the row, which the push stored them in before it went out (ADR 38).
    let now = shown(&h).await;
    assert_eq!((now.commands, now.command_lines), (Some(2), lines.clone()));
    let told = |event: UiEvent| match event {
        UiEvent::Notification { message, .. } if message["method"] == "_sloppod/session" => {
            Some(message["params"]["session"]["commands"].clone())
        }
        _ => None,
    };
    assert_eq!(told(events.try_recv().unwrap()), Some(json!(2)));
    // Told once: the same again isn't a change.
    h.hub.set_commands(h.id, &h.agent, 2, lines).await;
    assert!(events.try_recv().is_err());

    // A dropped link makes it unknown again, stored at most a second after the last store.
    h.hub
        .attach_agent(h.id, Arc::new(AgentConn::new(mpsc::unbounded_channel().0)))
        .await;
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert_eq!(shown(&h).await.commands, None);
}

#[tokio::test]
async fn a_prompt_during_a_pod_replacement_waits_for_the_new_agent() {
    let mut h = Harness::ready().await;
    // A prompt arrives while the old pod is being deleted.
    let (hub, id) = (h.hub.clone(), h.id);
    let prompt = std::sync::Arc::new(tokio::sync::Mutex::new(None));
    let started = prompt.clone();
    let replaced = h
        .hub
        .replace_pod(h.id, || async move {
            let params =
                json!({"sessionId": id, "prompt": [{"type": "text", "text": "Meanwhile"}]});
            *started.lock().await = Some(tokio::spawn(async move { hub.prompt(id, params).await }));
            tokio::time::sleep(Duration::from_millis(50)).await;
            Ok(())
        })
        .await
        .unwrap();
    assert!(replaced);
    h.agent_sent_nothing();

    h.replace_agent().await;
    let request = h.next().await;
    assert_eq!(prompt_text(&request), ["Meanwhile"]);
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    prompt.lock().await.take().unwrap().await.unwrap().unwrap();
}

#[tokio::test]
async fn a_quiet_agent_is_restarted_and_a_prompt_meanwhile_waits_for_it() {
    let mut h = Harness::ready().await;
    h.hub.set_commands(h.id, &h.agent, 0, Vec::new()).await;
    assert!(h.hub.restart_agent(h.id).await.unwrap());
    let mut asked = false;
    while let Ok(message) = h.to_agent.try_recv() {
        asked |= matches!(message, ToSupervisor::Restart);
    }
    assert!(asked, "the supervisor wasn't asked to restart the agent");

    let (hub, id) = (h.hub.clone(), h.id);
    let prompt = tokio::spawn(async move {
        let params = json!({"sessionId": id, "prompt": [{"type": "text", "text": "Meanwhile"}]});
        hub.prompt(id, params).await
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    h.agent_sent_nothing();

    // The supervisor's next link launches it again.
    h.replace_agent().await;
    let request = h.next().await;
    assert_eq!(prompt_text(&request), ["Meanwhile"]);
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    prompt.await.unwrap().unwrap();
}

fn names(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

impl Harness {
    /// The agent restarted in its pod, with `servers`, of which `missing` didn't answer as it started.
    async fn start_again(&mut self, servers: &[&str], missing: &[&str]) {
        self.hub.detach_agent(self.id, &self.agent).await;
        let (tx, to_agent) = mpsc::unbounded_channel();
        let agent = AgentConn::new(tx);
        agent.allow_restart();
        agent.started_with(Some(names(servers)));
        agent.started_without(names(missing));
        self.agent = Arc::new(agent);
        self.to_agent = to_agent;
        self.hub.attach_agent(self.id, self.agent.clone()).await;
        self.agent_ready().await;
        self.hub
            .set_commands(self.id, &self.agent, 0, Vec::new())
            .await;
    }
}

fn names_the_new_server(request: &Value) {
    let text = prompt_text(request).join("\n");
    assert!(
        text.contains("the victorialogs MCP server is now available") && !text.contains("docs"),
        "{text}"
    );
}

#[tokio::test]
async fn an_agent_restarted_for_a_server_granted_while_it_was_idle_gets_a_turn_to_use_it() {
    let mut h = Harness::ready().await;
    h.agent.allow_restart();
    h.agent.started_with(Some(names(&["docs"])));
    h.hub.set_commands(h.id, &h.agent, 0, Vec::new()).await;
    // Not due for the servers it has.
    assert!(
        !h.hub
            .restart_agent_for(h.id, &names(&["docs"]))
            .await
            .unwrap()
    );

    let servers = names(&["docs", "victorialogs"]);
    assert!(h.hub.restart_agent_for(h.id, &servers).await.unwrap());
    tokio::time::sleep(Duration::from_millis(50)).await;
    h.agent_sent_nothing();

    h.start_again(&["docs", "victorialogs"], &[]).await;
    names_the_new_server(&h.next().await);
}

#[tokio::test]
async fn a_granted_server_that_was_down_as_the_agent_started_gets_its_turn_once_it_answers() {
    let mut h = Harness::ready().await;
    h.agent.allow_restart();
    h.agent.started_with(Some(names(&["docs"])));
    h.hub.set_commands(h.id, &h.agent, 0, Vec::new()).await;
    let servers = names(&["docs", "victorialogs"]);
    assert!(h.hub.restart_agent_for(h.id, &servers).await.unwrap());

    // It didn't answer in time, so the agent hasn't got it yet.
    h.start_again(&["docs", "victorialogs"], &["victorialogs"])
        .await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    h.agent_sent_nothing();

    // It answers now, and the agent is restarted again to have it.
    h.agent.endpoints_up();
    assert!(h.hub.restart_agent_for(h.id, &servers).await.unwrap());
    h.start_again(&["docs", "victorialogs"], &[]).await;
    names_the_new_server(&h.next().await);
}

impl Harness {
    /// The supervisor linked again, to `hub`, with its agent still running: started with `servers`, of which
    /// `missing` didn't answer.
    async fn reattach(&mut self, hub: Arc<Hub>, servers: &[&str], missing: &[&str]) {
        let (tx, to_agent) = mpsc::unbounded_channel();
        let agent = AgentConn::new(tx);
        agent.allow_restart();
        let ready = AgentReady {
            agent_session_id: "agent-session".into(),
            capabilities: json!({}),
            mcp_servers: Some(names(servers)),
            missing: names(missing),
        };
        agent.started_as(&ready);
        self.hub = hub;
        self.agent = Arc::new(agent);
        self.to_agent = to_agent;
        self.hub.attach_agent(self.id, self.agent.clone()).await;
        let running = RunningAgent {
            ready,
            open: Vec::new(),
            waiting: Vec::new(),
        };
        self.hub.adopt_agent(self.id, &self.agent, running).await;
        self.hub
            .set_commands(self.id, &self.agent, 0, Vec::new())
            .await;
    }
}

#[tokio::test]
async fn a_granted_server_still_down_stays_due_across_a_new_link_and_a_runtime_restart() {
    let mut h = Harness::ready().await;
    h.agent.allow_restart();
    h.agent.started_with(Some(names(&["docs"])));
    h.hub.set_commands(h.id, &h.agent, 0, Vec::new()).await;
    let servers = names(&["docs", "victorialogs"]);
    assert!(h.hub.restart_agent_for(h.id, &servers).await.unwrap());
    h.start_again(&["docs", "victorialogs"], &["victorialogs"])
        .await;

    // The supervisor links again, still without it.
    let hub = h.hub.clone();
    h.reattach(hub, &["docs", "victorialogs"], &["victorialogs"])
        .await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    h.agent_sent_nothing();

    // So does a restarted runtime's.
    let hub = Arc::new(Hub::new(h.store.clone()));
    hub.set_now(START.parse().unwrap());
    h.reattach(hub, &["docs", "victorialogs"], &["victorialogs"])
        .await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    h.agent_sent_nothing();

    h.agent.endpoints_up();
    assert!(h.hub.restart_agent_for(h.id, &servers).await.unwrap());
    h.start_again(&["docs", "victorialogs"], &[]).await;
    names_the_new_server(&h.next().await);
}

#[tokio::test]
async fn an_agent_restarted_only_for_a_revoked_server_gets_no_turn() {
    let mut h = Harness::ready().await;
    h.agent.allow_restart();
    h.agent.started_with(Some(names(&["docs", "victorialogs"])));
    h.hub.set_commands(h.id, &h.agent, 0, Vec::new()).await;
    assert!(
        h.hub
            .restart_agent_for(h.id, &names(&["docs"]))
            .await
            .unwrap()
    );

    h.start_again(&["docs"], &[]).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    h.agent_sent_nothing();
    assert!(h.store.queues().await.unwrap().is_empty());
}

#[tokio::test]
async fn an_agent_is_restarted_only_once_a_report_on_its_commands_covers_its_last_turn() {
    let mut h = Harness::ready().await;
    // Its commands aren't known yet.
    assert!(!h.hub.restart_agent(h.id).await.unwrap());
    h.hub.set_commands(h.id, &h.agent, 0, Vec::new()).await;

    // A turn that ends now may have started a command the last report, of none, missed.
    let turn = h.prompt("Start something in the background");
    let request = h.next().await;
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    turn.await.unwrap().unwrap();
    assert!(!h.hub.restart_agent(h.id).await.unwrap());

    // It had: the next report says so.
    h.hub
        .set_commands(h.id, &h.agent, 1, vec!["sleep 600".into()])
        .await;
    let later =
        START.parse::<chrono::DateTime<chrono::Utc>>().unwrap() + chrono::TimeDelta::seconds(30);
    h.hub.set_now(later);
    assert!(!h.hub.restart_agent(h.id).await.unwrap());

    // Once it ends, and with the turn long enough ago, the agent is restarted.
    h.hub.set_commands(h.id, &h.agent, 0, Vec::new()).await;
    assert!(h.hub.restart_agent(h.id).await.unwrap());
}

#[tokio::test]
async fn a_busy_agent_isnt_restarted() {
    let mut h = Harness::ready().await;
    let _turn = h.prompt("Busy");
    h.next().await;
    assert!(!h.hub.restart_agent(h.id).await.unwrap());
    let h = Harness::ready().await;
    h.hub.set_commands(h.id, &h.agent, 1, Vec::new()).await;
    assert!(!h.hub.restart_agent(h.id).await.unwrap());
    let mut to_agent = h.to_agent;
    while let Ok(message) = to_agent.try_recv() {
        assert!(!matches!(message, ToSupervisor::Restart));
    }
}

#[tokio::test]
async fn a_busy_session_keeps_its_pod() {
    let mut h = Harness::ready().await;
    let _turn = h.prompt("Busy");
    h.next().await;
    let replaced = h
        .hub
        .replace_pod(h.id, || async {
            panic!("a busy session's pod was replaced")
        })
        .await
        .unwrap();
    assert!(!replaced);

    // Nor one whose agent has commands running.
    let h = Harness::ready().await;
    h.hub.set_commands(h.id, &h.agent, 1, Vec::new()).await;
    let replaced = h
        .hub
        .replace_pod(h.id, || async {
            panic!("a pod with commands running was replaced")
        })
        .await
        .unwrap();
    assert!(!replaced);
}

#[tokio::test]
async fn a_question_from_ask_user_doesnt_keep_the_pod() {
    // The runtime keeps the question and its answer reaches the agent in the new pod, so a session waiting days on
    // its user isn't held on an old image.
    let h = Harness::ready().await;
    let questions = json!([{"question": "Which backoff?", "options": [{"label": "Exponential"}, {"label": "Fixed"}]}]);
    h.hub.ask(h.id, questions).await.unwrap();
    h.hub.set_commands(h.id, &h.agent, 0, Vec::new()).await;
    assert_eq!(h.hub.busy(h.id).await, Some(false));
    assert!(h.hub.replace_pod(h.id, || async { Ok(()) }).await.unwrap());
    assert_eq!(h.hub.open_questions(h.id).await, 1);
}

#[tokio::test]
async fn the_idle_park_goes_past_a_question_from_ask_user_and_its_answer_wakes_the_session() {
    let h = Harness::ready().await;
    let mut woken = wakes(&h.hub);
    let questions = json!([{"question": "Which backoff?", "options": [{"label": "Exponential"}, {"label": "Fixed"}]}]);
    h.hub.ask(h.id, questions).await.unwrap();
    h.hub.set_commands(h.id, &h.agent, 0, Vec::new()).await;
    // Other quiet parks (settling, making room, waiting) still leave it up for the user.
    let busy = || async { panic!("a quiet park other than the idle one went past a question") };
    assert!(!h.hub.park_quiet(h.id, busy).await.unwrap());
    assert!(h.hub.park_idle(h.id, || async { Ok(()) }).await.unwrap());
    assert_eq!(h.phase().await, "parked");
    assert_eq!(h.hub.open_questions(h.id).await, 1);

    let replay = h.hub.replay(h.id).await.unwrap();
    let (pid, _, _) = replay.permissions.first().cloned().expect("the question");
    let answer = json!({"action": "accept", "content": {"question_0": "Exponential"}});
    h.hub
        .answer_permission(h.id, pid, Ok(answer), "a test")
        .await;
    let woke = tokio::time::timeout(Duration::from_secs(5), woken.recv()).await;
    assert_eq!(
        woke.expect("the answer wakes it"),
        Some((h.id, WakeFor::News))
    );
    assert_eq!(h.hub.open_questions(h.id).await, 0);
}

#[tokio::test]
async fn a_question_from_ask_user_keeps_a_sub_session_from_the_idle_park() {
    // Its answer's wake can find the tree full, and nothing would wake it once a slot frees.
    let h = Harness::ready().await;
    let mut row = h.store.get_session(h.id).await.unwrap().unwrap();
    row.parent_id = Some(Uuid::new_v4());
    h.store.add_session(row);
    let questions = json!([{"question": "Which backoff?", "options": [{"label": "Exponential"}, {"label": "Fixed"}]}]);
    h.hub.ask(h.id, questions).await.unwrap();
    h.hub.set_commands(h.id, &h.agent, 0, Vec::new()).await;
    let busy = || async { panic!("a sub-session with a question open was parked") };
    assert!(!h.hub.park_idle(h.id, busy).await.unwrap());
}

#[tokio::test]
async fn a_command_run_in_the_pod_gets_its_own_result() {
    let mut h = Harness::ready().await;
    let run = |input: &str| {
        let (agent, input) = (h.agent.clone(), input.to_owned());
        tokio::spawn(async move {
            agent
                .run(
                    vec!["judge".into()],
                    Vec::new(),
                    input,
                    Duration::from_secs(5),
                )
                .await
        })
    };
    let (first, second) = (run("one"), run("two"));
    let mut ids = Vec::new();
    while ids.len() < 2 {
        if let ToSupervisor::Run { id, input, .. } = h.to_agent.recv().await.unwrap() {
            ids.push((id, input));
        }
    }
    ids.sort_by_key(|(_, input)| input.clone());
    // Answered out of order, each gets its own.
    h.agent.run_result(ids[1].0, None, Some("failed".into()));
    h.agent.run_result(ids[0].0, Some("ok".into()), None);
    assert_eq!(first.await.unwrap(), Ok("ok".into()));
    assert_eq!(second.await.unwrap(), Err("failed".into()));

    // A link that goes fails what's still waiting, and what's run after it.
    let pending = run("three");
    tokio::time::sleep(Duration::from_millis(20)).await;
    h.agent.close();
    assert!(pending.await.unwrap().is_err());
    assert!(run("four").await.unwrap().is_err());

    // So does a run whose request can't be sent.
    let (tx, rx) = mpsc::unbounded_channel();
    drop(rx);
    let unsent = AgentConn::new(tx);
    let result = tokio::time::timeout(
        Duration::from_secs(1),
        unsent.run(
            vec!["judge".into()],
            Vec::new(),
            String::new(),
            Duration::from_secs(5),
        ),
    )
    .await
    .expect("a run whose request couldn't be sent waited");
    assert!(result.is_err());
}

#[tokio::test]
async fn a_turn_that_ends_well_is_handed_on_for_checking() {
    let mut h = Harness::ready().await;
    let (tx, mut ended) = mpsc::unbounded_channel();
    h.hub.set_turn_ended(Arc::new(move |id| {
        let tx = tx.clone();
        Box::pin(async move {
            let _ = tx.send(id);
        })
    }));
    let turn = h.prompt("Fine");
    let request = h.next().await;
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    turn.await.unwrap().unwrap();
    let id = tokio::time::timeout(Duration::from_secs(5), ended.recv())
        .await
        .unwrap();
    assert_eq!(id, Some(h.id));

    // One that fails isn't.
    let _failed = h.prompt("Fails");
    let request = h.next().await;
    let error = json!({"jsonrpc": "2.0", "id": request["id"], "error": {"code": -32603, "message": "upstream 503"}});
    from_agent(&h.hub, h.id, &h.agent, error).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(ended.try_recv().is_err());
}

#[tokio::test]
async fn a_conditional_notice_goes_only_to_the_session_as_it_was_seen() {
    let mut h = Harness::ready().await;
    let (seen, running) = h.hub.turn_state(h.id).await;
    assert!(!running);

    // A turn ends after it was seen: the notice is about the past.
    let turn = h.prompt("Meanwhile");
    let request = h.next().await;
    assert!(
        !h.hub
            .notify_when_idle(h.id, Some(seen), "stale".into())
            .await,
        "not while a turn runs"
    );
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    turn.await.unwrap().unwrap();
    assert!(
        !h.hub
            .notify_when_idle(h.id, Some(seen), "stale".into())
            .await
    );
    h.agent_sent_nothing();

    // As it was seen, the notice runs as a turn, and nothing else can start in between.
    let (seen, _) = h.hub.turn_state(h.id).await;
    assert!(
        h.hub
            .notify_when_idle(h.id, Some(seen), "sloppod: start it.".into())
            .await
    );
    assert!(h.hub.turn_state(h.id).await.1, "its turn is reserved");
    let request = h.next().await;
    assert_eq!(prompt_text(&request), ["sloppod: start it."]);
}

#[tokio::test]
async fn a_notice_for_an_idle_session_is_never_steered_into_a_turn() {
    let mut h = Harness::ready().await;
    let turn = h.prompt("Busy");
    let request = h.next().await;
    assert!(
        !h.hub
            .notify_when_idle(h.id, None, "sloppod: a newer image is out.".into())
            .await
    );
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    turn.await.unwrap().unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    while let Ok(message) = h.to_agent.try_recv() {
        assert!(
            !matches!(message, ToSupervisor::Acp { .. }),
            "the agent was sent {message:?}"
        );
    }
    // Once the session is idle, it goes as a turn of its own.
    assert!(
        h.hub
            .notify_when_idle(h.id, None, "sloppod: a newer image is out.".into())
            .await
    );
    let request = h.next().await;
    assert_eq!(prompt_text(&request), ["sloppod: a newer image is out."]);
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
}

#[tokio::test]
async fn a_notice_waits_for_the_agent_to_be_up() {
    let mut h = Harness::starting().await;
    h.hub
        .notify(h.id, "sloppod: the runtime restarted.".into())
        .await;
    h.agent_ready().await;
    let request = h.next().await;
    assert_eq!(request["method"], "session/prompt");
    assert_eq!(prompt_text(&request), ["sloppod: the runtime restarted."]);
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
}

#[tokio::test]
async fn an_adopted_turn_runs_on_and_ends_as_usual() {
    let turn = json!({"jsonrpc": "2.0", "id": 7, "method": "session/prompt", "params": {"sessionId": "agent-session"}});
    let mut h = Harness::adopted(vec![turn.clone()], Vec::new()).await;
    assert_eq!(h.phase().await, "working");

    let next = h.prompt("Next");
    wait_for_queue(&h, 1).await;
    h.respond(&turn, json!({"stopReason": "end_turn"})).await;
    let request = h.next().await;
    assert_eq!(request["method"], "session/prompt");
    assert_eq!(prompt_text(&request), ["Next"]);
    // Numbered past the request the earlier link left open.
    assert!(request["id"].as_i64().unwrap() > 7);

    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    next.await.unwrap().unwrap();
    assert_eq!(h.phase().await, "idle");
}

#[tokio::test]
async fn an_adopted_question_is_shown_again_and_answered() {
    let question = json!({
        "jsonrpc": "2.0",
        "id": "q-1",
        "method": "elicitation/create",
        "params": {"message": "Which branch?"},
    });
    let turn = json!({"jsonrpc": "2.0", "id": 3, "method": "session/prompt", "params": {}});
    let mut h = Harness::adopted(vec![turn], vec![question]).await;
    assert_eq!(h.phase().await, "waiting");
    let replay = h.hub.replay(h.id).await.unwrap();
    assert_eq!(replay.permissions.len(), 1);
    assert_eq!(replay.permissions[0].2["message"], "Which branch?");

    h.hub
        .answer_permission(
            h.id,
            replay.permissions[0].0,
            Ok(json!({"action": "accept"})),
            "a test",
        )
        .await;
    let answer = h.next().await;
    assert_eq!(answer["id"], "q-1");
    assert_eq!(answer["result"]["action"], "accept");
    assert_eq!(h.phase().await, "working");
}

#[tokio::test]
async fn an_idle_adopted_agent_takes_new_prompts() {
    let mut h = Harness::adopted(Vec::new(), Vec::new()).await;
    assert_eq!(h.phase().await, "idle");
    let turn = h.prompt("Hello again");
    let request = h.next().await;
    assert_eq!(request["params"]["sessionId"], "agent-session");
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    turn.await.unwrap().unwrap();
}

#[tokio::test]
async fn parking_waits_for_the_turn_to_end() {
    let mut h = Harness::ready().await;
    let turn = h.prompt("Fix the build");
    let request = h.next().await;
    let suspended = Arc::new(std::sync::Mutex::new(false));
    let parked = h
        .hub
        .park(h.id, || {
            let suspended = suspended.clone();
            async move {
                *suspended.lock().unwrap() = true;
                Ok(())
            }
        })
        .await;
    assert!(matches!(parked, Err(crate::session::ParkError::InTurn)));
    assert!(!*suspended.lock().unwrap());
    assert_eq!(h.phase().await, "working");

    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    turn.await.unwrap().unwrap();
    h.hub.park(h.id, || async { Ok(()) }).await.unwrap();
    assert_eq!(h.phase().await, "parked");
}

#[tokio::test]
async fn a_message_to_a_parked_session_waits_for_its_wake() {
    let h = Harness::ready().await;
    h.hub.park(h.id, || async { Ok(()) }).await.unwrap();
    let turn = h.prompt("Carry on");
    while h.user_messages().is_empty() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(h.user_messages(), [("Carry on".to_owned(), false)]);
    assert!(!turn.is_finished());
    assert_eq!(h.phase().await, "parked");
}

#[tokio::test]
async fn a_wake_the_session_as_it_is_under_its_lock_turns_down_leaves_it_parked() {
    let h = Harness::ready().await;
    h.hub.park(h.id, || async { Ok(()) }).await.unwrap();
    // As news is for a session archived while the news waited for its lock (ADR 25).
    h.hub
        .wake_if(
            h.id,
            |row| row.phase() != sloppod_protocol::api::Phase::Parked,
            || async { panic!("placed a session the check turned down") },
        )
        .await
        .unwrap();
    assert_eq!(h.phase().await, "parked");
    h.hub
        .wake_if(h.id, |_| true, || async { Ok(()) })
        .await
        .unwrap();
    assert_eq!(h.phase().await, "starting");
}

#[tokio::test]
async fn a_failed_wake_leaves_the_session_parked_to_retry() {
    let h = Harness::ready().await;
    h.hub.park(h.id, || async { Ok(()) }).await.unwrap();

    let failed = h
        .hub
        .wake(h.id, || async {
            Err(anyhow::anyhow!("the API server is down"))
        })
        .await;
    assert!(failed.is_err());
    assert_eq!(h.phase().await, "parked");

    h.hub.wake(h.id, || async { Ok(()) }).await.unwrap();
    assert_eq!(h.phase().await, "starting");
    // Waking a session that isn't parked places nothing.
    h.hub
        .wake(h.id, || async {
            panic!("placed a session that isn't parked")
        })
        .await
        .unwrap();
}

/// A park asked for while a wake places the session waits for that, so what it does under the lock, such as asking for
/// an archive (`lifecycle::park_to_archive`), lands after the wake rather than being undone by it; the same for what
/// runs while it's parked.
#[tokio::test]
async fn a_park_during_a_wake_runs_after_it() {
    let h = Harness::starting().await;
    h.store.set_phase(h.id, Phase::Parked, None).await.unwrap();
    let steps = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (release, released) = tokio::sync::oneshot::channel::<()>();
    let (placing, started) = tokio::sync::oneshot::channel::<()>();
    let wake = {
        let (hub, id, steps) = (h.hub.clone(), h.id, steps.clone());
        tokio::spawn(async move {
            hub.wake(id, || async move {
                placing.send(()).unwrap();
                released.await.unwrap();
                steps.lock().unwrap().push("placed");
                Ok(())
            })
            .await
        })
    };
    started.await.unwrap();
    let park = {
        let (hub, id, steps) = (h.hub.clone(), h.id, steps.clone());
        tokio::spawn(async move {
            let suspended = steps.clone();
            hub.park(id, || async move {
                suspended.lock().unwrap().push("suspended");
                Ok(())
            })
            .await?;
            hub.while_parked(id, || async move {
                steps.lock().unwrap().push("asked while parked");
                Ok(())
            })
            .await
            .map_err(crate::session::ParkError::from)
        })
    };
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(steps.lock().unwrap().is_empty());
    release.send(()).unwrap();
    wake.await.unwrap().unwrap();
    park.await.unwrap().unwrap();
    assert_eq!(
        *steps.lock().unwrap(),
        ["placed", "suspended", "asked while parked"]
    );
}

/// Parking a session that's parked already runs what's to be done then under the same lock, not a second one: a wake
/// that comes meanwhile, as news can, waits for it, and so finds the archive asked for (`lifecycle::park_to_archive`).
#[tokio::test]
async fn parking_a_parked_session_runs_its_else_before_a_wake() {
    let h = Harness::starting().await;
    h.store.set_phase(h.id, Phase::Parked, None).await.unwrap();
    let steps = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (release, released) = tokio::sync::oneshot::channel::<()>();
    let (asking, started) = tokio::sync::oneshot::channel::<()>();
    let park = {
        let (hub, id, steps) = (h.hub.clone(), h.id, steps.clone());
        tokio::spawn(async move {
            let suspended = steps.clone();
            hub.park_else(
                id,
                || async move {
                    suspended.lock().unwrap().push("suspended");
                    Ok(())
                },
                || async move {
                    asking.send(()).unwrap();
                    released.await.unwrap();
                    steps.lock().unwrap().push("asked");
                    Ok(())
                },
            )
            .await
        })
    };
    started.await.unwrap();
    let wake = {
        let (hub, id, steps) = (h.hub.clone(), h.id, steps.clone());
        tokio::spawn(async move {
            hub.wake(id, || async move {
                steps.lock().unwrap().push("placed");
                Ok(())
            })
            .await
        })
    };
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(steps.lock().unwrap().is_empty());
    release.send(()).unwrap();
    park.await.unwrap().unwrap();
    wake.await.unwrap().unwrap();
    assert_eq!(*steps.lock().unwrap(), ["asked", "placed"]);
}

#[tokio::test]
async fn a_wake_during_parking_runs_after_it() {
    let h = Harness::ready().await;
    let steps = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (release, released) = tokio::sync::oneshot::channel::<()>();
    let park = {
        let (hub, id, steps) = (h.hub.clone(), h.id, steps.clone());
        tokio::spawn(async move {
            hub.park(id, || async move {
                released.await.unwrap();
                steps.lock().unwrap().push("suspended");
                Ok(())
            })
            .await
        })
    };
    while h.phase().await != "parked" {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let wake = {
        let (hub, id, steps) = (h.hub.clone(), h.id, steps.clone());
        tokio::spawn(async move {
            hub.wake(id, || async move {
                steps.lock().unwrap().push("placed");
                Ok(())
            })
            .await
        })
    };
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(steps.lock().unwrap().is_empty());

    release.send(()).unwrap();
    park.await.unwrap().unwrap();
    wake.await.unwrap().unwrap();
    assert_eq!(*steps.lock().unwrap(), ["suspended", "placed"]);
    assert_eq!(h.phase().await, "starting");
}

#[tokio::test]
async fn parking_that_cant_be_saved_leaves_the_pod_and_the_agent() {
    let mut h = Harness::ready().await;
    *h.store.fail_phase.lock().unwrap() = Some(Phase::Parked);
    let suspended = Arc::new(std::sync::Mutex::new(false));
    let result = {
        let suspended = suspended.clone();
        h.hub
            .park(h.id, || async move {
                *suspended.lock().unwrap() = true;
                Ok(())
            })
            .await
    };
    assert!(result.is_err());
    assert!(
        !*suspended.lock().unwrap(),
        "suspended without being parked"
    );
    assert_eq!(h.phase().await, "idle");

    // The agent is still the session's.
    let turn = h.prompt("Still here?");
    let request = h.next().await;
    assert_eq!(prompt_text(&request), ["Still here?"]);
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    turn.await.unwrap().unwrap();
}

#[tokio::test]
async fn waking_that_cant_be_saved_doesnt_place_the_pod() {
    let h = Harness::ready().await;
    h.hub.park(h.id, || async { Ok(()) }).await.unwrap();
    *h.store.fail_phase.lock().unwrap() = Some(Phase::Starting);
    let placed = Arc::new(std::sync::Mutex::new(false));
    let result = {
        let placed = placed.clone();
        h.hub
            .wake(h.id, || async move {
                *placed.lock().unwrap() = true;
                Ok(())
            })
            .await
    };
    assert!(result.is_err());
    assert!(!*placed.lock().unwrap());
    assert_eq!(h.phase().await, "parked");
}

#[tokio::test]
async fn stopping_that_cant_be_saved_says_so() {
    let h = Harness::ready().await;
    *h.store.fail_phase.lock().unwrap() = Some(Phase::Stopped);
    assert!(h.hub.stop(h.id).await.is_err());
}

#[tokio::test]
async fn a_failed_suspend_gives_the_session_its_agent_back() {
    let mut h = Harness::ready().await;
    let (release, released) = tokio::sync::oneshot::channel::<()>();
    let park = {
        let hub = h.hub.clone();
        let id = h.id;
        tokio::spawn(async move {
            hub.park(id, || async move {
                released.await.unwrap();
                Err(anyhow::anyhow!("the API server is down"))
            })
            .await
        })
    };
    while h.phase().await != "parked" {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // Sent while parking, so it waits for the agent.
    let turn = h.prompt("Carry on");
    while h.user_messages().is_empty() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    release.send(()).unwrap();
    assert!(park.await.unwrap().is_err());

    let request = h.next().await;
    assert_eq!(prompt_text(&request), ["Carry on"]);
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    turn.await.unwrap().unwrap();
    assert_eq!(h.phase().await, "idle");
}

#[tokio::test]
async fn a_message_queued_while_parking_wakes_the_session() {
    let h = Harness::ready().await;
    let woken = Arc::new(std::sync::Mutex::new(0));
    {
        let (hub, woken) = (Arc::downgrade(&h.hub), woken.clone());
        h.hub.set_waker(Arc::new(move |id, _| {
            let (hub, woken) = (hub.clone(), woken.clone());
            Box::pin(async move {
                let hub = hub.upgrade().expect("hub");
                hub.wake(id, || async move {
                    *woken.lock().unwrap() += 1;
                    Ok(())
                })
                .await
            })
        }));
    }
    let (release, released) = tokio::sync::oneshot::channel::<()>();
    let park = {
        let (hub, id) = (h.hub.clone(), h.id);
        tokio::spawn(async move {
            hub.park(id, || async move {
                released.await.unwrap();
                Ok(())
            })
            .await
        })
    };
    while h.phase().await != "parked" {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let _turn = h.prompt("Carry on");
    tokio::time::sleep(Duration::from_millis(50)).await;
    // The wake waits for the park to finish rather than missing it.
    assert_eq!(*woken.lock().unwrap(), 0);

    release.send(()).unwrap();
    park.await.unwrap().unwrap();
    while *woken.lock().unwrap() == 0 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(h.phase().await, "starting");
}

#[tokio::test]
async fn messages_are_recorded_under_the_ids_their_ui_gave_them() {
    let mut h = Harness::ready().await;
    let (hub, id) = (h.hub.clone(), h.id);
    let prompt = |text: &str, message_id: Uuid| {
        let hub = hub.clone();
        let params = json!({
            "sessionId": id,
            "prompt": [{"type": "text", "text": text}],
            "_meta": {"sloppod": {"messageId": message_id}},
        });
        tokio::spawn(async move { hub.prompt(id, params).await })
    };
    let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
    let turn = prompt("Fix the build", first);
    let request = h.next().await;
    // Sent during the turn, it waits behind it under the same id.
    let queued = prompt("Then the docs", second);
    assert_eq!(wait_for_queue(&h, 1).await, [second.to_string()]);

    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    turn.await.unwrap().unwrap();
    let next = h.next().await;
    h.respond(&next, json!({"stopReason": "end_turn"})).await;
    queued.await.unwrap().unwrap();

    let ids: Vec<String> = h
        .store
        .updates(h.id)
        .iter()
        .filter(|u| u["sessionUpdate"] == "user_message_chunk")
        .map(|u| u["messageId"].as_str().unwrap_or_default().to_owned())
        .collect();
    assert_eq!(ids, [first.to_string(), second.to_string()]);
}

#[tokio::test]
async fn a_turn_ending_on_a_replaced_agent_leaves_the_new_one_alone() {
    let mut h = Harness::ready().await;
    let old = h.agent.clone();
    let _old_turn = h.prompt("Fix the build");
    h.next().await;

    // The supervisor reconnects: a new agent takes over and starts a turn.
    let (tx, mut to_new) = mpsc::unbounded_channel();
    let new = Arc::new(AgentConn::new(tx));
    h.hub.attach_agent(h.id, new.clone()).await;
    h.hub
        .agent_ready(h.id, &new, "agent-session-2".into(), json!({}), None)
        .await;
    let (hub, id) = (h.hub.clone(), h.id);
    let _new_turn = tokio::spawn(async move {
        let params = json!({"sessionId": id, "prompt": [{"type": "text", "text": "Carry on"}]});
        hub.prompt(id, params).await
    });
    loop {
        match tokio::time::timeout(Duration::from_secs(5), to_new.recv()).await {
            Ok(Some(ToSupervisor::Acp { message })) if message["method"] == "session/prompt" => {
                break;
            }
            Ok(Some(_)) => {}
            other => panic!("the new agent got no prompt: {other:?}"),
        }
    }
    assert_eq!(h.phase().await, "working");

    // The old agent's turn ends late, and changes nothing: the new turn still runs, so the next message waits.
    h.hub.end_turn(h.id, &old).await;
    assert_eq!(h.phase().await, "working");
    let _waiting = h.prompt("And then this");
    assert_eq!(wait_for_queue(&h, 1).await.len(), 1);
}

/// A batch of one message, as `run_queued` gets it, with the receiver of its reply.
fn batch(
    text: &str,
) -> (
    Vec<crate::session::Queued>,
    tokio::sync::oneshot::Receiver<Result<Value, RpcError>>,
) {
    let (reply, receiver) = tokio::sync::oneshot::channel();
    let queued = crate::session::Queued {
        id: None,
        blocks: vec![json!({"type": "text", "text": text})],
        notice: false,
        ride_along: false,
        own_work: false,
        reply: Some(reply),
        edits: None,
        trace: None,
        seq: 0,
    };
    (vec![queued], receiver)
}

/// A new agent replacing the harness's, ready, and the ACP messages it's sent.
async fn replace_agent(h: &Harness) -> (Arc<AgentConn>, mpsc::UnboundedReceiver<ToSupervisor>) {
    let (tx, to_new) = mpsc::unbounded_channel();
    let new = Arc::new(AgentConn::new(tx));
    h.hub.attach_agent(h.id, new.clone()).await;
    h.hub
        .agent_ready(h.id, &new, "agent-session-2".into(), json!({}), None)
        .await;
    (new, to_new)
}

async fn next_prompt(to_agent: &mut mpsc::UnboundedReceiver<ToSupervisor>) -> Value {
    loop {
        match tokio::time::timeout(Duration::from_secs(5), to_agent.recv()).await {
            Ok(Some(ToSupervisor::Acp { message })) if message["method"] == "session/prompt" => {
                return message;
            }
            Ok(Some(_)) => {}
            other => panic!("no prompt for the agent: {other:?}"),
        }
    }
}

#[tokio::test]
async fn a_batch_taken_for_a_replaced_agent_runs_on_the_new_idle_one() {
    let h = Harness::ready().await;
    let old = h.agent.clone();
    let (new, mut to_new) = replace_agent(&h).await;
    let (queued, reply) = batch("Late");
    h.hub
        .clone()
        .run_queued(h.id, old, None, queued, None)
        .await;

    let request = next_prompt(&mut to_new).await;
    assert_eq!(prompt_text(&request), ["Late"]);
    let response =
        json!({"jsonrpc": "2.0", "id": request["id"], "result": {"stopReason": "end_turn"}});
    from_agent(&h.hub, h.id, &new, response).await;
    assert_eq!(reply.await.unwrap().unwrap()["stopReason"], "end_turn");
}

#[tokio::test]
async fn a_batch_for_a_replaced_agent_waits_behind_the_new_ones_turn() {
    let h = Harness::ready().await;
    let old = h.agent.clone();
    let (new, mut to_new) = replace_agent(&h).await;
    let (hub, id) = (h.hub.clone(), h.id);
    let _turn = tokio::spawn(async move {
        hub.prompt(
            id,
            json!({"sessionId": id, "prompt": [{"type": "text", "text": "Busy"}]}),
        )
        .await
    });
    let busy = next_prompt(&mut to_new).await;

    let (queued, reply) = batch("Late");
    h.hub
        .clone()
        .run_queued(h.id, old, None, queued, None)
        .await;
    assert_eq!(h.phase().await, "working");

    // Only once the new agent's turn ends does the batch run on it.
    let response =
        json!({"jsonrpc": "2.0", "id": busy["id"], "result": {"stopReason": "end_turn"}});
    from_agent(&h.hub, h.id, &new, response).await;
    let late = next_prompt(&mut to_new).await;
    assert_eq!(prompt_text(&late), ["Late"]);
    let response =
        json!({"jsonrpc": "2.0", "id": late["id"], "result": {"stopReason": "end_turn"}});
    from_agent(&h.hub, h.id, &new, response).await;
    assert!(reply.await.unwrap().is_ok());
}

#[tokio::test]
async fn the_first_message_is_forgotten_only_once_a_turn_starts_with_it() {
    let mut h = Harness::starting().await;
    h.hub
        .agent_ready(
            h.id,
            &h.agent,
            "agent-session".into(),
            json!({}),
            Some(vec![json!({"type": "text", "text": "Hello"})]),
        )
        .await;
    let request = loop {
        let message = h.next().await;
        if message["method"] == "session/prompt" {
            break message;
        }
    };
    assert_eq!(prompt_text(&request), ["Hello"]);
    assert_eq!(*h.store.cleared_prompts.lock().unwrap(), [h.id]);
}

#[tokio::test]
async fn a_first_message_taken_for_a_replaced_agent_stays_stored_for_the_next() {
    let h = Harness::ready().await;
    let old = h.agent.clone();
    let (_new, mut to_new) = replace_agent(&h).await;
    h.hub
        .clone()
        .run_queued(
            h.id,
            old,
            Some(vec![json!({"type": "text", "text": "Hello"})]),
            Vec::new(),
            None,
        )
        .await;
    // Not run, not forgotten, and not queued in memory either: the next agent reads it from the store. With
    // nothing else to requeue, the new agent isn't sent an empty turn.
    assert!(h.store.cleared_prompts.lock().unwrap().is_empty());
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(to_new.try_recv().is_err());
    assert_eq!(h.phase().await, "idle");
}

#[tokio::test]
async fn an_adopted_idle_agent_runs_the_first_message_it_never_got() {
    // The agent came up, then the link dropped before its first turn started: the message is still stored.
    let mut h = Harness::starting().await;
    h.store
        .pending_prompts
        .lock()
        .unwrap()
        .insert(h.id, vec![json!({"type": "text", "text": "Hello"})]);
    h.hub
        .adopt_agent(
            h.id,
            &h.agent,
            RunningAgent {
                ready: AgentReady {
                    agent_session_id: "agent-session".into(),
                    capabilities: json!({}),
                    mcp_servers: None,
                    missing: Vec::new(),
                },
                open: Vec::new(),
                waiting: Vec::new(),
            },
        )
        .await;
    let request = loop {
        let message = h.next().await;
        if message["method"] == "session/prompt" {
            break message;
        }
    };
    assert_eq!(prompt_text(&request), ["Hello"]);
    assert!(h.store.pending_prompts.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_first_message_that_cant_be_marked_taken_isnt_run() {
    let mut h = Harness::starting().await;
    h.store
        .pending_prompts
        .lock()
        .unwrap()
        .insert(h.id, vec![json!({"type": "text", "text": "Hello"})]);
    h.store
        .fail_clearing
        .store(true, std::sync::atomic::Ordering::SeqCst);
    h.hub
        .agent_ready(
            h.id,
            &h.agent,
            "agent-session".into(),
            json!({}),
            Some(vec![json!({"type": "text", "text": "Hello"})]),
        )
        .await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    // Nothing reached the agent, the message is still stored for the next start, and the session isn't stuck.
    while let Ok(message) = h.to_agent.try_recv() {
        if let ToSupervisor::Acp { message } = message {
            assert_ne!(message["method"], "session/prompt");
        }
    }
    assert_eq!(
        h.store.pending_prompts.lock().unwrap().get(&h.id).cloned(),
        Some(vec![json!({"type": "text", "text": "Hello"})])
    );
    assert_eq!(h.phase().await, "idle");
}

#[tokio::test]
async fn a_batch_that_can_no_longer_start_in_a_stopped_session_fails() {
    let h = Harness::ready().await;
    let agent = h.agent.clone();
    h.hub.stop(h.id).await.unwrap();
    let (queued, reply) = batch("Too late");
    h.hub
        .clone()
        .run_queued(h.id, agent, None, queued, None)
        .await;
    assert!(reply.await.unwrap().is_err());
}

#[tokio::test(start_paused = true)]
async fn a_question_from_ask_user_waits_for_its_answer_without_the_agent() {
    let mut h = Harness::ready().await;
    let questions = json!([{"question": "Which backoff?", "options": [{"label": "Exponential"}, {"label": "Fixed"}]}]);
    h.hub.ask(h.id, questions).await.unwrap();
    // The agent isn't blocked on it, and cancelling a turn leaves it.
    assert_eq!(h.phase().await, "idle");
    h.hub.cancel(h.id, "a test").await;
    let replay = h.hub.replay(h.id).await.unwrap();
    let (pid, method, _) = replay.permissions.first().cloned().expect("the question");
    assert_eq!(method, "elicitation/create");
    // The session says it's waiting on the user, though it's idle (#368), stored for reads within a second.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let waiting = shown(&h).await.waiting;
    assert_eq!((waiting.questions, waiting.permissions), (1, 0));

    // Answered, it reaches the agent as a notice.
    let answer = json!({"action": "accept", "content": {"question_0": "Fixed"}});
    h.hub
        .answer_permission(h.id, pid, Ok(answer), "a test")
        .await;
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert_eq!(shown(&h).await.waiting.questions, 0);
    // Past the cancel the agent was sent.
    let request = loop {
        let message = h.next().await;
        if message["method"] == "session/prompt" {
            break message;
        }
    };
    assert_eq!(
        prompt_text(&request),
        ["sloppod: the user answered your question:\n- Which backoff?: Fixed"]
    );
    assert!(h.hub.replay(h.id).await.unwrap().permissions.is_empty());
}

#[tokio::test]
async fn a_question_whose_answer_could_not_be_stored_comes_back_after_a_restart() {
    // The agent isn't up, so the answer would wait in the stored queue, which can't be written.
    let h = Harness::starting().await;
    let questions = json!([{"question": "Which backoff?", "options": [{"label": "Exponential"}, {"label": "Fixed"}]}]);
    h.hub.ask(h.id, questions).await.unwrap();
    let (pid, _, _) = h.hub.replay(h.id).await.unwrap().permissions[0].clone();
    h.store.fail_saving_queues.store(true, Ordering::SeqCst);
    let answer = json!({"action": "accept", "content": {"question_0": "Fixed"}});
    h.hub
        .answer_permission(h.id, pid, Ok(answer), "a test")
        .await;
    assert_eq!(h.store.questions().await.unwrap().len(), 1);

    h.store.fail_saving_queues.store(false, Ordering::SeqCst);
    let (hub, _agent, _to_agent) = restarted(&h).await;
    hub.restore_questions().await.unwrap();
    let replay = hub.replay(h.id).await.unwrap();
    assert_eq!(replay.permissions.len(), 1);
    assert_eq!(replay.permissions[0].2["message"], "Which backoff?");
}

#[tokio::test]
async fn questions_a_restart_could_not_read_are_shown_once_it_can() {
    let h = Harness::ready().await;
    let questions = json!([{"question": "Which backoff?", "options": [{"label": "Exponential"}, {"label": "Fixed"}]}]);
    h.hub.ask(h.id, questions).await.unwrap();

    let (hub, _agent, _to_agent) = restarted(&h).await;
    h.store.fail_reading_questions.store(true, Ordering::SeqCst);
    assert!(hub.restore_questions().await.is_err());
    assert!(hub.replay(h.id).await.unwrap().permissions.is_empty());
    h.store
        .fail_reading_questions
        .store(false, Ordering::SeqCst);
    hub.restore_questions().await.unwrap();
    let replay = hub.replay(h.id).await.unwrap();
    assert_eq!(replay.permissions.len(), 1);
    assert_eq!(replay.permissions[0].2["message"], "Which backoff?");
}

#[tokio::test]
async fn a_question_from_ask_user_outlives_a_restart() {
    let h = Harness::ready().await;
    let questions = json!([{"question": "Which backoff?", "options": [{"label": "Exponential"}, {"label": "Fixed"}]}]);
    h.hub.ask(h.id, questions).await.unwrap();

    let (hub, agent, mut to_agent) = restarted(&h).await;
    hub.restore_questions().await.unwrap();
    let replay = hub.replay(h.id).await.unwrap();
    let (pid, method, params) = replay.permissions.first().cloned().expect("the question");
    assert_eq!(method, "elicitation/create");
    assert_eq!(params["message"], "Which backoff?");

    // Answered after the restart, it reaches the agent and is kept no longer.
    hub.agent_ready(h.id, &agent, "agent-session".into(), json!({}), None)
        .await;
    let answer = json!({"action": "accept", "content": {"question_0": "Fixed"}});
    hub.answer_permission(h.id, pid, Ok(answer), "a test").await;
    assert_eq!(
        prompt_text(&next_prompt(&mut to_agent).await),
        ["sloppod: the user answered your question:\n- Which backoff?: Fixed"]
    );
    assert!(hub.replay(h.id).await.unwrap().permissions.is_empty());
    assert!(h.store.questions().await.unwrap().is_empty());
}

#[tokio::test]
async fn a_queued_message_is_kept_until_its_turn_takes_it() {
    let mut h = Harness::ready().await;
    let _busy = h.prompt("Busy");
    let busy = next_prompt(&mut h.to_agent).await;
    let _later = h.prompt("Later");
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(kept_texts(&h).await, ["Busy", "Later"]);

    h.respond(&busy, json!({"stopReason": "end_turn"})).await;
    let later = next_prompt(&mut h.to_agent).await;
    assert_eq!(prompt_text(&later), ["Later"]);
    // Kept until the agent answers the turn that took it.
    assert_eq!(kept_texts(&h).await, ["Later"]);
    h.respond(&later, json!({"stopReason": "end_turn"})).await;
    wait_until_nothing_kept(&h).await;
}

#[tokio::test]
async fn a_queue_kept_before_a_restart_runs_once_the_agent_is_up() {
    // A restarted runtime: the store has the queue, the hub has nothing yet.
    let mut h = Harness::starting().await;
    h.store
        .save_queue(
            h.id,
            &[json!({"id": null, "blocks": [{"type": "text", "text": "Sent before the restart"}]})],
            None,
        )
        .await
        .unwrap();
    h.hub.restore_queues().await.unwrap();
    h.agent_ready().await;
    let restored = next_prompt(&mut h.to_agent).await;
    assert_eq!(prompt_text(&restored), ["Sent before the restart"]);
    h.respond(&restored, json!({"stopReason": "end_turn"}))
        .await;
    wait_until_nothing_kept(&h).await;
}

#[tokio::test]
async fn a_message_taken_back_before_a_restart_does_not_run_from_the_kept_queue() {
    // Taken back, but the restart came before the queue was saved without it.
    let mut h = Harness::starting().await;
    let (taken, kept) = (Uuid::new_v4(), Uuid::new_v4());
    h.store
        .save_queue(
            h.id,
            &[
                json!({"id": taken, "blocks": [{"type": "text", "text": "Taken back"}]}),
                json!({"id": kept, "blocks": [{"type": "text", "text": "Kept"}]}),
            ],
            None,
        )
        .await
        .unwrap();
    h.store.remove_message(h.id, taken).await.unwrap();
    h.hub.restore_queues().await.unwrap();
    assert_eq!(h.queued().await, [kept.to_string()]);
    h.agent_ready().await;
    let restored = next_prompt(&mut h.to_agent).await;
    assert_eq!(prompt_text(&restored), ["Kept"]);
}

#[tokio::test]
async fn a_message_sent_again_while_it_is_taken_back_does_not_run() {
    let mut h = Harness::ready().await;
    let _first = h.prompt("First");
    h.next().await;
    let _taken = h.prompt("Taken back");
    let qid = wait_for_queue(&h, 1).await.remove(0);

    // The removal holds the session while it notes the message was taken back; the resend comes in meanwhile.
    h.store.gate_removals.store(true, Ordering::SeqCst);
    let (hub, id, removed_id) = (h.hub.clone(), h.id, qid.clone());
    let removal =
        tokio::spawn(async move { hub.remove_queued(id, json!({"id": removed_id})).await });
    h.store.removal_started.notified().await;
    let (hub, id) = (h.hub.clone(), h.id);
    let resend = tokio::spawn(async move {
        hub.prompt(
            id,
            json!({"sessionId": id, "prompt": [{"type": "text", "text": "Taken back"}],
                "_meta": {"sloppod": {"messageId": qid}}}),
        )
        .await
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    h.store.removals_released.notify_one();
    removal.await.unwrap().unwrap();
    let resent = tokio::time::timeout(Duration::from_secs(2), resend)
        .await
        .expect("the resend is answered")
        .unwrap()
        .unwrap();
    assert_eq!(resent["stopReason"], "cancelled");
    assert!(h.queued().await.is_empty());
}

#[tokio::test]
async fn a_restore_that_cannot_read_removals_changes_nothing_until_it_can() {
    let mut h = Harness::starting().await;
    let (taken, kept) = (Uuid::new_v4(), Uuid::new_v4());
    let queue = [
        json!({"id": taken, "blocks": [{"type": "text", "text": "Taken back"}]}),
        json!({"id": kept, "blocks": [{"type": "text", "text": "Kept"}]}),
    ];
    h.store.save_queue(h.id, &queue, None).await.unwrap();
    h.store.remove_message(h.id, taken).await.unwrap();
    h.store.fail_removal_lookups.store(true, Ordering::SeqCst);
    assert!(h.hub.restore_queues().await.is_err());
    assert!(h.queued().await.is_empty());
    assert_eq!(h.store.queues().await.unwrap(), [(h.id, queue.to_vec())]);

    // Tried again once it can be read: the one taken back is dropped and the other runs.
    h.store.fail_removal_lookups.store(false, Ordering::SeqCst);
    h.hub.restore_queues().await.unwrap();
    assert_eq!(h.queued().await, [kept.to_string()]);
    h.agent_ready().await;
    assert_eq!(prompt_text(&next_prompt(&mut h.to_agent).await), ["Kept"]);
}

#[tokio::test]
async fn a_message_taken_back_before_a_restart_leaves_nothing_kept() {
    let h = Harness::starting().await;
    let taken = Uuid::new_v4();
    h.store
        .save_queue(
            h.id,
            &[json!({"id": taken, "blocks": [{"type": "text", "text": "Taken back"}]})],
            None,
        )
        .await
        .unwrap();
    h.store.remove_message(h.id, taken).await.unwrap();
    h.hub.restore_queues().await.unwrap();
    assert!(h.queued().await.is_empty());
    assert!(h.store.queues().await.unwrap().is_empty());
}

#[tokio::test]
async fn a_message_steered_before_the_agent_is_up_is_kept() {
    let mut h = Harness::starting().await;
    let steered = h
        .hub
        .clone()
        .steer(
            h.id,
            json!({"sessionId": h.id, "prompt": [{"type": "text", "text": "Steered early"}]}),
        )
        .await
        .unwrap();
    assert_eq!(steered["outcome"], "queued");
    let kept = h.store.queues().await.unwrap();
    assert_eq!(kept[0].1[0]["blocks"][0]["text"], "Steered early");

    h.agent_ready().await;
    assert_eq!(
        prompt_text(&next_prompt(&mut h.to_agent).await),
        ["Steered early"]
    );
}

#[tokio::test]
async fn a_notice_after_a_restore_joins_the_kept_queue() {
    let mut h = Harness::starting().await;
    h.store
        .save_queue(
            h.id,
            &[json!({"id": null, "blocks": [{"type": "text", "text": "Kept"}]})],
            None,
        )
        .await
        .unwrap();
    h.hub.restore_queues().await.unwrap();
    h.hub.clone().notify(h.id, "A notice".into()).await;
    let kept = h.store.queues().await.unwrap();
    let texts: Vec<&str> = kept[0]
        .1
        .iter()
        .filter_map(|m| m["blocks"][0]["text"].as_str())
        .collect();
    assert_eq!(texts, ["Kept", "A notice"]);

    h.agent_ready().await;
    assert_eq!(
        prompt_text(&next_prompt(&mut h.to_agent).await),
        ["Kept", "A notice"]
    );
}

/// What a session whose workspace is full and can't grow is told (#479). A session at its most idle is told it as
/// its pod stops, which is the report the supervisor sends last.
const FULL_WORKSPACE: &str =
    "sloppod: the workspace is 91% full and can't grow any more; clean build output or caches.";

#[tokio::test]
async fn what_a_parked_session_is_told_goes_in_its_transcript_and_not_its_queue() {
    let h = Harness::starting().await;
    h.store.set_phase(h.id, Phase::Parked, None).await.unwrap();
    // Waking the session would be recorded here; nothing about its workspace should ask for it.
    let woken = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = woken.clone();
    h.hub.set_waker(Arc::new(move |id, _| {
        seen.lock().unwrap().push(id);
        Box::pin(async { Ok(()) })
    }));

    let told_its_agent = h
        .hub
        .clone()
        .notify_or_record(h.id, "Workspace volume", FULL_WORKSPACE.into())
        .await;
    assert!(!told_its_agent);

    // Its transcript heads it by what it's about, and nothing was queued for it.
    let notices: Vec<Value> = h
        .store
        .updates(h.id)
        .into_iter()
        .filter(|u| u["sessionUpdate"] == "notice")
        .collect();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0]["title"], "Workspace volume");
    assert_eq!(notices[0]["description"], FULL_WORKSPACE);
    assert!(h.store.queues().await.unwrap().is_empty());

    // A restart puts the kept queues back and wakes a session for them: it kept none, so it stays parked, with
    // nothing sent to its agent.
    let (hub, _agent, mut to_agent) = restarted(&h).await;
    assert_eq!(
        hub.replay(h.id).await.unwrap().queue["params"]["messages"],
        json!([])
    );
    assert!(woken.lock().unwrap().is_empty());
    assert!(
        tokio::time::timeout(Duration::from_millis(50), to_agent.recv())
            .await
            .is_err()
    );
    assert_eq!(h.phase().await, "parked");
}

#[tokio::test]
async fn a_notice_that_overlaps_parking_reaches_the_agent_that_is_still_there() {
    let mut h = Harness::ready().await;
    // The notice reads the session as it is now — idle, with its agent up — and holds there. Parking, if the two
    // aren't kept apart, happens in that moment and takes the agent away, so the notice is left queued behind a
    // session whose next start would wake it for it (#454). Deciding and telling are one step, under the transition
    // lock parking takes, so the notice reaches the agent that's still there and parking then gives way to its turn.
    h.store.gate_reads.store(true, Ordering::SeqCst);
    let notice = {
        let (hub, id) = (h.hub.clone(), h.id);
        tokio::spawn(async move {
            hub.notify_or_record(id, "Workspace volume", FULL_WORKSPACE.into())
                .await
        })
    };
    h.store.read_started.notified().await;
    h.store.gate_reads.store(false, Ordering::SeqCst);

    let parking = {
        let (hub, id) = (h.hub.clone(), h.id);
        tokio::spawn(async move { hub.park(id, || async { Ok(()) }).await })
    };
    tokio::time::sleep(Duration::from_millis(50)).await;

    h.store.reads_released.notify_one();
    assert!(
        notice.await.unwrap(),
        "the agent that was still there should have been told"
    );
    // Parking waited for it, and found a turn: the session isn't parked with the notice left in its queue for a
    // start to wake it for.
    assert!(matches!(
        parking.await.unwrap(),
        Err(crate::session::ParkError::InTurn)
    ));
    assert_ne!(h.phase().await, "parked");
    assert_eq!(
        prompt_text(&next_prompt(&mut h.to_agent).await),
        [FULL_WORKSPACE]
    );
}

#[tokio::test]
async fn what_a_session_that_is_acting_is_told_still_waits_for_its_agent() {
    // Starting: its agent is on its way, so the notice waits queued for it rather than only being recorded.
    let h = Harness::starting().await;
    assert!(
        h.hub
            .clone()
            .notify_or_record(h.id, "Workspace volume", FULL_WORKSPACE.into())
            .await
    );
    let kept = h.store.queues().await.unwrap();
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].1[0]["blocks"][0]["text"], FULL_WORKSPACE);
}

#[tokio::test]
async fn every_turn_that_ends_is_counted_with_its_error() {
    let mut h = Harness::ready().await;
    assert_eq!(h.hub.turns_ended(h.id).await, (0, None));

    let _ok = h.prompt("Fine");
    let request = next_prompt(&mut h.to_agent).await;
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(h.hub.turns_ended(h.id).await, (1, Some(TurnEnd::Ended)));

    // A failed turn is counted too, with its error, however quickly it ends.
    let _failed = h.prompt("Fails");
    let request = next_prompt(&mut h.to_agent).await;
    let error = json!({"jsonrpc": "2.0", "id": request["id"], "error": {"code": -32603, "message": "upstream 503"}});
    from_agent(&h.hub, h.id, &h.agent, error).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        h.hub.turns_ended(h.id).await,
        (2, Some(TurnEnd::Failed("upstream 503".into())))
    );
    // A failed turn can be resumed too, and says why it failed.
    let marker = last_notice(&h).expect("a failure marker");
    assert_eq!(
        (
            marker["title"].as_str(),
            marker["description"].as_str(),
            marker["resume"].as_bool()
        ),
        (Some("The turn failed"), Some("upstream 503"), Some(true))
    );
}

/// The last notice recorded in the session's transcript.
fn last_notice(h: &Harness) -> Option<Value> {
    h.store
        .updates(h.id)
        .into_iter()
        .rev()
        .find(|u| u["sessionUpdate"] == "notice")
}

#[tokio::test]
async fn a_turn_someone_stopped_isnt_checked_for_unfinished_work() {
    let mut h = Harness::ready().await;
    let checked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = checked.clone();
    h.hub.set_turn_ended(Arc::new(move |_| {
        count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Box::pin(async {})
    }));

    let _stopped = h.prompt("Do a long thing");
    let request = next_prompt(&mut h.to_agent).await;
    h.respond(&request, json!({"stopReason": "cancelled"}))
        .await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(h.hub.turns_ended(h.id).await, (1, Some(TurnEnd::Cancelled)));
    assert_eq!(
        checked.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "no nudge after a stop"
    );
    // The stop is marked in the transcript, for the user to resume from (#406).
    let marker = last_notice(&h).expect("a stop marker");
    assert_eq!(
        (marker["title"].as_str(), marker["resume"].as_bool()),
        (Some("Stopped"), Some(true))
    );

    let _done = h.prompt("Now a short one");
    let request = next_prompt(&mut h.to_agent).await;
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        checked.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "a turn that ends is checked"
    );
}

/// The texts the store keeps for the session's queue.
async fn kept_texts(h: &Harness) -> Vec<String> {
    h.store
        .queues()
        .await
        .unwrap()
        .into_iter()
        .flat_map(|(_, messages)| messages)
        .filter_map(|m| m["blocks"][0]["text"].as_str().map(str::to_owned))
        .collect()
}

/// Waits for the store to keep nothing for the session; a turn lets go of what it carried once its answer is in.
async fn wait_until_nothing_kept(h: &Harness) {
    for _ in 0..100 {
        if h.store.queues().await.unwrap().is_empty() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("still kept: {:?}", kept_texts(h).await);
}

/// A runtime restart: a new hub on the same store, with what it restores.
async fn restarted(
    h: &Harness,
) -> (
    Arc<Hub>,
    Arc<AgentConn>,
    mpsc::UnboundedReceiver<ToSupervisor>,
) {
    let hub = Arc::new(Hub::new(h.store.clone()));
    hub.set_now(START.parse().unwrap());
    let (tx, to_agent) = mpsc::unbounded_channel();
    let agent = Arc::new(AgentConn::new(tx));
    hub.attach_agent(h.id, agent.clone()).await;
    hub.restore_queues().await.unwrap();
    (hub, agent, to_agent)
}

/// The agent as it was before the restart, with `open` requests still unanswered.
fn running(open: Vec<Value>) -> RunningAgent {
    RunningAgent {
        ready: AgentReady {
            agent_session_id: "agent-session".into(),
            capabilities: json!({}),
            mcp_servers: None,
            missing: Vec::new(),
        },
        open,
        waiting: Vec::new(),
    }
}

#[tokio::test]
async fn a_message_taken_back_does_not_run_when_sent_again_after_a_restart() {
    let mut h = Harness::ready().await;
    let _first = h.prompt("First");
    h.next().await;
    let _taken = h.prompt("Taken back");
    let queued = wait_for_queue(&h, 1).await;
    h.hub
        .remove_queued(h.id, json!({"id": queued[0]}))
        .await
        .unwrap();

    // The UI never heard, and sends it again to the restarted runtime.
    let (hub, _agent, _to_agent) = restarted(&h).await;
    let resent = hub
        .prompt(
            h.id,
            json!({"sessionId": h.id, "prompt": [{"type": "text", "text": "Taken back"}],
                "_meta": {"sloppod": {"messageId": queued[0]}}}),
        )
        .await
        .unwrap();
    assert_eq!(resent["stopReason"], "cancelled");
    assert_eq!(kept_texts(&h).await, ["First"], "only the running turn's");
}

#[tokio::test]
async fn a_notice_is_kept_until_the_agent_answers_its_turn() {
    let mut h = Harness::ready().await;
    h.hub
        .clone()
        .notify(h.id, "sloppod: approved.".into())
        .await;
    assert_eq!(kept_texts(&h).await, ["sloppod: approved."]);
    let turn = next_prompt(&mut h.to_agent).await;
    assert_eq!(prompt_text(&turn), ["sloppod: approved."]);
    // Sent, but only in the runtime's hands until the agent answers.
    assert_eq!(kept_texts(&h).await, ["sloppod: approved."]);
    h.respond(&turn, json!({"stopReason": "end_turn"})).await;
    wait_until_nothing_kept(&h).await;
}

#[tokio::test]
async fn a_notice_a_restart_caught_before_it_was_sent_is_sent_again() {
    let h = Harness::ready().await;
    h.hub
        .clone()
        .notify(h.id, "sloppod: approved.".into())
        .await;
    // The runtime restarts before its turn sends it; the agent comes up anew.
    let (hub, agent, mut to_agent) = restarted(&h).await;
    hub.agent_ready(h.id, &agent, "agent-session".into(), json!({}), None)
        .await;
    assert_eq!(
        prompt_text(&next_prompt(&mut to_agent).await),
        ["sloppod: approved."]
    );
}

#[tokio::test]
async fn a_notice_the_agent_has_isnt_sent_again_after_a_restart() {
    let mut h = Harness::ready().await;
    h.hub
        .clone()
        .notify(h.id, "sloppod: approved.".into())
        .await;
    let turn = next_prompt(&mut h.to_agent).await;
    // The runtime restarts mid-turn; the agent outlived it and still has the turn open.
    let (hub, agent, mut to_agent) = restarted(&h).await;
    hub.adopt_agent(h.id, &agent, running(vec![turn])).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(to_agent.try_recv().is_err(), "not sent twice");
    assert!(h.store.queues().await.unwrap().is_empty());
}

#[tokio::test]
async fn a_notice_sent_but_never_received_is_sent_again_after_a_restart() {
    let mut h = Harness::ready().await;
    h.hub
        .clone()
        .notify(h.id, "sloppod: approved.".into())
        .await;
    let _lost = next_prompt(&mut h.to_agent).await;
    // The restart lost it on the way: the supervisor has nothing open.
    let (hub, agent, mut to_agent) = restarted(&h).await;
    hub.adopt_agent(h.id, &agent, running(Vec::new())).await;
    assert_eq!(
        prompt_text(&next_prompt(&mut to_agent).await),
        ["sloppod: approved."]
    );
}

#[tokio::test]
async fn a_notice_steered_into_a_turn_is_kept_until_the_agent_takes_it() {
    let mut h = Harness::ready().await;
    let turn = h.prompt("Busy");
    let turn_request = next_prompt(&mut h.to_agent).await;
    h.hub
        .clone()
        .notify(h.id, "sloppod: approved.".into())
        .await;
    assert_eq!(kept_texts(&h).await, ["Busy", "sloppod: approved."]);

    let steering = h.next().await;
    assert_eq!(steering["method"], "_session/steering");
    assert_eq!(
        kept_texts(&h).await,
        ["Busy", "sloppod: approved."],
        "sent, not yet taken"
    );
    h.respond(&steering, json!({"outcome": "injected"})).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(kept_texts(&h).await, ["Busy"], "only the running turn's");

    h.respond(&turn_request, json!({"stopReason": "end_turn"}))
        .await;
    turn.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_notice_whose_steer_failed_after_the_turn_ended_starts_a_turn() {
    let mut h = Harness::ready().await;
    let turn = h.prompt("Busy");
    let turn_request = next_prompt(&mut h.to_agent).await;
    h.hub
        .clone()
        .notify(h.id, "sloppod: approved.".into())
        .await;
    let steering = h.next().await;
    // The turn ends with the steer still open, and then the steer fails.
    h.respond(&turn_request, json!({"stopReason": "end_turn"}))
        .await;
    turn.await.unwrap().unwrap();
    let failed = json!({"jsonrpc": "2.0", "id": steering["id"], "error": {"code": -32603, "message": "boom"}});
    from_agent(&h.hub, h.id, &h.agent, failed).await;
    assert_eq!(
        prompt_text(&next_prompt(&mut h.to_agent).await),
        ["sloppod: approved."]
    );
}

#[tokio::test]
async fn a_steer_a_restart_left_open_and_the_agent_then_refuses_still_delivers_its_notice() {
    let mut h = Harness::ready().await;
    let _turn = h.prompt("Busy");
    let turn_request = next_prompt(&mut h.to_agent).await;
    h.hub
        .clone()
        .notify(h.id, "sloppod: approved.".into())
        .await;
    let steering = h.next().await;
    assert_eq!(steering["method"], "_session/steering");

    // The runtime restarts with both open on the agent.
    let (hub, agent, mut to_agent) = restarted(&h).await;
    hub.adopt_agent(
        h.id,
        &agent,
        running(vec![turn_request.clone(), steering.clone()]),
    )
    .await;
    assert_eq!(
        kept_texts(&h).await,
        ["sloppod: approved."],
        "held until the steer's answer"
    );

    // The turn ends first, so the agent refuses the steer: the notice runs as a turn of its own.
    let answer = |request: &Value, result: Value| json!({"jsonrpc": "2.0", "id": request["id"], "result": result});
    from_agent(
        &hub,
        h.id,
        &agent,
        answer(&turn_request, json!({"stopReason": "end_turn"})),
    )
    .await;
    from_agent(
        &hub,
        h.id,
        &agent,
        answer(&steering, json!({"outcome": "promptRequired"})),
    )
    .await;
    assert_eq!(
        prompt_text(&next_prompt(&mut to_agent).await),
        ["sloppod: approved."]
    );
}

#[tokio::test]
async fn a_steered_message_a_restart_cut_off_goes_back_to_the_queue() {
    let mut h = Harness::ready().await;
    let _first = h.prompt("First");
    let turn_request = next_prompt(&mut h.to_agent).await;
    let _second = h.prompt("Steered");
    let queued = wait_for_queue(&h, 1).await;
    let (hub, id, qid) = (h.hub.clone(), h.id, queued[0].clone());
    tokio::spawn(async move { hub.steer_queued(id, json!({"id": qid})).await });
    let _lost = h.next().await;

    // The runtime restarts; the agent outlived it with its turn open, but never got the steer.
    let (hub, agent, mut to_agent) = restarted(&h).await;
    hub.adopt_agent(h.id, &agent, running(vec![turn_request.clone()]))
        .await;
    assert_eq!(kept_texts(&h).await, ["Steered"]);
    assert_eq!(h.user_messages(), [("First".to_owned(), false)]);
    assert!(
        steering_of(&hub, h.id).await.is_empty(),
        "it's queued again"
    );

    let answer =
        json!({"jsonrpc": "2.0", "id": turn_request["id"], "result": {"stopReason": "end_turn"}});
    from_agent(&hub, h.id, &agent, answer).await;
    let next = next_prompt(&mut to_agent).await;
    assert_eq!(prompt_text(&next), ["Steered"]);
    assert_eq!(
        h.user_messages(),
        [("First".to_owned(), false), ("Steered".to_owned(), false)]
    );
}

#[tokio::test]
async fn a_steered_message_a_restart_left_open_is_logged_once_the_agent_takes_it() {
    let mut h = Harness::ready().await;
    let _first = h.prompt("First");
    let turn_request = next_prompt(&mut h.to_agent).await;
    let _second = h.prompt("Steered");
    let queued = wait_for_queue(&h, 1).await;
    let (hub, id, qid) = (h.hub.clone(), h.id, queued[0].clone());
    tokio::spawn(async move { hub.steer_queued(id, json!({"id": qid})).await });
    let steering = h.next().await;

    let (hub, agent, mut to_agent) = restarted(&h).await;
    hub.adopt_agent(
        h.id,
        &agent,
        running(vec![turn_request.clone(), steering.clone()]),
    )
    .await;
    assert_eq!(kept_texts(&h).await, ["Steered"]);
    assert_eq!(steering_of(&hub, h.id).await, queued, "still on its way");

    let answer = json!({"jsonrpc": "2.0", "id": steering["id"], "result": {"outcome": "injected"}});
    from_agent(&hub, h.id, &agent, answer).await;
    wait_until_nothing_kept(&h).await;
    assert_eq!(
        h.user_messages(),
        [("First".to_owned(), false), ("Steered".to_owned(), true)]
    );
    assert!(steering_of(&hub, h.id).await.is_empty());
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        !std::iter::from_fn(|| to_agent.try_recv().ok())
            .any(|m| matches!(m, ToSupervisor::Acp { .. })),
        "not sent twice"
    );
}

impl Harness {
    /// The supervisor reconnects on a new link, with the agent's `open` requests still unanswered.
    async fn relink(&mut self, open: Vec<Value>) {
        let (tx, to_agent) = mpsc::unbounded_channel();
        self.agent = Arc::new(AgentConn::new(tx));
        self.to_agent = to_agent;
        self.hub.attach_agent(self.id, self.agent.clone()).await;
        self.hub
            .adopt_agent(self.id, &self.agent, running(open))
            .await;
    }
}

#[tokio::test]
async fn reconnects_during_an_adopted_turn_dont_end_it() {
    let turn = json!({"jsonrpc": "2.0", "id": 7, "method": "session/prompt", "params": {"sessionId": "agent-session"}});
    let mut h = Harness::adopted(vec![turn.clone()], Vec::new()).await;
    let ended = Arc::new(std::sync::Mutex::new(0));
    {
        let ended = ended.clone();
        h.hub.set_turn_ended(Arc::new(move |_| {
            let ended = ended.clone();
            Box::pin(async move { *ended.lock().unwrap() += 1 })
        }));
    }

    // Each new link closes the one before, whose wait for the turn's answer ends unanswered.
    h.relink(vec![turn.clone()]).await;
    h.relink(vec![turn.clone()]).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(h.hub.turn_state(h.id).await, (0, true));
    assert_eq!(h.phase().await, "working");
    assert_eq!(*ended.lock().unwrap(), 0);

    // The turn ends once, when the agent answers it on the current link.
    h.respond(&turn, json!({"stopReason": "end_turn"})).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(h.hub.turn_state(h.id).await, (1, false));
    assert_eq!(h.phase().await, "idle");
    assert_eq!(*ended.lock().unwrap(), 1);
}

#[tokio::test]
async fn a_reconnect_during_a_turn_doesnt_end_it() {
    let mut h = Harness::ready().await;
    let _turn = h.prompt("Work");
    let turn = h.next().await;

    // The agent outlives its link, and the new one adopts the turn.
    h.relink(vec![turn.clone()]).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(h.hub.turn_state(h.id).await, (0, true));
    assert_eq!(h.phase().await, "working");

    h.respond(&turn, json!({"stopReason": "end_turn"})).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(h.hub.turn_state(h.id).await, (1, false));
    assert_eq!(h.phase().await, "idle");
}

#[tokio::test]
async fn a_link_that_drops_doesnt_end_its_turns() {
    // The link closes (its pending answers dropped) before the hub hears it's gone.
    let mut h = Harness::ready().await;
    let _turn = h.prompt("Work");
    h.next().await;
    let _next = h.prompt("Queued");
    wait_for_queue(&h, 1).await;
    h.agent.close();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(h.hub.turns_ended(h.id).await.0, 0);
    assert_eq!(h.queued().await.len(), 1, "not handed to the closed link");
    h.hub.detach_agent(h.id, &h.agent).await;
    assert_eq!(h.hub.turns_ended(h.id).await.0, 0);

    let turn = json!({"jsonrpc": "2.0", "id": 7, "method": "session/prompt", "params": {"sessionId": "agent-session"}});
    let h = Harness::adopted(vec![turn], Vec::new()).await;
    h.agent.close();
    tokio::time::sleep(Duration::from_millis(50)).await;
    h.hub.detach_agent(h.id, &h.agent).await;
    assert_eq!(h.hub.turns_ended(h.id).await.0, 0);
}

impl Harness {
    /// The link drops: closed, its answers dropped, and then detached.
    async fn drop_link(&self) {
        self.agent.close();
        self.hub.detach_agent(self.id, &self.agent).await;
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    /// The text of each user message logged so far, however many chunks it has.
    fn logged(&self) -> Vec<String> {
        self.user_messages()
            .into_iter()
            .map(|(text, _)| text)
            .collect()
    }
}

#[tokio::test]
async fn a_batch_whose_link_drops_before_the_agent_gets_it_runs_on_the_next_link() {
    let mut h = Harness::ready().await;
    let first = h.prompt("First");
    let first_request = h.next().await;
    let _queued = h.prompt("Queued");
    wait_for_queue(&h, 1).await;
    h.respond(&first_request, json!({"stopReason": "end_turn"}))
        .await;
    first.await.unwrap().unwrap();
    let lost = h.next().await;
    assert_eq!(prompt_text(&lost), ["Queued"]);

    h.drop_link().await;
    assert_eq!(kept_texts(&h).await, ["Queued"], "kept, not let go");

    // The agent on the next link never got it: it's sent again, and logged once.
    h.relink(Vec::new()).await;
    let again = h.next().await;
    assert_eq!(prompt_text(&again), ["Queued"]);
    h.respond(&again, json!({"stopReason": "end_turn"})).await;
    wait_until_nothing_kept(&h).await;
    assert_eq!(h.logged(), ["First", "Queued"]);
}

#[tokio::test]
async fn a_batch_the_agent_has_when_its_link_drops_isnt_sent_again() {
    let mut h = Harness::ready().await;
    let first = h.prompt("First");
    let first_request = h.next().await;
    let _queued = h.prompt("Queued");
    wait_for_queue(&h, 1).await;
    h.respond(&first_request, json!({"stopReason": "end_turn"}))
        .await;
    first.await.unwrap().unwrap();
    let batch = h.next().await;

    h.drop_link().await;
    h.relink(vec![batch.clone()]).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    h.agent_sent_nothing();
    assert_eq!(kept_texts(&h).await, Vec::<String>::new());
    h.respond(&batch, json!({"stopReason": "end_turn"})).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(h.phase().await, "idle");
    assert_eq!(h.logged(), ["First", "Queued"]);
}

#[tokio::test]
async fn a_prompt_whose_link_goes_before_its_turn_starts_runs_on_the_next_link() {
    let mut h = Harness::ready().await;
    h.hub.start_gate.on.store(true, Ordering::SeqCst);
    let _only = h.prompt("Only");
    h.hub.start_gate.reached.notified().await;
    h.hub.start_gate.on.store(false, Ordering::SeqCst);
    // Taken for the idle agent and logged, but the link goes before the turn starts.
    h.drop_link().await;
    h.hub.start_gate.released.notify_one();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(kept_texts(&h).await, ["Only"]);

    h.relink(Vec::new()).await;
    let request = h.next().await;
    assert_eq!(prompt_text(&request), ["Only"]);
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    wait_until_nothing_kept(&h).await;
    assert_eq!(h.logged(), ["Only"]);
}

#[tokio::test]
async fn a_prompt_whose_link_goes_just_before_it_is_sent_runs_on_the_next_link() {
    let mut h = Harness::ready().await;
    h.hub.send_gate.on.store(true, Ordering::SeqCst);
    let _only = h.prompt("Only");
    h.hub.send_gate.reached.notified().await;
    h.hub.send_gate.on.store(false, Ordering::SeqCst);
    // The link goes, and the next one is up and idle, before the turn is sent.
    h.drop_link().await;
    h.relink(Vec::new()).await;
    h.hub.send_gate.released.notify_one();

    let request = h.next().await;
    assert_eq!(prompt_text(&request), ["Only"]);
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    wait_until_nothing_kept(&h).await;
    assert_eq!(h.logged(), ["Only"]);
}

#[tokio::test]
async fn a_prompt_whose_link_drops_before_the_agent_gets_it_runs_on_the_next_link() {
    let mut h = Harness::ready().await;
    let _only = h.prompt("Only");
    let lost = h.next().await;
    assert_eq!(prompt_text(&lost), ["Only"]);

    h.drop_link().await;
    assert_eq!(kept_texts(&h).await, ["Only"]);
    h.relink(Vec::new()).await;
    let again = h.next().await;
    assert_eq!(prompt_text(&again), ["Only"]);
    h.respond(&again, json!({"stopReason": "end_turn"})).await;
    wait_until_nothing_kept(&h).await;
    assert_eq!(h.logged(), ["Only"]);
}

/// A ready session that has declared itself done, with news for information waiting to ride along: its next prompt
/// is led by that note and the line telling the agent its finish was taken back.
async fn finished_with_a_note() -> Harness {
    let h = Harness::ready().await;
    let mut row = h.store.get_session(h.id).await.unwrap().unwrap();
    row.finished_at = Some(START.parse().unwrap());
    row.finish_summary = Some("Answered the question".into());
    h.store.add_session(row);
    h.hub
        .notify_info(h.id, "sloppod: o/r#7 was merged.".into())
        .await;
    h
}

#[tokio::test]
async fn a_prompt_whose_link_drops_before_the_agent_gets_it_keeps_its_riding_notes() {
    let mut h = finished_with_a_note().await;
    let _only = h.prompt("Only");
    let lost = h.next().await;
    let led = [
        "sloppod: o/r#7 was merged.",
        crate::session::FINISH_TAKEN_BACK,
        "Only",
    ];
    assert_eq!(prompt_text(&lost), led);

    // The finish is taken back already, so the line telling of it can't be made again: it's kept with the prompt.
    h.drop_link().await;
    assert_eq!(kept_texts(&h).await, ["sloppod: o/r#7 was merged.", "Only"]);
    h.relink(Vec::new()).await;
    let again = h.next().await;
    assert_eq!(prompt_text(&again), led);
    h.respond(&again, json!({"stopReason": "end_turn"})).await;
    wait_until_nothing_kept(&h).await;
    // The news was logged when it came, and neither it nor the prompt is logged again.
    assert_eq!(h.logged(), ["sloppod: o/r#7 was merged.", "Only"]);
}

#[tokio::test]
async fn riding_notes_on_a_prompt_a_restart_caught_unanswered_are_sent_again_with_it() {
    let mut h = finished_with_a_note().await;
    let _only = h.prompt("Only");
    h.next().await;

    // The runtime restarts, and the agent no longer has the prompt open: the kept notes lead it again.
    let (hub, agent, mut to_agent) = restarted(&h).await;
    hub.adopt_agent(h.id, &agent, running(Vec::new())).await;
    assert_eq!(
        prompt_text(&next_prompt(&mut to_agent).await),
        [
            "sloppod: o/r#7 was merged.",
            crate::session::FINISH_TAKEN_BACK,
            "Only"
        ]
    );
}

#[tokio::test]
async fn riding_notes_on_a_prompt_the_agent_got_before_its_link_dropped_arent_told_again() {
    let mut h = finished_with_a_note().await;
    let _only = h.prompt("Only");
    let got = h.next().await;

    h.drop_link().await;
    h.relink(vec![got.clone()]).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    h.agent_sent_nothing();
    assert_eq!(kept_texts(&h).await, Vec::<String>::new());
    h.respond(&got, json!({"stopReason": "end_turn"})).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(h.phase().await, "idle");

    let next = h.prompt("Next");
    let request = h.next().await;
    assert_eq!(prompt_text(&request), ["Next"]);
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    next.await.unwrap().unwrap();
}

/// `START`, moved on by `minutes`.
fn later(minutes: i64) -> chrono::DateTime<chrono::Utc> {
    START.parse::<chrono::DateTime<chrono::Utc>>().unwrap() + chrono::Duration::minutes(minutes)
}

/// Runs a prompt as a turn that ends at once, and returns what the agent was sent.
async fn prompt_and_answer(h: &mut Harness, text: &str) -> Value {
    let turn = h.prompt(text);
    let request = h.next().await;
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    turn.await.unwrap().unwrap();
    request
}

#[tokio::test]
async fn a_prompt_after_a_gap_tells_the_agent_the_time() {
    let mut h = Harness::ready().await;
    let first = prompt_and_answer(&mut h, "First").await;
    assert_eq!(time_line(&first), None);

    h.hub.set_now(later(20));
    let soon = prompt_and_answer(&mut h, "Soon after").await;
    assert_eq!(time_line(&soon), None, "20 minutes isn't a gap");

    h.hub.set_now(later(20 + 3 * 60 + 5));
    let after_gap = prompt_and_answer(&mut h, "Is CI done?").await;
    assert_eq!(
        all_text(&after_gap),
        [
            "[sloppod: it's 2026-10-27 19:05 UTC, 3 hours since the last message]",
            "Is CI done?"
        ]
    );
    // Only the agent gets the line; the log has the message as it was sent.
    assert_eq!(
        h.user_messages().last().unwrap(),
        &("Is CI done?".to_owned(), false)
    );
}

#[tokio::test]
async fn a_prompt_on_a_new_day_tells_the_agent_the_time() {
    let mut h = Harness::ready().await;
    h.hub.set_now("2026-10-27T23:55:00Z".parse().unwrap());
    prompt_and_answer(&mut h, "Late").await;
    h.hub.set_now("2026-10-28T00:05:00Z".parse().unwrap());
    let request = prompt_and_answer(&mut h, "Early").await;
    assert_eq!(
        time_line(&request).as_deref(),
        Some("[sloppod: it's 2026-10-28 00:05 UTC, 10 minutes since the last message]")
    );
}

#[tokio::test]
async fn a_gap_counts_from_the_agents_last_output_not_the_turns_start() {
    let mut h = Harness::ready().await;
    let turn = h.prompt("Long job");
    let request = h.next().await;
    h.hub.set_now(later(2 * 60));
    let chunk = json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "agent-session", "update": {
        "sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Done."},
    }}});
    from_agent(&h.hub, h.id, &h.agent, chunk).await;
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    turn.await.unwrap().unwrap();

    h.hub.set_now(later(2 * 60 + 10));
    let next = prompt_and_answer(&mut h, "Thanks").await;
    assert_eq!(time_line(&next), None);
}

#[tokio::test]
async fn the_last_turn_counts_from_the_end_of_the_one_before_whatever_was_steered_into_it() {
    let mut h = Harness::ready().await;
    assert_eq!(h.hub.last_turn_after(h.id).await, (0, None));
    prompt_and_answer(&mut h, "First").await;
    assert_eq!(h.hub.last_turn_after(h.id).await, (1, None));

    // A notice steered in mid-turn doesn't move where the turn began.
    h.hub.set_now(later(10));
    let turn = h.prompt("Second");
    let request = h.next().await;
    h.hub.set_now(later(20));
    h.hub.notify(h.id, "sloppod: merged.".into()).await;
    assert_eq!(h.next().await["method"], "_session/steering");
    h.hub.set_now(later(30));
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    turn.await.unwrap().unwrap();
    assert_eq!(h.hub.last_turn_after(h.id).await, (2, Some(later(0))));
}

#[tokio::test]
async fn a_notice_always_carries_the_time() {
    let mut h = Harness::ready().await;
    h.hub.notify(h.id, "sloppod: approved.".into()).await;
    let request = h.next().await;
    assert_eq!(
        all_text(&request),
        ["[sloppod: it's 2026-10-27 15:40 UTC]", "sloppod: approved."]
    );
    h.respond(&request, json!({"stopReason": "end_turn"})).await;

    // Steered into a running turn, too.
    let turn = h.prompt("First");
    let turn_request = h.next().await;
    h.hub.notify(h.id, "sloppod: merged.".into()).await;
    let steering = h.next().await;
    assert_eq!(steering["method"], "_session/steering");
    assert_eq!(
        time_line(&steering).as_deref(),
        Some("[sloppod: it's 2026-10-27 15:40 UTC]")
    );
    let recorded: Vec<Value> = h
        .store
        .updates(h.id)
        .into_iter()
        .filter(|u| u["_meta"]["sloppod"]["notice"] == true)
        .map(|u| u["content"]["text"].clone())
        .collect();
    assert_eq!(recorded, ["sloppod: approved.", "sloppod: merged."]);
    h.respond(&steering, json!({"outcome": "injected"})).await;
    h.respond(&turn_request, json!({"stopReason": "end_turn"}))
        .await;
    turn.await.unwrap().unwrap();
}

#[tokio::test]
async fn after_a_restart_a_gap_counts_from_the_sessions_last_activity() {
    let h = Harness::ready().await;
    let (hub, agent, mut to_agent) = restarted(&h).await;
    hub.set_now(later(2 * 24 * 60 + 30));
    hub.agent_ready(h.id, &agent, "agent-session".into(), json!({}), None)
        .await;
    let (id, prompting) = (h.id, hub.clone());
    tokio::spawn(async move {
        let params = json!({"sessionId": id, "prompt": [{"type": "text", "text": "Back"}]});
        prompting.prompt(id, params).await
    });
    let request = next_prompt(&mut to_agent).await;
    assert_eq!(
        time_line(&request).as_deref(),
        Some("[sloppod: it's 2026-10-29 16:10 UTC, 2 days since the last message]")
    );
}

#[tokio::test]
async fn an_adopted_turn_that_ends_counts_as_hearing_from_the_agent() {
    let turn = json!({"jsonrpc": "2.0", "id": 7, "method": "session/prompt", "params": {"sessionId": "agent-session", "prompt": []}});
    let mut h = Harness::adopted(vec![turn.clone()], Vec::new()).await;
    let chunk = json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "agent-session", "update": {
        "sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Working on it."},
    }}});
    from_agent(&h.hub, h.id, &h.agent, chunk).await;
    h.hub.set_now(later(3 * 60));
    let next = h.prompt("Next");
    wait_for_queue(&h, 1).await;
    h.respond(&turn, json!({"stopReason": "end_turn"})).await;
    let request = h.next().await;
    assert_eq!(time_line(&request), None);
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    next.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_message_kept_across_a_restart_tells_the_agent_how_long_it_waited() {
    let h = Harness::starting().await;
    let (id, hub) = (h.id, h.hub.clone());
    tokio::spawn(async move {
        let params = json!({"sessionId": id, "prompt": [{"type": "text", "text": "Sent while it was down"}]});
        hub.prompt(id, params).await
    });
    for _ in 0..100 {
        if kept_texts(&h).await == ["Sent while it was down"] {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // The restarted runtime records nothing before the kept message runs.
    let (hub, agent, mut to_agent) = restarted(&h).await;
    hub.set_now(later(3 * 60));
    hub.agent_ready(h.id, &agent, "agent-session".into(), json!({}), None)
        .await;
    let request = next_prompt(&mut to_agent).await;
    assert_eq!(
        all_text(&request),
        [
            "[sloppod: it's 2026-10-27 18:40 UTC, 3 hours since the last message]",
            "Sent while it was down"
        ]
    );
}

#[tokio::test]
async fn usage_updates_are_handed_on_but_not_when_replayed() {
    let h = Harness::ready().await;
    let (tx, mut seen) = mpsc::unbounded_channel();
    h.hub.set_usage_seen(Arc::new(move |id, update| {
        let tx = tx.clone();
        Box::pin(async move {
            let _ = tx.send((id, update));
        })
    }));
    let usage = |used: u64| {
        json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "agent-session", "update": {
            "sessionUpdate": "usage_update", "used": used, "size": 200_000,
            "_meta": {"_claude/rateLimit": {"status": "allowed"}},
        }}})
    };
    h.hub.set_loading(h.id, true).await;
    from_agent(&h.hub, h.id, &h.agent, usage(1)).await;
    h.hub.set_loading(h.id, false).await;
    from_agent(&h.hub, h.id, &h.agent, usage(2)).await;
    let (id, update) = tokio::time::timeout(Duration::from_secs(5), seen.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(id, h.id);
    assert_eq!(update["used"], 2);
    assert!(seen.try_recv().is_err());
}

/// Fails the turn `request` carries as claude-agent-acp does when the account is at its usage limit.
async fn hit_the_limit(h: &Harness, request: &Value) {
    let error = json!({"jsonrpc": "2.0", "id": request["id"], "error": {
        "code": -32603,
        "message": "Internal error: You've hit your limit · resets 3pm (UTC)",
        "data": {"errorKind": "rate_limit"},
    }});
    from_agent(&h.hub, h.id, &h.agent, error).await;
}

/// Waits until the session waits for its usage limit, and says until when.
async fn limited(h: &Harness) -> chrono::DateTime<chrono::Utc> {
    for _ in 0..100 {
        if let Some(until) = h.hub.limited_until(h.id).await {
            return until;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the session never waited for its limit");
}

#[tokio::test]
async fn a_session_at_its_usage_limit_waits_then_carries_on_with_what_queued() {
    let mut h = Harness::ready().await;
    let reset = chrono::Utc::now() + chrono::Duration::hours(2);
    h.hub.set_limit_hit(Arc::new(move |_, _| {
        Box::pin(async move { limits::Next::Wait(Some(reset)) })
    }));
    let turn = h.prompt("Work");
    let request = h.next().await;
    hit_the_limit(&h, &request).await;
    assert!(turn.await.unwrap().is_err());

    // It waits until just after the reset, kept for a restart, and counts the turn as limited, not failed.
    let until = limited(&h).await;
    assert!(until > reset && until < reset + chrono::Duration::minutes(5));
    let row = h.store.get_session(h.id).await.unwrap().unwrap();
    assert_eq!(row.limited_until, Some(until));
    assert_eq!(
        h.hub.turns_ended(h.id).await,
        (1, Some(TurnEnd::Limited(None)))
    );
    assert_eq!(h.phase().await, "idle");

    // Meanwhile nothing starts a turn: a message queues as it would behind one, and so does a notice.
    let message = h.prompt("Also this");
    wait_for_queue(&h, 1).await;
    h.hub.notify(h.id, "sloppod: a notice".into()).await;
    assert!(
        !h.hub
            .notify_when_idle(h.id, None, "sloppod: only if idle".into())
            .await
    );
    tokio::time::sleep(Duration::from_millis(50)).await;
    h.agent_sent_nothing();

    // At the reset, it's told to carry on, in one turn with what queued.
    h.hub.resume_after_limit(h.id, until).await;
    let request = h.next().await;
    assert_eq!(request["method"], "session/prompt");
    let text = prompt_text(&request);
    assert!(text[0].contains("usage limit"), "{text:?}");
    assert_eq!(text[1..], ["Also this", "sloppod: a notice"]);
    assert_eq!(h.hub.limited_until(h.id).await, None);
    let row = h.store.get_session(h.id).await.unwrap().unwrap();
    assert_eq!(row.limited_until, None);
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    message.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_quota_error_that_names_its_reset_passes_it_on_and_waits_for_it() {
    let mut h = Harness::ready().await;
    let reset =
        chrono::SubsecRound::trunc_subsecs(chrono::Utc::now(), 0) + chrono::Duration::hours(4);
    let told = Arc::new(std::sync::Mutex::new(None));
    let telling = told.clone();
    h.hub.set_limit_hit(Arc::new(move |_, reset| {
        *telling.lock().unwrap() = Some(reset);
        Box::pin(async move { limits::Next::Wait(reset) })
    }));
    let turn = h.prompt("Work");
    let request = h.next().await;
    let error = json!({"jsonrpc": "2.0", "id": request["id"], "error": {
        "code": -32003,
        "message": "Quota exceeded",
        "data": {"poolId": "session", "resetsAt": reset.to_rfc3339(), "errorKind": "rate_limit"},
    }});
    from_agent(&h.hub, h.id, &h.agent, error).await;
    assert!(turn.await.unwrap().is_err());

    let until = limited(&h).await;
    assert_eq!(*told.lock().unwrap(), Some(Some(reset)));
    assert_eq!(until, limits::wait_until(Some(reset), chrono::Utc::now()));
    assert_eq!(
        h.hub.turns_ended(h.id).await,
        (1, Some(TurnEnd::Limited(Some(reset))))
    );
}

#[tokio::test(start_paused = true)]
async fn a_turn_the_agent_started_on_its_own_waits_for_the_limit_too() {
    let mut h = Harness::ready().await;
    let reset =
        START.parse::<chrono::DateTime<chrono::Utc>>().unwrap() + chrono::Duration::hours(2);
    let worked_out = Arc::new(tokio::sync::Semaphore::new(0));
    let gate = worked_out.clone();
    let entered = Arc::new(tokio::sync::Semaphore::new(0));
    let entering = entered.clone();
    h.hub.set_limit_hit(Arc::new(move |_, _| {
        let (gate, entering) = (gate.clone(), entering.clone());
        Box::pin(async move {
            entering.add_permits(1);
            gate.acquire().await.unwrap().forget();
            limits::Next::Wait(Some(reset))
        })
    }));
    let chunk = |text: &str| {
        agent_update(
            json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}}),
        )
    };
    let limit = "You've hit your 5-hour limit · resets 3pm (UTC)";

    // Inside a turn the hub sent, the text alone isn't the end: the agent went on after it here.
    let turn = h.prompt("Work");
    let request = h.next().await;
    from_agent(&h.hub, h.id, &h.agent, chunk(limit)).await;
    assert_eq!(h.hub.limited_until(h.id).await, None);
    from_agent(&h.hub, h.id, &h.agent, chunk("Done.")).await;
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    turn.await.unwrap().unwrap();
    assert_eq!(h.hub.limited_until(h.id).await, None);

    // Claude Code takes in a background task's end in a turn of its own, which stops at the limit with only its
    // text; prose that starts like it doesn't.
    from_agent(
        &h.hub,
        h.id,
        &h.agent,
        chunk("You've reached your coverage target."),
    )
    .await;
    assert_eq!(h.hub.limited_until(h.id).await, None);
    let seen = {
        let (hub, id, agent) = (h.hub.clone(), h.id, h.agent.clone());
        tokio::spawn(async move { from_agent(&hub, id, &agent, chunk(limit)).await })
    };

    // While what follows is worked out, a message queues rather than starting a turn.
    entered.acquire().await.unwrap().forget();
    let message = h.prompt("Also this");
    wait_for_queue(&h, 1).await;
    h.agent_sent_nothing();

    worked_out.add_permits(1);
    seen.await.unwrap();
    let until = h.hub.limited_until(h.id).await.unwrap();
    assert!(until > reset && until < reset + chrono::Duration::minutes(5));
    let row = h.store.get_session(h.id).await.unwrap().unwrap();
    assert_eq!(row.limited_until, Some(until));
    h.agent_sent_nothing();

    // Its timer tells it to carry on at the reset, with what queued.
    tokio::time::sleep(Duration::from_millis(1)).await;
    tokio::time::advance(Duration::from_secs(2 * 60 * 60 + 2 * 60)).await;
    let request = h.next().await;
    let text = prompt_text(&request);
    assert!(text[0].contains("usage limit"), "{text:?}");
    assert_eq!(text[1..], ["Also this"]);
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    message.await.unwrap().unwrap();
}

/// A message as claude-agent-acp sends the agent's text.
fn said(text: &str) -> Value {
    agent_update(
        json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}}),
    )
}

const LIMIT_MESSAGE: &str = "You've hit your 5-hour limit · resets 3pm (UTC)";

/// claude-agent-acp holds a prompt open while the background subagents its turn started run, and Claude Code takes in
/// their end in a turn of its own inside it. When that turn stops at the limit, the adapter says so as text, then
/// answers the held prompt with the `end_turn` its own result had (f941560a, 2026-12-23).
#[tokio::test(start_paused = true)]
async fn a_limit_in_the_turn_after_a_background_subagent_waits_for_the_reset() {
    let mut h = Harness::ready().await;
    let reset =
        START.parse::<chrono::DateTime<chrono::Utc>>().unwrap() + chrono::Duration::hours(2);
    h.hub.set_limit_hit(Arc::new(move |_, _| {
        Box::pin(async move { limits::Next::Wait(Some(reset)) })
    }));
    let judged = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let judging = judged.clone();
    h.hub.set_turn_ended(Arc::new(move |_| {
        judging.fetch_add(1, Ordering::SeqCst);
        Box::pin(async {})
    }));

    let turn = h.prompt("Review it in the background");
    let request = h.next().await;
    let call = agent_update(json!({
        "sessionUpdate": "tool_call", "toolCallId": "a1", "status": "completed",
        "rawInput": {"prompt": "review it", "run_in_background": true},
        "_meta": {"claudeCode": {"toolName": "Agent"}},
    }));
    from_agent(&h.hub, h.id, &h.agent, call).await;
    from_agent(&h.hub, h.id, &h.agent, said("I'll wait for the review.")).await;
    from_agent(&h.hub, h.id, &h.agent, result_usage(None)).await;
    from_agent(&h.hub, h.id, &h.agent, said(LIMIT_MESSAGE)).await;
    assert_eq!(h.hub.limited_until(h.id).await, None);
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    turn.await.unwrap().unwrap();

    let until = h
        .hub
        .limited_until(h.id)
        .await
        .expect("waiting for the reset");
    assert!(until > reset && until < reset + chrono::Duration::minutes(5));
    let row = h.store.get_session(h.id).await.unwrap().unwrap();
    assert_eq!(row.limited_until, Some(until));
    assert!(matches!(
        h.hub.turns_ended(h.id).await,
        (1, Some(TurnEnd::Limited(None)))
    ));
    assert_eq!(
        judged.load(Ordering::SeqCst),
        0,
        "not judged as an ordinary end"
    );

    tokio::time::sleep(Duration::from_millis(1)).await;
    h.agent_sent_nothing();
    tokio::time::advance(Duration::from_secs(2 * 60 * 60 + 2 * 60)).await;
    let request = h.next().await;
    let text = prompt_text(&request);
    assert!(text[0].contains("usage limit"), "{text:?}");
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
}

/// A sent turn that ends well with other words after the limit's text, or that was stopped, isn't a limit.
#[tokio::test]
async fn a_sent_turn_whose_last_words_are_not_the_limit_does_not_wait() {
    let mut h = Harness::ready().await;
    h.hub.set_limit_hit(Arc::new(|_, _| {
        Box::pin(async { limits::Next::Wait(None) })
    }));
    let turn = h.prompt("Work");
    let request = h.next().await;
    from_agent(&h.hub, h.id, &h.agent, said(LIMIT_MESSAGE)).await;
    h.hub.cancel(h.id, "user").await;
    assert_eq!(sent(&mut h).expect("cancelled")["method"], "session/cancel");
    h.respond(&request, json!({"stopReason": "cancelled"}))
        .await;
    turn.await.unwrap().unwrap();
    assert_eq!(h.hub.limited_until(h.id).await, None);

    // The flag went with that turn: the next one, which ends well, isn't limited by it.
    let turn = h.prompt("Again");
    let request = h.next().await;
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    turn.await.unwrap().unwrap();
    assert_eq!(h.hub.limited_until(h.id).await, None);
}

#[tokio::test]
async fn what_queued_while_a_limit_came_to_nothing_goes_then() {
    let mut h = Harness::ready().await;
    let worked_out = Arc::new(tokio::sync::Semaphore::new(0));
    let gate = worked_out.clone();
    let entered = Arc::new(tokio::sync::Semaphore::new(0));
    let entering = entered.clone();
    // An endpoint's model: its limit is an ordinary failure.
    h.hub.set_limit_hit(Arc::new(move |_, _| {
        let (gate, entering) = (gate.clone(), entering.clone());
        Box::pin(async move {
            entering.add_permits(1);
            gate.acquire().await.unwrap().forget();
            limits::Next::Failed("the endpoint's budget".into())
        })
    }));
    let seen = {
        let (hub, id, agent) = (h.hub.clone(), h.id, h.agent.clone());
        tokio::spawn(async move { from_agent(&hub, id, &agent, said(LIMIT_MESSAGE)).await })
    };
    entered.acquire().await.unwrap().forget();
    let message = h.prompt("Meanwhile");
    wait_for_queue(&h, 1).await;
    h.agent_sent_nothing();

    worked_out.add_permits(1);
    seen.await.unwrap();
    let request = h.next().await;
    assert_eq!(prompt_text(&request), ["Meanwhile"]);
    assert_eq!(h.hub.limited_until(h.id).await, None);
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    message.await.unwrap().unwrap();
}

#[tokio::test]
async fn another_adapter_s_text_that_reads_like_the_limit_is_not_one() {
    let mut h = Harness::starting().await;
    h.hub
        .agent_ready(
            h.id,
            &h.agent,
            "agent-session".into(),
            json!({"agentInfo": {"name": "codex-acp"}}),
            None,
        )
        .await;
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = calls.clone();
    h.hub.set_limit_hit(Arc::new(move |_, _| {
        counted.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { limits::Next::Wait(None) })
    }));
    from_agent(&h.hub, h.id, &h.agent, said(LIMIT_MESSAGE)).await;
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert_eq!(h.hub.limited_until(h.id).await, None);
    // A message goes at once.
    let message = h.prompt("Next");
    let request = h.next().await;
    assert_eq!(prompt_text(&request), ["Next"]);
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    message.await.unwrap().unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_limit_worked_out_after_its_link_was_replaced_still_holds_the_session() {
    let mut h = Harness::ready().await;
    let reset =
        START.parse::<chrono::DateTime<chrono::Utc>>().unwrap() + chrono::Duration::hours(2);
    let worked_out = Arc::new(tokio::sync::Semaphore::new(0));
    let gate = worked_out.clone();
    let entered = Arc::new(tokio::sync::Semaphore::new(0));
    let entering = entered.clone();
    h.hub.set_limit_hit(Arc::new(move |_, _| {
        let (gate, entering) = (gate.clone(), entering.clone());
        Box::pin(async move {
            entering.add_permits(1);
            gate.acquire().await.unwrap().forget();
            limits::Next::Wait(Some(reset))
        })
    }));
    let seen = {
        let (hub, id, agent) = (h.hub.clone(), h.id, h.agent.clone());
        tokio::spawn(async move { from_agent(&hub, id, &agent, said(LIMIT_MESSAGE)).await })
    };
    entered.acquire().await.unwrap().forget();
    let message = h.prompt("Meanwhile");
    wait_for_queue(&h, 1).await;

    // A new agent comes up while the limit is worked out: it waits for that too.
    h.replace_agent().await;
    h.agent_sent_nothing();

    // The limit is the account's, whatever the link: the session waits for the reset, and what queued waits with it.
    worked_out.add_permits(1);
    seen.await.unwrap();
    let until = h
        .hub
        .limited_until(h.id)
        .await
        .expect("waiting for the reset");
    assert!(until > reset);
    tokio::time::sleep(Duration::from_millis(1)).await;
    h.agent_sent_nothing();

    // At the reset, the new agent is told to carry on, with what queued.
    tokio::time::advance(Duration::from_secs(2 * 60 * 60 + 2 * 60)).await;
    let request = h.next().await;
    let text = prompt_text(&request);
    assert!(text[0].contains("usage limit"), "{text:?}");
    assert_eq!(text[1..], ["Meanwhile"]);
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    message.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_session_parked_while_a_limit_came_to_nothing_is_woken_for_what_queued() {
    let h = Harness::ready().await;
    let worked_out = Arc::new(tokio::sync::Semaphore::new(0));
    let gate = worked_out.clone();
    let entered = Arc::new(tokio::sync::Semaphore::new(0));
    let entering = entered.clone();
    h.hub.set_limit_hit(Arc::new(move |_, _| {
        let (gate, entering) = (gate.clone(), entering.clone());
        Box::pin(async move {
            entering.add_permits(1);
            gate.acquire().await.unwrap().forget();
            limits::Next::Failed("the endpoint's budget".into())
        })
    }));
    let woken = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen_wakes = woken.clone();
    h.hub.set_waker(Arc::new(move |id, _| {
        seen_wakes.lock().unwrap().push(id);
        Box::pin(async { Ok(()) })
    }));
    let seen = {
        let (hub, id, agent) = (h.hub.clone(), h.id, h.agent.clone());
        tokio::spawn(async move { from_agent(&hub, id, &agent, said(LIMIT_MESSAGE)).await })
    };
    entered.acquire().await.unwrap().forget();
    tokio::time::timeout(
        Duration::from_secs(3),
        h.hub.park(h.id, || async { Ok(()) }),
    )
    .await
    .expect("park")
    .unwrap();
    let _message = h.prompt("Meanwhile");
    wait_for_queue(&h, 1).await;
    assert!(woken.lock().unwrap().is_empty(), "held, it isn't woken yet");

    worked_out.add_permits(1);
    tokio::time::timeout(Duration::from_secs(3), seen)
        .await
        .expect("seen")
        .unwrap();
    assert_eq!(*woken.lock().unwrap(), [h.id]);
}

/// As an autopilot run's digest the limit stopped is (ADR 32): parked while it waits, the reset still wakes it.
#[tokio::test]
async fn a_session_parked_while_it_waits_for_its_limit_is_woken_at_the_reset() {
    let mut h = Harness::ready().await;
    let reset = chrono::Utc::now() + chrono::Duration::hours(2);
    h.hub.set_limit_hit(Arc::new(move |_, _| {
        Box::pin(async move { limits::Next::Wait(Some(reset)) })
    }));
    let turn = h.prompt("Write the digest");
    let request = h.next().await;
    hit_the_limit(&h, &request).await;
    assert!(turn.await.unwrap().is_err());
    let until = limited(&h).await;
    tokio::time::timeout(
        Duration::from_secs(3),
        h.hub.park(h.id, || async { Ok(()) }),
    )
    .await
    .expect("park")
    .unwrap();
    assert_eq!(h.hub.limited_until(h.id).await, Some(until));
    let mut woken = wakes(&h.hub);

    h.hub.resume_after_limit(h.id, until).await;
    assert_eq!(woken.recv().await, Some((h.id, WakeFor::LimitReset)));
    assert!(kept_texts(&h).await[0].contains("usage limit"));
    assert_eq!(h.hub.limited_until(h.id).await, None);
}

/// The safety net for a limit the hub missed: an autopilot session that would be parked as idle is given the wait,
/// and parked, the reset still wakes it.
#[tokio::test(start_paused = true)]
async fn a_session_given_a_missed_limit_s_wait_is_woken_at_the_reset() {
    let mut h = Harness::ready().await;
    let turn = h.prompt("Work");
    let request = h.next().await;
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    turn.await.unwrap().unwrap();
    let until =
        START.parse::<chrono::DateTime<chrono::Utc>>().unwrap() + chrono::Duration::hours(1);

    h.hub.wait_for_limit(h.id, until).await;
    assert_eq!(h.hub.limited_until(h.id).await, Some(until));
    // A wait it has isn't replaced.
    h.hub
        .wait_for_limit(h.id, until + chrono::Duration::hours(1))
        .await;
    assert_eq!(h.hub.limited_until(h.id).await, Some(until));
    tokio::time::timeout(
        Duration::from_secs(3),
        h.hub.park(h.id, || async { Ok(()) }),
    )
    .await
    .expect("park")
    .unwrap();
    let mut woken = wakes(&h.hub);

    tokio::time::sleep(Duration::from_millis(1)).await;
    tokio::time::advance(Duration::from_secs(60 * 60 + 60)).await;
    assert_eq!(woken.recv().await, Some((h.id, WakeFor::LimitReset)));
    assert!(kept_texts(&h).await[0].contains("usage limit"));
    assert_eq!(h.hub.limited_until(h.id).await, None);
}

#[tokio::test]
async fn a_session_in_a_turn_isn_t_given_a_missed_limit_s_wait() {
    let mut h = Harness::ready().await;
    let _turn = h.prompt("Work");
    let _request = h.next().await;
    h.hub
        .wait_for_limit(h.id, chrono::Utc::now() + chrono::Duration::hours(1))
        .await;
    assert_eq!(h.hub.limited_until(h.id).await, None);
}

#[tokio::test(start_paused = true)]
async fn a_limit_said_again_keeps_the_wait_s_timer() {
    let mut h = Harness::ready().await;
    let reset =
        START.parse::<chrono::DateTime<chrono::Utc>>().unwrap() + chrono::Duration::hours(2);
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = calls.clone();
    h.hub.set_limit_hit(Arc::new(move |_, _| {
        counted.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move { limits::Next::Wait(Some(reset)) })
    }));
    from_agent(&h.hub, h.id, &h.agent, said(LIMIT_MESSAGE)).await;
    let until = limited(&h).await;
    // Said again while it waits, it's nothing new: the wait, and the timer set the first time, carry it on.
    from_agent(&h.hub, h.id, &h.agent, said(LIMIT_MESSAGE)).await;
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(h.hub.limited_until(h.id).await, Some(until));
    tokio::time::sleep(Duration::from_millis(1)).await;
    tokio::time::advance(Duration::from_secs(2 * 60 * 60 + 2 * 60)).await;
    let request = h.next().await;
    assert!(prompt_text(&request)[0].contains("usage limit"));
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
}

#[tokio::test]
async fn a_limited_session_tries_again_later_when_the_reset_is_unknown() {
    let mut h = Harness::ready().await;
    let before = START.parse::<chrono::DateTime<chrono::Utc>>().unwrap();
    let _turn = h.prompt("Work");
    let request = h.next().await;
    hit_the_limit(&h, &request).await;
    let first = limited(&h).await;
    assert!(first > before + chrono::Duration::minutes(10));

    // A wait that's been replaced doesn't end at its old time.
    h.hub.resume_after_limit(h.id, before).await;
    assert_eq!(h.hub.limited_until(h.id).await, Some(first));

    // Trying again hits the limit again: it waits again, from then.
    h.hub.resume_after_limit(h.id, first).await;
    let request = h.next().await;
    hit_the_limit(&h, &request).await;
    let second = limited(&h).await;
    assert!(second >= first);
}

#[tokio::test]
async fn a_message_steered_in_while_limited_tries_now_and_ends_the_wait() {
    let mut h = Harness::ready().await;
    let _turn = h.prompt("Work");
    let request = h.next().await;
    hit_the_limit(&h, &request).await;
    let until = limited(&h).await;

    let message = h.prompt("Try now");
    let queued = wait_for_queue(&h, 1).await;
    let (hub, id) = (h.hub.clone(), h.id);
    let qid = queued[0].clone();
    tokio::spawn(async move { hub.steer_queued(id, json!({"id": qid})).await });
    let steering = h.next().await;
    assert_eq!(steering["method"], "_session/steering");
    h.respond(&steering, json!({"outcome": "promptRequired"}))
        .await;
    let request = h.next().await;
    assert_eq!(prompt_text(&request), ["Try now"]);
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    message.await.unwrap().unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(h.hub.limited_until(h.id).await, None);

    // The wait that ended doesn't carry the session on again.
    h.hub.resume_after_limit(h.id, until).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    h.agent_sent_nothing();
}

#[tokio::test]
async fn a_session_at_one_account_s_limit_carries_on_at_once_with_the_next() {
    let mut h = Harness::ready().await;
    let notice = "sloppod: this session's Claude account Work hit its usage limit; carrying on with Personal. Carry on \
                  where you left off.";
    h.hub.set_limit_hit(Arc::new(move |_, _| {
        Box::pin(async move { limits::Next::Fallback(notice.to_owned()) })
    }));
    let turn = h.prompt("Work");
    let request = h.next().await;
    hit_the_limit(&h, &request).await;
    assert!(turn.await.unwrap().is_err());

    // No wait for the reset: the next turn goes out at once, telling the agent which account it carries on with.
    let request = h.next().await;
    assert_eq!(request["method"], "session/prompt");
    assert_eq!(prompt_text(&request), [notice]);
    assert_eq!(h.hub.limited_until(h.id).await, None);
    h.respond(&request, json!({"stopReason": "end_turn"})).await;

    // A later wait for a reset is told the usual notice, not this one.
    h.hub.set_limit_hit(Arc::new(|_, _| {
        Box::pin(async { limits::Next::Wait(None) })
    }));
    let _turn = h.prompt("More");
    let request = h.next().await;
    hit_the_limit(&h, &request).await;
    let until = limited(&h).await;
    h.hub.resume_after_limit(h.id, until).await;
    let request = h.next().await;
    assert!(prompt_text(&request)[0].contains("has likely reset"));
}
#[tokio::test]
async fn a_wait_for_the_usage_limit_moves_with_the_quota() {
    let mut h = Harness::ready().await;
    let _turn = h.prompt("Work");
    let request = h.next().await;
    hit_the_limit(&h, &request).await;
    let probe = limited(&h).await;

    // The quota learns when the limit resets: the wait moves there.
    let reset = chrono::Utc::now() + chrono::Duration::hours(3);
    h.hub.move_limit(h.id, reset).await;
    assert_eq!(h.hub.limited_until(h.id).await, Some(reset));
    let row = h.store.get_session(h.id).await.unwrap().unwrap();
    assert_eq!(row.limited_until, Some(reset));
    h.hub.resume_after_limit(h.id, probe).await;
    h.agent_sent_nothing();

    // The credential isn't limited any more: the session carries on now.
    h.hub.move_limit(h.id, START.parse().unwrap()).await;
    let request = h.next().await;
    assert!(prompt_text(&request)[0].contains("usage limit"));
    assert_eq!(h.hub.limited_until(h.id).await, None);
}

impl Harness {
    /// A runtime that restarted while the session waited for its usage limit until `until`, with `kept` in its
    /// stored queue; its agent is attached but not up yet. Restored in startup's order.
    async fn restarted_limited(until: chrono::DateTime<chrono::Utc>, kept: &[&str]) -> Self {
        let store = Arc::new(MemoryStore::default());
        let id = Uuid::new_v4();
        let mut row = SessionRow::for_test(id, "dev");
        row.limited_until = Some(until);
        store.add_session(row);
        let stored: Vec<Value> = kept
            .iter()
            .map(|text| json!({"id": Uuid::new_v4(), "blocks": [{"type": "text", "text": text}]}))
            .collect();
        store.save_queue(id, &stored, None).await.unwrap();
        let hub = Arc::new(Hub::new(store.clone()));
        let (tx, to_agent) = mpsc::unbounded_channel();
        let agent = Arc::new(AgentConn::new(tx));
        hub.attach_agent(id, agent.clone()).await;
        let limited = hub.restore_limits().await;
        assert_eq!(limited, [(id, until)]);
        hub.restore_queues().await.unwrap();
        hub.resume_limits(limited);
        Self {
            hub,
            store,
            id,
            agent,
            to_agent,
        }
    }
}

#[tokio::test]
async fn a_wait_that_ended_during_a_restart_carries_on_with_the_kept_queue() {
    let past = chrono::Utc::now() - chrono::Duration::minutes(5);
    let mut h = Harness::restarted_limited(past, &["Kept"]).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(h.hub.limited_until(h.id).await, None);
    let kept = kept_texts(&h).await;
    assert_eq!(kept.len(), 2, "{kept:?}");
    assert!(kept[0].contains("usage limit"));
    assert_eq!(kept[1], "Kept");

    h.agent_ready().await;
    let request = h.next().await;
    let text = prompt_text(&request);
    assert!(text.iter().any(|t| t.contains("usage limit")), "{text:?}");
    assert_eq!(text.last().map(String::as_str), Some("Kept"));
}

#[tokio::test]
async fn an_agent_that_comes_back_during_the_wait_keeps_the_queue_until_it_ends() {
    let until = chrono::Utc::now() + chrono::Duration::hours(1);
    let mut h = Harness::restarted_limited(until, &["Kept"]).await;
    assert_eq!(h.hub.limited_until(h.id).await, Some(until));

    h.agent_ready().await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    h.agent_sent_nothing();
    assert_eq!(kept_texts(&h).await, ["Kept"]);
    assert_eq!(h.phase().await, "idle");

    h.hub.resume_after_limit(h.id, until).await;
    let request = h.next().await;
    let text = prompt_text(&request);
    assert!(text.iter().any(|t| t.contains("usage limit")), "{text:?}");
    assert_eq!(text.last().map(String::as_str), Some("Kept"));
}

#[tokio::test]
async fn a_message_to_a_limited_session_without_its_agent_waits_and_steering_it_carries_on() {
    let until = chrono::Utc::now() + chrono::Duration::hours(1);
    let mut h = Harness::restarted_limited(until, &[]).await;
    let woken = Arc::new(std::sync::Mutex::new(0));
    {
        let woken = woken.clone();
        h.hub.set_waker(Arc::new(move |_, _| {
            let woken = woken.clone();
            Box::pin(async move {
                *woken.lock().unwrap() += 1;
                Ok(())
            })
        }));
    }

    // It waits, shown in the queue, and doesn't wake the session.
    let message = h.prompt("Later");
    let queued = wait_for_queue(&h, 1).await;
    assert_eq!(*woken.lock().unwrap(), 0);

    // Steering it in ends the wait: the session is woken to carry on with it.
    let result = h
        .hub
        .steer_queued(h.id, json!({"id": queued[0]}))
        .await
        .unwrap();
    assert_eq!(result["outcome"], "queued");
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(h.hub.limited_until(h.id).await, None);
    assert_eq!(*woken.lock().unwrap(), 1);

    h.agent_ready().await;
    let request = h.next().await;
    assert_eq!(
        prompt_text(&request).last().map(String::as_str),
        Some("Later")
    );
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    message.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_carry_on_kept_before_a_restart_is_queued_once() {
    // The runtime stopped after keeping the carry-on notice but before clearing the wait it ended.
    let past = chrono::Utc::now() - chrono::Duration::minutes(5);
    let h = Harness::restarted_limited(past, &[crate::session::LIMIT_RESET_NOTICE, "Kept"]).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(h.hub.limited_until(h.id).await, None);
    let kept = kept_texts(&h).await;
    assert_eq!(kept.len(), 2, "{kept:?}");
    assert_eq!(kept[0], crate::session::LIMIT_RESET_NOTICE);
    assert_eq!(kept[1], "Kept");
}

#[tokio::test]
async fn the_end_of_a_wait_is_kept_as_it_happens() {
    let mut h = Harness::ready().await;
    let turn = h.prompt("Work");
    let request = h.next().await;
    hit_the_limit(&h, &request).await;
    assert!(turn.await.unwrap().is_err());
    let until = limited(&h).await;
    assert!(
        h.store.limits_ended.lock().unwrap().is_empty(),
        "still waiting"
    );

    // Ending the wait is one write with ending a review round's wait (`end_limit`), at the time it ends.
    h.hub.resume_after_limit(h.id, until).await;
    let ended = h.store.limits_ended.lock().unwrap().clone();
    assert_eq!(ended.len(), 1);
    assert_eq!(ended[0].0, h.id);
}

#[tokio::test]
async fn the_time_is_in_the_owners_timezone() {
    let mut h = Harness::ready().await;
    h.store
        .zones
        .lock()
        .unwrap()
        .insert("dev".into(), chrono_tz::Europe::Amsterdam);
    h.hub.set_now("2026-10-27T22:50:00Z".parse().unwrap());
    prompt_and_answer(&mut h, "Late").await;
    // Still the 27th in UTC, but the 28th in Amsterdam: a new day there.
    h.hub.set_now("2026-10-27T23:05:00Z".parse().unwrap());
    let request = prompt_and_answer(&mut h, "Early").await;
    assert_eq!(
        time_line(&request).as_deref(),
        Some("[sloppod: it's 2026-10-28 00:05 CET, 15 minutes since the last message]")
    );
}

/// An enforcer that records what lands, in order, and can hold the next apply mid-write, as a slow patch would.
#[derive(Default)]
struct GatedEnforcer {
    landed: std::sync::Mutex<Vec<Option<Vec<String>>>>,
    hold_next: std::sync::atomic::AtomicBool,
    held: tokio::sync::Notify,
    go_on: tokio::sync::Notify,
}

impl GatedEnforcer {
    /// What landed last: the direct hosts of an apply, or `None` for a release.
    fn last(&self) -> Option<Option<Vec<String>>> {
        self.landed.lock().unwrap().last().cloned()
    }
}

#[async_trait::async_trait]
impl sloppod_contracts::Enforcer for GatedEnforcer {
    fn manifest(&self) -> sloppod_contracts::Manifest {
        sloppod_contracts::Manifest::builtin("gated")
    }

    async fn apply(&self, egress: &sloppod_contracts::EgressSpec) -> sloppod_contracts::Result<()> {
        if self.hold_next.swap(false, Ordering::SeqCst) {
            self.held.notify_one();
            self.go_on.notified().await;
        }
        self.landed
            .lock()
            .unwrap()
            .push(Some(egress.direct_hosts.clone()));
        Ok(())
    }

    async fn release(
        &self,
        _: &str,
        _: &std::collections::BTreeMap<String, String>,
    ) -> sloppod_contracts::Result<()> {
        self.landed.lock().unwrap().push(None);
        Ok(())
    }

    async fn remove(&self, _: &str) -> sloppod_contracts::Result<()> {
        Ok(())
    }
}

impl Harness {
    async fn set_grants(&self, grants: &[sloppod_contracts::Grant]) {
        let mut row = self.store.get_session(self.id).await.unwrap().unwrap();
        row.set_grants(grants);
        self.store.add_session(row);
    }

    /// Applies the session's egress as the runtime does, with `crates.io` as the deployment's package host.
    fn apply_egress(&self, enforcer: &Arc<GatedEnforcer>) -> JoinHandle<bool> {
        let (hub, enforcer, id) = (self.hub.clone(), enforcer.clone(), self.id);
        tokio::spawn(async move {
            hub.apply_egress(id, &*enforcer, |row| async move { Ok(egress_spec(&row)) })
                .await
                .unwrap()
        })
    }
}

/// What the runtime's `lifecycle::egress_spec` gives a session with no intercepted or linked hosts: the package host
/// only with a grant that has an egress part.
fn egress_spec(row: &SessionRow) -> sloppod_contracts::EgressSpec {
    use sloppod_base::capabilities::{Part, holds};
    let id = row.id.to_string();
    let direct_hosts = if holds(&row.context(), &Part::Egress) {
        vec!["crates.io".to_owned()]
    } else {
        Vec::new()
    };
    sloppod_contracts::EgressSpec {
        session_id: id.clone(),
        pod_labels: crate::pods::pod_labels(&id),
        intercepted_hosts: Vec::new(),
        direct_hosts,
        linked_hosts: Vec::new(),
        kube: false,
        kube_epoch: String::new(),
        web_read: false,
        workload_namespace: None,
    }
}

fn packages() -> sloppod_contracts::Grant {
    sloppod_contracts::Grant::new(sloppod_contracts::capability::PACKAGES, json!({}))
}

#[tokio::test]
async fn a_revocation_lands_after_an_apply_already_under_way() {
    let h = Harness::ready().await;
    let enforcer = Arc::new(GatedEnforcer::default());
    h.set_grants(&[packages()]).await;
    enforcer.hold_next.store(true, Ordering::SeqCst);
    let granted = h.apply_egress(&enforcer);
    enforcer.held.notified().await;

    h.set_grants(&[]).await;
    let revoked = h.apply_egress(&enforcer);
    // The revocation's apply gets every chance to land first, as it would if nothing ordered them.
    tokio::time::sleep(Duration::from_millis(50)).await;
    enforcer.go_on.notify_one();
    assert!(granted.await.unwrap());
    assert!(revoked.await.unwrap());

    assert_eq!(enforcer.last(), Some(Some(Vec::new())));
}

#[tokio::test]
async fn parking_releases_egress_after_an_apply_already_under_way() {
    let h = Harness::ready().await;
    let enforcer = Arc::new(GatedEnforcer::default());
    h.set_grants(&[packages()]).await;
    enforcer.hold_next.store(true, Ordering::SeqCst);
    let applied = h.apply_egress(&enforcer);
    enforcer.held.notified().await;

    let parked = tokio::spawn({
        let (hub, enforcer, id) = (h.hub.clone(), enforcer.clone(), h.id);
        async move {
            hub.clone()
                .park(
                    id,
                    || async move { hub.release_egress(id, &*enforcer).await },
                )
                .await
        }
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    enforcer.go_on.notify_one();
    assert!(applied.await.unwrap());
    parked.await.unwrap().unwrap();
    assert_eq!(enforcer.last(), Some(None));

    // A grant change's apply that comes after the park, a retry among them, gives the stopping pod nothing.
    assert!(!h.apply_egress(&enforcer).await.unwrap());
    assert_eq!(enforcer.last(), Some(None));
}

#[tokio::test]
async fn parking_a_quiet_session_leaves_a_busy_one_alone() {
    let mut h = Harness::ready().await;
    let busy = || async { panic!("a busy session was parked") };
    // Its supervisor hasn't said what's running yet.
    assert!(!h.hub.park_quiet(h.id, busy).await.unwrap());
    h.hub.set_commands(h.id, &h.agent, 1, Vec::new()).await;
    assert!(!h.hub.park_quiet(h.id, busy).await.unwrap());

    h.hub.set_commands(h.id, &h.agent, 0, Vec::new()).await;
    let turn = h.prompt("Busy");
    let request = h.next().await;
    assert!(!h.hub.park_quiet(h.id, busy).await.unwrap());
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    turn.await.unwrap().unwrap();

    assert!(h.hub.park_quiet(h.id, || async { Ok(()) }).await.unwrap());
    assert_eq!(h.phase().await, "parked");
    assert!(!h.hub.park_quiet(h.id, busy).await.unwrap());
}

#[tokio::test(start_paused = true)]
async fn a_change_to_what_the_session_waits_on_is_told_to_its_owners_uis() {
    use sloppod_protocol::api::{Proposal, ProposalStatus};
    let h = Harness::ready().await;
    let mut changed = h.hub.changed_sessions();
    let mut proposal = Proposal {
        id: Uuid::new_v4(),
        session_id: h.id,
        kind: "github.issue.create".into(),
        status: ProposalStatus::Pending,
        payload: json!({}),
        result: None,
        error: None,
        reason: None,
        created_at: START.into(),
        decided_at: None,
        decided_by: None,
        review_session_id: None,
        review_skipped: false,
        summary: None,
        version: None,
        progress: None,
        unreviewed: None,
    };
    // Made, then decided: each moves the proposals the session waits on.
    h.hub.broadcast_proposal(&proposal);
    assert_eq!(changed.try_recv().unwrap(), h.id);
    proposal.status = ProposalStatus::Rejected;
    h.hub.broadcast_proposal(&proposal);
    assert_eq!(changed.try_recv().unwrap(), h.id);

    // A question asked and answered.
    let questions = json!([{"question": "Which backoff?", "options": [{"label": "Exponential"}, {"label": "Fixed"}]}]);
    h.hub.ask(h.id, questions).await.unwrap();
    // Pushed once stored, within a second of the last store.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert_eq!(changed.try_recv().unwrap(), h.id);
    let replay = h.hub.replay(h.id).await.unwrap();
    let (pid, _, _) = replay.permissions.first().cloned().expect("the question");
    while changed.try_recv().is_ok() {}
    let answer = json!({"action": "accept", "content": {"question_0": "Exponential"}});
    h.hub
        .answer_permission(h.id, pid, Ok(answer), "a test")
        .await;
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert_eq!(changed.try_recv().unwrap(), h.id);
}

#[tokio::test]
async fn a_highlight_is_told_to_the_session_and_changes_what_it_waits_on() {
    let h = Harness::ready().await;
    let mut changed = h.hub.changed_sessions();
    let mut events = h.hub.subscribe(h.id);
    let highlight = sloppod_protocol::api::Highlight {
        id: Uuid::new_v4(),
        session_id: h.id,
        text: "It's done".into(),
        created_at: START.into(),
        seen_at: None,
        snoozed_until: None,
        retracted_at: None,
        retraction_reason: None,
    };
    h.hub.broadcast_highlight(&highlight);
    assert_eq!(changed.try_recv().unwrap(), h.id);
    match events.try_recv().unwrap() {
        UiEvent::Notification { message, .. } => {
            assert_eq!(message["method"], "_sloppod/highlight");
            assert_eq!(message["params"]["highlight"]["text"], "It's done");
        }
        _ => panic!("the highlight comes as a notification"),
    }
}

#[tokio::test]
async fn a_question_the_agent_withdraws_closes_without_an_answer() {
    let h = Harness::ready().await;
    let mut events = h.hub.subscribe(h.id);
    let questions = json!([{"question": "Which backoff?", "options": [{"label": "Exponential"}, {"label": "Fixed"}]}]);
    let key = h.hub.ask(h.id, questions).await.unwrap();
    let replay = h.hub.replay(h.id).await.unwrap();
    assert_eq!(replay.permissions.len(), 1);
    while events.try_recv().is_ok() {}

    // Another question's id isn't this one's to withdraw; its own is.
    assert!(
        h.hub
            .withdraw_question(h.id, Uuid::new_v4(), "no such")
            .await
            .is_err()
    );
    h.hub
        .withdraw_question(h.id, key, "The user answered in the chat")
        .await
        .unwrap();
    assert!(h.hub.replay(h.id).await.unwrap().permissions.is_empty());
    let mut resolved = false;
    let mut said = None;
    while let Ok(event) = events.try_recv() {
        match event {
            UiEvent::PermissionResolved { .. } => resolved = true,
            UiEvent::Notification { message, .. }
                if message["params"]["update"]["sessionUpdate"] == "notice" =>
            {
                said = Some(message["params"]["update"].clone());
            }
            _ => {}
        }
    }
    assert!(resolved, "the UIs are told it closed");
    let said = said.expect("the chat says it was withdrawn");
    assert_eq!(said["title"], "Withdrawn: The user answered in the chat");
    assert!(
        said["description"]
            .as_str()
            .unwrap()
            .contains("Which backoff?")
    );
    // Gone for good: it can't be withdrawn again, and the agent was told nothing.
    assert!(h.hub.withdraw_question(h.id, key, "again").await.is_err());
}

#[tokio::test]
async fn a_withdrawal_the_database_cannot_keep_leaves_the_question_open_to_try_again() {
    use std::sync::atomic::Ordering::Relaxed;
    let h = Harness::ready().await;
    let questions = json!([{"question": "Which backoff?", "options": [{"label": "Exponential"}, {"label": "Fixed"}]}]);
    let key = h.hub.ask(h.id, questions).await.unwrap();

    h.store.fail_forgetting_questions.store(true, Relaxed);
    assert!(
        h.hub
            .withdraw_question(h.id, key, "answered")
            .await
            .is_err()
    );
    // Still open for the user and still kept, so a restart would show it too.
    assert_eq!(h.hub.replay(h.id).await.unwrap().permissions.len(), 1);
    assert_eq!(h.store.questions.lock().unwrap().len(), 1);

    // The database is back: the same withdrawal goes through, and nothing is left to restore.
    h.store.fail_forgetting_questions.store(false, Relaxed);
    h.hub
        .withdraw_question(h.id, key, "answered")
        .await
        .unwrap();
    assert!(h.hub.replay(h.id).await.unwrap().permissions.is_empty());
    assert!(h.store.questions.lock().unwrap().is_empty());
}

#[tokio::test]
async fn commands_ended_by_a_park_are_recorded_not_queued_so_the_next_start_leaves_it_parked() {
    let h = Harness::ready().await;
    h.store.set_phase(h.id, Phase::Parked, None).await.unwrap();
    h.hub
        .commands_ended(h.id, "sloppod: these were ended:\n- `sleep 999`".into())
        .await;
    assert!(
        kept_texts(&h).await.is_empty(),
        "nothing queued for the agent"
    );
    let last = h.store.updates(h.id).pop().unwrap();
    assert_eq!(last["sessionUpdate"], "notice");
    assert!(last["description"].as_str().unwrap().contains("sleep 999"));

    // At the next start, nothing wakes it.
    let woken = Arc::new(std::sync::Mutex::new(0));
    let hub = Arc::new(Hub::new(h.store.clone()));
    {
        let woken = woken.clone();
        hub.set_waker(Arc::new(move |_, _| {
            let woken = woken.clone();
            Box::pin(async move {
                *woken.lock().unwrap() += 1;
                Ok(())
            })
        }));
    }
    hub.restore_queues().await.unwrap();
    assert_eq!(*woken.lock().unwrap(), 0);
}

#[tokio::test]
async fn commands_ended_by_a_new_pod_are_told_to_the_agent() {
    let h = Harness::starting().await;
    h.hub
        .commands_ended(h.id, "sloppod: these were ended:\n- `sleep 999`".into())
        .await;
    assert_eq!(kept_texts(&h).await.len(), 1);
}

#[tokio::test]
async fn a_session_whose_pod_cant_be_placed_says_why() {
    let h = Harness::starting().await;
    let row = h.store.get_session(h.id).await.unwrap().unwrap();
    assert_eq!(h.hub.session_api(&row).await.unschedulable, None);
    h.hub
        .set_unschedulable(std::collections::HashMap::from([(
            h.id,
            "waiting for room (insufficient memory)".to_owned(),
        )]))
        .await;
    assert_eq!(
        h.hub.session_api(&row).await.unschedulable.as_deref(),
        Some("waiting for room (insufficient memory)")
    );
    h.hub.set_unschedulable(Default::default()).await;
    assert_eq!(h.hub.session_api(&row).await.unschedulable, None);
}

#[tokio::test]
async fn an_update_goes_out_with_its_place_in_the_log() {
    let h = Harness::ready().await;
    let mut events = h.hub.subscribe(h.id);
    h.hub
        .record(h.id, json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Hello"}}))
        .await;
    let seq = loop {
        match events.try_recv().unwrap() {
            UiEvent::Notification {
                message,
                seq: Some(seq),
                ..
            } if message["method"] == "session/update" => {
                // What a UI reports as read is the seq the message carries.
                assert_eq!(message["params"]["_meta"]["sloppod"]["seq"], seq);
                // And when it was recorded, as an RFC 3339 time.
                assert_eq!(
                    message["params"]["_meta"]["sloppod"]["at"],
                    "1970-01-01T00:00:01Z"
                );
                break seq;
            }
            _ => continue,
        }
    };
    assert!(seq > 0);
}

#[tokio::test]
async fn updates_recorded_at_once_go_out_in_the_order_of_the_log() {
    let h = Harness::ready().await;
    let mut events = h.hub.subscribe(h.id);
    let chunk = |text: &str| json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}});
    // The first is stored, then slow to come back; the second is stored after it, while it waits.
    h.store.gate_appends.store(true, Ordering::SeqCst);
    let first = {
        let (hub, id, update) = (h.hub.clone(), h.id, chunk("first"));
        tokio::spawn(async move { hub.record(id, update).await })
    };
    h.store.append_started.notified().await;
    h.store.gate_appends.store(false, Ordering::SeqCst);
    let second = {
        let (hub, id, update) = (h.hub.clone(), h.id, chunk("second"));
        tokio::spawn(async move { hub.record(id, update).await })
    };
    tokio::time::sleep(Duration::from_millis(50)).await;
    h.store.appends_released.notify_one();
    first.await.unwrap();
    second.await.unwrap();
    let mut sent = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let UiEvent::Notification {
            message,
            seq: Some(seq),
        } = event
            && message["method"] == "session/update"
        {
            sent.push((seq, message["params"]["update"]["content"]["text"].clone()));
        }
    }
    assert_eq!(sent.len(), 2, "{sent:?}");
    assert!(sent[0].0 < sent[1].0, "{sent:?}");
    assert_eq!(sent[0].1, "first");
}

#[tokio::test]
async fn a_release_while_parked_and_a_wake_dont_interleave() {
    let h = Harness::starting().await;
    h.store.set_phase(h.id, Phase::Parked, None).await.unwrap();
    let order = Arc::new(std::sync::Mutex::new(Vec::<&str>::new()));
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let release = {
        let (hub, id, order) = (h.hub.clone(), h.id, order.clone());
        tokio::spawn(async move {
            hub.while_parked(id, || async move {
                let _ = started_tx.send(());
                order.lock().unwrap().push("release started");
                tokio::time::sleep(Duration::from_millis(100)).await;
                order.lock().unwrap().push("release done");
                Ok(())
            })
            .await
            .unwrap()
        })
    };
    started_rx.await.unwrap();
    // The wake waits for the release, so what it puts back stays.
    let woken = {
        let order = order.clone();
        h.hub.wake(h.id, || async move {
            order.lock().unwrap().push("placed");
            Ok(())
        })
    };
    woken.await.unwrap();
    assert_eq!(release.await.unwrap(), Some(()));
    assert_eq!(
        *order.lock().unwrap(),
        ["release started", "release done", "placed"]
    );

    // Once it's woken, a release finds it not parked and does nothing.
    let ran = h.hub.while_parked(h.id, || async { Ok(()) }).await.unwrap();
    assert_eq!(ran, None);
}

#[tokio::test]
async fn a_session_moves_to_another_provider_only_when_quiet_and_never_half_way() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let counted = || Arc::new(AtomicUsize::new(0));
    let (changed, replaced, reverted) = (counted(), counted(), counted());
    let switch = |h: &Harness, fail: bool| {
        let (changed, replaced, reverted) = (changed.clone(), replaced.clone(), reverted.clone());
        let hub = h.hub.clone();
        let id = h.id;
        async move {
            hub.switch_provider(
                id,
                || async move {
                    changed.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                },
                || async move {
                    replaced.fetch_add(1, Ordering::SeqCst);
                    if fail {
                        anyhow::bail!("the pod wasn't replaced")
                    } else {
                        Ok(())
                    }
                },
                || async move {
                    reverted.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                },
            )
            .await
        }
    };

    // Busy: in a turn, or with commands running: nothing is changed.
    let mut h = Harness::ready().await;
    let _turn = h.prompt("Busy");
    h.next().await;
    assert!(!switch(&h, false).await.unwrap());
    let h = Harness::ready().await;
    h.hub.set_commands(h.id, &h.agent, 1, Vec::new()).await;
    assert!(!switch(&h, false).await.unwrap());
    assert_eq!(changed.load(Ordering::SeqCst), 0);

    // Quiet: recorded, and the agent starts again.
    let h = Harness::ready().await;
    assert!(switch(&h, false).await.unwrap());
    assert_eq!(
        (
            changed.load(Ordering::SeqCst),
            replaced.load(Ordering::SeqCst)
        ),
        (1, 1)
    );

    // The pod not replaced: the record is put back, and the old agent carries on.
    let mut h = Harness::ready().await;
    assert!(switch(&h, true).await.is_err());
    assert_eq!(reverted.load(Ordering::SeqCst), 1);
    assert_eq!(h.phase().await, "idle");
    let _turn = h.prompt("Still here");
    assert_eq!(prompt_text(&h.next().await), ["Still here"]);
}

#[tokio::test]
async fn a_move_whose_change_fails_is_put_back_idle_or_parked() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let fail_change = |h: &Harness, reverted: Arc<AtomicUsize>| {
        let hub = h.hub.clone();
        let id = h.id;
        async move {
            hub.switch_provider(
                id,
                || async { anyhow::bail!("the key couldn't be made") },
                || async { panic!("a pod was replaced after its change failed") },
                || async move {
                    reverted.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                },
            )
            .await
        }
    };
    // Idle: put back, and the old agent carries on.
    let mut h = Harness::ready().await;
    let reverted = Arc::new(AtomicUsize::new(0));
    assert!(fail_change(&h, reverted.clone()).await.is_err());
    assert_eq!(reverted.load(Ordering::SeqCst), 1);
    let _turn = h.prompt("Still here");
    assert_eq!(prompt_text(&h.next().await), ["Still here"]);

    // Parked: put back too, and it stays parked.
    let h = Harness::ready().await;
    h.hub.park(h.id, || async { Ok(()) }).await.unwrap();
    let reverted = Arc::new(AtomicUsize::new(0));
    assert!(fail_change(&h, reverted.clone()).await.is_err());
    assert_eq!(reverted.load(Ordering::SeqCst), 1);
    assert_eq!(h.phase().await, "parked");
}

/// What a hub's waker was asked to wake, and for what.
fn wakes(hub: &Hub) -> mpsc::UnboundedReceiver<(Uuid, WakeFor)> {
    let (tx, rx) = mpsc::unbounded_channel();
    hub.set_waker(Arc::new(move |id, why| {
        let _ = tx.send((id, why));
        Box::pin(async { Ok(()) })
    }));
    rx
}

#[tokio::test]
async fn news_to_act_on_wakes_a_parked_session_and_news_for_information_does_not() {
    let mut h = Harness::starting().await;
    h.store.set_phase(h.id, Phase::Parked, None).await.unwrap();
    let mut woken = wakes(&h.hub);

    // Information only waits, riding along, for whatever next reaches the agent (#539); it wakes nothing.
    h.hub
        .notify_info(h.id, "sloppod: o/r#7 was merged.".into())
        .await;
    assert!(
        tokio::time::timeout(Duration::from_millis(50), woken.recv())
            .await
            .is_err()
    );

    // News to act on is queued behind it and wakes the session, as news.
    h.hub
        .notify(h.id, "sloppod: o/r#8's checks failed.".into())
        .await;
    assert_eq!(woken.recv().await, Some((h.id, WakeFor::News)));
    assert_eq!(
        kept_texts(&h).await,
        [
            "sloppod: o/r#7 was merged.",
            "sloppod: o/r#8's checks failed."
        ]
    );

    // Once its agent is up, both go as one turn, the note leading.
    h.store.set_phase(h.id, Phase::Idle, None).await.unwrap();
    h.agent_ready().await;
    let request = h.next().await;
    let text = prompt_text(&request);
    assert_eq!(
        text[text.len() - 2..],
        [
            "sloppod: o/r#7 was merged.",
            "sloppod: o/r#8's checks failed."
        ]
    );
}

#[tokio::test]
async fn news_for_information_waits_rather_than_taking_back_an_idle_sessions_finish() {
    let mut h = Harness::ready().await;
    let mut row = h.store.get_session(h.id).await.unwrap().unwrap();
    row.finished_at = Some(START.parse().unwrap());
    row.finish_summary = Some("Answered the question".into());
    h.store.add_session(row);

    // A turn for it would take the finish back, and the session wouldn't settle.
    h.hub
        .notify_info(
            h.id,
            "sloppod: your proposal (skill slop) was approved and done.".into(),
        )
        .await;
    tokio::task::yield_now().await;
    assert!(h.to_agent.try_recv().is_err());
    assert_eq!(
        kept_texts(&h).await,
        ["sloppod: your proposal (skill slop) was approved and done."]
    );
    let row = h.store.get_session(h.id).await.unwrap().unwrap();
    assert!(row.finished_at.is_some());

    // News to act on still gets a turn, which the notes lead, and takes the finish back, telling the agent so.
    h.hub
        .notify(h.id, "sloppod: o/r#8's checks failed.".into())
        .await;
    let request = h.next().await;
    let text = prompt_text(&request);
    assert_eq!(
        text[text.len() - 3..],
        [
            "sloppod: your proposal (skill slop) was approved and done.",
            crate::session::FINISH_TAKEN_BACK,
            "sloppod: o/r#8's checks failed."
        ]
    );
    let row = h.store.get_session(h.id).await.unwrap().unwrap();
    assert!(row.finished_at.is_none());
}

#[tokio::test]
async fn a_message_that_takes_back_the_finish_tells_the_agent_once() {
    let mut h = Harness::ready().await;
    let mut row = h.store.get_session(h.id).await.unwrap().unwrap();
    row.finished_at = Some(START.parse().unwrap());
    row.finish_summary = Some("Answered the question".into());
    h.store.add_session(row);

    let turn = h.prompt("One more thing");
    let request = h.next().await;
    assert_eq!(
        prompt_text(&request),
        [crate::session::FINISH_TAKEN_BACK, "One more thing"]
    );
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    turn.await.unwrap().unwrap();

    // With nothing to take back, the next message goes as it is.
    let turn = h.prompt("And another");
    let request = h.next().await;
    assert_eq!(prompt_text(&request), ["And another"]);
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    turn.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_finish_taken_back_by_waking_is_told_with_the_next_message() {
    let mut h = Harness::ready().await;
    h.hub.note_finish_taken_back(h.id).await;

    // Nothing goes to the agent for it alone: it waits for what reaches the agent next.
    assert!(h.to_agent.try_recv().is_err());
    assert_eq!(kept_texts(&h).await, [crate::session::FINISH_TAKEN_BACK]);

    let turn = h.prompt("Carry on");
    let request = h.next().await;
    assert_eq!(
        prompt_text(&request),
        [crate::session::FINISH_TAKEN_BACK, "Carry on"]
    );
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    turn.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_line_added_to_notes_put_back_from_an_unsent_prompt_keeps_them_all() {
    let mut h = Harness::ready().await;
    let mut row = h.store.get_session(h.id).await.unwrap().unwrap();
    row.finished_at = Some(START.parse().unwrap());
    row.finish_summary = Some("Answered the question".into());
    h.store.add_session(row);
    h.hub
        .notify_info(h.id, "sloppod: o/r#7 was merged.".into())
        .await;

    // The prompt takes the note and the finish, and its link goes before it's sent: both go back as one note.
    h.hub.send_gate.on.store(true, Ordering::SeqCst);
    let turn = h.prompt("Carry on");
    h.hub.send_gate.reached.notified().await;
    h.hub.send_gate.on.store(false, Ordering::SeqCst);
    h.drop_link().await;
    h.hub.send_gate.released.notify_one();
    turn.await.unwrap().unwrap_err();

    let id = Uuid::new_v4();
    h.hub
        .note_highlight_seen(h.id, &seen_highlight(id, h.id, "It's done"))
        .await;
    h.relink(Vec::new()).await;
    let request = h.next().await;
    assert_eq!(
        prompt_text(&request),
        [
            "sloppod: o/r#7 was merged.".to_owned(),
            format!(
                "{}\nsloppod: the user has seen your highlight {id}: It's done",
                crate::session::FINISH_TAKEN_BACK
            ),
            "Carry on".to_owned(),
        ]
    );
}

#[tokio::test]
async fn a_restart_wakes_a_parked_session_for_news_to_act_on_as_news() {
    let h = Harness::starting().await;
    h.store.set_phase(h.id, Phase::Parked, None).await.unwrap();
    h.hub.notify_info(h.id, "sloppod: merged.".into()).await;
    let hub = Arc::new(Hub::new(h.store.clone()));
    let mut woken = wakes(&hub);
    hub.restore_queues().await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(50), woken.recv())
            .await
            .is_err(),
        "only information: nothing to wake it for"
    );

    h.hub.notify(h.id, "sloppod: it conflicts.".into()).await;
    let hub = Arc::new(Hub::new(h.store.clone()));
    let mut woken = wakes(&hub);
    hub.restore_queues().await.unwrap();
    assert_eq!(woken.recv().await, Some((h.id, WakeFor::News)));
}

#[tokio::test]
async fn news_about_its_own_work_wakes_a_parked_session_as_such_also_after_a_restart() {
    use sloppod_db::notices::Receipt;
    let h = Harness::starting().await;
    h.store.set_phase(h.id, Phase::Parked, None).await.unwrap();
    let mut woken = wakes(&h.hub);

    // Other news wakes it as news, which a session held after its autopilot run isn't woken for (ADR 32).
    h.hub
        .notify(h.id, "sloppod: a message from another session.".into())
        .await;
    assert_eq!(woken.recv().await, Some((h.id, WakeFor::News)));
    // A conflict on a pull request it opened is news about its own work, which wakes it even then.
    h.hub
        .notify_own_work_once(
            h.id,
            "sloppod: o/r#7 conflicts with its base.".into(),
            &Receipt::wait(Uuid::new_v4(), 1),
        )
        .await;
    assert_eq!(woken.recv().await, Some((h.id, WakeFor::OwnWork)));

    // Kept with the queue, so a restart wakes it for its own work too.
    let hub = Arc::new(Hub::new(h.store.clone()));
    let mut woken = wakes(&hub);
    hub.restore_queues().await.unwrap();
    assert_eq!(woken.recv().await, Some((h.id, WakeFor::OwnWork)));
}

/// A waker that fails its first `fails` calls, and the times it was called at, with what for.
fn failing_wakes(
    hub: &Hub,
    fails: usize,
) -> mpsc::UnboundedReceiver<(tokio::time::Instant, WakeFor)> {
    let (tx, rx) = mpsc::unbounded_channel();
    let fails = Arc::new(std::sync::atomic::AtomicUsize::new(fails));
    hub.set_waker(Arc::new(move |_, why| {
        let _ = tx.send((tokio::time::Instant::now(), why));
        let failed = fails
            .try_update(
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
                |n| n.checked_sub(1),
            )
            .is_ok();
        Box::pin(async move {
            if failed {
                anyhow::bail!("no room for its pod");
            }
            Ok(())
        })
    }));
    rx
}

#[tokio::test(start_paused = true)]
async fn a_wake_for_news_that_fails_is_tried_again_with_backoff_until_it_wakes() {
    let h = Harness::starting().await;
    h.hub.park(h.id, || async { Ok(()) }).await.unwrap();
    let mut tried = failing_wakes(&h.hub, 3);
    let start = tokio::time::Instant::now();
    h.hub
        .notify_own_work(h.id, "sloppod: o/r#7 conflicts with its base.".into())
        .await;
    assert_eq!(tried.recv().await, Some((start, WakeFor::OwnWork)));
    // More news meanwhile tries once itself, and leaves the retrying to the wake already at it.
    h.hub.notify(h.id, "sloppod: it conflicts.".into()).await;
    assert_eq!(tried.recv().await, Some((start, WakeFor::News)));
    // Woken for the news that waits, its own work among it.
    let again = start + Duration::from_secs(15);
    assert_eq!(tried.recv().await, Some((again, WakeFor::OwnWork)));
    let woke = again + Duration::from_secs(30);
    assert_eq!(tried.recv().await, Some((woke, WakeFor::OwnWork)));
    assert!(
        tokio::time::timeout(Duration::from_secs(3600), tried.recv())
            .await
            .is_err(),
        "woken: not tried again"
    );
}

/// A waker that sends each call, with what it's for, and waits for the test to say how it went.
type Answered = (WakeFor, tokio::sync::oneshot::Sender<anyhow::Result<()>>);

fn answered_wakes(hub: &Hub) -> mpsc::UnboundedReceiver<Answered> {
    let (tx, rx) = mpsc::unbounded_channel();
    hub.set_waker(Arc::new(move |_, why| {
        let (answer, answered) = tokio::sync::oneshot::channel();
        let _ = tx.send((why, answer));
        Box::pin(async move { answered.await.unwrap_or(Ok(())) })
    }));
    rx
}

/// Answers each wake tried with `error(n)` (`n` counting from 0) until one is tried at or past `until`, which is left
/// unanswered and returned with when it came.
async fn fail_wakes_until(
    tried: &mut mpsc::UnboundedReceiver<Answered>,
    until: tokio::time::Instant,
    error: impl Fn(usize) -> String,
) -> (tokio::time::Instant, Answered) {
    for n in 0.. {
        let wake = tried.recv().await.unwrap();
        let at = tokio::time::Instant::now();
        if at >= until {
            return (at, wake);
        }
        wake.1.send(Err(anyhow::anyhow!(error(n)))).unwrap();
    }
    unreachable!()
}

/// A wake for news that keeps failing the same way, such as a placement the cluster refuses, stops being tried once it
/// has for an hour, rather than every 10 minutes for good.
#[tokio::test(start_paused = true)]
async fn a_wake_for_news_that_fails_the_same_way_for_an_hour_stops_being_tried() {
    let h = Harness::starting().await;
    h.hub.park(h.id, || async { Ok(()) }).await.unwrap();
    let mut tried = answered_wakes(&h.hub);
    let start = tokio::time::Instant::now();
    h.hub.notify(h.id, "sloppod: it conflicts.".into()).await;
    let immutable = |_| "volumeClaimTemplates is immutable".to_owned();
    let (_, (_, last)) = fail_wakes_until(&mut tried, start + NEWS_RETRY_SAME_FOR, immutable).await;
    last.send(Err(anyhow::anyhow!(immutable(0)))).unwrap();
    assert!(
        tokio::time::timeout(Duration::from_secs(24 * 3600), tried.recv())
            .await
            .is_err(),
        "given up: not tried again"
    );

    // News that comes later tries again.
    h.hub
        .notify(h.id, "sloppod: it conflicts again.".into())
        .await;
    let (_, answer) = tried.recv().await.unwrap();
    answer.send(Ok(())).unwrap();
}

/// The controls: a wake that fails the same way many times within the hour, as through an outage of the cluster's API,
/// is still tried, and wakes once that's over; so is one whose failure keeps changing, past the hour.
#[tokio::test(start_paused = true)]
async fn a_wake_for_news_that_fails_alike_for_less_than_an_hour_or_otherwise_is_still_tried() {
    let h = Harness::starting().await;
    h.hub.park(h.id, || async { Ok(()) }).await.unwrap();
    let mut tried = answered_wakes(&h.hub);
    let start = tokio::time::Instant::now();
    h.hub.notify(h.id, "sloppod: it conflicts.".into()).await;
    let outage = |_| "503 Service Unavailable".to_owned();
    // Eight tries, the first seven failed, by 45 minutes in.
    let (_, (_, answer)) =
        fail_wakes_until(&mut tried, start + Duration::from_secs(45 * 60), outage).await;
    answer.send(Ok(())).unwrap();
    assert!(
        tokio::time::timeout(Duration::from_secs(3600), tried.recv())
            .await
            .is_err(),
        "woken: not tried again"
    );

    let start = tokio::time::Instant::now();
    h.hub
        .notify(h.id, "sloppod: it conflicts again.".into())
        .await;
    let (_, (_, answer)) = fail_wakes_until(&mut tried, start + 2 * NEWS_RETRY_SAME_FOR, |n| {
        format!("no room for its pod ({})", n % 2)
    })
    .await;
    answer.send(Ok(())).unwrap();
}

/// News to act on whose own wake fails while the last try before giving up runs is tried for, not left with what
/// that try gave up on.
#[tokio::test(start_paused = true)]
async fn a_wake_that_fails_during_the_last_try_is_tried_before_giving_up() {
    let h = Harness::starting().await;
    h.hub.park(h.id, || async { Ok(()) }).await.unwrap();
    let mut tried = answered_wakes(&h.hub);
    let start = tokio::time::Instant::now();
    h.hub.notify(h.id, "sloppod: it conflicts.".into()).await;
    let immutable = |_| "volumeClaimTemplates is immutable".to_owned();
    let (_, (_, last)) = fail_wakes_until(&mut tried, start + NEWS_RETRY_SAME_FOR, immutable).await;
    h.hub
        .notify_own_work(h.id, "sloppod: o/r#7 conflicts with its base.".into())
        .await;
    let (why, answer) = tried.recv().await.unwrap();
    assert_eq!(why, WakeFor::OwnWork);
    answer
        .send(Err(anyhow::anyhow!("no room for its pod")))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(1)).await;
    last.send(Err(anyhow::anyhow!(immutable(0)))).unwrap();
    let (why, answer) = tried.recv().await.unwrap();
    assert_eq!(
        why,
        WakeFor::OwnWork,
        "tried again at once, for its own work"
    );
    answer.send(Ok(())).unwrap();
    assert!(
        tokio::time::timeout(Duration::from_secs(3600), tried.recv())
            .await
            .is_err(),
        "woken: not tried again"
    );
}

#[tokio::test(start_paused = true)]
async fn a_wake_that_fails_while_one_is_tried_again_is_looked_at_before_that_stops() {
    let h = Harness::starting().await;
    h.hub.park(h.id, || async { Ok(()) }).await.unwrap();
    let mut tried = answered_wakes(&h.hub);
    h.hub.notify(h.id, "sloppod: it conflicts.".into()).await;
    let (why, answer) = tried.recv().await.unwrap();
    assert_eq!(why, WakeFor::News);
    answer
        .send(Err(anyhow::anyhow!("no room for its pod")))
        .unwrap();
    let (why, retried) = tried.recv().await.unwrap();
    assert_eq!(why, WakeFor::News);
    // While that's tried, news about its own work comes, and its wake fails.
    h.hub
        .notify_own_work(h.id, "sloppod: o/r#7 conflicts with its base.".into())
        .await;
    let (why, answer) = tried.recv().await.unwrap();
    assert_eq!(why, WakeFor::OwnWork);
    answer
        .send(Err(anyhow::anyhow!("no room for its pod")))
        .unwrap();
    // The retry comes to nothing, as for a session held after its autopilot run, which other news doesn't wake.
    retried.send(Ok(())).unwrap();
    let (why, answer) = tried.recv().await.unwrap();
    assert_eq!(
        why,
        WakeFor::OwnWork,
        "tried again at once, for its own work"
    );
    answer.send(Ok(())).unwrap();
    assert!(
        tokio::time::timeout(Duration::from_secs(3600), tried.recv())
            .await
            .is_err(),
        "woken: not tried again"
    );
}

#[tokio::test(start_paused = true)]
async fn a_failed_wake_for_news_is_not_tried_again_once_the_agent_is_back() {
    let h = Harness::starting().await;
    h.hub.park(h.id, || async { Ok(()) }).await.unwrap();
    let mut tried = failing_wakes(&h.hub, usize::MAX);
    h.hub.notify(h.id, "sloppod: it conflicts.".into()).await;
    assert_eq!(tried.recv().await.map(|(_, why)| why), Some(WakeFor::News));
    // Something else woke it: its agent takes the news.
    h.hub.attach_agent(h.id, h.agent.clone()).await;
    assert!(
        tokio::time::timeout(Duration::from_secs(3600), tried.recv())
            .await
            .is_err(),
        "its agent is back: not tried again"
    );
}

#[tokio::test]
async fn news_to_act_on_that_came_as_it_parked_wakes_it_once_parked() {
    // Information only, waiting for the session's next turn, doesn't.
    let h = Harness::starting().await;
    let mut woken = wakes(&h.hub);
    h.hub.notify_info(h.id, "sloppod: merged.".into()).await;
    h.hub.park(h.id, || async { Ok(()) }).await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(50), woken.recv())
            .await
            .is_err(),
        "only information: nothing to wake it for"
    );

    // Told once parking has taken its agent, and before the parked phase is saved, the news finds the session neither
    // up nor parked: the wake it asks for comes to nothing, as `lifecycle::wake_queued` reads the phase first.
    let h = Harness::ready().await;
    let mut woken = wakes(&h.hub);
    *h.store.gate_phase.lock().unwrap() = Some(Phase::Parked);
    let parking = tokio::spawn({
        let hub = h.hub.clone();
        let id = h.id;
        async move { hub.park(id, || async { Ok(()) }).await }
    });
    h.store.phase_started.notified().await;
    h.hub.notify(h.id, "sloppod: it conflicts.".into()).await;
    assert_eq!(woken.recv().await, Some((h.id, WakeFor::News)));
    *h.store.gate_phase.lock().unwrap() = None;
    h.store.phases_released.notify_one();
    parking.await.unwrap().unwrap();
    // Parked, it's woken for it again.
    assert_eq!(woken.recv().await, Some((h.id, WakeFor::News)));
}

fn agent_update(update: Value) -> Value {
    json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "agent-session", "update": update}})
}

/// What the hub knows the agent is doing, before it's stored for reads.
async fn doing(h: &Harness) -> Option<(sloppod_protocol::api::DoingKind, String)> {
    h.hub.live_fields(h.id).doing.map(|d| (d.kind, d.text))
}

/// The session as any replica's reads serve it: from its row (ADR 38).
async fn shown(h: &Harness) -> sloppod_protocol::api::Session {
    let row = h.store.get_session(h.id).await.unwrap().unwrap();
    h.hub.session_api(&row).await
}

#[tokio::test(start_paused = true)]
async fn what_the_agent_is_doing_is_told_to_the_owners_uis_a_second_at_most() {
    use sloppod_protocol::api::DoingKind::{Message, Tool};
    let mut h = Harness::ready().await;
    let mut changed = h.hub.changed_sessions();
    let turn = h.prompt("Build it");
    let request = h.next().await;
    while changed.try_recv().is_ok() {}

    let say = |text: &str| {
        agent_update(
            json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}}),
        )
    };
    from_agent(&h.hub, h.id, &h.agent, say("Looking ")).await;
    from_agent(&h.hub, h.id, &h.agent, say("around.")).await;
    assert_eq!(doing(&h).await, Some((Message, "Looking around.".into())));
    from_agent(
        &h.hub,
        h.id,
        &h.agent,
        agent_update(json!({"sessionUpdate": "tool_call", "toolCallId": "t1", "title": "Terminal", "status": "pending"})),
    )
    .await;
    // The agent fills its call in; another call's update doesn't take its place.
    from_agent(
        &h.hub,
        h.id,
        &h.agent,
        agent_update(
            json!({"sessionUpdate": "tool_call_update", "toolCallId": "t1", "title": "cargo test"}),
        ),
    )
    .await;
    from_agent(
        &h.hub,
        h.id,
        &h.agent,
        agent_update(
            json!({"sessionUpdate": "tool_call_update", "toolCallId": "t0", "title": "older"}),
        ),
    )
    .await;
    assert_eq!(doing(&h).await, Some((Tool, "cargo test".into())));
    assert_eq!(shown(&h).await.doing, None, "not stored until it's pushed");

    // All of it is one push, a second on, stored with the session as it goes out, so reads that have no hub serve it.
    assert!(changed.try_recv().is_err());
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    assert_eq!(changed.try_recv().unwrap(), h.id);
    assert!(changed.try_recv().is_err());
    let doing_shown = shown(&h).await.doing.unwrap();
    assert_eq!(
        (doing_shown.kind, doing_shown.text.as_str()),
        (Tool, "cargo test")
    );

    // A message after the call starts afresh, and keeps only its start.
    from_agent(&h.hub, h.id, &h.agent, say(&"word ".repeat(100))).await;
    let (kind, text) = doing(&h).await.unwrap();
    assert_eq!(kind, Message);
    assert_eq!(
        text.chars().count(),
        199,
        "200 characters, the trailing space trimmed"
    );
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    turn.await.unwrap().unwrap();

    // The user's next message ends it: the agent's reply to it is a message of its own.
    let turn = h.prompt("Thanks");
    let request = h.next().await;
    from_agent(&h.hub, h.id, &h.agent, say("You're welcome.")).await;
    assert_eq!(doing(&h).await, Some((Message, "You're welcome.".into())));
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    turn.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_new_message_after_a_thought_or_with_another_id_replaces_the_preview() {
    use sloppod_protocol::api::DoingKind::Message;
    let mut h = Harness::ready().await;
    let turn = h.prompt("Think it over");
    let request = h.next().await;
    let chunk = |kind: &str, text: &str, id: Option<&str>| {
        let mut update = json!({"sessionUpdate": kind, "content": {"type": "text", "text": text}});
        if let Some(id) = id {
            update["messageId"] = json!(id);
        }
        agent_update(update)
    };

    // A message long enough to fill the preview, a thought, then the final reply.
    let long = "x".repeat(250);
    from_agent(
        &h.hub,
        h.id,
        &h.agent,
        chunk("agent_message_chunk", &long, None),
    )
    .await;
    from_agent(
        &h.hub,
        h.id,
        &h.agent,
        chunk("agent_thought_chunk", "Hmm.", None),
    )
    .await;
    from_agent(
        &h.hub,
        h.id,
        &h.agent,
        chunk("agent_message_chunk", "All done.", None),
    )
    .await;
    assert_eq!(doing(&h).await, Some((Message, "All done.".into())));

    // Chunks of one message join; one with another id starts afresh.
    from_agent(
        &h.hub,
        h.id,
        &h.agent,
        chunk("agent_message_chunk", "First ", Some("m1")),
    )
    .await;
    from_agent(
        &h.hub,
        h.id,
        &h.agent,
        chunk("agent_message_chunk", "part.", Some("m1")),
    )
    .await;
    assert_eq!(doing(&h).await, Some((Message, "First part.".into())));
    from_agent(
        &h.hub,
        h.id,
        &h.agent,
        chunk("agent_message_chunk", "Second.", Some("m2")),
    )
    .await;
    assert_eq!(doing(&h).await, Some((Message, "Second.".into())));

    // A full message with an id, then a reply without one: the reply is a message of its own.
    from_agent(
        &h.hub,
        h.id,
        &h.agent,
        chunk("agent_message_chunk", &long, Some("m3")),
    )
    .await;
    from_agent(
        &h.hub,
        h.id,
        &h.agent,
        chunk("agent_message_chunk", "Last word.", None),
    )
    .await;
    assert_eq!(doing(&h).await, Some((Message, "Last word.".into())));
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    turn.await.unwrap().unwrap();
}

#[tokio::test]
async fn an_agent_idle_with_commands_running_is_asked_about_them_once() {
    let mut h = Harness::ready().await;
    let notice = |lines: &[String]| format!("sloppod: still running: {}", lines.join(", "));
    // Nothing to ask about until its supervisor says something runs.
    assert!(!h.hub.ask_about_commands(h.id, notice).await);
    h.hub
        .set_commands(h.id, &h.agent, 1, vec!["npm run dev".into()])
        .await;

    // Not while a turn runs.
    let turn = h.prompt("Busy");
    let request = h.next().await;
    assert!(!h.hub.ask_about_commands(h.id, notice).await);
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    turn.await.unwrap().unwrap();

    // Idle, it's asked, as a turn of its own.
    assert!(h.hub.ask_about_commands(h.id, notice).await);
    let request = h.next().await;
    assert_eq!(
        prompt_text(&request),
        ["sloppod: still running: npm run dev"]
    );
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    // The same command still running after that turn: not asked again.
    assert!(!h.hub.ask_about_commands(h.id, notice).await);
    // One it wasn't asked about is.
    h.hub
        .set_commands(
            h.id,
            &h.agent,
            2,
            vec!["npm run dev".into(), "cargo test".into()],
        )
        .await;
    assert!(h.hub.ask_about_commands(h.id, notice).await);
    let request = h.next().await;
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Once none run, the next stretch is asked about, even for the same command.
    h.hub.set_commands(h.id, &h.agent, 0, Vec::new()).await;
    assert!(!h.hub.ask_about_commands(h.id, notice).await);
    h.hub
        .set_commands(h.id, &h.agent, 1, vec!["npm run dev".into()])
        .await;
    assert!(h.hub.ask_about_commands(h.id, notice).await);
}

#[tokio::test]
async fn commands_ending_while_the_agent_is_asked_about_them_start_a_new_stretch() {
    let mut h = Harness::ready().await;
    let notice = |_: &[String]| "sloppod: still running".to_owned();
    h.hub
        .set_commands(h.id, &h.agent, 1, vec!["npm run dev".into()])
        .await;
    // None run while the notice is being recorded.
    h.store.gate_appends.store(true, Ordering::SeqCst);
    let asking = {
        let hub = h.hub.clone();
        let id = h.id;
        tokio::spawn(async move { hub.ask_about_commands(id, notice).await })
    };
    h.store.append_started.notified().await;
    h.hub.set_commands(h.id, &h.agent, 0, Vec::new()).await;
    h.store.gate_appends.store(false, Ordering::SeqCst);
    h.store.appends_released.notify_one();
    assert!(asking.await.unwrap());
    let request = h.next().await;
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    // The same command again is another stretch, and asked about.
    h.hub
        .set_commands(h.id, &h.agent, 1, vec!["npm run dev".into()])
        .await;
    assert!(h.hub.ask_about_commands(h.id, notice).await);
}

#[tokio::test(start_paused = true)]
async fn the_agents_plan_is_kept_with_the_session_and_told_to_the_owners_uis() {
    use sloppod_protocol::api::PlanProgress;
    let mut h = Harness::ready().await;
    let mut changed = h.hub.changed_sessions();
    let turn = h.prompt("Build it");
    let request = h.next().await;
    while changed.try_recv().is_ok() {}
    let plan = |statuses: &[&str]| {
        let entries: Vec<Value> = statuses
            .iter()
            .enumerate()
            .map(|(i, status)| json!({"content": format!("Step {i}"), "priority": "medium", "status": status}))
            .collect();
        agent_update(json!({"sessionUpdate": "plan", "entries": entries}))
    };
    let kept = |h: &Harness| {
        let (store, id) = (h.store.clone(), h.id);
        async move { store.get_session(id).await.unwrap().unwrap().to_api().plan }
    };

    from_agent(
        &h.hub,
        h.id,
        &h.agent,
        plan(&["completed", "in_progress", "pending"]),
    )
    .await;
    assert_eq!(
        kept(&h).await,
        Some(PlanProgress {
            done: 1,
            total: 3,
            current: Some("Step 1".into())
        })
    );
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    assert_eq!(changed.try_recv().unwrap(), h.id);

    // The same progress again tells no one.
    from_agent(
        &h.hub,
        h.id,
        &h.agent,
        plan(&["completed", "in_progress", "pending"]),
    )
    .await;
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    assert!(changed.try_recv().is_err());

    from_agent(
        &h.hub,
        h.id,
        &h.agent,
        plan(&["completed", "completed", "completed"]),
    )
    .await;
    assert_eq!(
        kept(&h).await,
        Some(PlanProgress {
            done: 3,
            total: 3,
            current: None
        })
    );
    // A plan with no entries clears it.
    from_agent(&h.hub, h.id, &h.agent, plan(&[])).await;
    assert_eq!(kept(&h).await, None);
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    turn.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_background_workflow_outlives_its_turn_until_its_notice() {
    let mut h = Harness::ready().await;
    let update = |update: Value| json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "agent-session", "update": update}});
    let turn = h.prompt("Run the reviews");
    let turn_request = h.next().await;
    for status in ["pending", "completed"] {
        let call = update(json!({
            "sessionUpdate": if status == "pending" { "tool_call" } else { "tool_call_update" },
            "toolCallId": "w1", "title": "Workflow", "status": status, "rawInput": {"script": "..."},
            "_meta": {"claudeCode": {"toolName": "Workflow"}},
        }));
        from_agent(&h.hub, h.id, &h.agent, call).await;
    }
    h.respond(&turn_request, json!({"stopReason": "end_turn"}))
        .await;
    turn.await.unwrap().unwrap();
    assert_eq!(
        h.hub.background_tasks(h.id).await,
        1,
        "running after its turn"
    );

    // Claude Code takes in the workflow's end on its own, and the adapter passes on that result's usage.
    let notified = update(json!({
        "sessionUpdate": "usage_update", "used": 1000, "size": 200000,
        "_meta": {"_claude/origin": {"kind": "task-notification"}},
    }));
    from_agent(&h.hub, h.id, &h.agent, notified).await;
    assert_eq!(h.hub.background_tasks(h.id).await, 0);
}

#[tokio::test]
async fn a_background_workflow_holds_off_a_quiet_park_until_its_notice() {
    let mut h = Harness::ready().await;
    h.hub.set_commands(h.id, &h.agent, 0, Vec::new()).await;
    let update = |update: Value| json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "agent-session", "update": update}});
    let turn = h.prompt("Run the reviews");
    let turn_request = h.next().await;
    let call = update(json!({
        "sessionUpdate": "tool_call", "toolCallId": "w1", "status": "completed", "rawInput": {"script": "..."},
        "_meta": {"claudeCode": {"toolName": "Workflow"}},
    }));
    from_agent(&h.hub, h.id, &h.agent, call).await;
    h.respond(&turn_request, json!({"stopReason": "end_turn"}))
        .await;
    turn.await.unwrap().unwrap();

    let busy = || async { panic!("parked mid-workflow") };
    assert!(!h.hub.park_quiet(h.id, busy).await.unwrap());
    assert!(!h.hub.replace_pod(h.id, busy).await.unwrap());
    assert!(!h.hub.switch_provider(h.id, busy, busy, busy).await.unwrap());

    let notified = update(json!({
        "sessionUpdate": "usage_update", "used": 1000, "size": 200000,
        "_meta": {"_claude/origin": {"kind": "task-notification"}},
    }));
    from_agent(&h.hub, h.id, &h.agent, notified).await;
    assert!(h.hub.park_quiet(h.id, || async { Ok(()) }).await.unwrap());
}

#[tokio::test]
async fn a_new_agent_link_forgets_background_tasks() {
    let mut h = Harness::ready().await;
    let turn = h.prompt("Run the reviews");
    let turn_request = h.next().await;
    let call = json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "agent-session", "update": {
        "sessionUpdate": "tool_call", "toolCallId": "a1", "status": "completed",
        "rawInput": {"prompt": "review it", "run_in_background": true},
        "_meta": {"claudeCode": {"toolName": "Agent"}},
    }}});
    from_agent(&h.hub, h.id, &h.agent, call).await;
    h.respond(&turn_request, json!({"stopReason": "end_turn"}))
        .await;
    turn.await.unwrap().unwrap();
    assert_eq!(h.hub.background_tasks(h.id).await, 1);

    // The pod restarted: its tasks are gone and will never report their end.
    let (tx, _to_agent) = mpsc::unbounded_channel();
    h.hub.attach_agent(h.id, Arc::new(AgentConn::new(tx))).await;
    assert_eq!(h.hub.background_tasks(h.id).await, 0);
}

#[tokio::test]
async fn a_session_nothing_needs_has_its_entry_dropped_once_quiet() {
    let h = Harness::ready().await;
    assert_eq!(h.hub.drop_quiet(Duration::ZERO), 0, "its agent is linked");

    let ui = h.hub.subscribe(h.id);
    h.hub.detach_agent(h.id, &h.agent).await;
    assert_eq!(h.hub.drop_quiet(Duration::ZERO), 0, "a UI follows it");
    drop(ui);

    let _queued = h.prompt("Later");
    while kept_texts(&h).await.is_empty() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        h.hub.drop_quiet(Duration::ZERO),
        0,
        "a message waits for its agent"
    );
    // Stopping it clears its queue; a stopped session needs nothing more.
    h.hub.stop(h.id).await.unwrap();

    assert_eq!(
        h.hub.drop_quiet(Duration::from_secs(60)),
        0,
        "not quiet long enough"
    );
    assert_eq!(h.hub.drop_quiet(Duration::ZERO), 1);
    assert_eq!(h.hub.entries(), 0);

    // The next call that needs it makes it afresh.
    let agent = Arc::new(AgentConn::new(mpsc::unbounded_channel().0));
    h.hub.attach_agent(h.id, agent).await;
    assert_eq!(h.hub.entries(), 1);
}

#[tokio::test]
async fn a_ui_following_a_session_between_sweeps_starts_its_quiet_period_over() {
    let quiet = Duration::from_millis(200);
    let h = Harness::ready().await;
    h.hub.detach_agent(h.id, &h.agent).await;
    assert_eq!(h.hub.drop_quiet(quiet), 0, "its quiet period starts");
    tokio::time::sleep(quiet).await;

    drop(h.hub.subscribe(h.id));
    assert_eq!(h.hub.drop_quiet(quiet), 0, "a UI followed it since");
    assert_eq!(h.hub.entries(), 1);
    tokio::time::sleep(quiet).await;
    assert_eq!(h.hub.drop_quiet(quiet), 1);
}

#[tokio::test]
async fn a_session_told_of_its_container_end_keeps_its_entry_while_that_is_news() {
    let h = Harness::ready().await;
    h.hub.detach_agent(h.id, &h.agent).await;
    let now = chrono::Utc::now();
    assert!(h.hub.first_told_of_container_end(h.id, now));
    assert_eq!(
        h.hub.drop_quiet(Duration::ZERO),
        0,
        "it would be told again"
    );

    let long_ago = now - CONTAINER_END_NEWS_FOR - chrono::TimeDelta::minutes(1);
    let other = Uuid::now_v7();
    assert!(h.hub.first_told_of_container_end(other, long_ago));
    assert_eq!(
        h.hub.drop_quiet(Duration::ZERO),
        1,
        "only the old end's goes"
    );
}

#[tokio::test]
async fn a_container_end_is_news_once() {
    let h = Harness::ready().await;
    let at = START.parse::<chrono::DateTime<chrono::Utc>>().unwrap();
    assert!(h.hub.first_told_of_container_end(h.id, at));
    assert!(!h.hub.first_told_of_container_end(h.id, at));
    assert!(
        h.hub
            .first_told_of_container_end(h.id, at + chrono::TimeDelta::minutes(30))
    );
}

/// The result of one of Claude Code's model cycles, as claude-agent-acp passes it on: its usage with the cost.
fn result_usage(origin: Option<&str>) -> Value {
    let mut update = json!({
        "sessionUpdate": "usage_update", "used": 1000, "size": 200000,
        "cost": {"amount": 0.01, "currency": "USD"},
    });
    if let Some(kind) = origin {
        update["_meta"] = json!({"_claude/origin": {"kind": kind}});
    }
    agent_update(update)
}

/// What the hub reports it settled: the session, how long its turn was silent, and how.
type Settled = Arc<std::sync::Mutex<Vec<(Uuid, Duration, &'static str)>>>;

/// A hub that settles a silent turn after three minutes, with what it reports it settled.
fn settling(h: &Harness) -> Settled {
    let settled: Settled = Arc::default();
    let seen = settled.clone();
    h.hub.set_settle_silent_after(
        Some(Duration::from_secs(180)),
        Some(Arc::new(move |id, silent, how| {
            seen.lock().unwrap().push((id, silent, how))
        })),
    );
    settled
}

/// The next ACP message the hub sent the agent, if it sent one.
fn sent(h: &mut Harness) -> Option<Value> {
    while let Ok(message) = h.to_agent.try_recv() {
        if let ToSupervisor::Acp { message } = message {
            return Some(message);
        }
    }
    None
}

#[tokio::test(start_paused = true)]
async fn a_turn_silent_after_its_last_model_call_is_settled() {
    let mut h = Harness::ready().await;
    let settled = settling(&h);
    h.hub.set_commands(h.id, &h.agent, 0, Vec::new()).await;
    let turn = h.prompt("You're done");
    let request = h.next().await;
    let say = agent_update(
        json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Done."}}),
    );
    from_agent(&h.hub, h.id, &h.agent, say.clone()).await;
    from_agent(&h.hub, h.id, &h.agent, result_usage(None)).await;

    // Work after a model call's end starts the silence afresh.
    tokio::time::sleep(Duration::from_secs(120)).await;
    from_agent(&h.hub, h.id, &h.agent, say).await;
    from_agent(&h.hub, h.id, &h.agent, result_usage(None)).await;
    // Usage without a cost says nothing of work going on.
    let context =
        agent_update(json!({"sessionUpdate": "usage_update", "used": 1000, "size": 200000}));
    from_agent(&h.hub, h.id, &h.agent, context).await;
    tokio::time::sleep(Duration::from_secs(120)).await;
    assert_eq!(sent(&mut h), None, "not silent for three minutes yet");
    assert!(settled.lock().unwrap().is_empty());

    // The agent never answers the turn: three minutes on, the hub cancels it.
    tokio::time::sleep(Duration::from_secs(61)).await;
    let cancel = sent(&mut h).expect("the hub cancelled the turn");
    assert_eq!(cancel["method"], "session/cancel");
    assert_eq!(cancel["params"]["sessionId"], "agent-session");
    // Reported only once the turn has ended.
    assert!(settled.lock().unwrap().is_empty());

    // Its `cancelled` is the end it had already had, not someone's Stop.
    h.respond(&request, json!({"stopReason": "cancelled"}))
        .await;
    turn.await.unwrap().unwrap();
    let reported = settled.lock().unwrap().clone();
    assert_eq!(reported.len(), 1);
    assert_eq!((reported[0].0, reported[0].2), (h.id, "answered"));
    assert_eq!(reported[0].1, Duration::from_secs(181));
    assert_eq!(h.phase().await, "idle");
    assert_eq!(h.hub.turns_ended(h.id).await, (1, Some(TurnEnd::Ended)));
    assert!(
        !h.store
            .updates(h.id)
            .iter()
            .any(|u| u["sessionUpdate"] == "notice"),
        "no Stopped marker"
    );
}

#[tokio::test(start_paused = true)]
async fn a_turn_waiting_on_its_background_work_is_not_settled() {
    let mut h = Harness::ready().await;
    let settled = settling(&h);
    h.hub.set_commands(h.id, &h.agent, 0, Vec::new()).await;
    let turn = h.prompt("Run the reviews");
    let request = h.next().await;
    for status in ["pending", "completed"] {
        let call = agent_update(json!({
            "sessionUpdate": if status == "pending" { "tool_call" } else { "tool_call_update" },
            "toolCallId": "w1", "title": "Workflow", "status": status, "rawInput": {"script": "..."},
            "_meta": {"claudeCode": {"toolName": "Workflow"}},
        }));
        from_agent(&h.hub, h.id, &h.agent, call).await;
    }
    from_agent(&h.hub, h.id, &h.agent, result_usage(None)).await;

    // The adapter holds the turn open for the workflow, however long it runs.
    tokio::time::sleep(Duration::from_secs(20 * 60)).await;
    assert_eq!(sent(&mut h), None);

    // Nor while one of the agent's commands runs.
    h.hub
        .set_commands(h.id, &h.agent, 1, vec!["cargo build".into()])
        .await;
    from_agent(
        &h.hub,
        h.id,
        &h.agent,
        result_usage(Some("task-notification")),
    )
    .await;
    assert_eq!(h.hub.background_tasks(h.id).await, 0);
    tokio::time::sleep(Duration::from_secs(10 * 60)).await;
    assert_eq!(sent(&mut h), None);
    assert!(settled.lock().unwrap().is_empty());

    // Once nothing is in flight, the silence counts from then.
    h.hub.set_commands(h.id, &h.agent, 0, Vec::new()).await;
    tokio::time::sleep(Duration::from_secs(150)).await;
    assert_eq!(sent(&mut h), None);
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert_eq!(sent(&mut h).expect("settled")["method"], "session/cancel");

    h.respond(&request, json!({"stopReason": "cancelled"}))
        .await;
    turn.await.unwrap().unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_turn_that_answers_is_left_alone() {
    let mut h = Harness::ready().await;
    let settled = settling(&h);
    h.hub.set_commands(h.id, &h.agent, 0, Vec::new()).await;
    let turn = h.prompt("Hello");
    let request = h.next().await;
    from_agent(&h.hub, h.id, &h.agent, result_usage(None)).await;
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    turn.await.unwrap().unwrap();
    // An autonomous cycle between turns isn't a turn to settle.
    from_agent(
        &h.hub,
        h.id,
        &h.agent,
        result_usage(Some("task-notification")),
    )
    .await;
    tokio::time::sleep(Duration::from_secs(10 * 60)).await;
    assert_eq!(sent(&mut h), None);
    assert!(settled.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn work_that_ends_between_looks_starts_the_silence_afresh() {
    let mut h = Harness::ready().await;
    let settled = settling(&h);
    h.hub.set_commands(h.id, &h.agent, 0, Vec::new()).await;
    let turn = h.prompt("Wrap up");
    let request = h.next().await;
    from_agent(&h.hub, h.id, &h.agent, result_usage(None)).await;

    // A command runs from the first minute until just before the deadline, as its supervisor reports.
    tokio::time::sleep(Duration::from_secs(60)).await;
    for _ in 0..5 {
        h.hub
            .set_commands(h.id, &h.agent, 1, vec!["cargo test".into()])
            .await;
        tokio::time::sleep(Duration::from_secs(20)).await;
    }
    h.hub.set_commands(h.id, &h.agent, 0, Vec::new()).await;
    tokio::time::sleep(Duration::from_secs(30)).await;
    assert_eq!(sent(&mut h), None, "silent only since the command ended");

    // So is a question that opens and closes between looks.
    let ask = json!({"jsonrpc": "2.0", "id": "p-1", "method": "session/request_permission", "params": {
        "sessionId": "agent-session", "toolCall": {"toolCallId": "t1"},
        "options": [{"optionId": "allow", "name": "Allow", "kind": "allow_once"}],
    }});
    from_agent(&h.hub, h.id, &h.agent, ask).await;
    let asked = h.hub.replay(h.id).await.unwrap().permissions[0].0;
    h.hub
        .answer_permission(
            h.id,
            asked,
            Ok(json!({"outcome": {"outcome": "selected", "optionId": "allow"}})),
            "test",
        )
        .await;
    while sent(&mut h).is_some() {}
    tokio::time::sleep(Duration::from_secs(170)).await;
    assert_eq!(sent(&mut h), None, "silent only since the question closed");
    tokio::time::sleep(Duration::from_secs(20)).await;
    assert_eq!(sent(&mut h).expect("settled")["method"], "session/cancel");
    h.respond(&request, json!({"stopReason": "cancelled"}))
        .await;
    turn.await.unwrap().unwrap();
    assert_eq!(settled.lock().unwrap().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_steer_into_a_silent_turn_ends_its_silence() {
    let mut h = Harness::ready().await;
    let settled = settling(&h);
    h.hub.set_commands(h.id, &h.agent, 0, Vec::new()).await;
    let turn = h.prompt("First");
    let request = h.next().await;
    from_agent(&h.hub, h.id, &h.agent, result_usage(None)).await;
    tokio::time::sleep(Duration::from_secs(170)).await;

    let _next = h.prompt("And another thing");
    let queued = wait_for_queue(&h, 1).await;
    let (hub, id) = (h.hub.clone(), h.id);
    let _steer = tokio::spawn(async move { hub.steer_queued(id, json!({"id": queued[0]})).await });
    assert_eq!(h.next().await["method"], "_session/steering");
    // The agent hasn't said anything of the steer yet when the old silence would have run out.
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert_eq!(sent(&mut h), None);
    assert!(settled.lock().unwrap().is_empty());
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    turn.await.unwrap().unwrap();
}

#[tokio::test(start_paused = true)]
async fn an_adopted_turn_settled_for_its_silence_ends_as_ended() {
    let turn = json!({"jsonrpc": "2.0", "id": 7, "method": "session/prompt", "params": {"sessionId": "agent-session"}});
    let mut h = Harness::adopted(vec![turn.clone()], Vec::new()).await;
    let settled = settling(&h);
    h.hub.set_commands(h.id, &h.agent, 0, Vec::new()).await;
    from_agent(&h.hub, h.id, &h.agent, result_usage(None)).await;
    tokio::time::sleep(Duration::from_secs(181)).await;
    assert_eq!(sent(&mut h).expect("settled")["method"], "session/cancel");

    h.respond(&turn, json!({"stopReason": "cancelled"})).await;
    for _ in 0..100 {
        if h.hub.turns_ended(h.id).await.0 == 1 {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(h.hub.turns_ended(h.id).await, (1, Some(TurnEnd::Ended)));
    assert_eq!(settled.lock().unwrap()[0].2, "answered");
}

#[tokio::test(start_paused = true)]
async fn a_cancel_the_agent_ignores_is_reported_and_stop_still_works() {
    let mut h = Harness::ready().await;
    let settled = settling(&h);
    h.hub.set_commands(h.id, &h.agent, 0, Vec::new()).await;
    let turn = h.prompt("You're done");
    let request = h.next().await;
    from_agent(&h.hub, h.id, &h.agent, result_usage(None)).await;
    tokio::time::sleep(Duration::from_secs(181)).await;
    assert_eq!(sent(&mut h).expect("settled")["method"], "session/cancel");
    tokio::time::sleep(Duration::from_secs(61)).await;
    let reported = settled.lock().unwrap().clone();
    assert_eq!(reported.len(), 1);
    assert_eq!(reported[0].2, "unanswered");
    assert_eq!(h.phase().await, "working");

    // The user's Stop, then the agent's `cancelled`, is the user's: the turn ends stopped.
    h.hub.cancel(h.id, "user").await;
    assert_eq!(sent(&mut h).expect("cancelled")["method"], "session/cancel");
    h.respond(&request, json!({"stopReason": "cancelled"}))
        .await;
    turn.await.unwrap().unwrap();
    assert_eq!(h.hub.turns_ended(h.id).await, (1, Some(TurnEnd::Cancelled)));
    assert_eq!(settled.lock().unwrap().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_stop_after_the_hubs_cancel_is_the_users() {
    let mut h = Harness::ready().await;
    let settled = settling(&h);
    h.hub.set_commands(h.id, &h.agent, 0, Vec::new()).await;
    let turn = h.prompt("You're done");
    let request = h.next().await;
    from_agent(&h.hub, h.id, &h.agent, result_usage(None)).await;
    tokio::time::sleep(Duration::from_secs(181)).await;
    assert_eq!(sent(&mut h).expect("settled")["method"], "session/cancel");
    h.hub.cancel(h.id, "user").await;
    h.respond(&request, json!({"stopReason": "cancelled"}))
        .await;
    turn.await.unwrap().unwrap();
    assert_eq!(h.hub.turns_ended(h.id).await, (1, Some(TurnEnd::Cancelled)));
    assert!(
        h.store
            .updates(h.id)
            .iter()
            .any(|u| u["sessionUpdate"] == "notice" && u["title"] == "Stopped"),
        "marked Stopped, with its Resume"
    );
    tokio::time::sleep(Duration::from_secs(61)).await;
    assert!(settled.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_silent_turn_stays_silent_across_a_reconnect() {
    let mut h = Harness::ready().await;
    let settled = settling(&h);
    h.hub.set_commands(h.id, &h.agent, 0, Vec::new()).await;
    let turn = h.prompt("You're done");
    let request = h.next().await;
    from_agent(&h.hub, h.id, &h.agent, result_usage(None)).await;
    tokio::time::sleep(Duration::from_secs(100)).await;

    // The link drops and comes back with the prompt still open; the agent says nothing more.
    h.hub.detach_agent(h.id, &h.agent).await;
    let (tx, mut to_new) = mpsc::unbounded_channel();
    let new = Arc::new(AgentConn::new(tx));
    h.hub.attach_agent(h.id, new.clone()).await;
    let open = json!({"jsonrpc": "2.0", "id": request["id"], "method": "session/prompt", "params": {"sessionId": "agent-session"}});
    h.hub
        .adopt_agent(
            h.id,
            &new,
            RunningAgent {
                ready: AgentReady {
                    agent_session_id: "agent-session".into(),
                    capabilities: json!({}),
                    mcp_servers: None,
                    missing: Vec::new(),
                },
                open: vec![open.clone()],
                waiting: Vec::new(),
            },
        )
        .await;
    h.hub.set_commands(h.id, &new, 0, Vec::new()).await;
    let cancel = |to_new: &mut mpsc::UnboundedReceiver<ToSupervisor>| {
        std::iter::from_fn(|| to_new.try_recv().ok()).find_map(|m| match m {
            ToSupervisor::Acp { message } if message["method"] == "session/cancel" => Some(message),
            _ => None,
        })
    };
    // Its silence goes on from before the drop: three minutes after the result, not after the reconnect.
    tokio::time::sleep(Duration::from_secs(79)).await;
    assert!(cancel(&mut to_new).is_none());
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(cancel(&mut to_new).is_some());

    let answer =
        json!({"jsonrpc": "2.0", "id": request["id"], "result": {"stopReason": "cancelled"}});
    from_agent(&h.hub, h.id, &new, answer).await;
    for _ in 0..100 {
        if h.hub.turns_ended(h.id).await.0 == 1 {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(h.hub.turns_ended(h.id).await, (1, Some(TurnEnd::Ended)));
    assert_eq!(settled.lock().unwrap()[0].2, "answered");
    drop(turn);
}

/// The agent's link drops and a new one comes back, still running the prompt `open` asked for.
async fn reconnect(
    h: &Harness,
    open: &Value,
) -> (Arc<AgentConn>, mpsc::UnboundedReceiver<ToSupervisor>) {
    h.hub.detach_agent(h.id, &h.agent).await;
    let (tx, to_new) = mpsc::unbounded_channel();
    let new = Arc::new(AgentConn::new(tx));
    h.hub.attach_agent(h.id, new.clone()).await;
    let open = json!({"jsonrpc": "2.0", "id": open["id"], "method": "session/prompt", "params": {"sessionId": "agent-session"}});
    h.hub
        .adopt_agent(
            h.id,
            &new,
            RunningAgent {
                ready: AgentReady {
                    agent_session_id: "agent-session".into(),
                    capabilities: json!({}),
                    mcp_servers: None,
                    missing: Vec::new(),
                },
                open: vec![open],
                waiting: Vec::new(),
            },
        )
        .await;
    h.hub.set_commands(h.id, &new, 0, Vec::new()).await;
    (new, to_new)
}

/// The cancels sent on a link since the last look.
fn cancels(to: &mut mpsc::UnboundedReceiver<ToSupervisor>) -> usize {
    std::iter::from_fn(|| to.try_recv().ok())
        .filter(
            |m| matches!(m, ToSupervisor::Acp { message } if message["method"] == "session/cancel"),
        )
        .count()
}

async fn until_ended(h: &Harness) {
    for _ in 0..100 {
        if h.hub.turns_ended(h.id).await.0 == 1 {
            return;
        }
        tokio::task::yield_now().await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_stop_before_the_deadline_stays_the_users() {
    let mut h = Harness::ready().await;
    let settled = settling(&h);
    h.hub.set_commands(h.id, &h.agent, 0, Vec::new()).await;
    let turn = h.prompt("You're done");
    let request = h.next().await;
    from_agent(&h.hub, h.id, &h.agent, result_usage(None)).await;
    tokio::time::sleep(Duration::from_secs(170)).await;
    h.hub.cancel(h.id, "user").await;
    assert_eq!(cancels(&mut h.to_agent), 1);
    // The stopped cycle's result comes, and the agent's answer only after the deadline.
    from_agent(&h.hub, h.id, &h.agent, result_usage(None)).await;
    tokio::time::sleep(Duration::from_secs(200)).await;
    assert_eq!(cancels(&mut h.to_agent), 0, "the hub sends none of its own");
    h.respond(&request, json!({"stopReason": "cancelled"}))
        .await;
    turn.await.unwrap().unwrap();
    assert_eq!(h.hub.turns_ended(h.id).await, (1, Some(TurnEnd::Cancelled)));
    assert!(settled.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_reconnect_with_no_silence_seen_starts_none() {
    let mut h = Harness::ready().await;
    let _settled = settling(&h);
    h.hub.set_commands(h.id, &h.agent, 0, Vec::new()).await;
    let _turn = h.prompt("Think hard");
    let request = h.next().await;
    // The model is still working on its first answer when the link drops.
    tokio::time::sleep(Duration::from_secs(30)).await;
    let (_new, mut to_new) = reconnect(&h, &request).await;
    tokio::time::sleep(Duration::from_secs(10 * 60)).await;
    assert_eq!(cancels(&mut to_new), 0);
}

#[tokio::test(start_paused = true)]
async fn a_cancel_lost_with_its_link_goes_again_on_the_next() {
    let mut h = Harness::ready().await;
    let settled = settling(&h);
    h.hub.set_commands(h.id, &h.agent, 0, Vec::new()).await;
    let turn = h.prompt("You're done");
    let request = h.next().await;
    from_agent(&h.hub, h.id, &h.agent, result_usage(None)).await;
    tokio::time::sleep(Duration::from_secs(181)).await;
    assert_eq!(cancels(&mut h.to_agent), 1);

    // The link drops before the cancel reached the agent; the next one still has the prompt open.
    let (new, mut to_new) = reconnect(&h, &request).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(cancels(&mut to_new), 1, "sent again on the new link");
    let answer =
        json!({"jsonrpc": "2.0", "id": request["id"], "result": {"stopReason": "cancelled"}});
    from_agent(&h.hub, h.id, &new, answer).await;
    until_ended(&h).await;
    assert_eq!(h.hub.turns_ended(h.id).await, (1, Some(TurnEnd::Ended)));
    tokio::time::sleep(Duration::from_secs(61)).await;
    let reported: Vec<_> = settled.lock().unwrap().iter().map(|s| s.2).collect();
    assert_eq!(reported, ["answered"]);
    drop(turn);
}

#[tokio::test(start_paused = true)]
async fn work_begun_after_the_hubs_cancel_isnt_cancelled_again_on_the_next_link() {
    let mut h = Harness::ready().await;
    let settled = settling(&h);
    h.hub.set_commands(h.id, &h.agent, 0, Vec::new()).await;
    let turn = h.prompt("You're done");
    let request = h.next().await;
    from_agent(&h.hub, h.id, &h.agent, result_usage(None)).await;
    tokio::time::sleep(Duration::from_secs(181)).await;
    assert_eq!(cancels(&mut h.to_agent), 1);

    // The agent goes on with a tool instead, and the link drops while it runs.
    let call = agent_update(json!({
        "sessionUpdate": "tool_call", "toolCallId": "t1", "title": "Bash", "status": "pending",
    }));
    from_agent(&h.hub, h.id, &h.agent, call).await;
    tokio::time::sleep(Duration::from_secs(5)).await;
    let (new, mut to_new) = reconnect(&h, &request).await;
    tokio::time::sleep(Duration::from_secs(10 * 60)).await;
    assert_eq!(
        cancels(&mut to_new),
        0,
        "the working prompt isn't cancelled again"
    );

    // An answer to the first cancel is still the hub's.
    let answer =
        json!({"jsonrpc": "2.0", "id": request["id"], "result": {"stopReason": "cancelled"}});
    from_agent(&h.hub, h.id, &new, answer).await;
    until_ended(&h).await;
    assert_eq!(h.hub.turns_ended(h.id).await, (1, Some(TurnEnd::Ended)));
    let reported: Vec<_> = settled.lock().unwrap().iter().map(|s| s.2).collect();
    assert_eq!(reported, ["answered"]);
    drop(turn);
}

#[tokio::test(start_paused = true)]
async fn an_answer_to_the_hubs_cancel_on_the_next_link_is_still_the_hubs() {
    let mut h = Harness::ready().await;
    let settled = settling(&h);
    h.hub.set_commands(h.id, &h.agent, 0, Vec::new()).await;
    let turn = h.prompt("You're done");
    let request = h.next().await;
    from_agent(&h.hub, h.id, &h.agent, result_usage(None)).await;
    tokio::time::sleep(Duration::from_secs(181)).await;
    assert_eq!(cancels(&mut h.to_agent), 1);

    // The old link delivered the cancel; the agent's answer comes on the new link as soon as it's up.
    let (new, _to_new) = reconnect(&h, &request).await;
    let answer =
        json!({"jsonrpc": "2.0", "id": request["id"], "result": {"stopReason": "cancelled"}});
    from_agent(&h.hub, h.id, &new, answer).await;
    until_ended(&h).await;
    assert_eq!(h.hub.turns_ended(h.id).await, (1, Some(TurnEnd::Ended)));
    tokio::time::sleep(Duration::from_secs(61)).await;
    let reported: Vec<_> = settled.lock().unwrap().iter().map(|s| s.2).collect();
    assert_eq!(reported, ["answered"]);
    drop(turn);
}

#[tokio::test(start_paused = true)]
async fn the_hubs_cancel_stays_the_hubs_across_output_and_a_reconnect() {
    let mut h = Harness::ready().await;
    let settled = settling(&h);
    h.hub.set_commands(h.id, &h.agent, 0, Vec::new()).await;
    let turn = h.prompt("You're done");
    let request = h.next().await;
    from_agent(&h.hub, h.id, &h.agent, result_usage(None)).await;
    tokio::time::sleep(Duration::from_secs(181)).await;
    assert_eq!(cancels(&mut h.to_agent), 1);

    // The agent says something more, and a fresh model cycle ends; the hub doesn't cancel the prompt again.
    let say = agent_update(
        json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Stopping."}}),
    );
    from_agent(&h.hub, h.id, &h.agent, say).await;
    from_agent(&h.hub, h.id, &h.agent, result_usage(None)).await;
    tokio::time::sleep(Duration::from_secs(4 * 60)).await;
    assert_eq!(cancels(&mut h.to_agent), 0, "cancelled once");

    // Then the link drops; the answer that comes on the next one is still to the hub's cancel.
    let (new, _to_new) = reconnect(&h, &request).await;
    let answer =
        json!({"jsonrpc": "2.0", "id": request["id"], "result": {"stopReason": "cancelled"}});
    from_agent(&h.hub, h.id, &new, answer).await;
    until_ended(&h).await;
    assert_eq!(h.hub.turns_ended(h.id).await, (1, Some(TurnEnd::Ended)));
    let reported: Vec<_> = settled.lock().unwrap().iter().map(|s| s.2).collect();
    assert_eq!(reported, ["unanswered", "answered"]);
    drop(turn);
}

#[tokio::test(start_paused = true)]
async fn a_reconnect_during_a_workflow_starts_no_silence() {
    let mut h = Harness::ready().await;
    let _settled = settling(&h);
    h.hub.set_commands(h.id, &h.agent, 0, Vec::new()).await;
    let _turn = h.prompt("Run the reviews");
    let request = h.next().await;
    for status in ["pending", "completed"] {
        let call = agent_update(json!({
            "sessionUpdate": if status == "pending" { "tool_call" } else { "tool_call_update" },
            "toolCallId": "w1", "title": "Workflow", "status": status, "rawInput": {"script": "..."},
            "_meta": {"claudeCode": {"toolName": "Workflow"}},
        }));
        from_agent(&h.hub, h.id, &h.agent, call).await;
    }
    from_agent(&h.hub, h.id, &h.agent, result_usage(None)).await;
    tokio::time::sleep(Duration::from_secs(60)).await;

    // The new link can't see the workflow, and its supervisor reports no commands.
    let (_new, mut to_new) = reconnect(&h, &request).await;
    tokio::time::sleep(Duration::from_secs(10 * 60)).await;
    assert_eq!(cancels(&mut to_new), 0);
}

#[tokio::test]
async fn a_notice_that_must_land_once_is_retried_until_its_log_has_it() {
    use sloppod_db::notices::Receipt;

    let h = Harness::starting().await;
    let receipt = Receipt::wait(Uuid::new_v4(), 1);
    let text = "sloppod: your wait fired";
    let copies = |store: Arc<MemoryStore>, id: Uuid| async move {
        let queued = store.queues.lock().unwrap().get(&id).map_or(0, |q| {
            q.iter().filter(|m| m["blocks"][0]["text"] == text).count()
        });
        let logged = store
            .events_before(id, i64::MAX, 100)
            .await
            .unwrap()
            .into_iter()
            .filter(|(_, _, p)| p["_meta"]["sloppod"]["noticeId"] == receipt.notice_id())
            .count();
        (queued, logged)
    };

    // The queue keeps it, but the log can't be read: the producer is told to try again.
    h.store.fail_notice_lookups.store(true, Ordering::SeqCst);
    assert!(!h.hub.notify_once(h.id, text.into(), &receipt).await);
    assert_eq!(copies(h.store.clone(), h.id).await, (1, 0));
    // Its retry fails the same way, and changes nothing.
    assert!(!h.hub.notify_once(h.id, text.into(), &receipt).await);
    assert_eq!(copies(h.store.clone(), h.id).await, (1, 0));

    // Once it can, the next copy logs it, without queueing it again.
    h.store.fail_notice_lookups.store(false, Ordering::SeqCst);
    assert!(h.hub.notify_once(h.id, text.into(), &receipt).await);
    assert_eq!(copies(h.store.clone(), h.id).await, (1, 1));
    assert!(h.hub.notify_once(h.id, text.into(), &receipt).await);
    assert_eq!(copies(h.store.clone(), h.id).await, (1, 1));
}

#[tokio::test(start_paused = true)]
async fn a_change_within_a_second_of_the_last_store_is_pushed_once_it_is_stored() {
    let h = Harness::ready().await;
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let mut changed = h.hub.changed_sessions();
    let mut events = h.hub.subscribe(h.id);
    h.hub
        .set_commands(h.id, &h.agent, 1, vec!["cargo test".into()])
        .await;
    assert_eq!(changed.try_recv().unwrap(), h.id);
    assert!(events.try_recv().is_ok());
    assert_eq!(shown(&h).await.commands, Some(1));

    // Too soon to store again: nothing goes out that would say the count before.
    h.hub
        .set_commands(
            h.id,
            &h.agent,
            2,
            vec!["cargo test".into(), "npm run build".into()],
        )
        .await;
    assert!(changed.try_recv().is_err());
    assert!(events.try_recv().is_err());
    assert_eq!(shown(&h).await.commands, Some(1));

    // A second on it's stored, and pushed once.
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert_eq!(changed.try_recv().unwrap(), h.id);
    assert!(changed.try_recv().is_err());
    let now = shown(&h).await;
    assert_eq!((now.commands, now.command_lines.len()), (Some(2), 2));
}

#[tokio::test(start_paused = true)]
async fn a_dropped_link_goes_out_with_its_permission_requests_closed() {
    let h = Harness::ready().await;
    let _turn = h.prompt("First");
    let request = json!({"jsonrpc": "2.0", "id": "p-1", "method": "session/request_permission", "params": {
        "sessionId": "agent-session", "toolCall": {"toolCallId": "t1"},
        "options": [{"optionId": "allow", "name": "Allow", "kind": "allow_once"}],
    }});
    from_agent(&h.hub, h.id, &h.agent, request).await;
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert_eq!(shown(&h).await.waiting.permissions, 1);

    tokio::time::sleep(Duration::from_millis(1100)).await;
    let mut events = h.hub.subscribe(h.id);
    h.hub.detach_agent(h.id, &h.agent).await;
    let mut pushed = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let UiEvent::Notification { message, .. } = event
            && message["method"] == "_sloppod/session"
        {
            pushed.push(message["params"]["session"].clone());
        }
    }
    let last = pushed.last().expect("the session pushed");
    assert_eq!(last["phase"], "disconnected");
    assert_eq!(last["waiting"]["permissions"], 0);
    assert_eq!(shown(&h).await.waiting.permissions, 0);
}

#[tokio::test(start_paused = true)]
async fn a_dropped_entry_takes_what_it_stored_with_it() {
    let mut h = Harness::ready().await;
    let turn = h.prompt("Build it");
    let request = h.next().await;
    from_agent(
        &h.hub,
        h.id,
        &h.agent,
        agent_update(json!({"sessionUpdate": "tool_call", "toolCallId": "t1", "title": "cargo test", "status": "pending"})),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert!(shown(&h).await.doing.is_some());
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    turn.await.unwrap().unwrap();

    h.hub.detach_agent(h.id, &h.agent).await;
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert!(shown(&h).await.doing.is_some(), "kept while the entry is");

    // The database refuses the first clear; the next sweep tries again.
    h.store.fail_clearing_live.store(true, Ordering::SeqCst);
    assert_eq!(h.hub.drop_quiet(Duration::ZERO), 1);
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert!(shown(&h).await.doing.is_some());
    h.store.fail_clearing_live.store(false, Ordering::SeqCst);
    assert_eq!(
        h.hub.drop_quiet(Duration::ZERO),
        0,
        "the entry went already"
    );
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert_eq!(shown(&h).await.doing, None);
}

#[tokio::test]
async fn a_wake_checked_under_the_lock_after_waiting_for_it_turns_down_what_changed_meanwhile() {
    let h = Harness::ready().await;
    // Parking holds the session's transition lock until it's let go.
    let (let_go, gone) = tokio::sync::oneshot::channel::<()>();
    let parking = tokio::spawn({
        let hub = h.hub.clone();
        let id = h.id;
        async move {
            hub.park(id, || async {
                let _ = gone.await;
                Ok(())
            })
            .await
        }
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    // A wake that asks for the lock meanwhile, as a preview's does, whose login ends before it gets it (ADR 34).
    let revoked = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let waking = tokio::spawn({
        let hub = h.hub.clone();
        let id = h.id;
        let revoked = revoked.clone();
        async move {
            hub.wake_if_checked(
                id,
                |_| true,
                || async move { Ok(!revoked.load(std::sync::atomic::Ordering::SeqCst)) },
                || async { panic!("placed a session whose check turned it down") },
            )
            .await
        }
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    revoked.store(true, std::sync::atomic::Ordering::SeqCst);
    let_go.send(()).unwrap();
    parking.await.unwrap().unwrap();
    waking.await.unwrap().unwrap();
    assert_eq!(h.phase().await, "parked");
}

impl Harness {
    /// A message sent under the id `message`, as the web UI sends one.
    fn prompt_as(&self, message: Uuid, text: &str) -> JoinHandle<Result<Value, RpcError>> {
        let (hub, id) = (self.hub.clone(), self.id);
        let params = json!({
            "sessionId": id,
            "prompt": [{"type": "text", "text": text}],
            "_meta": {"sloppod": {"messageId": message}},
        });
        tokio::spawn(async move { hub.prompt(id, params).await })
    }

    /// An edit of the message `edits` (#47), sent under the id `message`.
    fn edit(&self, edits: Uuid, message: Uuid, text: &str) -> JoinHandle<Result<Value, RpcError>> {
        let (hub, id) = (self.hub.clone(), self.id);
        let params = json!({
            "sessionId": id,
            "messageId": edits,
            "prompt": [{"type": "text", "text": text}],
            "_meta": {"sloppod": {"messageId": message}},
        });
        tokio::spawn(async move { hub.edit_message(id, params).await })
    }

    /// What the log says the message `message` edits, if it's an edit.
    fn edits_of(&self, message: Uuid) -> Option<String> {
        self.store
            .updates(self.id)
            .iter()
            .find(|u| {
                u["sessionUpdate"] == "user_message_chunk" && u["messageId"] == message.to_string()
            })
            .and_then(|u| u["_meta"]["sloppod"]["edits"].as_str().map(str::to_owned))
    }
}

#[tokio::test]
async fn an_edit_of_the_last_message_is_sent_as_a_correction() {
    let mut h = Harness::ready().await;
    let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
    let turn = h.prompt_as(first, "Fix the biuld");
    let request = h.next().await;
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    turn.await.unwrap().unwrap();

    let edit = h.edit(first, second, "Fix the build");
    let request = h.next().await;
    assert_eq!(request["method"], "session/prompt");
    assert_eq!(
        prompt_text(&request),
        [crate::session::EDITED_LINE, "Fix the build"]
    );
    // The line is the agent's only: the log has the message as the user wrote it, marked as the edit it is.
    assert_eq!(
        h.user_messages(),
        [
            ("Fix the biuld".to_owned(), false),
            ("Fix the build".to_owned(), false)
        ]
    );
    assert_eq!(h.edits_of(second), Some(first.to_string()));
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    edit.await.unwrap().unwrap();

    // Sent again by a UI that didn't hear back, it's answered as received, not refused.
    let again = h
        .edit(first, second, "Fix the build")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(again["_meta"]["sloppod"]["alreadyReceived"], true);
}

#[tokio::test]
async fn an_edit_during_its_turn_stops_the_turn_first() {
    let mut h = Harness::ready().await;
    let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
    let turn = h.prompt_as(first, "Delete the logs");
    let request = h.next().await;
    h.hub
        .record(
            h.id,
            json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Deleting"}}),
        )
        .await;

    let edit = h.edit(first, second, "Keep the logs, delete the caches");
    let cancel = h.next().await;
    assert_eq!(cancel["method"], "session/cancel");
    // It waits behind the stopped turn, and is recorded once it runs.
    wait_for_queue(&h, 1).await;
    h.respond(&request, json!({"stopReason": "cancelled"}))
        .await;
    turn.await.unwrap().unwrap();
    let request = h.next().await;
    assert_eq!(
        prompt_text(&request),
        [
            crate::session::EDITED_LINE,
            "Keep the logs, delete the caches"
        ]
    );
    assert_eq!(h.edits_of(second), Some(first.to_string()));
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    edit.await.unwrap().unwrap();
}

#[tokio::test]
async fn an_edit_is_refused_once_a_notice_or_another_message_came_after() {
    let mut h = Harness::ready().await;
    let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
    let turn = h.prompt_as(first, "Open the pull request");
    let request = h.next().await;
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    turn.await.unwrap().unwrap();
    h.hub
        .notify(h.id, "sloppod: your proposal was approved.".into())
        .await;
    let request = h.next().await;
    h.respond(&request, json!({"stopReason": "end_turn"})).await;

    let refused = h.edit(first, second, "Open it as a draft").await.unwrap();
    assert!(
        matches!(refused, Err(e) if e.code == sloppod_base::api_error::ErrorKind::Conflict.rpc_code())
    );
    assert_eq!(h.edits_of(second), None);

    // Nor is any message but the latest editable.
    let third = Uuid::new_v4();
    let turn = h.prompt_as(third, "And merge it");
    let request = h.next().await;
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    turn.await.unwrap().unwrap();
    let refused = h.edit(first, second, "Open it as a draft").await.unwrap();
    assert!(refused.is_err());
}

fn refused(result: &Result<Value, RpcError>) -> bool {
    matches!(result, Err(e) if e.code == sloppod_base::api_error::ErrorKind::Conflict.rpc_code())
}

#[tokio::test]
async fn of_two_edits_of_one_message_only_the_first_is_taken() {
    let mut h = Harness::ready().await;
    let first = Uuid::new_v4();
    let turn = h.prompt_as(first, "Write the docs");
    let request = h.next().await;

    // The turn runs: the first edit stops it and waits behind it; the second comes after the first.
    let edit = h.edit(first, Uuid::new_v4(), "Write the docs in English");
    assert_eq!(h.next().await["method"], "session/cancel");
    wait_for_queue(&h, 1).await;
    let second = h
        .edit(first, Uuid::new_v4(), "Write the docs in Dutch")
        .await
        .unwrap();
    assert!(refused(&second));
    // Nor can the waiting edit be steered into the turn it stops.
    let queued = h.queued().await;
    let steered = h.hub.steer_queued(h.id, json!({"id": queued[0]})).await;
    assert!(steered.is_err());

    h.respond(&request, json!({"stopReason": "cancelled"}))
        .await;
    turn.await.unwrap().unwrap();
    let request = h.next().await;
    assert_eq!(
        prompt_text(&request),
        [crate::session::EDITED_LINE, "Write the docs in English"]
    );
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    edit.await.unwrap().unwrap();
}

#[tokio::test]
async fn an_edit_of_a_message_a_newer_one_followed_stops_nothing() {
    let mut h = Harness::ready().await;
    let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
    let turn = h.prompt_as(first, "Run the tests");
    let request = h.next().await;
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    turn.await.unwrap().unwrap();
    let newer = h.prompt_as(second, "Then fix what fails");
    let running = h.next().await;

    let edit = h
        .edit(first, Uuid::new_v4(), "Run the unit tests")
        .await
        .unwrap();
    assert!(refused(&edit));
    // The newer turn runs on, uncancelled: the hub sent the agent nothing more.
    assert!(h.to_agent.try_recv().is_err());
    h.respond(&running, json!({"stopReason": "end_turn"})).await;
    newer.await.unwrap().unwrap();
}

#[tokio::test]
async fn an_edit_before_its_message_reached_the_agent_keeps_the_message_from_it() {
    let mut h = Harness::ready().await;
    let first = Uuid::new_v4();
    h.hub.send_gate.on.store(true, Ordering::SeqCst);
    let turn = h.prompt_as(first, "Deploy to production");
    h.hub.send_gate.reached.notified().await;
    h.hub.send_gate.on.store(false, Ordering::SeqCst);

    // Edited while the first message's turn is reserved but not sent: the cancel would reach the agent first.
    let edit = h.edit(first, Uuid::new_v4(), "Deploy to staging");
    assert_eq!(h.next().await["method"], "session/cancel");
    wait_for_queue(&h, 1).await;
    h.hub.send_gate.released.notify_one();
    assert_eq!(turn.await.unwrap().unwrap()["stopReason"], "cancelled");

    // The agent never gets the first message: the next prompt it sees is the edit.
    let request = h.next().await;
    assert_eq!(request["method"], "session/prompt");
    assert_eq!(
        prompt_text(&request),
        [crate::session::EDITED_LINE, "Deploy to staging"]
    );
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    edit.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_cancel_before_sending_stops_only_the_turn_it_was_for_after_a_new_link() {
    let mut h = Harness::ready().await;
    let first = Uuid::new_v4();
    h.hub.send_gate.on.store(true, Ordering::SeqCst);
    let _turn = h.prompt_as(first, "Deploy to production");
    h.hub.send_gate.reached.notified().await;
    h.hub.send_gate.on.store(false, Ordering::SeqCst);
    let edit = h.edit(first, Uuid::new_v4(), "Deploy to staging");
    assert_eq!(h.next().await["method"], "session/cancel");
    wait_for_queue(&h, 1).await;

    // The link goes before the stopped turn is sent, and the next one takes what waits.
    h.drop_link().await;
    h.relink(Vec::new()).await;
    h.hub.send_gate.released.notify_one();

    // The edit is sent on the new link, not taken for the stopped turn.
    let request = h.next().await;
    assert_eq!(request["method"], "session/prompt");
    assert!(all_text(&request).contains(&"Deploy to staging".to_owned()));
    assert!(!all_text(&request).contains(&"Deploy to production".to_owned()));
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    edit.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_message_while_the_pod_is_not_ready_asks_it_to_try_preparing_again_now() {
    let mut h = Harness::starting().await;
    let _prompt = h.prompt("Are you there?");
    let asked = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(ToSupervisor::RetryLaunch) = h.to_agent.recv().await {
                return;
            }
        }
    })
    .await;
    assert!(asked.is_ok(), "the supervisor wasn't asked to try again");

    // Once the agent is up, a message runs, asking nothing of the supervisor.
    let mut h = Harness::ready().await;
    h.agent.set_up();
    let _prompt = h.prompt("Hello");
    h.next().await;
    while let Ok(message) = h.to_agent.try_recv() {
        assert!(!matches!(message, ToSupervisor::RetryLaunch));
    }
}

#[tokio::test]
async fn a_supervisor_is_asked_for_a_fresh_launch_only_until_its_agent_is_up() {
    let mut h = Harness::starting().await;
    h.hub.retry_launch(h.id).await;
    assert!(matches!(
        h.to_agent.try_recv(),
        Ok(ToSupervisor::RetryLaunch)
    ));

    h.agent.set_up();
    h.hub.retry_launch(h.id).await;
    assert!(h.to_agent.try_recv().is_err());
}

#[tokio::test(start_paused = true)]
async fn when_the_agent_was_last_heard_from_is_shown_to_half_a_minute() {
    let mut h = Harness::ready().await;
    let start: chrono::DateTime<chrono::Utc> = START.parse().unwrap();
    let heard = |h: &Harness| h.hub.live_fields(h.id).heard_at;
    let at = |seconds: i64| Some(event_time(start + chrono::TimeDelta::seconds(seconds)));
    let thought = agent_update(
        json!({"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": "Hmm."}}),
    );

    // A turn starts its quiet afresh, however long ago the agent was last heard from.
    h.hub.set_now(start + chrono::TimeDelta::hours(2));
    let turn = h.prompt("Build it");
    let request = h.next().await;
    assert_eq!(heard(&h), at(7200));

    // Word from the agent moves it on, but only once what was shown is half a minute old.
    h.hub.set_now(start + chrono::TimeDelta::seconds(7210));
    from_agent(&h.hub, h.id, &h.agent, thought.clone()).await;
    assert_eq!(heard(&h), at(7200));
    h.hub.set_now(start + chrono::TimeDelta::seconds(7240));
    from_agent(&h.hub, h.id, &h.agent, thought.clone()).await;
    assert_eq!(heard(&h), at(7240));
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    assert_eq!(shown(&h).await.heard_at, at(7240), "stored as it's pushed");

    // The link coming back with the same turn open isn't word from the agent: its quiet goes on.
    h.hub.set_now(start + chrono::TimeDelta::seconds(7500));
    let (tx, to_agent) = mpsc::unbounded_channel();
    h.agent = Arc::new(AgentConn::new(tx));
    h.to_agent = to_agent;
    h.hub.attach_agent(h.id, h.agent.clone()).await;
    h.hub
        .adopt_agent(h.id, &h.agent, running(vec![request.clone()]))
        .await;
    assert_eq!(heard(&h), at(7240));

    // A command the agent runs is word from it too: it waits on the command.
    h.hub.set_now(start + chrono::TimeDelta::seconds(7600));
    h.hub.set_commands(h.id, &h.agent, 1, Vec::new()).await;
    assert_eq!(heard(&h), at(7600));
    h.hub.set_now(start + chrono::TimeDelta::seconds(8000));
    h.hub.set_commands(h.id, &h.agent, 0, Vec::new()).await;
    assert_eq!(heard(&h), at(8000));

    // Silence isn't: it stays where the agent was last heard from.
    h.hub.set_now(start + chrono::TimeDelta::seconds(9000));
    h.hub.set_commands(h.id, &h.agent, 0, Vec::new()).await;
    assert_eq!(heard(&h), at(8000));
    // The prompt the user sent waits under the old link; the turn goes on under the new one.
    drop(turn);
}

#[tokio::test]
async fn the_owner_restarts_an_agent_in_its_turn_and_it_carries_on_with_it_told_why() {
    let mut h = Harness::ready().await;
    assert_eq!(
        h.hub.restart_turn(h.id, "restarted".into()).await,
        Err("no turn is running".into())
    );
    let restarted = |h: &mut Harness| {
        let mut asked = false;
        while let Ok(message) = h.to_agent.try_recv() {
            asked |= matches!(message, ToSupervisor::RestartInTurn);
        }
        asked
    };
    let turn = h.prompt("Build it");
    h.next().await;
    assert!(
        h.hub.restart_turn(h.id, "restarted".into()).await.is_err(),
        "a supervisor that can't restart its agent isn't asked to"
    );
    h.agent.allow_restart();
    assert!(
        h.hub.restart_turn(h.id, "restarted".into()).await.is_err(),
        "nor one that restarts it without looking for its commands first, as before 2026-12-10"
    );
    h.agent.allow_restart_in_turn();
    assert!(
        h.hub.restart_turn(h.id, "restarted".into()).await.is_err(),
        "nor one that hasn't said none of its commands run"
    );
    h.hub.set_commands(h.id, &h.agent, 1, Vec::new()).await;
    assert!(
        h.hub.restart_turn(h.id, "restarted".into()).await.is_err(),
        "nor one whose commands run, which would go on beside the next agent"
    );
    assert!(!restarted(&mut h));
    h.hub.set_commands(h.id, &h.agent, 0, Vec::new()).await;
    assert!(
        h.hub.restart_turn(h.id, "restarted".into()).await.is_err(),
        "nor one whose turn started just now, before the agent said anything"
    );
    let thought = agent_update(
        json!({"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": "Hmm."}}),
    );
    from_agent(&h.hub, h.id, &h.agent, thought).await;
    assert!(
        h.hub.restart_turn(h.id, "restarted".into()).await.is_err(),
        "nor one heard from just now, whose count may not have the command it started yet"
    );
    h.hub.set_now(
        START.parse::<chrono::DateTime<chrono::Utc>>().unwrap() + chrono::TimeDelta::seconds(30),
    );

    assert_eq!(h.hub.restart_turn(h.id, "restarted".into()).await, Ok(()));
    assert!(
        restarted(&mut h),
        "the supervisor wasn't asked to restart the agent"
    );

    // A command started since the count: the supervisor keeps the agent and says so, and the notice is dropped.
    h.hub.restart_refused(h.id, &h.agent, 1, Vec::new()).await;
    assert_eq!(h.hub.take_restart_notice(h.id).await, None);
    assert_eq!(h.hub.commands(h.id).await, Some(1));
    h.hub
        .set_restart_notice(h.id, "the runtime restarted".into())
        .await;
    h.hub.restart_refused(h.id, &h.agent, 2, Vec::new()).await;
    assert_eq!(
        h.hub.take_restart_notice(h.id).await.as_deref(),
        Some("the runtime restarted"),
        "a runtime restart's notice isn't the owner's, which the supervisor refused"
    );
    h.hub.set_commands(h.id, &h.agent, 0, Vec::new()).await;
    h.hub.set_now(
        START.parse::<chrono::DateTime<chrono::Utc>>().unwrap() + chrono::TimeDelta::seconds(60),
    );
    assert_eq!(h.hub.restart_turn(h.id, "restarted".into()).await, Ok(()));
    assert!(restarted(&mut h));
    // A count of commands alone, as one sent before the request for a command that has ended since, isn't a refusal:
    // the supervisor restarts the agent, which is told why.
    h.hub.set_commands(h.id, &h.agent, 1, Vec::new()).await;
    h.hub.set_commands(h.id, &h.agent, 0, Vec::new()).await;

    // The supervisor ends the link; the next launches the agent afresh, which is told why (as the link does) and gets
    // the turn's message again.
    h.hub.detach_agent(h.id, &h.agent).await;
    let (tx, to_agent) = mpsc::unbounded_channel();
    h.agent = Arc::new(AgentConn::new(tx));
    h.to_agent = to_agent;
    h.hub.attach_agent(h.id, h.agent.clone()).await;
    let notice = h.hub.take_restart_notice(h.id).await.unwrap();
    h.hub.notify(h.id, notice).await;
    h.agent_ready().await;
    let request = h.next().await;
    let text = prompt_text(&request);
    assert!(text.contains(&"Build it".to_owned()), "{text:?}");
    assert!(text.contains(&"restarted".to_owned()), "{text:?}");
    drop(turn);
}

/// The hub's blob store, a new one in memory if it has none.
fn blobs(hub: &Hub) -> Arc<dyn BlobStore> {
    let mut blobs = hub.blobs.lock().unwrap();
    blobs
        .get_or_insert_with(|| Arc::new(sloppod_contracts::blob::Memory::default()))
        .clone()
}

/// Keeps a file uploaded to the harness's session, as the API would, and gives the block a prompt links it with.
async fn uploaded(h: &Harness, name: &str, content: &[u8]) -> (Uuid, Value) {
    let upload = Uuid::new_v4();
    blobs(&h.hub)
        .put(&BlobKey::upload(upload), content.to_vec())
        .await
        .unwrap();
    let path = format!("/workspace/home/uploads/{name}");
    h.store.uploads.lock().unwrap().insert(
        upload,
        (
            h.id,
            sloppod_db::uploads::Stored {
                file_name: name.into(),
                path: path.clone(),
                written: false,
            },
        ),
    );
    let block = json!({"type": "resource_link", "uri": format!("file://{path}"), "name": name,
                       "mimeType": "text/plain", "size": content.len(), "_meta": {"sloppod": {"upload": upload}}});
    (upload, block)
}

/// The next thing sent to the pod, whatever it is.
async fn next_to_pod(to_agent: &mut mpsc::UnboundedReceiver<ToSupervisor>) -> ToSupervisor {
    tokio::time::timeout(Duration::from_secs(5), to_agent.recv())
        .await
        .expect("nothing was sent to the pod")
        .expect("the link closed")
}

/// Takes the pieces of an upload sent to the pod, as a supervisor does, until the last; its id, name and content.
async fn receive_upload(
    to_agent: &mut mpsc::UnboundedReceiver<ToSupervisor>,
) -> (Uuid, String, Vec<u8>) {
    use base64::Engine;
    let mut content = Vec::new();
    loop {
        match next_to_pod(to_agent).await {
            ToSupervisor::Upload {
                id,
                name,
                offset,
                content_b64,
                last,
            } => {
                assert_eq!(offset, content.len() as u64);
                content.extend(
                    base64::engine::general_purpose::STANDARD
                        .decode(content_b64)
                        .unwrap(),
                );
                if last {
                    return (id, name, content);
                }
            }
            ToSupervisor::Acp { message } => {
                panic!("the agent heard {message} before the file was written")
            }
            _ => {}
        }
    }
}

fn prompt_links(request: &Value) -> Vec<Value> {
    request["params"]["prompt"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|b| b["type"] == "resource_link")
        .cloned()
        .collect()
}

#[tokio::test]
async fn an_uploaded_file_is_written_before_the_prompt_linking_it_reaches_the_agent() {
    let mut h = Harness::ready().await;
    h.agent.allow_uploads();
    let content: Vec<u8> = (0..(3 << 20) + 7).map(|i| (i % 251) as u8).collect();
    let (upload, link) = uploaded(&h, "data.bin", &content).await;
    let (hub, id) = (h.hub.clone(), h.id);
    let params = json!({"sessionId": id, "prompt": [{"type": "text", "text": "Read it"}, link]});
    let turn = tokio::spawn(async move { hub.prompt(id, params).await });

    let (sent, name, received) = receive_upload(&mut h.to_agent).await;
    assert_eq!((sent, name.as_str()), (upload, "data.bin"));
    assert_eq!(received, content, "in pieces, all of it");
    // The supervisor found the name taken and wrote it under another.
    h.agent.upload_written(
        upload,
        Some("/workspace/home/uploads/data-2.bin".into()),
        None,
    );

    let request = h.next().await;
    assert_eq!(request["method"], "session/prompt");
    let links = prompt_links(&request);
    assert_eq!(links[0]["uri"], "file:///workspace/home/uploads/data-2.bin");
    assert_eq!(links[0]["name"], "data.bin");
    // Written once: its content isn't kept any more.
    let kept = h.store.uploads.lock().unwrap()[&upload].1.clone();
    assert!(kept.written);
    assert_eq!(
        blobs(&h.hub).get(&BlobKey::upload(upload)).await.unwrap(),
        None
    );
    assert_eq!(kept.path, "/workspace/home/uploads/data-2.bin");
    // The user's message keeps the link, for the UI to show, and nothing of the file.
    let recorded: Vec<Value> = h
        .store
        .updates(h.id)
        .into_iter()
        .filter(|u| {
            u["sessionUpdate"] == "user_message_chunk" && u["content"]["type"] == "resource_link"
        })
        .collect();
    assert_eq!(recorded.len(), 1);
    assert_eq!(
        recorded[0]["content"]["_meta"]["sloppod"]["upload"],
        upload.to_string()
    );
    assert!(
        !serde_json::to_string(&h.store.updates(h.id))
            .unwrap()
            .contains("data-2"),
        "recorded as sent"
    );
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    turn.await.unwrap().unwrap();

    // A later message linking it again doesn't send it again.
    let (hub, id) = (h.hub.clone(), h.id);
    let again = json!({"sessionId": id, "prompt": [links[0].clone()]});
    tokio::spawn(async move { hub.prompt(id, again).await });
    let request = h.next().await;
    assert_eq!(
        prompt_links(&request)[0]["uri"],
        "file:///workspace/home/uploads/data-2.bin"
    );
}

#[tokio::test]
async fn a_file_queued_while_the_pod_is_down_is_written_once_it_is_up_even_after_a_restart() {
    let mut h = Harness::starting().await;
    let (upload, link) = uploaded(&h, "notes.txt", b"remember this").await;
    let (hub, id) = (h.hub.clone(), h.id);
    let params = json!({"sessionId": id, "prompt": [{"type": "text", "text": "Read it"}, link]});
    tokio::spawn(async move { hub.prompt(id, params).await });
    for _ in 0..100 {
        if !h
            .store
            .queues
            .lock()
            .unwrap()
            .get(&h.id)
            .is_none_or(Vec::is_empty)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    while let Ok(sent) = h.to_agent.try_recv() {
        match sent {
            ToSupervisor::Upload { .. } => panic!("a file went to a pod that isn't up"),
            ToSupervisor::Acp { message } => assert_ne!(
                message["method"], "session/prompt",
                "a prompt went to a pod that isn't up"
            ),
            _ => {}
        }
    }

    // The runtime restarts: the queue and the file are in the store, and a new link brings the agent up.
    let hub = Arc::new(Hub::new(h.store.clone()));
    hub.set_blobs(blobs(&h.hub));
    hub.set_now(START.parse().unwrap());
    hub.restore_queues().await.unwrap();
    let (tx, mut to_agent) = mpsc::unbounded_channel();
    let agent = Arc::new(AgentConn::new(tx));
    agent.allow_uploads();
    hub.attach_agent(h.id, agent.clone()).await;
    hub.agent_ready(h.id, &agent, "agent-session".into(), json!({}), None)
        .await;

    let (sent, name, content) = receive_upload(&mut to_agent).await;
    assert_eq!(
        (sent, name.as_str(), content.as_slice()),
        (upload, "notes.txt", &b"remember this"[..])
    );
    agent.upload_written(
        upload,
        Some("/workspace/home/uploads/notes.txt".into()),
        None,
    );
    let request = next_prompt(&mut to_agent).await;
    assert_eq!(prompt_text(&request)[0], "Read it");
    assert_eq!(
        prompt_links(&request)[0]["uri"],
        "file:///workspace/home/uploads/notes.txt"
    );
}

#[tokio::test]
async fn a_link_that_goes_while_a_file_is_written_keeps_the_prompt_for_the_next() {
    let mut h = Harness::ready().await;
    h.agent.allow_uploads();
    let (upload, link) = uploaded(&h, "a.txt", b"x").await;
    let (hub, id) = (h.hub.clone(), h.id);
    let params = json!({"sessionId": id, "prompt": [link]});
    let turn = tokio::spawn(async move { hub.prompt(id, params).await });
    receive_upload(&mut h.to_agent).await;
    h.agent.close();
    h.hub.detach_agent(h.id, &h.agent).await;
    assert!(turn.await.unwrap().is_err(), "it waits for the next link");

    let (tx, mut to_agent) = mpsc::unbounded_channel();
    let agent = Arc::new(AgentConn::new(tx));
    agent.allow_uploads();
    h.hub.attach_agent(h.id, agent.clone()).await;
    h.hub
        .agent_ready(h.id, &agent, "agent-session".into(), json!({}), None)
        .await;
    let (sent, _, _) = receive_upload(&mut to_agent).await;
    assert_eq!(sent, upload, "sent again on the new link");
    agent.upload_written(upload, Some("/workspace/home/uploads/a.txt".into()), None);
    let request = next_prompt(&mut to_agent).await;
    assert_eq!(prompt_links(&request).len(), 1);
}

#[tokio::test]
async fn a_pod_that_cant_take_files_hears_which_didnt_arrive_and_the_log_says_why() {
    let mut h = Harness::ready().await;
    let (_, link) = uploaded(&h, "report.pdf", b"%PDF").await;
    let (hub, id) = (h.hub.clone(), h.id);
    let params =
        json!({"sessionId": id, "prompt": [{"type": "text", "text": "Summarise it"}, link]});
    tokio::spawn(async move { hub.prompt(id, params).await });
    let request = h.next().await;
    assert!(prompt_links(&request).is_empty());
    let text = prompt_text(&request);
    assert_eq!(text[0], "Summarise it");
    assert!(
        text[1].starts_with(
            "sloppod: the user attached report.pdf, but it couldn't be put in your workspace: "
        ),
        "{text:?}"
    );
    let notice = h
        .store
        .updates(h.id)
        .into_iter()
        .find(|u| u["_meta"]["sloppod"]["notice"] == true)
        .expect("a notice in the log");
    assert_eq!(
        notice["_meta"]["sloppod"]["summary"],
        "report.pdf didn't reach the session's workspace"
    );
}

#[tokio::test]
async fn a_first_message_whose_file_was_being_written_when_the_link_went_is_kept_for_the_next() {
    let mut h = Harness::starting().await;
    h.agent.allow_uploads();
    let (upload, link) = uploaded(&h, "brief.md", b"# Brief").await;
    let first = vec![json!({"type": "text", "text": "Start here"}), link];
    h.store
        .pending_prompts
        .lock()
        .unwrap()
        .insert(h.id, first.clone());
    h.hub
        .agent_ready(
            h.id,
            &h.agent,
            "agent-session".into(),
            json!({}),
            Some(first.clone()),
        )
        .await;
    receive_upload(&mut h.to_agent).await;
    h.agent.close();
    h.hub.detach_agent(h.id, &h.agent).await;
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
    assert!(
        h.store.cleared_prompts.lock().unwrap().is_empty(),
        "the first message is still stored"
    );

    let (tx, mut to_agent) = mpsc::unbounded_channel();
    let agent = Arc::new(AgentConn::new(tx));
    agent.allow_uploads();
    h.hub.attach_agent(h.id, agent.clone()).await;
    let pending = h.store.pending_prompt(h.id).await.unwrap();
    h.hub
        .agent_ready(h.id, &agent, "agent-session".into(), json!({}), pending)
        .await;
    let (sent, _, _) = receive_upload(&mut to_agent).await;
    assert_eq!(sent, upload);
    agent.upload_written(
        upload,
        Some("/workspace/home/uploads/brief.md".into()),
        None,
    );
    let request = next_prompt(&mut to_agent).await;
    assert_eq!(prompt_text(&request)[0], "Start here");
    assert_eq!(
        prompt_links(&request)[0]["uri"],
        "file:///workspace/home/uploads/brief.md"
    );
    assert_eq!(*h.store.cleared_prompts.lock().unwrap(), [h.id]);
}

#[tokio::test]
async fn a_file_linked_by_a_prompt_and_a_steer_at_once_is_written_once() {
    let mut h = Harness::ready().await;
    h.agent.allow_uploads();
    let (upload, link) = uploaded(&h, "shared.txt", b"both").await;
    let (hub, id) = (h.hub.clone(), h.id);
    let params = json!({"sessionId": id, "prompt": [link.clone()]});
    tokio::spawn(async move { hub.prompt(id, params).await });
    receive_upload(&mut h.to_agent).await;
    // A steer linking the same file while it's being written waits for that write rather than starting another.
    let (hub, id) = (h.hub.clone(), h.id);
    let steer = json!({"sessionId": id, "prompt": [link]});
    tokio::spawn(async move { hub.steer(id, steer).await });
    tokio::time::sleep(Duration::from_millis(50)).await;
    h.agent.upload_written(
        upload,
        Some("/workspace/home/uploads/shared.txt".into()),
        None,
    );
    let mut uploads = 0;
    let mut sent = Vec::new();
    while sent.len() < 2 {
        match next_to_pod(&mut h.to_agent).await {
            ToSupervisor::Upload { .. } => uploads += 1,
            ToSupervisor::Acp { message } if message.get("method").is_some() => sent.push(message),
            _ => {}
        }
    }
    assert_eq!(uploads, 0, "written once");
    for request in &sent {
        assert_eq!(
            prompt_links(request)[0]["uri"],
            "file:///workspace/home/uploads/shared.txt"
        );
    }
}

#[tokio::test]
async fn a_first_message_and_one_queued_behind_it_both_wait_for_a_link_that_went_mid_write() {
    let mut h = Harness::starting().await;
    h.agent.allow_uploads();
    let (first_upload, first_link) = uploaded(&h, "brief.md", b"# Brief").await;
    let (second_upload, second_link) = uploaded(&h, "data.csv", b"a,b").await;
    let first = vec![json!({"type": "text", "text": "Start here"}), first_link];
    h.store
        .pending_prompts
        .lock()
        .unwrap()
        .insert(h.id, first.clone());
    let (hub, id) = (h.hub.clone(), h.id);
    let queued =
        json!({"sessionId": id, "prompt": [{"type": "text", "text": "And this"}, second_link]});
    tokio::spawn(async move { hub.prompt(id, queued).await });
    for _ in 0..100 {
        if !h
            .store
            .queues
            .lock()
            .unwrap()
            .get(&h.id)
            .is_none_or(Vec::is_empty)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    h.hub
        .agent_ready(
            h.id,
            &h.agent,
            "agent-session".into(),
            json!({}),
            Some(first),
        )
        .await;
    let (sent, _, _) = receive_upload(&mut h.to_agent).await;
    assert_eq!(sent, first_upload);
    h.agent.upload_written(
        first_upload,
        Some("/workspace/home/uploads/brief.md".into()),
        None,
    );
    let (sent, _, _) = receive_upload(&mut h.to_agent).await;
    assert_eq!(sent, second_upload);
    h.agent.close();
    h.hub.detach_agent(h.id, &h.agent).await;
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
    assert!(
        h.store.cleared_prompts.lock().unwrap().is_empty(),
        "the first message is still stored"
    );

    let (tx, mut to_agent) = mpsc::unbounded_channel();
    let agent = Arc::new(AgentConn::new(tx));
    agent.allow_uploads();
    h.hub.attach_agent(h.id, agent.clone()).await;
    let pending = h.store.pending_prompt(h.id).await.unwrap();
    h.hub
        .agent_ready(h.id, &agent, "agent-session".into(), json!({}), pending)
        .await;
    // The first file is written already; only the second goes again.
    let (sent, _, _) = receive_upload(&mut to_agent).await;
    assert_eq!(sent, second_upload);
    agent.upload_written(
        second_upload,
        Some("/workspace/home/uploads/data.csv".into()),
        None,
    );
    let request = next_prompt(&mut to_agent).await;
    let text = prompt_text(&request);
    assert!(
        text.contains(&"Start here".to_owned()) && text.contains(&"And this".to_owned()),
        "{text:?}"
    );
    let uris: Vec<Value> = prompt_links(&request)
        .iter()
        .map(|l| l["uri"].clone())
        .collect();
    assert_eq!(
        uris,
        [
            json!("file:///workspace/home/uploads/brief.md"),
            json!("file:///workspace/home/uploads/data.csv")
        ]
    );
}

#[tokio::test]
async fn stop_while_a_first_messages_file_is_written_keeps_it_from_the_agent_and_runs_what_waits_behind_it()
 {
    let mut h = Harness::starting().await;
    h.agent.allow_uploads();
    let (upload, link) = uploaded(&h, "brief.md", b"# Brief").await;
    let (_, second) = uploaded(&h, "data.csv", b"a,b").await;
    let first = vec![json!({"type": "text", "text": "Start here"}), link, second];
    h.store
        .pending_prompts
        .lock()
        .unwrap()
        .insert(h.id, first.clone());
    h.hub
        .agent_ready(
            h.id,
            &h.agent,
            "agent-session".into(),
            json!({}),
            Some(first),
        )
        .await;
    receive_upload(&mut h.to_agent).await;
    // Working while its file is written, so UIs offer Stop.
    assert_eq!(h.phase().await, "working");
    // A follow-up sent meanwhile waits behind the first turn, and runs once that ends stopped.
    let follow_up = h.prompt("And then this");
    wait_for_queue(&h, 1).await;
    h.hub.cancel(h.id, "test").await;
    h.agent.upload_written(
        upload,
        Some("/workspace/home/uploads/brief.md".into()),
        None,
    );
    // The file after the one in flight isn't sent once stopped.
    let prompt = loop {
        match next_to_pod(&mut h.to_agent).await {
            ToSupervisor::Upload { name, .. } => panic!("{name} was sent after Stop"),
            ToSupervisor::Acp { message } if message["method"] == "session/prompt" => {
                break message;
            }
            _ => {}
        }
    };
    let sent = prompt["params"]["prompt"].to_string();
    assert!(sent.contains("And then this"), "{sent}");
    assert!(
        !sent.contains("Start here"),
        "the stopped first message was sent: {sent}"
    );
    assert_eq!(*h.store.cleared_prompts.lock().unwrap(), [h.id]);
    h.respond(&prompt, json!({"stopReason": "end_turn"})).await;
    assert_eq!(follow_up.await.unwrap().unwrap()["stopReason"], "end_turn");
}

/// A hub that is one of the runtime's replicas (ADR 38), as `replica`, over `store`, with session `id` in it.
fn replica_hub(store: &Arc<MemoryStore>, replica: Uuid) -> Arc<Hub> {
    let hub = Arc::new(Hub::new(store.clone()));
    hub.set_now(START.parse().unwrap());
    hub.set_replica(replica);
    hub
}

fn chunk(text: &str) -> Value {
    json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}})
}

#[tokio::test]
async fn a_hub_claims_a_session_as_it_first_writes_it() {
    let store = Arc::new(MemoryStore::default());
    let id = Uuid::new_v4();
    store.add_session(SessionRow::for_test(id, "dev"));
    let a = Uuid::new_v4();
    let hub = replica_hub(&store, a);
    hub.record(id, chunk("hi")).await;
    assert_eq!(store.owners.lock().unwrap()[&id], (Some(a), 1));
    // Its later writes go under the lease it has.
    hub.save_phase(id, Phase::Idle).await.unwrap();
    hub.record(id, chunk(" there")).await;
    assert_eq!(store.owners.lock().unwrap()[&id], (Some(a), 1));
    assert_eq!(store.updates(id).len(), 2);
}

#[tokio::test]
async fn a_write_under_a_lease_another_replica_took_drops_the_session() {
    let store = Arc::new(MemoryStore::default());
    let id = Uuid::new_v4();
    store.add_session(SessionRow::for_test(id, "dev"));
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    let hub = replica_hub(&store, a);
    hub.claim(id).await.unwrap();
    let (tx, _to_agent) = mpsc::unbounded_channel();
    let agent = Arc::new(AgentConn::new(tx));
    hub.attach_agent(id, agent.clone()).await;
    let mut ui = hub.subscribe(id);
    hub.record(id, chunk("mine")).await;
    assert!(matches!(
        ui.recv().await,
        Ok(UiEvent::Notification { seq: Some(1), .. })
    ));

    // Another replica takes the session over, as one whose supervisor linked there would.
    assert_eq!(store.take_over_session(id, b).await.unwrap(), Some(2));
    hub.record(id, chunk("not mine")).await;
    assert_eq!(
        store.updates(id).len(),
        1,
        "nothing is written under the stale lease"
    );
    assert_eq!(hub.entries(), 0, "the session is dropped here");
    // Its UIs' stream ends, and its link is dropped, so its supervisor connects again.
    let ended = tokio::time::timeout(Duration::from_secs(5), ui.recv())
        .await
        .unwrap();
    assert!(matches!(
        ended,
        Err(tokio::sync::broadcast::error::RecvError::Closed)
    ));
    tokio::time::timeout(Duration::from_secs(5), agent.link_dropped())
        .await
        .unwrap();
    assert!(agent.is_closed());

    // A write doesn't take it back before what it left is loaded; its supervisor linking again does, as the only
    // runtime would, since nothing forwards to the owner yet.
    assert!(hub.save_phase(id, Phase::Idle).await.is_err());
    hub.claim(id).await.unwrap();
    hub.save_phase(id, Phase::Idle).await.unwrap();
    assert_eq!(store.owners.lock().unwrap()[&id], (Some(a), 3));
}

#[tokio::test]
async fn a_queue_and_a_phase_written_under_a_stale_lease_are_not_kept() {
    let h = Harness::ready().await;
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    // The harness's hub isn't a replica; this one is, over the same store.
    let hub = replica_hub(&h.store, a);
    hub.claim(h.id).await.unwrap();
    h.store.take_over_session(h.id, b).await.unwrap();
    assert!(hub.save_phase(h.id, Phase::Parked).await.is_err());
    assert_ne!(
        h.store.get_session(h.id).await.unwrap().unwrap().phase(),
        Phase::Parked
    );
    // A notice queued for its absent agent isn't kept either: the queue the store has stays the new owner's.
    let hub = replica_hub(&h.store, a);
    hub.claim(h.id).await.unwrap();
    h.store.take_over_session(h.id, b).await.unwrap();
    hub.notify_info(h.id, "news".into()).await;
    assert!(h.store.queues().await.unwrap().is_empty());
}

#[tokio::test]
async fn claiming_a_session_loads_what_it_left_in_the_store() {
    let store = Arc::new(MemoryStore::default());
    let id = Uuid::new_v4();
    let mut row = SessionRow::for_test(id, "dev");
    row.phase = Phase::Parked;
    store.add_session(row);
    let queued = json!({"id": Uuid::new_v4(), "blocks": [{"type": "text", "text": "left behind"}]});
    store.save_queue(id, &[queued], None).await.unwrap();
    store
        .save_question(
            id,
            Uuid::new_v4(),
            &json!([{"question": "Which?", "options": [{"label": "A"}, {"label": "B"}]}]),
        )
        .await
        .unwrap();
    let woken = Arc::new(std::sync::Mutex::new(0));
    let hub = replica_hub(&store, Uuid::new_v4());
    {
        let woken = woken.clone();
        hub.set_waker(Arc::new(move |_, _| {
            *woken.lock().unwrap() += 1;
            Box::pin(async { Ok(()) })
        }));
    }
    hub.claim(id).await.unwrap();
    let replay = hub.replay(id).await.unwrap();
    assert_eq!(
        replay.queue["params"]["messages"].as_array().unwrap().len(),
        1
    );
    assert_eq!(replay.permissions.len(), 1, "its question is asked again");
    assert_eq!(
        *woken.lock().unwrap(),
        1,
        "a parked session is woken for its queue"
    );

    // Claimed again by the entry that holds it, it loads nothing twice.
    hub.claim(id).await.unwrap();
    let replay = hub.replay(id).await.unwrap();
    assert_eq!(
        replay.queue["params"]["messages"].as_array().unwrap().len(),
        1
    );
    assert_eq!(replay.permissions.len(), 1);
}

#[tokio::test]
async fn a_dropped_quiet_session_releases_its_lease() {
    let store = Arc::new(MemoryStore::default());
    let id = Uuid::new_v4();
    store.add_session(SessionRow::for_test(id, "dev"));
    let a = Uuid::new_v4();
    let hub = replica_hub(&store, a);
    hub.save_phase(id, Phase::Idle).await.unwrap();
    assert_eq!(hub.drop_quiet(Duration::ZERO), 1);
    tokio::time::timeout(Duration::from_secs(5), async {
        while store.owners.lock().unwrap()[&id].0.is_some() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    // The next entry claims it afresh.
    hub.save_phase(id, Phase::Idle).await.unwrap();
    assert_eq!(store.owners.lock().unwrap()[&id], (Some(a), 2));
}

/// A replica hub with session `id` claimed and a news notice kept in its queue, its agent linked but not up.
async fn claimed_with_a_queue(store: &Arc<MemoryStore>, id: Uuid) -> (Arc<Hub>, Arc<AgentConn>) {
    store.add_session(SessionRow::for_test(id, "dev"));
    let hub = replica_hub(store, Uuid::new_v4());
    hub.set_waker(Arc::new(|_, _| Box::pin(async { Ok(()) })));
    hub.claim(id).await.unwrap();
    let (tx, _to_agent) = mpsc::unbounded_channel();
    let agent = Arc::new(AgentConn::new(tx));
    hub.attach_agent(id, agent.clone()).await;
    hub.notify(id, "news".into()).await;
    assert_eq!(store.queues().await.unwrap().len(), 1);
    (hub, agent)
}

#[tokio::test]
async fn an_entry_made_after_its_session_was_dropped_loads_it_before_writing() {
    let store = Arc::new(MemoryStore::default());
    let id = Uuid::new_v4();
    let (hub, _agent) = claimed_with_a_queue(&store, id).await;
    let kept = store.queues().await.unwrap();
    store.take_over_session(id, Uuid::new_v4()).await.unwrap();
    hub.record(id, chunk("stale")).await;
    assert_eq!(hub.entries(), 0);
    // A UI following it makes an entry, which doesn't claim the session by writing over what it left.
    let _ui = hub.subscribe(id);
    hub.notify(id, "more news".into()).await;
    assert_eq!(store.queues().await.unwrap(), kept);
    // A link claims it, and its entry loads what it left, ahead of what came since.
    hub.claim(id).await.unwrap();
    hub.notify(id, "later news".into()).await;
    let kept_now = store.queues().await.unwrap();
    assert_eq!(
        kept_now[0].1.len(),
        kept[0].1.len() + 2,
        "what it left, what came since and the latest"
    );
}

#[tokio::test]
async fn a_prompt_whose_admission_finds_the_lease_lost_is_refused_and_not_logged() {
    let store = Arc::new(MemoryStore::default());
    let id = Uuid::new_v4();
    store.add_session(SessionRow::for_test(id, "dev"));
    let hub = replica_hub(&store, Uuid::new_v4());
    hub.set_waker(Arc::new(|_, _| Box::pin(async { Ok(()) })));
    hub.claim(id).await.unwrap();
    store.take_over_session(id, Uuid::new_v4()).await.unwrap();
    let message = Uuid::new_v4();
    let prompt = json!({"sessionId": id, "prompt": [{"type": "text", "text": "hello"}], "_meta": {"sloppod": {"messageId": message}}});
    let refused = hub.prompt(id, prompt).await;
    assert!(refused.is_err());
    assert!(!store.has_message(id, message).await.unwrap());
    assert!(store.queues().await.unwrap().is_empty());
}
#[tokio::test]
async fn a_hub_that_steps_down_writes_nothing_until_it_recovers_and_keeps_what_it_held() {
    let store = Arc::new(MemoryStore::default());
    let id = Uuid::new_v4();
    let (hub, agent) = claimed_with_a_queue(&store, id).await;
    let kept = store.queues().await.unwrap();
    let mut ui = hub.subscribe(id);
    assert_eq!(hub.step_down(), 1);
    // Its link is dropped and its UIs' streams end.
    tokio::time::timeout(Duration::from_secs(5), agent.link_dropped())
        .await
        .unwrap();
    let ended = tokio::time::timeout(Duration::from_secs(5), ui.recv())
        .await
        .unwrap();
    assert!(matches!(
        ended,
        Err(tokio::sync::broadcast::error::RecvError::Closed)
    ));
    // The dropped link's handler cleans up as for any link that goes.
    hub.detach_agent(id, &agent).await;
    // Nothing claims or writes the session meanwhile: not a link, nor a write.
    assert!(hub.claim(id).await.is_err());
    hub.record(id, chunk("late")).await;
    assert!(store.updates(id).iter().all(|u| u != &chunk("late")));
    assert_eq!(
        store.queues().await.unwrap(),
        kept,
        "what it left stays as it was"
    );

    hub.recover().await;
    // The entry kept its queue: a notice after it queues behind it.
    hub.notify(id, "more news".into()).await;
    assert_eq!(store.queues().await.unwrap()[0].1.len(), 2);
    assert_eq!(
        store.owners.lock().unwrap()[&id].1,
        2,
        "claimed again, as nobody claimed it since"
    );
}

#[tokio::test]
async fn a_reconnect_and_a_second_claim_together_load_a_dropped_session_once() {
    let store = Arc::new(MemoryStore::default());
    let id = Uuid::new_v4();
    let (hub, _agent) = claimed_with_a_queue(&store, id).await;
    let kept = store.queues().await.unwrap();
    store.take_over_session(id, Uuid::new_v4()).await.unwrap();
    hub.record(id, chunk("stale")).await;
    assert_eq!(hub.entries(), 0);
    let (first, second) = tokio::join!(hub.claim(id), hub.claim(id));
    first.unwrap();
    second.unwrap();
    assert_eq!(
        store.queues().await.unwrap(),
        kept,
        "loaded once, not twice"
    );
}

#[tokio::test]
async fn a_hub_that_recovers_after_another_replica_took_a_session_writes_nothing_over_it() {
    let store = Arc::new(MemoryStore::default());
    let id = Uuid::new_v4();
    let (hub, _agent) = claimed_with_a_queue(&store, id).await;
    hub.step_down();
    // Meanwhile another replica takes the session and keeps a queue of its own.
    store.take_over_session(id, Uuid::new_v4()).await.unwrap();
    let theirs = vec![json!({"id": null, "blocks": [{"type": "text", "text": "theirs"}]})];
    store.save_queue(id, &theirs, None).await.unwrap();
    hub.recover().await;
    // Its next write finds the lease stale: the entry goes, and what the other replica kept stays.
    hub.notify(id, "stale news".into()).await;
    assert_eq!(store.queues().await.unwrap(), [(id, theirs)]);
}

#[tokio::test]
async fn a_hub_whose_leases_lapsed_while_it_was_stepped_down_keeps_its_sessions_when_nobody_took_them()
 {
    let store = Arc::new(MemoryStore::default());
    let id = Uuid::new_v4();
    let (hub, _agent) = claimed_with_a_queue(&store, id).await;
    let replica = store.owners.lock().unwrap()[&id].0;
    hub.step_down();
    // Its heartbeat came back late, which dropped its leases.
    store.owners.lock().unwrap().get_mut(&id).unwrap().0 = None;
    hub.recover().await;
    assert_eq!(store.owners.lock().unwrap()[&id], (replica, 2));
    hub.notify(id, "more news".into()).await;
    assert_eq!(
        store.queues().await.unwrap()[0].1.len(),
        2,
        "it kept its queue"
    );
}

#[tokio::test]
async fn a_prompt_while_the_hub_is_stepped_down_is_refused_and_not_kept() {
    let store = Arc::new(MemoryStore::default());
    let id = Uuid::new_v4();
    let (hub, _agent) = claimed_with_a_queue(&store, id).await;
    hub.step_down();
    let prompt = json!({"sessionId": id, "prompt": [{"type": "text", "text": "hello"}]});
    assert!(hub.prompt(id, prompt).await.is_err());
    hub.recover().await;
    hub.notify(id, "more news".into()).await;
    assert_eq!(
        store.queues().await.unwrap()[0].1.len(),
        2,
        "the refused prompt isn't queued"
    );
}

#[tokio::test]
async fn a_failed_claim_after_a_step_down_is_tried_again_before_the_next_write() {
    let store = Arc::new(MemoryStore::default());
    let id = Uuid::new_v4();
    let (hub, _agent) = claimed_with_a_queue(&store, id).await;
    let replica = store.owners.lock().unwrap()[&id].0;
    hub.step_down();
    // Its heartbeat came back late, which dropped its leases, and the database fails its claims for a while.
    store.owners.lock().unwrap().get_mut(&id).unwrap().0 = None;
    store
        .fail_reclaims
        .store(true, std::sync::atomic::Ordering::SeqCst);
    hub.recover().await;
    store
        .fail_reclaims
        .store(false, std::sync::atomic::Ordering::SeqCst);
    hub.notify(id, "more news".into()).await;
    assert_eq!(store.owners.lock().unwrap()[&id], (replica, 2));
    assert_eq!(hub.entries(), 1, "the entry stays");
    assert_eq!(
        store.queues().await.unwrap()[0].1.len(),
        2,
        "it kept its queue, and the notice queued behind it"
    );
}

#[tokio::test]
async fn a_prompt_to_an_unclaimed_session_while_the_hub_is_stepped_down_is_refused_and_not_kept() {
    let store = Arc::new(MemoryStore::default());
    let id = Uuid::new_v4();
    store.add_session(SessionRow::for_test(id, "dev"));
    let hub = replica_hub(&store, Uuid::new_v4());
    hub.set_waker(Arc::new(|_, _| Box::pin(async { Ok(()) })));
    hub.step_down();
    let prompt = json!({"sessionId": id, "prompt": [{"type": "text", "text": "hello"}]});
    assert!(hub.prompt(id, prompt).await.is_err());
    hub.recover().await;
    hub.notify(id, "news".into()).await;
    assert_eq!(
        store.queues().await.unwrap()[0].1.len(),
        1,
        "the refused prompt isn't queued in memory either"
    );
}

/// A peer link that only carries calls, made by `F`.
struct Calls<F>(F);

impl<F> crate::handle::PeerLink for Calls<F>
where
    F: Fn(
            crate::handle::Peer,
            Uuid,
            crate::handle::Call,
        )
            -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value, RpcError>> + Send>>
        + Send
        + Sync,
{
    fn call(
        &self,
        peer: crate::handle::Peer,
        session: Uuid,
        call: crate::handle::Call,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value, RpcError>> + Send>> {
        (self.0)(peer, session, call)
    }

    fn subscribe(
        &self,
        _: crate::handle::Peer,
        _: Uuid,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<crate::handle::Subscription, RpcError>> + Send>,
    > {
        Box::pin(async { Err(RpcError::internal(anyhow::anyhow!("no subscriptions here"))) })
    }
}

/// Hub `edge` sends calls on sessions another replica owns to `owner`, as the peer link does (ADR 38).
fn linked(edge: &Arc<Hub>, owner: &Arc<Hub>) {
    let owner = Arc::downgrade(owner);
    edge.set_peers(Arc::new(Calls(move |_, id, call| {
        let owner = owner.upgrade().expect("owner");
        Box::pin(async move { owner.serve(id, call).await })
            as std::pin::Pin<Box<dyn std::future::Future<Output = _> + Send>>
    })));
}

#[tokio::test]
async fn the_owner_restarts_an_agent_in_its_turn_asked_on_another_replica() {
    let mut h = Harness::ready().await;
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    h.hub.set_replica(a);
    h.hub.claim(h.id).await.unwrap();
    let edge = replica_hub(&h.store, b);
    linked(&edge, &h.hub);
    let turn = h.prompt("Build it");
    h.next().await;
    h.agent.allow_restart();
    h.agent.allow_restart_in_turn();
    h.hub.set_commands(h.id, &h.agent, 0, Vec::new()).await;
    h.hub.set_now(
        START.parse::<chrono::DateTime<chrono::Utc>>().unwrap() + chrono::TimeDelta::seconds(30),
    );

    // The edge has no turn of the session's; the owner, which has, restarts its agent.
    assert_eq!(edge.restart_turn(h.id, "restarted".into()).await, Ok(()));
    let mut asked = false;
    while let Ok(message) = h.to_agent.try_recv() {
        asked |= matches!(message, ToSupervisor::RestartInTurn);
    }
    assert!(
        asked,
        "the owner's supervisor wasn't asked to restart the agent"
    );
    assert_eq!(edge.entries(), 0, "the edge holds nothing of the session");
    drop(turn);
}

#[tokio::test]
async fn a_call_that_comes_while_a_claim_loads_the_session_waits_for_the_load() {
    let store = Arc::new(MemoryStore::default());
    let id = Uuid::new_v4();
    store.add_session(SessionRow::for_test(id, "dev"));
    // The replica that held it last kept a message, which loading it wakes the session for.
    store.queues.lock().unwrap().insert(
        id,
        vec![json!({"id": Uuid::new_v4(), "blocks": [{"type": "text", "text": "Kept elsewhere"}], "notice": false, "seq": 1})],
    );
    let hub = replica_hub(&store, Uuid::new_v4());
    hub.set_peers(Arc::new(Calls(|_, _, _| {
        Box::pin(async {
            panic!("nobody else owns the session");
            #[allow(unreachable_code)]
            Ok(Value::Null)
        }) as std::pin::Pin<Box<dyn std::future::Future<Output = _> + Send>>
    })));
    let (reached, release) = (
        Arc::new(tokio::sync::Notify::new()),
        Arc::new(tokio::sync::Notify::new()),
    );
    let (r, l) = (reached.clone(), release.clone());
    hub.set_waker(Arc::new(move |_, why| {
        let (r, l) = (r.clone(), l.clone());
        Box::pin(async move {
            // Only the load's wake for the message it put back is held up.
            if why == WakeFor::Message {
                r.notify_one();
                l.notified().await;
            }
            Ok(())
        })
    }));

    let first = tokio::spawn({
        let hub = hub.clone();
        async move { hub.notify(id, "sloppod: first".into()).await }
    });
    reached.notified().await;
    let second = tokio::spawn({
        let hub = hub.clone();
        async move { hub.notify_info(id, "sloppod: second".into()).await }
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!second.is_finished(), "a call ran before the load ended");
    release.notify_one();
    assert!(first.await.unwrap());
    assert!(
        second.await.unwrap(),
        "the second call's notice wasn't kept"
    );

    let kept: Vec<String> = store.queues.lock().unwrap()[&id]
        .iter()
        .map(|q| {
            q["blocks"][0]["text"]
                .as_str()
                .unwrap_or_default()
                .to_owned()
        })
        .collect();
    assert_eq!(kept.len(), 3, "{kept:?}");
    assert_eq!(
        kept.iter().filter(|t| t.contains("second")).count(),
        1,
        "{kept:?}"
    );
    assert_eq!(
        kept.iter().filter(|t| t.contains("Kept elsewhere")).count(),
        1,
        "{kept:?}"
    );
}

/// The jobs that decide from sessions' live state go over the sessions their replica owns (ADR 38's class 1): not
/// another replica's, nor one nobody owns; a hub that is no replica owns them all, as one runtime does.
#[tokio::test]
async fn a_job_goes_over_only_the_sessions_its_replica_owns() {
    let store = Arc::new(MemoryStore::default());
    let [mine, theirs, nobodys] = [(); 3].map(|_| {
        let id = Uuid::new_v4();
        store.add_session(SessionRow::for_test(id, "dev"));
        id
    });
    let a = replica_hub(&store, Uuid::new_v4());
    let b = replica_hub(&store, Uuid::new_v4());
    a.claim(mine).await.unwrap();
    b.claim(theirs).await.unwrap();

    let all = vec![mine, theirs, nobodys];
    assert_eq!(a.owned(all.clone(), |s| *s).await, [mine]);
    assert_eq!(b.owned(all.clone(), |s| *s).await, [theirs]);
    assert_eq!(a.entries(), 1, "looking holds nothing of the others");
    let single = Arc::new(Hub::new(store.clone()));
    assert_eq!(single.owned(all.clone(), |s| *s).await, all);

    // Taken over by another replica, it's that one's once this one finds out, as its next write does.
    b.claim(mine).await.unwrap();
    a.set_phase(mine, Phase::Idle).await;
    assert!(!a.owns(mine).await);
    assert_eq!(b.owned(all, |s| *s).await, [mine, theirs]);
}

/// The sweep claims a session nobody owns (ADR 38's class 2), loading what it left, such as its wait for its usage
/// limit; another replica's it leaves alone, holding nothing of it.
#[tokio::test]
async fn the_sweep_claims_a_session_nobody_owns_and_loads_what_it_left() {
    let store = Arc::new(MemoryStore::default());
    let id = Uuid::new_v4();
    let until: chrono::DateTime<chrono::Utc> = "2026-10-27T20:00:00Z".parse().unwrap();
    let mut row = SessionRow::for_test(id, "dev");
    row.limited_until = Some(until);
    store.add_session(row);
    // Released by the replica that held it last.
    store.owners.lock().unwrap().insert(id, (None, 3));
    let (a, b) = (
        replica_hub(&store, Uuid::new_v4()),
        replica_hub(&store, Uuid::new_v4()),
    );

    assert!(a.claim_unowned(id).await.unwrap());
    assert!(a.owns(id).await);
    assert_eq!(a.limited_until(id).await, Some(until));
    assert!(a.claim_unowned(id).await.unwrap(), "its own already");

    assert!(
        !b.claim_unowned(id).await.unwrap(),
        "another replica owns it"
    );
    assert!(!b.owns(id).await);
    assert_eq!(b.entries(), 0);
}

/// A wait for a usage limit carries on only where the session is owned (ADR 38): a replica that lost the session
/// leaves the reset to the one that claimed it, which loaded the wait.
#[tokio::test(start_paused = true)]
async fn a_usage_limit_resets_only_on_the_replica_that_owns_the_session() {
    let store = Arc::new(MemoryStore::default());
    let id = Uuid::new_v4();
    let until =
        START.parse::<chrono::DateTime<chrono::Utc>>().unwrap() + chrono::TimeDelta::seconds(60);
    let mut row = SessionRow::for_test(id, "dev");
    row.limited_until = Some(until);
    store.add_session(row);
    let a = replica_hub(&store, Uuid::new_v4());
    a.claim(id).await.unwrap();
    // Another replica takes it over, and `a` finds out at its next write.
    let b = replica_hub(&store, Uuid::new_v4());
    b.claim(id).await.unwrap();
    a.set_phase(id, Phase::Idle).await;
    assert_eq!(a.entries(), 0);

    tokio::time::sleep(std::time::Duration::from_secs(120)).await;
    assert_eq!(
        a.entries(),
        0,
        "the replica that lost it carried the wait on"
    );
    assert_eq!(b.limited_until(id).await, None, "the owner carried it on");
}

/// A claim whose load fails lets the lease go (ADR 38), so the next sweep, here or on another replica, claims and loads
/// the session again rather than finding it owned and passing it by.
#[tokio::test]
async fn a_claim_whose_load_fails_lets_the_session_go() {
    let store = Arc::new(MemoryStore::default());
    let id = Uuid::new_v4();
    store.add_session(SessionRow::for_test(id, "dev"));
    store.owners.lock().unwrap().insert(id, (None, 3));
    let a = replica_hub(&store, Uuid::new_v4());
    store
        .fail_reading_questions
        .store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(a.claim_unowned(id).await.is_err());
    assert_eq!(store.owners.lock().unwrap()[&id].0, None, "released");
    assert!(!a.owns(id).await);
    assert_eq!(a.entries(), 0);

    store
        .fail_reading_questions
        .store(false, std::sync::atomic::Ordering::SeqCst);
    assert!(a.claim_unowned(id).await.unwrap());
    assert!(a.owns(id).await);
}

#[tokio::test]
async fn a_hand_off_waits_for_a_turn_answered_on_the_old_link_to_let_go_of_what_it_carried() {
    let mut h = Harness::starting().await;
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    h.hub.set_replica(a);
    h.store.replicas.lock().unwrap().extend([a, b]);
    h.agent.allow_redirect();
    h.agent.set_up();
    h.agent.set_attachable();
    h.hub.claim(h.id).await.unwrap();
    h.agent_ready().await;
    let turn = h.prompt("Once only");
    let request = h.next().await;
    assert_eq!(prompt_text(&request), ["Once only"]);

    h.hub.answer_gate.on.store(true, Ordering::SeqCst);
    h.hub.drain();
    let handing = {
        let hub = h.hub.clone();
        tokio::spawn(async move {
            let until = tokio::time::Instant::now() + Duration::from_secs(20);
            hub.hand_off_all(|_| Some("http://b".into()), until).await
        })
    };
    loop {
        let message = tokio::time::timeout(Duration::from_secs(5), h.to_agent.recv())
            .await
            .expect("the supervisor was sent no redirect")
            .expect("the link closed");
        if matches!(message, ToSupervisor::Redirect { .. }) {
            break;
        }
    }
    // The agent answered the turn just before the supervisor read the redirect, and the link closes straight after,
    // before the turn has stored how it ended.
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    h.hub.answer_gate.reached.notified().await;
    h.hub.answer_gate.on.store(false, Ordering::SeqCst);
    h.drop_link().await;
    drop(crate::agent::LinkOver(h.agent.clone()));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!handing.is_finished(), "the hand-off waits for the turn");
    assert_eq!(h.store.owners.lock().unwrap()[&h.id].0, Some(a));

    h.hub.answer_gate.released.notify_one();
    let handed = handing.await.unwrap();
    assert_eq!(handed.handed, 1);
    assert_eq!(h.store.owners.lock().unwrap()[&h.id].0, Some(b));
    // Nothing is kept for the next owner to send the agent again: its supervisor has no request open for it.
    assert!(kept_texts(&h).await.is_empty());
    assert_eq!(turn.await.unwrap().unwrap()["stopReason"], "end_turn");
}

#[tokio::test]
async fn a_hand_off_keeps_a_session_whose_answered_turn_is_slow_to_store_its_end() {
    let mut h = Harness::starting().await;
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    h.hub.set_replica(a);
    h.store.replicas.lock().unwrap().extend([a, b]);
    h.agent.allow_redirect();
    h.agent.set_up();
    h.agent.set_attachable();
    h.hub.claim(h.id).await.unwrap();
    h.agent_ready().await;
    let turn = h.prompt("Once only");
    let request = h.next().await;

    h.hub.answer_gate.on.store(true, Ordering::SeqCst);
    h.hub.drain();
    let handing = {
        let hub = h.hub.clone();
        tokio::spawn(async move {
            let until = tokio::time::Instant::now() + Duration::from_secs(20);
            hub.hand_off_all(|_| Some("http://b".into()), until).await
        })
    };
    loop {
        let message = tokio::time::timeout(Duration::from_secs(5), h.to_agent.recv())
            .await
            .expect("the supervisor was sent no redirect")
            .expect("the link closed");
        if matches!(message, ToSupervisor::Redirect { .. }) {
            break;
        }
    }
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    h.hub.answer_gate.reached.notified().await;
    h.hub.answer_gate.on.store(false, Ordering::SeqCst);
    h.drop_link().await;
    drop(crate::agent::LinkOver(h.agent.clone()));
    // The turn doesn't store its end in time: the session stays, under the lease it had.
    let handed = handing.await.unwrap();
    assert_eq!((handed.handed, handed.kept), (0, 1));
    assert_eq!(h.store.owners.lock().unwrap()[&h.id].0, Some(a));
    // And the turn lets go of what it carried under it once it does, leaving nothing to run again.
    h.hub.answer_gate.released.notify_one();
    assert_eq!(turn.await.unwrap().unwrap()["stopReason"], "end_turn");
    assert!(kept_texts(&h).await.is_empty());
}

#[tokio::test]
async fn a_hand_off_waits_for_a_steer_answered_on_the_old_link_to_let_go_of_what_it_carried() {
    let mut h = Harness::starting().await;
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    h.hub.set_replica(a);
    h.store.replicas.lock().unwrap().extend([a, b]);
    h.agent.allow_redirect();
    h.agent.set_up();
    h.agent.set_attachable();
    h.hub.claim(h.id).await.unwrap();
    h.agent_ready().await;
    let first = h.prompt("First");
    let first_request = h.next().await;
    let _second = h.prompt("Steered in");
    let queued = wait_for_queue(&h, 1).await;
    let (hub, id) = (h.hub.clone(), h.id);
    let qid = queued[0].clone();
    let _steer = tokio::spawn(async move { hub.steer_queued(id, json!({"id": qid})).await });
    let steering = h.next().await;
    assert_eq!(steering["method"], "_session/steering");
    // The turn it was steered into ends first, so only the steer is left to settle.
    h.respond(&first_request, json!({"stopReason": "end_turn"}))
        .await;
    first.await.unwrap().unwrap();

    h.hub.answer_gate.on.store(true, Ordering::SeqCst);
    h.hub.drain();
    let handing = {
        let hub = h.hub.clone();
        tokio::spawn(async move {
            let until = tokio::time::Instant::now() + Duration::from_secs(20);
            hub.hand_off_all(|_| Some("http://b".into()), until).await
        })
    };
    loop {
        let message = tokio::time::timeout(Duration::from_secs(5), h.to_agent.recv())
            .await
            .expect("the supervisor was sent no redirect")
            .expect("the link closed");
        if matches!(message, ToSupervisor::Redirect { .. }) {
            break;
        }
    }
    // The agent took the steer just before the supervisor read the redirect, and the link closes straight after.
    h.respond(&steering, json!({"outcome": "injected"})).await;
    h.hub.answer_gate.reached.notified().await;
    h.hub.answer_gate.on.store(false, Ordering::SeqCst);
    h.drop_link().await;
    drop(crate::agent::LinkOver(h.agent.clone()));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!handing.is_finished(), "the hand-off waits for the steer");

    h.hub.answer_gate.released.notify_one();
    let handed = handing.await.unwrap();
    assert_eq!(handed.handed, 1);
    assert!(kept_texts(&h).await.is_empty());
}

#[tokio::test]
async fn a_hand_off_ends_the_agents_work_without_a_prompt_here() {
    let mut h = Harness::starting().await;
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    h.hub.set_replica(a);
    h.store.replicas.lock().unwrap().extend([a, b]);
    h.agent.allow_redirect();
    h.agent.set_up();
    h.agent.set_attachable();
    h.hub.claim(h.id).await.unwrap();
    h.agent_ready().await;
    let (traces, exporter) = crate::traces::Traces::in_memory();
    h.hub.set_traces(traces);
    let say = json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "On it."}});
    from_agent(&h.hub, h.id, &h.agent, agent_update(say)).await;

    h.hub.drain();
    let handing = {
        let hub = h.hub.clone();
        tokio::spawn(async move {
            let until = tokio::time::Instant::now() + Duration::from_secs(20);
            hub.hand_off_all(|_| Some("http://b".into()), until).await
        })
    };
    loop {
        let message = tokio::time::timeout(Duration::from_secs(5), h.to_agent.recv())
            .await
            .expect("the supervisor was sent no redirect")
            .expect("the link closed");
        if matches!(message, ToSupervisor::Redirect { .. }) {
            break;
        }
    }
    h.drop_link().await;
    drop(crate::agent::LinkOver(h.agent.clone()));
    assert_eq!(handing.await.unwrap().handed, 1);
    let background = background_spans(&exporter).await;
    assert_eq!(background.len(), 1);
    assert!(
        background[0]
            .attributes
            .contains(&opentelemetry::KeyValue::new(
                "sloppod.agent.background.end",
                "handed_off"
            ))
    );
}

#[tokio::test]
async fn a_session_whose_state_is_busy_holds_up_no_other_sessions_hand_off() {
    let store = Arc::new(MemoryStore::default());
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    store.replicas.lock().unwrap().extend([a, b]);
    let hub = replica_hub(&store, a);
    let (busy, free) = (Uuid::new_v4(), Uuid::new_v4());
    for id in [busy, free] {
        store.add_session(SessionRow::for_test(id, "dev"));
        hub.claim(id).await.unwrap();
    }
    // Something holds one session's state through the deadline.
    let _held = hub.live(busy).hold_state().await;
    hub.drain();
    let until = tokio::time::Instant::now() + Duration::from_millis(300);
    let handed = hub.hand_off_all(|_| Some("http://b".into()), until).await;
    assert_eq!((handed.released, handed.kept), (1, 1));
    assert_eq!(store.owners.lock().unwrap()[&free].0, None, "released");
    assert_eq!(store.owners.lock().unwrap()[&busy].0, Some(a), "kept");
}

#[tokio::test]
async fn a_hand_off_keeps_a_session_whose_old_link_is_still_busy() {
    let h = Harness::starting().await;
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    h.hub.set_replica(a);
    h.store.replicas.lock().unwrap().extend([a, b]);
    h.agent.allow_redirect();
    h.agent.set_up();
    h.agent.set_attachable();
    h.hub.claim(h.id).await.unwrap();
    h.agent_ready().await;
    h.hub.drain();
    // The old link's handler never finishes: it may be writing what the supervisor sent before the redirect.
    let until = tokio::time::Instant::now() + Duration::from_secs(20);
    let handed = h.hub.hand_off_all(|_| Some("http://b".into()), until).await;
    assert_eq!((handed.handed, handed.kept), (0, 1));
    assert!(h.agent.is_closed(), "the link is dropped");
    assert_eq!(
        h.store.owners.lock().unwrap()[&h.id].0,
        Some(a),
        "the lease stays"
    );
}

#[tokio::test]
async fn a_hand_off_keeps_a_session_whose_agent_is_still_starting() {
    let mut h = Harness::starting().await;
    let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
    h.hub.set_replica(a);
    h.store.replicas.lock().unwrap().extend([a, b]);
    h.agent.allow_redirect();
    // The supervisor started the agent, which the runtime is still initializing: it hasn't been sent `AgentReady`, so
    // a redirected supervisor would start the agent over.
    h.agent.set_up();
    h.hub.claim(h.id).await.unwrap();
    h.hub.drain();
    let until = tokio::time::Instant::now() + Duration::from_secs(20);
    let handed = h.hub.hand_off_all(|_| Some("http://b".into()), until).await;
    assert_eq!((handed.handed, handed.kept), (0, 1));
    while let Ok(sent) = h.to_agent.try_recv() {
        assert!(
            !matches!(sent, ToSupervisor::Redirect { .. }),
            "no redirect"
        );
    }
    assert!(!h.agent.is_closed(), "the link stays");

    // Once `AgentReady` is queued, a redirect comes behind it.
    h.agent.ready(AgentReady {
        agent_session_id: "agent-session".into(),
        capabilities: json!({}),
        mcp_servers: None,
        missing: Vec::new(),
    });
    assert!(h.agent.attachable());
    assert!(h.agent.redirect("http://b".into()));
    assert!(matches!(
        h.to_agent.try_recv(),
        Ok(ToSupervisor::AgentReady(_))
    ));
    assert!(matches!(
        h.to_agent.try_recv(),
        Ok(ToSupervisor::Redirect { .. })
    ));
}

#[tokio::test]
async fn nothing_is_sent_on_a_link_after_its_redirect() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let agent = AgentConn::new(tx);
    agent.allow_redirect();
    assert!(agent.redirect("http://b".into()));
    assert!(agent.redirected());
    assert!(matches!(rx.try_recv(), Ok(ToSupervisor::Redirect { .. })));
    // Refused rather than queued behind the redirect, where the link's writer would drop it: a request is answered at
    // once as on a link that went.
    assert!(!agent.notify("session/cancel", json!({})));
    let (_, answer) = agent.send_request("session/prompt", json!({}));
    assert!(answer.await.unwrap_err().is_disconnected());
    let ran = agent
        .run(
            vec!["true".into()],
            Vec::new(),
            String::new(),
            Duration::from_secs(1),
        )
        .await;
    assert!(ran.is_err());
    assert!(rx.try_recv().is_err(), "nothing queued after the redirect");
}

/// An enforcer that records what each write did, in order, by any replica.
#[derive(Default)]
struct Recording(std::sync::Mutex<Vec<&'static str>>);

#[async_trait::async_trait]
impl sloppod_contracts::Enforcer for Recording {
    fn manifest(&self) -> sloppod_contracts::Manifest {
        sloppod_contracts::Manifest::builtin("recording")
    }

    async fn apply(&self, _: &sloppod_contracts::EgressSpec) -> sloppod_contracts::Result<()> {
        self.0.lock().unwrap().push("apply");
        Ok(())
    }

    async fn release(
        &self,
        _: &str,
        _: &std::collections::BTreeMap<String, String>,
    ) -> sloppod_contracts::Result<()> {
        self.0.lock().unwrap().push("release");
        Ok(())
    }

    async fn remove(&self, _: &str) -> sloppod_contracts::Result<()> {
        self.0.lock().unwrap().push("remove");
        Ok(())
    }
}

/// Two replicas' hubs on one database, each with its own transition locks, and a parked session.
async fn two_replicas(db: &sqlx::PgPool) -> (Arc<Hub>, Arc<Hub>, Uuid) {
    let id = sloppod_db::test_util::session(db, "dev").await;
    sloppod_db::db::set_phase(db, id, Phase::Parked)
        .await
        .unwrap();
    let hub = || Arc::new(Hub::new(Arc::new(sloppod_db::store::PgStore(db.clone()))));
    (hub(), hub(), id)
}

/// Wakes the session on `hub`, placing it as the runtime does: its egress applied, then its pod.
fn wake_applying(hub: &Arc<Hub>, enforcer: &Arc<Recording>, id: Uuid) -> JoinHandle<()> {
    let (hub, enforcer) = (hub.clone(), enforcer.clone());
    tokio::spawn(async move {
        let placing = hub.clone();
        hub.wake(id, || async move {
            let spec = |row: SessionRow| async move { Ok(egress_spec(&row)) };
            assert!(placing.apply_egress(id, &*enforcer, spec).await?);
            Ok(())
        })
        .await
        .unwrap()
    })
}

/// Waits, up to a few seconds, until a connection to the test's database waits for an advisory lock.
async fn waiting_for_a_lock(db: &sqlx::PgPool) {
    let waiting = async {
        loop {
            let (n,): (i64,) = sqlx::query_as(
                "select count(*) from pg_locks where locktype = 'advisory' and not granted \
                 and database = (select oid from pg_database where datname = current_database())",
            )
            .fetch_one(db)
            .await
            .unwrap();
            if n > 0 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(10), waiting)
        .await
        .expect("nothing waited for the egress lock");
}

#[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
async fn a_wake_on_another_replica_decides_on_what_a_sweep_left(db: sqlx::PgPool) {
    let (waking, sweeping, id) = two_replicas(&db).await;
    let (read, go_on) = (
        Arc::new(tokio::sync::Notify::new()),
        Arc::new(tokio::sync::Notify::new()),
    );
    let archive = tokio::spawn({
        let (db, read, go_on) = (db.clone(), read.clone(), go_on.clone());
        async move {
            sweeping
                .while_parked_held(id, |_, _egress| async move {
                    read.notify_one();
                    go_on.notified().await;
                    sloppod_db::db::set_archived(&db, id).await?;
                    Ok(())
                })
                .await
                .unwrap()
        }
    });
    read.notified().await;

    // A wake that only an unarchived session may have, as a preview's does, asked for while it's being archived.
    let woken = tokio::spawn({
        let hub = waking.clone();
        async move {
            hub.wake_if(
                id,
                |row| row.archived_at.is_none(),
                || async { panic!("an archived session was placed") },
            )
            .await
            .unwrap()
        }
    });
    waiting_for_a_lock(&db).await;
    go_on.notify_one();
    assert_eq!(archive.await.unwrap(), Some(()));
    woken.await.unwrap();
    let row = sloppod_db::db::get_session(&db, id).await.unwrap().unwrap();
    assert_eq!(row.phase(), Phase::Parked);
}

#[sqlx::test(migrator = "sloppod_db::db::MIGRATOR")]
async fn a_sweep_on_another_replica_cant_undo_a_wake(db: sqlx::PgPool) {
    let (waking, sweeping, id) = two_replicas(&db).await;
    let enforcer = Arc::new(Recording::default());
    let (read, go_on) = (
        Arc::new(tokio::sync::Notify::new()),
        Arc::new(tokio::sync::Notify::new()),
    );

    // The sweep reads the session as parked, and its removal comes only once the wake has had every chance to start.
    let sweep = tokio::spawn({
        let (enforcer, read, go_on) = (enforcer.clone(), read.clone(), go_on.clone());
        async move {
            sweeping
                .while_parked_held(id, |_, egress| async move {
                    read.notify_one();
                    go_on.notified().await;
                    egress.remove(&*enforcer).await
                })
                .await
                .unwrap()
        }
    });
    read.notified().await;
    let woken = wake_applying(&waking, &enforcer, id);
    waiting_for_a_lock(&db).await;
    assert!(!woken.is_finished(), "the wake waits for the sweep");
    // Before it leaves parked, not only before its apply: a sweep's other removals, such as archiving's, can't land
    // on a session already being placed.
    let row = sloppod_db::db::get_session(&db, id).await.unwrap().unwrap();
    assert_eq!(row.phase(), Phase::Parked);
    go_on.notify_one();
    assert_eq!(sweep.await.unwrap(), Some(()));
    woken.await.unwrap();

    assert_eq!(*enforcer.0.lock().unwrap(), ["remove", "apply"]);
    let row = sloppod_db::db::get_session(&db, id).await.unwrap().unwrap();
    assert_eq!(row.phase(), Phase::Starting);

    // A sweep after the wake finds it isn't parked any more, and leaves its egress alone.
    let late = waking
        .while_parked_held(id, |_, egress| {
            let enforcer = enforcer.clone();
            async move { egress.remove(&*enforcer).await }
        })
        .await
        .unwrap();
    assert_eq!(late, None);
    assert_eq!(*enforcer.0.lock().unwrap(), ["remove", "apply"]);
}

/// A Stop made before the link that takes over a running turn (as when the session was handed here) cancels that turn
/// once it's taken over, and answers what the turn waits on as cancelled, as a Stop with the agent here does.
#[tokio::test]
async fn a_stop_made_before_a_turn_is_taken_over_answers_its_permission_requests() {
    let turn = json!({"jsonrpc": "2.0", "id": 7, "method": "session/prompt",
        "params": {"sessionId": "agent-session"}});
    let permission = json!({"jsonrpc": "2.0", "id": "p-1", "method": "session/request_permission", "params": {
        "sessionId": "agent-session", "toolCall": {"toolCallId": "t1"},
        "options": [{"optionId": "allow", "name": "Allow", "kind": "allow_once"}],
    }});
    let mut h = Harness::starting().await;
    h.hub.cancel(h.id, "a test").await;
    let mut running = running(vec![turn]);
    running.waiting = vec![permission];
    h.hub.adopt_agent(h.id, &h.agent, running).await;

    let (mut cancelled, mut answered) = (false, false);
    while !cancelled || !answered {
        let message = h.next().await;
        if message["method"] == "session/cancel" {
            cancelled = true;
        } else if message["id"] == "p-1" {
            assert_eq!(message["result"]["outcome"]["outcome"], "cancelled");
            answered = true;
        }
    }
}

impl Harness {
    /// The session's pod is recreated: the link drops, and a new one launches an agent afresh, which comes up.
    async fn fresh_agent(&mut self) {
        self.drop_link().await;
        let (tx, to_agent) = mpsc::unbounded_channel();
        self.agent = Arc::new(AgentConn::new(tx));
        self.to_agent = to_agent;
        self.hub.attach_agent(self.id, self.agent.clone()).await;
        self.agent_ready().await;
    }

    /// The tool call ids the log has marked failed.
    fn failed_tools(&self) -> Vec<String> {
        self.store
            .updates(self.id)
            .iter()
            .filter(|u| u["sessionUpdate"] == "tool_call_update" && u["status"] == "failed")
            .map(|u| u["toolCallId"].as_str().unwrap_or_default().to_owned())
            .collect()
    }

    /// The titles of the turn-end markers logged so far.
    fn markers(&self) -> Vec<String> {
        self.store
            .updates(self.id)
            .iter()
            .filter(|u| u["sessionUpdate"] == "notice")
            .map(|u| u["title"].as_str().unwrap_or_default().to_owned())
            .collect()
    }
}

/// The 2026-12-23 roll: a turn adopted from the replica that shut down was running a tool call when the session's pod
/// was recreated. The new agent carries on with it, told why, rather than the session sitting idle with the tool call
/// shown running.
#[tokio::test]
async fn an_adopted_turn_whose_pod_is_recreated_carries_on_in_the_new_agent() {
    let turn = json!({"jsonrpc": "2.0", "id": 7, "method": "session/prompt", "params": {"sessionId": "agent-session"}});
    let mut h = Harness::adopted(vec![turn], Vec::new()).await;
    from_agent(
        &h.hub,
        h.id,
        &h.agent,
        tool_update("tool_call", "in_progress"),
    )
    .await;

    h.fresh_agent().await;
    let request = h.next().await;
    assert_eq!(request["method"], "session/prompt");
    assert_eq!(prompt_text(&request), [crate::session::CUT_OFF_NOTICE]);
    assert_eq!(h.failed_tools(), ["t1"]);
    assert_eq!(h.phase().await, "working");
    assert!(
        h.store
            .updates(h.id)
            .iter()
            .any(|u| u["content"]["text"] == crate::session::CUT_OFF_NOTICE),
        "the user sees why it carries on"
    );

    h.respond(&request, json!({"stopReason": "end_turn"})).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(h.phase().await, "idle");
}

#[tokio::test]
async fn a_turn_stopped_before_its_pod_is_recreated_ends_stopped() {
    let mut h = Harness::ready().await;
    let _turn = h.prompt("Work");
    h.next().await;
    from_agent(
        &h.hub,
        h.id,
        &h.agent,
        tool_update("tool_call", "in_progress"),
    )
    .await;
    h.hub.cancel(h.id, "a test").await;
    assert_eq!(h.next().await["method"], "session/cancel");

    // The pod goes before the agent answers the cancel.
    h.fresh_agent().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    h.agent_sent_nothing();
    assert_eq!(h.hub.turns_ended(h.id).await, (1, Some(TurnEnd::Cancelled)));
    assert_eq!(h.markers(), ["Stopped"]);
    assert_eq!(h.failed_tools(), ["t1"]);
    assert_eq!(h.phase().await, "idle");
}

#[tokio::test]
async fn a_turn_stopped_while_its_agent_was_gone_ends_stopped() {
    let mut h = Harness::ready().await;
    let _turn = h.prompt("Work");
    h.next().await;
    h.drop_link().await;
    h.hub.cancel(h.id, "a test").await;

    let (tx, to_agent) = mpsc::unbounded_channel();
    h.agent = Arc::new(AgentConn::new(tx));
    h.to_agent = to_agent;
    h.hub.attach_agent(h.id, h.agent.clone()).await;
    h.agent_ready().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    h.agent_sent_nothing();
    assert_eq!(h.hub.turns_ended(h.id).await, (1, Some(TurnEnd::Cancelled)));
    assert_eq!(h.phase().await, "idle");
}

/// The control: an agent that outlived its link still has its turn, and isn't told it lost it.
#[tokio::test]
async fn a_turn_whose_agent_outlives_its_link_isnt_cut_off() {
    let mut h = Harness::ready().await;
    let _turn = h.prompt("Work");
    let turn = h.next().await;
    from_agent(
        &h.hub,
        h.id,
        &h.agent,
        tool_update("tool_call", "in_progress"),
    )
    .await;
    h.drop_link().await;
    h.relink(vec![turn.clone()]).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    h.agent_sent_nothing();
    assert!(h.failed_tools().is_empty());
    assert_eq!(h.phase().await, "working");

    // Its link goes again once the turn has ended: a later fresh agent has nothing to carry on.
    h.respond(&turn, json!({"stopReason": "end_turn"})).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    h.fresh_agent().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    h.agent_sent_nothing();
    assert_eq!(h.phase().await, "idle");
}

#[test]
fn open_tools_are_those_the_log_leaves_running() {
    let log = [
        json!({"sessionUpdate": "tool_call", "toolCallId": "a", "status": "pending"}),
        json!({"sessionUpdate": "tool_call", "toolCallId": "b"}),
        json!({"sessionUpdate": "tool_call", "toolCallId": "c", "status": "completed"}),
        json!({"sessionUpdate": "tool_call_update", "toolCallId": "a", "status": "in_progress"}),
        json!({"sessionUpdate": "tool_call_update", "toolCallId": "b", "status": "failed"}),
        json!({"sessionUpdate": "tool_call", "toolCallId": "d", "status": "in_progress"}),
        json!({"sessionUpdate": "tool_call_update", "toolCallId": "d", "content": []}),
        json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "hi"}}),
        json!({"sessionUpdate": "tool_call_update", "toolCallId": "e", "status": "in_progress"}),
        json!({"sessionUpdate": "tool_call_update", "toolCallId": "f", "title": "no status"}),
    ];
    assert_eq!(crate::session::open_tools(log.iter()), ["a", "d", "e"]);
}

/// A Stop that comes once the new pod's link is up, while its agent is still starting, holds too.
#[tokio::test]
async fn a_turn_stopped_while_its_new_agent_starts_ends_stopped() {
    let mut h = Harness::ready().await;
    let _turn = h.prompt("Work");
    h.next().await;
    h.drop_link().await;
    let (tx, to_agent) = mpsc::unbounded_channel();
    h.agent = Arc::new(AgentConn::new(tx));
    h.to_agent = to_agent;
    h.hub.attach_agent(h.id, h.agent.clone()).await;
    h.hub.cancel(h.id, "a test").await;

    h.agent_ready().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    h.agent_sent_nothing();
    assert_eq!(h.hub.turns_ended(h.id).await, (1, Some(TurnEnd::Cancelled)));
    assert_eq!(h.phase().await, "idle");
}

/// The new pod's link can replace the old one before the old one's end is heard: the turn is cut off all the same.
#[tokio::test]
async fn a_turn_whose_link_is_replaced_before_it_ends_carries_on_in_the_new_agent() {
    let turn = json!({"jsonrpc": "2.0", "id": 7, "method": "session/prompt", "params": {"sessionId": "agent-session"}});
    let mut h = Harness::adopted(vec![turn], Vec::new()).await;
    let old = h.agent.clone();
    let (tx, to_agent) = mpsc::unbounded_channel();
    h.agent = Arc::new(AgentConn::new(tx));
    h.to_agent = to_agent;
    h.hub.attach_agent(h.id, h.agent.clone()).await;
    h.hub.detach_agent(h.id, &old).await;

    h.agent_ready().await;
    let request = h.next().await;
    assert_eq!(prompt_text(&request), [crate::session::CUT_OFF_NOTICE]);
    h.respond(&request, json!({"stopReason": "end_turn"})).await;
}
