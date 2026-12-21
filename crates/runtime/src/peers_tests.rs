//! Two of the runtime's replicas against one database, linked by the peer link (ADR 38): calls on a session made on
//! the replica that doesn't own it reach the one that does.

use std::net::IpAddr;
use std::sync::Arc;

use serde_json::json;
use sloppod_db::store::SessionStore;
use sloppod_db::{owners, replicas};
use sloppod_session::agent::RpcError;
use sloppod_session::handle::{Call, Peer};
use sloppod_session::session::Hub;
use sqlx::PgPool;
use uuid::Uuid;

use crate::peers::{self, Links, Tls};

/// One replica: its hub, serving the peer link on `ip`, and its links to the others.
struct Replica {
    id: Uuid,
    hub: Arc<Hub>,
    links: Arc<Links>,
    port: u16,
    /// The test's turn among those running at once ([`three`]), held by its first replica.
    _turn: Option<tokio::sync::OwnedSemaphorePermit>,
}

async fn replica(db: &PgPool, ca: &sloppod_enforcer::tls::Ca, ip: &str, port: u16) -> Replica {
    let id = Uuid::now_v7();
    let ip: IpAddr = ip.parse().unwrap();
    replicas::register(db, id, Some(ip)).await.unwrap();
    replicas::accept_links(db, id).await.unwrap();
    let hub = Arc::new(Hub::new(Arc::new(sloppod_db::store::PgStore(db.clone()))));
    hub.set_replica(id);
    let tls = Tls::new(ca).unwrap();
    let links = Links::new(id, port, &tls);
    hub.set_peers(links.peers());
    let listener = tokio::net::TcpListener::bind((ip, port)).await.unwrap();
    let served = hub.clone();
    tokio::spawn(peers::serve(
        listener,
        tls,
        id,
        Arc::new(move |session, call| {
            let hub = served.clone();
            Box::pin(async move { serve(hub, session, call).await })
        }),
        hub.clone(),
    ));
    Replica {
        id,
        hub,
        links,
        port,
        _turn: None,
    }
}

/// Serves a call forwarded to a replica as `peers::serve_state` does, with the runtime's own calls standing in for
/// what they do with the session's agent, which needs an `AppState`: a grant change's sends the agent its kubeconfig,
/// and a sealed secret's writes a file.
async fn serve(hub: Arc<Hub>, session: Uuid, call: Call) -> Result<serde_json::Value, RpcError> {
    match call {
        Call::FollowGrants => {
            hub.held_for_call(session).await?;
            hub.forwarded(session, || async {
                if let Some(agent) = hub.agent(session).await {
                    agent.send_kube_config(None);
                }
                Ok(serde_json::Value::Null)
            })
            .await
        }
        Call::DeliverSealed => {
            hub.held_for_call(session).await?;
            hub.forwarded(session, || async {
                let Some(agent) = hub.agent(session).await else {
                    return Ok(json!(false));
                };
                agent.write_file(Uuid::nil(), "/repo".into(), "x.enc".into(), "sealed".into());
                Ok(json!(true))
            })
            .await
        }
        call => hub.serve(session, call).await,
    }
}

/// A port free on both loopback addresses the two replicas serve on, as every replica serves the peer link on one port.
async fn port() -> u16 {
    // Tests run at once, and a port found free is free again for the next test until its replicas bind it: none is
    // given out twice, or two tests' replicas would answer for each other.
    static GIVEN: std::sync::Mutex<Vec<u16>> = std::sync::Mutex::new(Vec::new());
    loop {
        let first = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = first.local_addr().unwrap().port();
        let mut free = true;
        for ip in ["127.0.0.2", "127.0.0.3"] {
            free &= tokio::net::TcpListener::bind((ip, port)).await.is_ok();
        }
        if free && !GIVEN.lock().unwrap().contains(&port) {
            GIVEN.lock().unwrap().push(port);
            return port;
        }
    }
}

/// Replicas `a` (owning a session) and `b`, and the session.
async fn two(db: &PgPool) -> (Replica, Replica, Uuid) {
    let (a, b, _, s) = three(db).await;
    (a, b, s)
}

/// Replicas `a` (owning a session), `b` and `c`, and the session.
async fn three(db: &PgPool) -> (Replica, Replica, Replica, Uuid) {
    // Each test takes up to five of the twenty connections every `sqlx::test` in the process shares, and its replicas
    // call each other while holding some: a few at a time, or tests running at once starve each other of them.
    static TURNS: std::sync::LazyLock<Arc<tokio::sync::Semaphore>> =
        std::sync::LazyLock::new(|| Arc::new(tokio::sync::Semaphore::new(3)));
    let turn = TURNS.clone().acquire_owned().await.unwrap();
    let ca = sloppod_enforcer::tls::Ca::ephemeral().unwrap();
    let port = port().await;
    let mut a = replica(db, &ca, "127.0.0.1", port).await;
    a._turn = Some(turn);
    let b = replica(db, &ca, "127.0.0.2", port).await;
    let c = replica(db, &ca, "127.0.0.3", port).await;
    let s = sloppod_db::test_util::session(db, "dev").await;
    a.hub.claim(s).await.unwrap();
    (a, b, c, s)
}

async fn owner(db: &PgPool, s: Uuid) -> Option<Uuid> {
    owners::owner(db, s)
        .await
        .unwrap()
        .map(|(replica, _)| replica)
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_notice_given_to_the_replica_that_doesnt_own_the_session_reaches_its_owner(db: PgPool) {
    let (a, b, s) = two(&db).await;
    assert!(b.hub.notify(s, "sloppod: news from elsewhere".into()).await);

    let queue = sloppod_db::store::PgStore(db.clone())
        .queue_of(s)
        .await
        .unwrap();
    assert_eq!(queue.len(), 1, "{queue:?}");
    assert!(queue[0].to_string().contains("news from elsewhere"));
    assert_eq!(owner(&db, s).await, Some(a.id), "the owner stays the owner");
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_question_asked_and_answered_on_the_other_replica_is_the_owners(db: PgPool) {
    let (a, b, s) = two(&db).await;
    let questions = json!([{"question": "Which backoff?", "options": [{"label": "Exponential"}, {"label": "Fixed"}]}]);
    b.hub.ask(s, questions).await.unwrap();
    assert_eq!(a.hub.open_questions(s).await, 1);
    assert_eq!(b.hub.open_questions(s).await, 0);

    // The UI saw it from the owner, and answers it on the other replica.
    let (pid, _, _) = a.hub.replay(s).await.unwrap().permissions[0].clone();
    let answer = json!({"action": "accept", "content": {"question_0": "Fixed"}});
    b.hub.answer_permission(s, pid, Ok(answer), "a test").await;
    assert_eq!(a.hub.open_questions(s).await, 0);
    assert!(
        sloppod_db::store::PgStore(db.clone())
            .questions_of(s)
            .await
            .unwrap()
            .is_empty()
    );
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn an_answer_reaches_the_question_however_each_replica_numbered_it(db: PgPool) {
    let (a, b, s) = two(&db).await;
    let ask = |q: &str| json!([{"question": q, "options": [{"label": "Yes"}, {"label": "No"}]}]);
    // The owner numbers the question it keeps open second, having shown and withdrawn another.
    let gone = a.hub.ask(s, ask("Gone?")).await.unwrap();
    a.hub.withdraw_question(s, gone, "a test").await.unwrap();
    a.hub.ask(s, ask("Kept?")).await.unwrap();
    // The other replica shows it first, as its startup does with every open question, and the UI answers it there.
    b.hub.restore_questions().await.unwrap();
    let (on_a, _, _) = a.hub.replay(s).await.unwrap().permissions[0].clone();
    let (on_b, _, _) = b.hub.replay(s).await.unwrap().permissions[0].clone();
    assert_ne!(on_a, on_b);
    let answer = json!({"action": "accept", "content": {"question_0": "Yes"}});
    b.hub.answer_permission(s, on_b, Ok(answer), "a test").await;
    assert_eq!(a.hub.open_questions(s).await, 0);
}
#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_call_on_a_session_nobody_owns_claims_it_where_it_is_made(db: PgPool) {
    let (_a, b, _) = two(&db).await;
    let s = sloppod_db::test_util::session(&db, "dev").await;
    assert!(b.hub.notify(s, "sloppod: news".into()).await);
    assert_eq!(owner(&db, s).await, Some(b.id));
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_call_follows_the_session_to_its_new_owner(db: PgPool) {
    let (a, b, s) = two(&db).await;
    // A UI followed the session on the other replica, which made an entry for it there that never held it.
    b.hub.replay(s).await.unwrap();
    assert!(b.hub.notify(s, "sloppod: first".into()).await);
    // The owner dies; the other replica claims the session with the next call made there, loading what it kept.
    sqlx::query(
        "update runtime_replicas set heartbeat_at = now() - interval '21 seconds' where id = $1",
    )
    .bind(a.id)
    .execute(&db)
    .await
    .unwrap();
    assert!(b.hub.notify(s, "sloppod: second".into()).await);
    assert_eq!(owner(&db, s).await, Some(b.id));
    let queue = sloppod_db::store::PgStore(db.clone())
        .queue_of(s)
        .await
        .unwrap();
    assert_eq!(queue.len(), 2, "{queue:?}");
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_call_forwarded_to_a_replica_that_doesnt_own_the_session_is_answered_moved(db: PgPool) {
    let (a, b, s) = two(&db).await;
    let call = Call::Tell {
        text: "sloppod: news".into(),
        summary: None,
        tell: sloppod_session::handle::TellKind::Act,
        receipt: None,
    };
    let answer = b.hub.serve(s, call.clone()).await.unwrap_err();
    assert!(answer.is_moved(), "{answer:?}");
    // Over the link too: a call sent to the wrong replica is answered so, for its sender to find the owner again.
    let wrong = Peer {
        replica: b.id,
        address: "127.0.0.2".into(),
    };
    let answer = a.links.call(&wrong, s, &call).await.unwrap_err();
    assert!(answer.is_moved(), "{answer:?}");
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn only_the_runtimes_replicas_link(db: PgPool) {
    let (a, _b, s) = two(&db).await;
    // A client whose certificate another CA signed is turned away, as is a dial to an address that's another replica.
    let stranger = Links::new(
        Uuid::now_v7(),
        a.port,
        &Tls::new(&sloppod_enforcer::tls::Ca::ephemeral().unwrap()).unwrap(),
    );
    let to_a = Peer {
        replica: a.id,
        address: "127.0.0.1".into(),
    };
    let call = Call::Cancel {
        by: "a test".into(),
    };
    assert!(stranger.call(&to_a, s, &call).await.is_err());
    let not_a = Peer {
        replica: Uuid::now_v7(),
        address: "127.0.0.1".into(),
    };
    assert!(a.links.call(&not_a, s, &call).await.is_err());
}

/// Says replica `r` is dead: it hasn't written its heartbeat for longer than a lease lasts.
async fn dies(db: &PgPool, r: &Replica) {
    sqlx::query(
        "update runtime_replicas set heartbeat_at = now() - interval '21 seconds' where id = $1",
    )
    .bind(r.id)
    .execute(db)
    .await
    .unwrap();
}

/// Has replica `from` announce its claims to the others over Postgres, and `to` hear them, as the runtime's fanout
/// does, until what it gives back is dropped: its tasks hold connections, which the test's pool waits for as it closes.
async fn announce_claims(db: &PgPool, from: &Replica, to: &Replica) -> Announcing {
    let (outbox, outgoing) = sloppod_db::fanout::Outbox::new();
    from.hub.set_fanout(outbox);
    let sending = tokio::spawn(sloppod_db::fanout::send_out(db.clone(), from.id, outgoing));
    let mut listener = sloppod_db::fanout::Listener::connect(db, to.id)
        .await
        .unwrap();
    let hub = to.hub.clone();
    let hearing = tokio::spawn(async move {
        loop {
            if let sloppod_db::fanout::Heard::Signal(sloppod_db::fanout::Signal::Claimed {
                session,
            }) = listener.next().await
            {
                hub.claimed_elsewhere(session);
            }
        }
    });
    Announcing([sending, hearing])
}

/// [`announce_claims`]' tasks, stopped as it's dropped.
struct Announcing([tokio::task::JoinHandle<()>; 2]);

impl Drop for Announcing {
    fn drop(&mut self) {
        for task in &self.0 {
            task.abort();
        }
    }
}

/// A UI on replica `on` following session `s`: what it's sent, and its connection's end of it.
async fn ui(
    on: &Replica,
    s: Uuid,
) -> (
    tokio::sync::mpsc::Receiver<serde_json::Value>,
    Arc<crate::acp::Outlet>,
) {
    let (tx, rx) = tokio::sync::mpsc::channel(64);
    let (feed, _) = crate::acp::Feed::start(&on.hub, s).await.unwrap();
    let hub = on.hub.clone();
    let outlet = Arc::new(crate::acp::Outlet::new(tx));
    let following = outlet.clone();
    tokio::spawn(async move {
        following.follow(&hub, s, feed).await;
    });
    (rx, outlet)
}

fn chunk(text: &str) -> serde_json::Value {
    json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}})
}

/// The next message the UI is sent that `wanted` picks something from.
async fn next<T>(
    ui: &mut tokio::sync::mpsc::Receiver<serde_json::Value>,
    wanted: impl Fn(&serde_json::Value) -> Option<T>,
) -> T {
    let found = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let message = ui.recv().await.expect("the UI's feed ended");
            if let Some(found) = wanted(&message) {
                return found;
            }
        }
    })
    .await;
    found.expect("the UI was sent nothing it waited for")
}

/// The text of a message chunk the UI is sent.
fn chunk_text(message: &serde_json::Value) -> Option<String> {
    (message["method"] == "session/update"
        && message["params"]["update"]["sessionUpdate"] == "agent_message_chunk")
        .then(|| {
            message["params"]["update"]["content"]["text"]
                .as_str()
                .unwrap()
                .to_owned()
        })
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_ui_on_another_replica_sees_a_turns_updates_in_order_across_an_owner_change(db: PgPool) {
    let (a, b, c, s) = three(&db).await;
    let _announcing = announce_claims(&db, &c, &b).await;
    let (mut ui, _) = ui(&b, s).await;
    for text in ["1", "2", "3"] {
        a.hub.record(s, chunk(text)).await;
    }
    for want in ["1", "2", "3"] {
        assert_eq!(next(&mut ui, chunk_text).await, want);
    }
    // The owner dies, still connected; a third replica claims the session and carries on with the turn at once,
    // perhaps before the UI's replica hears of the claim.
    dies(&db, &a).await;
    c.hub.claim(s).await.unwrap();
    for text in ["4", "5"] {
        c.hub.record(s, chunk(text)).await;
    }
    // The old owner's write is fenced off, and comes to nobody.
    a.hub.record(s, chunk("stale")).await;
    c.hub.record(s, chunk("6")).await;
    for want in ["4", "5", "6"] {
        assert_eq!(next(&mut ui, chunk_text).await, want);
    }
    // Nothing comes twice or out of order after.
    c.hub.record(s, chunk("7")).await;
    assert_eq!(next(&mut ui, chunk_text).await, "7");
    assert_eq!(owner(&db, s).await, Some(c.id));
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_ui_on_another_replica_gets_the_open_questions_again_from_the_new_owner(db: PgPool) {
    let (a, b, c, s) = three(&db).await;
    let _announcing = announce_claims(&db, &c, &b).await;
    let (mut ui, outlet) = ui(&b, s).await;
    let questions = json!([{"question": "Which backoff?", "options": [{"label": "Exponential"}, {"label": "Fixed"}]}]);
    a.hub.ask(s, questions).await.unwrap();
    let request = |message: &serde_json::Value| {
        (message["method"] == "elicitation/create").then(|| message["id"].clone())
    };
    let first = next(&mut ui, request).await;
    // The request as the connection maps the UI's id for it, as an answer to it would find it now.
    let (_, old) = outlet.answered(first.as_i64().unwrap()).await.unwrap();
    dies(&db, &a).await;
    c.hub.claim(s).await.unwrap();
    // The UI drops the request as the old owner numbered it, and gets it as the new one does.
    let resolved = next(&mut ui, |message| {
        (message["method"] == "_sloppod/permission_resolved")
            .then(|| message["params"]["requestId"].clone())
    })
    .await;
    assert_eq!(resolved, first);
    let again = next(&mut ui, request).await;
    assert_ne!(again, first);
    // An answer to the old request that reaches the new owner answers nothing there: each owner numbers its own.
    let answer = json!({"action": "accept", "content": {"question_0": "Fixed"}});
    b.hub
        .answer_permission(s, old, Ok(answer.clone()), "a test")
        .await;
    assert_eq!(c.hub.open_questions(s).await, 1);
    // Answered under the new id, as the connection maps it, it closes at the new owner.
    let (_, pid) = outlet.answered(again.as_i64().unwrap()).await.unwrap();
    b.hub.answer_permission(s, pid, Ok(answer), "a test").await;
    assert_eq!(c.hub.open_questions(s).await, 0);
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_ui_on_the_old_owner_follows_the_session_to_a_replica_that_took_it_over(db: PgPool) {
    let (a, b, _, s) = three(&db).await;
    let _announcing = announce_claims(&db, &b, &a).await;
    let (mut ui, outlet) = ui(&a, s).await;
    a.hub.record(s, chunk("1")).await;
    assert_eq!(next(&mut ui, chunk_text).await, "1");
    // Another replica takes the session over, as one an old supervisor links to does; the old owner, which writes
    // nothing more, still thinks it holds it.
    b.hub.claim(s).await.unwrap();
    for text in ["2", "3"] {
        b.hub.record(s, chunk(text)).await;
    }
    for want in ["2", "3"] {
        assert_eq!(next(&mut ui, chunk_text).await, want);
    }
    // A question the new owner asks shows on the UI, and the UI's answer, given on the old owner, reaches it.
    let questions = json!([{"question": "Which backoff?", "options": [{"label": "Exponential"}, {"label": "Fixed"}]}]);
    b.hub.ask(s, questions).await.unwrap();
    let request = next(&mut ui, |message| {
        (message["method"] == "elicitation/create").then(|| message["id"].as_i64().unwrap())
    })
    .await;
    let (_, pid) = outlet.answered(request).await.unwrap();
    let answer = json!({"action": "accept", "content": {"question_0": "Fixed"}});
    a.hub.answer_permission(s, pid, Ok(answer), "a test").await;
    assert_eq!(b.hub.open_questions(s).await, 0);
}

/// A supervisor's link to a replica, as the hub has it: the agent's connection, and what it's sent.
fn link() -> (
    Arc<sloppod_session::agent::AgentConn>,
    tokio::sync::mpsc::UnboundedReceiver<sloppod_protocol::link::ToSupervisor>,
) {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let agent = Arc::new(sloppod_session::agent::AgentConn::new(tx));
    agent.allow_redirect();
    agent.set_up();
    agent.set_attachable();
    (agent, rx)
}

/// The next thing a supervisor is sent that `wanted` picks something from.
async fn sent<T>(
    to: &mut tokio::sync::mpsc::UnboundedReceiver<sloppod_protocol::link::ToSupervisor>,
    wanted: impl Fn(sloppod_protocol::link::ToSupervisor) -> Option<T>,
) -> T {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let message = to.recv().await.expect("the link closed");
            if let Some(found) = wanted(message) {
                return found;
            }
        }
    })
    .await
    .expect("the supervisor was sent nothing it waited for")
}

fn acp(message: sloppod_protocol::link::ToSupervisor) -> Option<serde_json::Value> {
    match message {
        sloppod_protocol::link::ToSupervisor::Acp { message } => Some(message),
        _ => None,
    }
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_draining_replicas_sessions_go_to_the_other_and_their_turns_carry_on(db: PgPool) {
    use sloppod_protocol::api::Phase;
    use sloppod_protocol::link::{AgentReady, RunningAgent, ToSupervisor};
    use sloppod_session::agent::from_agent;

    let (a, b, c, s) = three(&db).await;
    // `c` stops taking sessions too, so `b` is the one to hand them to.
    replicas::drain(&db, c.id).await.unwrap();
    // The session's agent is linked to `a`, its owner, and mid-turn.
    let (agent, mut to_a) = link();
    a.hub.attach_agent(s, agent.clone()).await;
    let ready = AgentReady {
        agent_session_id: "agent-session".into(),
        capabilities: json!({}),
        mcp_servers: None,
        missing: Vec::new(),
    };
    a.hub
        .agent_ready(s, &agent, ready.agent_session_id.clone(), json!({}), None)
        .await;
    let turn = {
        let hub = a.hub.clone();
        let params = json!({"sessionId": s, "prompt": [{"type": "text", "text": "Carry on"}]});
        tokio::spawn(async move { hub.prompt(s, params).await })
    };
    let request = sent(&mut to_a, |m| {
        acp(m).filter(|m| m["method"] == "session/prompt")
    })
    .await;
    // A message waits behind the turn, kept in the store.
    let next = {
        let hub = a.hub.clone();
        let params = json!({"sessionId": s, "prompt": [{"type": "text", "text": "Then this"}]});
        tokio::spawn(async move { hub.prompt(s, params).await })
    };
    let kept = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !sloppod_db::db::queues(&db)
            .await
            .unwrap()
            .iter()
            .any(|(id, queue)| *id == s && json!(queue).to_string().contains("Then this"))
        {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(kept.is_ok(), "the queued message is kept");
    // A UI on `b` follows the session already, so `b` has an entry for it that never held it.
    let _following = b.hub.subscribe(s);
    // Another it owns has no link: there's nothing live to hand over.
    let unlinked = sloppod_db::test_util::session(&db, "dev").await;
    a.hub.claim(unlinked).await.unwrap();
    // It has a notice kept for its agent, and a UI on `b` follows it.
    a.hub.notify_info(unlinked, "Kept at a".into()).await;
    let _following_unlinked = b.hub.subscribe(unlinked);

    a.hub.drain();
    replicas::drain(&db, a.id).await.unwrap();
    let handing = {
        let hub = a.hub.clone();
        tokio::spawn(async move {
            let until = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
            hub.hand_off_all(|at| Some(format!("http://{at}:8081")), until)
                .await
        })
    };
    // Its supervisor is sent to `b`. What it sent before it read that is recorded here, as the session's owner still,
    // and its link here ends, as the supervisor ends it.
    let address = sent(&mut to_a, |m| match m {
        ToSupervisor::Redirect { address } => Some(address),
        _ => None,
    })
    .await;
    assert_eq!(address, "http://127.0.0.2:8081");
    assert_eq!(
        owner(&db, s).await,
        Some(a.id),
        "the lease waits for the link"
    );
    let update = json!({"jsonrpc": "2.0", "method": "session/update", "params": {
        "sessionId": "agent-session", "update": chunk("Sent before")}});
    from_agent(&a.hub, s, &agent, update).await;
    agent.close();
    a.hub.detach_agent(s, &agent).await;
    drop(sloppod_session::agent::LinkOver(agent.clone()));
    let handed = handing.await.unwrap();
    assert_eq!(
        handed,
        sloppod_session::session::HandOffs {
            handed: 1,
            released: 1,
            kept: 0
        }
    );
    assert_eq!(owner(&db, s).await, Some(b.id));
    assert_eq!(
        owners::holder(&db, unlinked).await.unwrap(),
        Some(None),
        "released, for whoever needs it next"
    );
    // The UI's prompt on `a` is cut off with the link, as in a restart; the turn itself goes on in the agent.
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), turn).await;
    // `a` takes nothing back as it drains.
    assert!(a.hub.claim(unlinked).await.is_err());
    // `b` claims the released one and loads what it kept: its next write keeps the notice queued at `a`.
    b.hub.claim(unlinked).await.unwrap();
    b.hub.notify_info(unlinked, "Kept at b".into()).await;
    let queue = sloppod_db::db::queues(&db)
        .await
        .unwrap()
        .into_iter()
        .find(|(id, _)| *id == unlinked)
        .map(|(_, queue)| json!(queue).to_string())
        .unwrap_or_default();
    assert!(
        queue.contains("Kept at a") && queue.contains("Kept at b"),
        "{queue}"
    );

    // The supervisor links to `b`, its agent still in the turn, and `b` attaches.
    let (agent, mut to_b) = link();
    b.hub.claim(s).await.unwrap();
    b.hub.attach_agent(s, agent.clone()).await;
    b.hub
        .adopt_agent(
            s,
            &agent,
            RunningAgent {
                ready,
                open: vec![request.clone()],
                waiting: Vec::new(),
            },
        )
        .await;
    let update = json!({"jsonrpc": "2.0", "method": "session/update", "params": {
        "sessionId": "agent-session", "update": chunk("Carried on")}});
    from_agent(&b.hub, s, &agent, update).await;
    let end = json!({"jsonrpc": "2.0", "id": request["id"], "result": {"stopReason": "end_turn"}});
    from_agent(&b.hub, s, &agent, end).await;
    // `b` loaded what the session kept as it claimed it, so the message queued at `a` runs next, at `b`.
    let then = sent(&mut to_b, |m| {
        acp(m).filter(|m| m["method"] == "session/prompt" && m.to_string().contains("Then this"))
    })
    .await;
    let end = json!({"jsonrpc": "2.0", "id": then["id"], "result": {"stopReason": "end_turn"}});
    from_agent(&b.hub, s, &agent, end).await;
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), next).await;

    // The turns end at `b`, which recorded what the agent said in them.
    let ended = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            let row = sloppod_db::db::get_session(&db, s).await.unwrap().unwrap();
            if row.phase() == Phase::Idle {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await;
    assert!(ended.is_ok(), "the turn ended at its new owner");
    assert!(
        b.hub.owns(s).await && !a.hub.owns(s).await,
        "owned by `b` alone"
    );
    // A write from `a` is refused: it holds the session no longer.
    a.hub.record(s, chunk("stale")).await;
    let last = sloppod_db::db::last_event(&db, s).await.unwrap();
    let events = sloppod_db::db::events_after(&db, s, 0, last + 1, 1000)
        .await
        .unwrap();
    assert!(
        !events
            .iter()
            .any(|(_, _, payload)| payload.to_string().contains("stale"))
    );
    for (words, at) in [("Sent before", "`a`"), ("Carried on", "`b`")] {
        assert!(
            events
                .iter()
                .any(|(_, _, payload)| payload.to_string().contains(words)),
            "the agent's words in the turn are recorded at {at}"
        );
    }
}

/// What the old owner would send its supervisor after the `Redirect` is refused rather than dropped behind it (ADR 38):
/// a message queued there that a turn ending then would send is kept, and the agent gets it from the next owner.
#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_message_the_old_owner_would_send_after_the_redirect_reaches_the_agent_from_the_next(
    db: PgPool,
) {
    use sloppod_protocol::link::{AgentReady, RunningAgent, ToSupervisor};
    use sloppod_session::agent::from_agent;

    let (a, b, c, s) = three(&db).await;
    replicas::drain(&db, c.id).await.unwrap();
    let (agent, mut to_a) = link();
    a.hub.attach_agent(s, agent.clone()).await;
    let ready = AgentReady {
        agent_session_id: "agent-session".into(),
        capabilities: json!({}),
        mcp_servers: None,
        missing: Vec::new(),
    };
    a.hub
        .agent_ready(s, &agent, ready.agent_session_id.clone(), json!({}), None)
        .await;
    // Mid-turn, with a message waiting behind it.
    let turn = {
        let hub = a.hub.clone();
        let params = json!({"sessionId": s, "prompt": [{"type": "text", "text": "First"}]});
        tokio::spawn(async move { hub.prompt(s, params).await })
    };
    let request = sent(&mut to_a, |m| {
        acp(m).filter(|m| m["method"] == "session/prompt")
    })
    .await;
    let next = {
        let hub = a.hub.clone();
        let params = json!({"sessionId": s, "prompt": [{"type": "text", "text": "Behind it"}]});
        tokio::spawn(async move { hub.prompt(s, params).await })
    };
    let kept = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !sloppod_db::db::queues(&db)
            .await
            .unwrap()
            .iter()
            .any(|(id, queue)| *id == s && json!(queue).to_string().contains("Behind it"))
        {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(kept.is_ok(), "the queued message is kept");

    a.hub.drain();
    replicas::drain(&db, a.id).await.unwrap();
    let handing = {
        let hub = a.hub.clone();
        tokio::spawn(async move {
            let until = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
            hub.hand_off_all(|at| Some(format!("http://{at}:8081")), until)
                .await
        })
    };
    sent(&mut to_a, |m| {
        matches!(m, ToSupervisor::Redirect { .. }).then_some(())
    })
    .await;
    // The turn's answer was on the link before the supervisor read the redirect: the turn ends at `a`, and the message
    // behind it would be sent next, behind the redirect.
    let end = json!({"jsonrpc": "2.0", "id": request["id"], "result": {"stopReason": "end_turn"}});
    from_agent(&a.hub, s, &agent, end).await;
    turn.await.unwrap().unwrap();
    // A UI's prompt reaching `a` now isn't taken: it drains, and the UI sends it again, to the next owner.
    let params = json!({"sessionId": s, "prompt": [{"type": "text", "text": "Sent late"}]});
    let refused = a.hub.prompt(s, params).await.unwrap_err();
    assert!(
        refused.message.contains("send it again"),
        "{}",
        refused.message
    );
    // The message behind the turn isn't sent behind the redirect: it's kept for the next owner, and its sender told so.
    let unsent = tokio::time::timeout(std::time::Duration::from_secs(5), next)
        .await
        .expect("the message behind the turn waits on a link that sends nothing")
        .unwrap()
        .unwrap_err();
    assert!(unsent.message.contains("kept"), "{}", unsent.message);
    while let Ok(message) = to_a.try_recv() {
        assert!(
            acp(message).is_none(),
            "nothing is sent to the agent after the redirect"
        );
    }

    agent.close();
    a.hub.detach_agent(s, &agent).await;
    drop(sloppod_session::agent::LinkOver(agent.clone()));
    let handed = handing.await.unwrap();
    assert_eq!(handed.handed, 1);
    assert_eq!(owner(&db, s).await, Some(b.id));

    // The supervisor links to `b`, which sends the agent the message `a` kept.
    let (agent, mut to_b) = link();
    b.hub.claim(s).await.unwrap();
    b.hub.attach_agent(s, agent.clone()).await;
    b.hub
        .adopt_agent(
            s,
            &agent,
            RunningAgent {
                ready,
                open: Vec::new(),
                waiting: Vec::new(),
            },
        )
        .await;
    sent(&mut to_b, |m| {
        acp(m).filter(|m| m["method"] == "session/prompt" && m.to_string().contains("Behind it"))
    })
    .await;
}

/// A proposal changed on a replica that doesn't own its session, as one carried out there says what it waits on, reaches
/// the UI following the session on its owner.
#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_proposal_changed_on_another_replica_reaches_the_ui_on_the_owner(db: PgPool) {
    let (a, b, s) = two(&db).await;
    let (outbox, outgoing) = sloppod_db::fanout::Outbox::new();
    b.hub.set_fanout(outbox);
    let sending = tokio::spawn(sloppod_db::fanout::send_out(db.clone(), b.id, outgoing));
    let mut listener = sloppod_db::fanout::Listener::connect(&db, a.id)
        .await
        .unwrap();
    let (hub, heard_by) = (a.hub.clone(), db.clone());
    let hearing = tokio::spawn(async move {
        loop {
            if let sloppod_db::fanout::Heard::Signal(sloppod_db::fanout::Signal::Proposal { id }) =
                listener.next().await
            {
                crate::fanout::proposal_heard(&heard_by, &hub, id).await;
            }
        }
    });
    // Stopped as the test ends, so they hold none of the pool's connections past it.
    let _tasks = Announcing([sending, hearing]);
    let (mut ui, _outlet) = ui(&a, s).await;
    let row = crate::db::insert_proposal(
        &db,
        s,
        "github.pr.merge",
        sloppod_protocol::api::ProposalStatus::Pending,
        &json!({}),
    )
    .await
    .unwrap();
    b.hub.broadcast_proposal(&row.to_api());
    let id = next(&mut ui, |message| {
        (message["method"] == "_sloppod/proposal").then(|| {
            message["params"]["proposal"]["id"]
                .as_str()
                .unwrap()
                .to_owned()
        })
    })
    .await;
    assert_eq!(id, row.id.to_string());
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_command_run_from_the_other_replica_runs_where_the_agent_is_linked(db: PgPool) {
    use sloppod_protocol::link::ToSupervisor;

    let (a, b, s) = two(&db).await;
    let run = Call::Run {
        command: vec!["judge".into()],
        env: Vec::new(),
        input: "is it done?".into(),
        timeout_secs: 5,
        judgement: true,
    };
    // Before the agent links, the owner says so, for the judgement to wait for it.
    let early = b.hub.forward(s, || run.clone()).await.unwrap_err();
    assert!(early.is_no_agent(), "{early:?}");

    let (agent, mut to_a) = link();
    a.hub.attach_agent(s, agent.clone()).await;
    a.hub
        .agent_ready(s, &agent, "agent-session".into(), json!({}), None)
        .await;
    let hub = b.hub.clone();
    let asked = tokio::spawn(async move { hub.forward(s, || run).await });
    let (id, input) = sent(&mut to_a, |m| match m {
        ToSupervisor::Run { id, input, .. } => Some((id, input)),
        _ => None,
    })
    .await;
    assert_eq!(input, "is it done?");
    agent.run_result(id, Some("{\"done\": true}".into()), None);
    let answer = asked
        .await
        .unwrap()
        .unwrap()
        .expect("forwarded to the owner");
    let ran: Result<String, String> = serde_json::from_value(answer).unwrap();
    assert_eq!(ran, Ok("{\"done\": true}".into()));
    assert_eq!(owner(&db, s).await, Some(a.id), "the owner stays the owner");
}

/// The owner's agent linked, up and taking sealed files.
async fn linked(
    owner: &Replica,
    s: Uuid,
) -> (
    Arc<sloppod_session::agent::AgentConn>,
    tokio::sync::mpsc::UnboundedReceiver<sloppod_protocol::link::ToSupervisor>,
) {
    let (agent, to) = link();
    agent.allow_write_files();
    owner.hub.attach_agent(s, agent.clone()).await;
    owner
        .hub
        .agent_ready(s, &agent, "agent-session".into(), json!({}), None)
        .await;
    (agent, to)
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_grant_change_made_on_the_other_replica_reaches_the_owners_agent(db: PgPool) {
    use sloppod_protocol::link::ToSupervisor;

    let (a, b, s) = two(&db).await;
    let (_agent, mut to_a) = linked(&a, s).await;
    let answer = b.hub.at_owner(s, || Call::FollowGrants).await.unwrap();
    assert!(answer.is_some(), "forwarded to the owner");
    sent(&mut to_a, |m| match m {
        ToSupervisor::KubeConfig(config) => Some(config),
        _ => None,
    })
    .await;
    assert_eq!(owner(&db, s).await, Some(a.id), "the owner stays the owner");
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_secret_sealed_on_the_other_replica_is_written_by_the_owners_agent(db: PgPool) {
    use sloppod_protocol::link::ToSupervisor;

    let (a, b, s) = two(&db).await;
    let (_agent, mut to_a) = linked(&a, s).await;
    let asked = b.hub.at_owner(s, || Call::DeliverSealed).await.unwrap();
    assert_eq!(
        asked,
        Some(json!(true)),
        "the owner's agent was there to ask"
    );
    let content = sent(&mut to_a, |m| match m {
        ToSupervisor::WriteFile { content, .. } => Some(content),
        _ => None,
    })
    .await;
    assert_eq!(content, "sealed");
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn what_needs_the_agent_claims_nothing_when_nobody_owns_the_session(db: PgPool) {
    let (_a, b, _) = two(&db).await;
    let s = sloppod_db::test_util::session(&db, "dev").await;
    assert_eq!(
        b.hub.at_owner(s, || Call::DeliverSealed).await.unwrap(),
        None
    );
    assert_eq!(owner(&db, s).await, None, "nobody owns it still");
    assert_eq!(
        b.hub
            .run_in_pod(
                s,
                vec!["sync".into()],
                Vec::new(),
                String::new(),
                std::time::Duration::from_secs(5)
            )
            .await,
        None,
        "no agent is linked anywhere"
    );
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_command_run_in_the_pod_from_the_other_replica_runs_where_the_agent_is_linked(
    db: PgPool,
) {
    use sloppod_protocol::link::ToSupervisor;

    let (a, b, s) = two(&db).await;
    let (agent, mut to_a) = linked(&a, s).await;
    let hub = b.hub.clone();
    let ran = tokio::spawn(async move {
        hub.run_in_pod(
            s,
            vec!["sync".into()],
            Vec::new(),
            String::new(),
            std::time::Duration::from_secs(5),
        )
        .await
    });
    let id = sent(&mut to_a, |m| match m {
        ToSupervisor::Run { id, .. } => Some(id),
        _ => None,
    })
    .await;
    agent.run_result(id, Some("flushed".into()), None);
    assert_eq!(ran.await.unwrap(), Some(Ok("flushed".into())));
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_usage_limit_moved_or_dropped_on_the_other_replica_is_the_owners(db: PgPool) {
    let (a, b, _) = two(&db).await;
    let s = sloppod_db::test_util::session(&db, "dev").await;
    let at = |hours: i64| {
        chrono::DateTime::from_timestamp(chrono::Utc::now().timestamp() + hours * 3600, 0).unwrap()
    };
    let later = at(5);
    let sooner = at(1);
    sloppod_db::store::PgStore(db.clone())
        .set_limited_until(s, Some(later))
        .await
        .unwrap();
    a.hub.claim(s).await.unwrap();
    assert_eq!(a.hub.limited_until(s).await, Some(later));

    b.hub.move_limit(s, sooner).await;
    assert_eq!(a.hub.limited_until(s).await, Some(sooner));
    b.hub.drop_limit(s).await;
    assert_eq!(a.hub.limited_until(s).await, None);
    assert_eq!(owner(&db, s).await, Some(a.id), "the owner stays the owner");
}

/// What the session's owner stored of its live fields, and which replica stored them.
async fn stored_live(db: &PgPool, s: Uuid) -> Option<(Option<Uuid>, serde_json::Value)> {
    sqlx::query_as("select replica, fields from session_live where session_id = $1")
        .bind(s)
        .fetch_optional(db)
        .await
        .unwrap()
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_highlight_marked_seen_on_the_other_replica_joins_the_owners_queue(db: PgPool) {
    let (a, b, s) = two(&db).await;
    assert!(a.hub.notify(s, "sloppod: news for the owner".into()).await);
    let highlight = sloppod_db::db::insert_highlight(&db, s, "It's done")
        .await
        .unwrap();
    // As the REST handler marks it, on the replica the request landed on.
    let marked = sloppod_db::db::mark_highlight_seen(&db, s, highlight.id)
        .await
        .unwrap();
    b.hub.note_highlight_seen(s, &marked).await;

    assert_eq!(owner(&db, s).await, Some(a.id), "the owner stays the owner");
    let queue = sloppod_db::store::PgStore(db.clone())
        .queue_of(s)
        .await
        .unwrap();
    let text = serde_json::to_string(&queue).unwrap();
    assert!(text.contains("news for the owner"), "{queue:?}");
    assert!(text.contains("has seen your highlight"), "{queue:?}");
    // The owner still holds it: its next write is kept.
    assert!(a.hub.notify(s, "sloppod: more news".into()).await);
    assert_eq!(owner(&db, s).await, Some(a.id));
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_session_broadcast_on_the_other_replica_leaves_the_owners_live_fields(db: PgPool) {
    let (a, b, s) = two(&db).await;
    let questions = json!([{"question": "Which backoff?", "options": [{"label": "Exponential"}, {"label": "Fixed"}]}]);
    a.hub.ask(s, questions).await.unwrap();
    a.hub.broadcast_session(s).await;
    // Fields stored a moment ago are stored again within a second.
    let (replica, fields) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if let Some((replica, fields)) = stored_live(&db, s).await
                && fields["questions"] == 1
            {
                return (replica, fields);
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the owner stored its question");
    assert_eq!(replica, Some(a.id));

    // A REST write on the other replica, which only read the session, tells its UIs of it.
    b.hub.replay(s).await.unwrap();
    b.hub.broadcast_session(s).await;
    assert_eq!(
        stored_live(&db, s).await,
        Some((Some(a.id), fields.clone()))
    );
    // Nor does dropping its quiet entry clear what the owner stored.
    b.hub.drop_quiet(std::time::Duration::ZERO);
    b.hub.drop_quiet(std::time::Duration::ZERO);
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    assert_eq!(stored_live(&db, s).await, Some((Some(a.id), fields)));
    assert_eq!(owner(&db, s).await, Some(a.id), "the owner stays the owner");
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn what_needs_the_agent_forwarded_to_a_replica_that_lost_the_session_claims_nothing(
    db: PgPool,
) {
    let (_a, b, _) = two(&db).await;
    // As if the owner it was sent to let the session go after the sender looked it up.
    let s = sloppod_db::test_util::session(&db, "dev").await;
    for call in [
        Call::FollowGrants,
        Call::DeliverSealed,
        Call::Run {
            command: vec!["sync".into()],
            env: Vec::new(),
            input: String::new(),
            timeout_secs: 5,
            judgement: false,
        },
    ] {
        let answer = serve(b.hub.clone(), s, call).await.unwrap_err();
        assert!(answer.is_moved(), "{answer:?}");
    }
    assert_eq!(owner(&db, s).await, None, "nobody owns it still");
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_session_stopped_from_the_other_replica_is_stopped_at_its_owner(db: PgPool) {
    let (a, b, s) = two(&db).await;
    assert!(a.hub.notify(s, "sloppod: news for the owner".into()).await);
    b.hub.stop(s).await.unwrap();
    let row = sloppod_db::db::get_session(&db, s).await.unwrap().unwrap();
    assert_eq!(row.phase, sloppod_protocol::api::Phase::Stopped);
    assert!(
        sloppod_db::store::PgStore(db.clone())
            .queue_of(s)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(owner(&db, s).await, Some(a.id), "the owner stays the owner");
    assert!(!b.hub.turn_running(s).await);
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_turn_waiting_on_a_permission_request_runs_as_the_other_replica_sees_it(db: PgPool) {
    use sloppod_session::agent::from_agent;

    let (a, b, s) = two(&db).await;
    let (agent, mut to_a) = link();
    a.hub.attach_agent(s, agent.clone()).await;
    a.hub
        .agent_ready(s, &agent, "agent-session".into(), json!({}), None)
        .await;
    assert!(!b.hub.turn_running(s).await);
    let _turn = {
        let hub = a.hub.clone();
        let params = json!({"sessionId": s, "prompt": [{"type": "text", "text": "Go"}]});
        tokio::spawn(async move { hub.prompt(s, params).await })
    };
    sent(&mut to_a, |m| {
        acp(m).filter(|m| m["method"] == "session/prompt")
    })
    .await;
    assert!(b.hub.turn_running(s).await);
    // The agent asks for permission mid-turn: the turn still runs.
    let request = json!({"jsonrpc": "2.0", "id": "p-1", "method": "session/request_permission", "params": {
        "sessionId": "agent-session", "toolCall": {"toolCallId": "t1"},
        "options": [{"optionId": "allow", "name": "Allow", "kind": "allow_once"}],
    }});
    from_agent(&a.hub, s, &agent, request).await;
    let row = sloppod_db::db::get_session(&db, s).await.unwrap().unwrap();
    assert_eq!(row.phase, sloppod_protocol::api::Phase::Waiting);
    assert!(a.hub.turn_running(s).await);
    assert!(b.hub.turn_running(s).await);
}

/// A Stop and a command run in the pod made on a third replica while the session is handed off (ADR 38, "Deploys") reach
/// the agent from its new owner: the old owner's redirected link refuses them unsent, and they wait for the lease to
/// move; the new owner holds them until its link has taken over the agent, and the Stop cancels the turn it took over.
async fn stopped_and_run_during_a_hand_off(db: PgPool, after_the_lease_moved: bool) {
    use sloppod_protocol::link::{AgentReady, RunningAgent, ToSupervisor};

    let (a, b, c, s) = three(&db).await;
    let (agent, mut to_a) = link();
    a.hub.attach_agent(s, agent.clone()).await;
    let ready = AgentReady {
        agent_session_id: "agent-session".into(),
        capabilities: json!({}),
        mcp_servers: None,
        missing: Vec::new(),
    };
    a.hub
        .agent_ready(s, &agent, ready.agent_session_id.clone(), json!({}), None)
        .await;
    let _turn = {
        let hub = a.hub.clone();
        let params = json!({"sessionId": s, "prompt": [{"type": "text", "text": "Work"}]});
        tokio::spawn(async move { hub.prompt(s, params).await })
    };
    let request = sent(&mut to_a, |m| {
        acp(m).filter(|m| m["method"] == "session/prompt")
    })
    .await;

    // `c` stops taking sessions too, so `b` is the one `a` hands it to; it still takes calls.
    replicas::drain(&db, c.id).await.unwrap();
    a.hub.drain();
    replicas::drain(&db, a.id).await.unwrap();
    let handing = {
        let hub = a.hub.clone();
        tokio::spawn(async move {
            let until = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
            hub.hand_off_all(|at| Some(format!("http://{at}:8081")), until)
                .await
        })
    };
    sent(&mut to_a, |m| {
        matches!(m, ToSupervisor::Redirect { .. }).then_some(())
    })
    .await;
    let calls = || {
        let hub = c.hub.clone();
        let stop = tokio::spawn(async move { hub.cancel(s, "a test").await });
        let hub = c.hub.clone();
        let run = tokio::spawn(async move {
            hub.run_in_pod(
                s,
                vec!["sync".into()],
                Vec::new(),
                String::new(),
                std::time::Duration::from_secs(5),
            )
            .await
        });
        (stop, run)
    };
    let early = (!after_the_lease_moved).then(calls);
    // They reach `a` while it still holds the lease.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert_eq!(owner(&db, s).await, Some(a.id));

    // The supervisor ends its link, and the lease moves to `b`.
    agent.close();
    drop(sloppod_session::agent::LinkOver(agent.clone()));
    assert_eq!(handing.await.unwrap().handed, 1);
    assert_eq!(owner(&db, s).await, Some(b.id));
    while let Ok(message) = to_a.try_recv() {
        assert!(
            !matches!(message, ToSupervisor::Acp { .. } | ToSupervisor::Run { .. }),
            "nothing is sent to the agent after the redirect: {message:?}"
        );
    }
    let (stop, run) = match early {
        Some(early) => early,
        None => calls(),
    };
    // They reach `b` before its supervisor has linked there.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(!stop.is_finished(), "the Stop waits for the link at `b`");
    assert!(!run.is_finished(), "the command waits for the agent at `b`");

    // The supervisor links to `b`, its agent still in the turn, and `b` takes it over.
    let adopting = b.hub.adopting(s);
    let (agent, mut to_b) = link();
    b.hub.claim(s).await.unwrap();
    b.hub.attach_agent(s, agent.clone()).await;
    b.hub
        .adopt_agent(
            s,
            &agent,
            RunningAgent {
                ready,
                open: vec![request.clone()],
                waiting: Vec::new(),
            },
        )
        .await;
    drop(adopting);

    let (mut cancelled, mut ran) = (false, None);
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while !cancelled || ran.is_none() {
            match to_b.recv().await.expect("the link closed") {
                ToSupervisor::Acp { message } if message["method"] == "session/cancel" => {
                    assert_eq!(message["params"]["sessionId"], "agent-session");
                    cancelled = true;
                }
                ToSupervisor::Run { id, .. } => ran = Some(id),
                _ => {}
            }
        }
    })
    .await
    .expect("the Stop and the command reach the agent at `b`");
    agent.run_result(ran.unwrap(), Some("flushed".into()), None);
    assert_eq!(run.await.unwrap(), Some(Ok("flushed".into())));
    stop.await.unwrap();
    // The turn it took over ends stopped.
    let end = json!({"jsonrpc": "2.0", "id": request["id"], "result": {"stopReason": "cancelled"}});
    sloppod_session::agent::from_agent(&b.hub, s, &agent, end).await;
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_stop_and_a_command_made_as_the_owner_hands_the_session_off_reach_the_next_owners_agent(
    db: PgPool,
) {
    stopped_and_run_during_a_hand_off(db, false).await;
}

#[sqlx::test(migrator = "crate::db::MIGRATOR")]
async fn a_stop_and_a_command_made_before_the_next_owner_takes_the_agent_over_reach_it(db: PgPool) {
    stopped_and_run_during_a_hand_off(db, true).await;
}
