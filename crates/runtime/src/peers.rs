//! The peer link between the runtime's replicas (ADR 38, "UIs and REST writes"): calls on a session that reach a
//! replica other than its owner are forwarded to the owner over it. Each replica serves a peer port, authenticated
//! with mutual TLS from the runtime's CA, and keeps at most one connection to each other replica, carrying any number
//! of calls at once. The frames and versions are `sloppod_protocol::peer`'s; what's called is
//! `sloppod_session::handle::Call`.

use std::collections::HashMap;
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use anyhow::Context;
use futures::{SinkExt, StreamExt};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use rustls::server::WebPkiClientVerifier;
use rustls::{ClientConfig, RootCertStore, ServerConfig};
use serde_json::Value;
use sloppod_base::api_error::ErrorKind;
use sloppod_protocol::peer::{self, Frame};
use sloppod_session::agent::RpcError;
use sloppod_session::handle::{Call, Followed, Peer, PeerLink, Peers, Subscription};
use sloppod_session::session::{Hub, UiEvent};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use uuid::Uuid;

use crate::AppState;

/// How long dialling a peer, its TLS handshake, and the hellos may each take.
const HANDSHAKE_WITHIN: Duration = Duration::from_secs(5);
/// How often the dialling end pings, so a peer that went silent is noticed.
const PING_EVERY: Duration = Duration::from_secs(20);
/// How long a link may carry nothing, pings included, before it's taken for dead.
const IDLE_FOR: Duration = Duration::from_secs(60);
/// How many messages may wait to go out on a link before a subscription it carries is ended as lagging, at the owner.
const OWNER_QUEUE: usize = 4096;
/// How long a subscription's answer may take.
const SUBSCRIBE_WITHIN: Duration = Duration::from_secs(10);
/// How many of a subscription's updates the subscribing end keeps for its UI before it takes the UI for too slow.
const FOLLOW_BUFFER: usize = 1024;

/// This replica's ends of the peer link's TLS: a certificate from the runtime's CA, good for serving and dialling, and
/// trust in that CA alone.
#[derive(Clone)]
pub struct Tls {
    server: Arc<ServerConfig>,
    client: Arc<ClientConfig>,
}

impl Tls {
    pub fn new(ca: &sloppod_enforcer::tls::Ca) -> anyhow::Result<Self> {
        let (cert, key) = ca.issue_peer(peer::SERVER_NAME)?;
        let chain = CertificateDer::pem_slice_iter(cert.as_bytes())
            .collect::<Result<Vec<_>, _>>()
            .context("reading the peer certificate")?;
        let key = PrivateKeyDer::from_pem_slice(key.as_bytes()).context("reading the peer key")?;
        let mut roots = RootCertStore::empty();
        for ca in CertificateDer::pem_slice_iter(ca.cert_pem.as_bytes()) {
            roots.add(ca.context("reading the CA certificate")?)?;
        }
        let roots = Arc::new(roots);
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let verifier =
            WebPkiClientVerifier::builder_with_provider(roots.clone(), provider.clone()).build()?;
        let server = ServerConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()?
            .with_client_cert_verifier(verifier)
            .with_single_cert(chain.clone(), key.clone_key())?;
        let client = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()?
            .with_root_certificates(roots)
            .with_client_auth_cert(chain, key)?;
        Ok(Self {
            server: Arc::new(server),
            client: Arc::new(client),
        })
    }
}

/// What runs a call forwarded to this replica: [`serve_state`] in the runtime.
pub type Serve = Arc<
    dyn Fn(Uuid, Call) -> Pin<Box<dyn Future<Output = Result<Value, RpcError>> + Send>>
        + Send
        + Sync,
>;

/// Runs calls forwarded here as the runtime does: a UI's requests as `/acp` runs them, parking and waking as the
/// lifecycle does, what follows a grant change or a sealed secret where that needs the agent, and the rest in the hub.
pub fn serve_state(state: AppState) -> Serve {
    Arc::new(move |session, call| {
        let state = state.clone();
        Box::pin(async move { serve_call(&state, session, call).await })
    })
}

async fn serve_call(state: &AppState, session: Uuid, call: Call) -> Result<Value, RpcError> {
    match call {
        Call::Acp { method, params } => {
            state
                .hub
                .forwarded(session, || crate::acp::act(state, session, &method, params))
                .await
        }
        Call::Park {
            why,
            quiet,
            archive,
        } => {
            state
                .hub
                .forwarded(session, || async {
                    let row = sloppod_db::db::get_session(&state.db, session)
                        .await
                        .map_err(RpcError::internal)?
                        .ok_or_else(|| RpcError::of(ErrorKind::NotFound, "no such session"))?;
                    let parked = if quiet {
                        crate::lifecycle::park_quiet(state, &row, &why).await
                    } else if archive {
                        crate::lifecycle::park_to_archive(state, &row)
                            .await
                            .map(|()| true)
                    } else {
                        crate::lifecycle::park(state, &row, &why)
                            .await
                            .map(|()| true)
                    };
                    parked
                        .map(Value::Bool)
                        .map_err(crate::lifecycle::park_error_to_rpc)
                })
                .await
        }
        Call::Wake { why, how, login } => {
            state
                .hub
                .forwarded(session, || async {
                    crate::lifecycle::wake_forwarded(state, session, &why, &how, login)
                        .await
                        .map(Value::Bool)
                        .map_err(|e| RpcError::of(ErrorKind::Unavailable, format!("{e:#}")))
                })
                .await
        }
        Call::OpenStream { stream, target, to } => {
            state
                .hub
                .forwarded(session, || async {
                    Ok(crate::streams::open_for(state, session, stream, target, to).await)
                })
                .await
        }
        Call::FollowGrants => {
            state.hub.held_for_call(session).await?;
            state
                .hub
                .forwarded(session, || async {
                    crate::lifecycle::follow_grants_here(state, session).await;
                    Ok(Value::Null)
                })
                .await
        }
        Call::DeliverSealed => {
            state.hub.held_for_call(session).await?;
            state
                .hub
                .forwarded(session, || async {
                    Ok(Value::Bool(
                        sloppod_lifecycle::sealed::deliver_here(state, session).await,
                    ))
                })
                .await
        }
        // A judgement asked on another replica (ADR 26): the utility session was used, for the owner's idle park.
        call @ Call::Run {
            judgement: true, ..
        } => {
            state.inference.used(session);
            let ran = state.hub.serve(session, call).await;
            state.inference.used(session);
            ran
        }
        call => state.hub.serve(session, call).await,
    }
}

/// Serves the peer port: each connection is another replica's link to this one. Calls go to `serve`; subscriptions to
/// sessions' updates are `hub`'s.
pub async fn serve(listener: TcpListener, tls: Tls, me: Uuid, serve: Serve, hub: Arc<Hub>) {
    let acceptor = tokio_rustls::TlsAcceptor::from(tls.server);
    loop {
        let (stream, from) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(e) => {
                tracing::warn!(error = %e, "accepting a peer connection");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let acceptor = acceptor.clone();
        let serve = serve.clone();
        let hub = hub.clone();
        tokio::spawn(async move {
            if let Err(e) = accept(stream, acceptor, me, serve, hub).await {
                tracing::warn!(%from, error = %e, "a peer link ended");
            }
        });
    }
}

async fn accept(
    stream: TcpStream,
    acceptor: tokio_rustls::TlsAcceptor,
    me: Uuid,
    serve: Serve,
    hub: Arc<Hub>,
) -> anyhow::Result<()> {
    let tls = tokio::time::timeout(HANDSHAKE_WITHIN, acceptor.accept(stream))
        .await
        .context("TLS handshake timed out")??;
    let mut ws = tokio::time::timeout(HANDSHAKE_WITHIN, tokio_tungstenite::accept_async(tls))
        .await
        .context("WebSocket handshake timed out")??;
    let hello = tokio::time::timeout(HANDSHAKE_WITHIN, next_frame(&mut ws))
        .await
        .context("no hello")??;
    let Some(Frame::Hello { replica, versions }) = hello else {
        anyhow::bail!("the link didn't open with a hello");
    };
    let Some(version) = peer::agree(peer::VERSIONS, &versions) else {
        let _ = ws.close(None).await;
        anyhow::bail!("replica {replica} speaks none of our peer link's versions ({versions:?})");
    };
    send_frame(
        &mut ws,
        &Frame::Welcome {
            replica: me,
            version,
        },
    )
    .await?;
    tracing::info!(peer = %replica, version, "a peer linked");
    let (sink, mut stream) = ws.split();
    let out = writer(sink, None);
    // The subscriptions served on this link, by number: they end with it.
    let mut subscriptions = Subscriptions::default();
    loop {
        let message = match tokio::time::timeout(IDLE_FOR, stream.next()).await {
            Ok(Some(Ok(message))) => message,
            Ok(Some(Err(e))) => return Err(e.into()),
            Ok(None) => return Ok(()),
            Err(_) => anyhow::bail!("the peer went silent"),
        };
        let Message::Text(text) = message else {
            if matches!(message, Message::Close(_)) {
                return Ok(());
            }
            continue;
        };
        let (id, session, call) = match serde_json::from_str::<Frame>(&text) {
            Ok(Frame::Call { id, session, call }) => (id, session, call),
            Ok(Frame::Subscribe { id, session }) => {
                let task = tokio::spawn(subscription(hub.clone(), id, session, out.clone()));
                subscriptions.0.insert(id, task.abort_handle());
                continue;
            }
            Ok(Frame::Unsubscribe { id }) => {
                if let Some(task) = subscriptions.0.remove(&id) {
                    task.abort();
                }
                continue;
            }
            _ => {
                tracing::warn!(peer = %replica, "a frame that isn't a call or subscription on the peer link");
                continue;
            }
        };
        let serve = serve.clone();
        let out = out.clone();
        tokio::spawn(async move {
            let answer = match serde_json::from_value::<Call>(call) {
                Ok(call) => serve(session, call).await,
                Err(e) => Err(RpcError::of(
                    ErrorKind::Invalid,
                    format!("a call this replica doesn't know: {e}"),
                )),
            };
            let _ = out.send(answer_frame(id, answer));
        });
    }
}

/// The subscriptions one link serves, which end as it does.
#[derive(Default)]
struct Subscriptions(HashMap<u64, tokio::task::AbortHandle>);

impl Drop for Subscriptions {
    fn drop(&mut self) {
        for task in self.0.values() {
            task.abort();
        }
    }
}

/// Serves subscription `id` to session `session`'s updates here, for a UI on the replica at the other end of `out`:
/// answers it with what the UI is sent besides the log, then sends the updates until they end here.
async fn subscription(hub: Arc<Hub>, id: u64, session: Uuid, out: Out) {
    let (replay, mut events) = match hub.serve_subscription(session).await {
        Ok(subscribed) => subscribed,
        Err(e) => {
            let _ = out.send(answer_frame(id, Err(e)));
            return;
        }
    };
    let replay = serde_json::to_value(&replay).expect("a replay serializes");
    if out.send(answer_frame(id, Ok(replay))).is_err() {
        return;
    }
    let lagged = loop {
        match events.recv().await {
            // The subscriber reads more slowly than the session's updates come: they'd pile up here.
            Ok(_) if out.queued() >= OWNER_QUEUE => break true,
            Ok(event) => {
                let event = serde_json::to_value(&event).expect("an update serializes");
                if out.send(frame(&Frame::Event { id, event })).is_err() {
                    return;
                }
            }
            Err(broadcast::error::RecvError::Lagged(_)) => break true,
            Err(broadcast::error::RecvError::Closed) => break false,
        }
    };
    let _ = out.send(frame(&Frame::Ended { id, lagged }));
}

fn frame(frame: &Frame) -> Message {
    Message::text(serde_json::to_string(frame).expect("frames serialize"))
}

fn answer_frame(id: u64, answer: Result<Value, RpcError>) -> Message {
    let frame = match answer {
        Ok(result) => Frame::Answer {
            id,
            result: Some(result),
            error: None,
        },
        Err(e) => Frame::Answer {
            id,
            result: None,
            error: serde_json::to_value(e).ok(),
        },
    };
    self::frame(&frame)
}

async fn next_frame<S>(ws: &mut WebSocketStream<S>) -> anyhow::Result<Option<Frame>>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    while let Some(message) = ws.next().await {
        match message? {
            Message::Text(text) => return Ok(Some(serde_json::from_str(&text)?)),
            Message::Close(_) => return Ok(None),
            _ => {}
        }
    }
    Ok(None)
}

async fn send_frame<S>(ws: &mut WebSocketStream<S>, frame: &Frame) -> anyhow::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    ws.send(Message::text(serde_json::to_string(frame)?))
        .await?;
    Ok(())
}

/// Where what a link sends goes: to its writer, which counts what waits to be written.
#[derive(Clone)]
struct Out {
    tx: mpsc::UnboundedSender<Message>,
    queued: Arc<AtomicUsize>,
}

impl Out {
    fn send(&self, message: Message) -> Result<(), ()> {
        self.queued.fetch_add(1, Ordering::Relaxed);
        self.tx.send(message).map_err(|_| {
            self.queued.fetch_sub(1, Ordering::Relaxed);
        })
    }

    /// How many messages wait to be written.
    fn queued(&self) -> usize {
        self.queued.load(Ordering::Relaxed)
    }

    fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }
}

/// Writes what's sent to the [`Out`] it returns to `sink`, pinging every `ping` if given, until it or the sink closes.
fn writer<K>(mut sink: K, ping: Option<Duration>) -> Out
where
    K: futures::Sink<Message> + Unpin + Send + 'static,
{
    let (tx, mut rx) = mpsc::unbounded_channel::<Message>();
    let queued = Arc::new(AtomicUsize::new(0));
    let written = queued.clone();
    tokio::spawn(async move {
        let mut ticks = ping.map(tokio::time::interval);
        loop {
            let (message, sent) = match &mut ticks {
                Some(ticks) => tokio::select! {
                    message = rx.recv() => (message, true),
                    _ = ticks.tick() => (Some(Message::Ping(Default::default())), false),
                },
                None => (rx.recv().await, true),
            };
            let Some(message) = message else {
                let _ = sink.close().await;
                return;
            };
            if sink.send(message).await.is_err() {
                return;
            }
            if sent {
                written.fetch_sub(1, Ordering::Relaxed);
            }
        }
    });
    Out { tx, queued }
}

type Pending = HashMap<u64, oneshot::Sender<Result<Value, RpcError>>>;

/// The subscriptions on a link, by number, as the subscribing end takes their updates.
type Subscribed = HashMap<u64, mpsc::Sender<Followed>>;

/// Where the link to one replica is kept, once it's dialled.
type Slot = Arc<tokio::sync::Mutex<Option<Arc<Link>>>>;

/// One link to another replica, as the dialling end holds it.
struct Link {
    out: Out,
    /// The calls on their way, by number; `None` once the link has ended.
    pending: Arc<StdMutex<Option<Pending>>>,
    /// The subscriptions on it; `None` once the link has ended.
    subscribed: Arc<StdMutex<Option<Subscribed>>>,
    next: AtomicU64,
}

impl Link {
    fn ended(&self) -> bool {
        self.pending.lock().expect("peer lock").is_none() || self.out.is_closed()
    }
}

/// This replica's links to the others, made as calls need them: at most one to each.
pub struct Links {
    me: Uuid,
    /// The peer port, which every replica serves on.
    port: u16,
    tls: Arc<ClientConfig>,
    links: StdMutex<HashMap<Uuid, Slot>>,
}

impl Links {
    pub fn new(me: Uuid, port: u16, tls: &Tls) -> Arc<Self> {
        Arc::new(Self {
            me,
            port,
            tls: tls.client.clone(),
            links: StdMutex::default(),
        })
    }

    /// The hub's way to reach the other replicas.
    pub fn peers(self: &Arc<Self>) -> Peers {
        Arc::new(Linked(self.clone()))
    }

    /// Sends `call` on session `session` to `peer`, which owns it, and waits for its answer.
    pub async fn call(&self, peer: &Peer, session: Uuid, call: &Call) -> Result<Value, RpcError> {
        let link = self.link(peer).await.map_err(|e| unreachable(peer, e))?;
        let id = link.next.fetch_add(1, Ordering::Relaxed);
        let call =
            serde_json::to_value(call).map_err(|e| RpcError::internal(anyhow::Error::from(e)))?;
        Self::request(&link, id, Frame::Call { id, session, call }).await
    }

    /// Subscribes to session `session`'s updates at `peer`, which owns it, for a UI here.
    pub async fn subscribe(&self, peer: &Peer, session: Uuid) -> Result<Subscription, RpcError> {
        let link = self.link(peer).await.map_err(|e| unreachable(peer, e))?;
        let id = link.next.fetch_add(1, Ordering::Relaxed);
        let (tx, events) = mpsc::channel(FOLLOW_BUFFER);
        match link.subscribed.lock().expect("peer lock").as_mut() {
            Some(subscribed) => subscribed.insert(id, tx),
            None => return Err(dropped()),
        };
        let guard = Unsubscribe {
            id,
            out: link.out.clone(),
            subscribed: link.subscribed.clone(),
        };
        let replay = tokio::time::timeout(
            SUBSCRIBE_WITHIN,
            Self::request(&link, id, Frame::Subscribe { id, session }),
        )
        .await
        .map_err(|_| {
            RpcError::of(
                ErrorKind::Unavailable,
                "the runtime replica that owns the session didn't answer in time; try again",
            )
        })??;
        let replay = serde_json::from_value(replay)
            .map_err(|e| RpcError::internal(anyhow::Error::from(e)))?;
        Ok(Subscription {
            replay,
            events,
            guard: Box::new(guard),
        })
    }

    /// Sends `frame`, numbered `id`, on `link`, and waits for its answer.
    async fn request(link: &Link, id: u64, frame: Frame) -> Result<Value, RpcError> {
        let (tx, rx) = oneshot::channel();
        match link.pending.lock().expect("peer lock").as_mut() {
            Some(pending) => pending.insert(id, tx),
            None => return Err(dropped()),
        };
        // A request given up on goes from the pending calls.
        let _pending = Forget {
            id,
            pending: link.pending.clone(),
        };
        let text = serde_json::to_string(&frame)
            .map_err(|e| RpcError::internal(anyhow::Error::from(e)))?;
        if link.out.send(Message::text(text)).is_err() {
            return Err(dropped());
        }
        rx.await.unwrap_or_else(|_| Err(dropped()))
    }

    /// The link to `peer`, dialled now if there's none that's up.
    async fn link(&self, peer: &Peer) -> anyhow::Result<Arc<Link>> {
        // Dials to one replica wait for each other, and for nothing else: a peer slow to answer holds up only its own.
        let slot = self
            .links
            .lock()
            .expect("peer lock")
            .entry(peer.replica)
            .or_default()
            .clone();
        let mut slot = slot.lock().await;
        if let Some(link) = slot.as_ref()
            && !link.ended()
        {
            return Ok(link.clone());
        }
        *slot = None;
        let link = self.dial(peer).await?;
        *slot = Some(link.clone());
        Ok(link)
    }

    async fn dial(&self, peer: &Peer) -> anyhow::Result<Arc<Link>> {
        let ip: IpAddr = peer
            .address
            .parse()
            .with_context(|| format!("{:?} is no IP address", peer.address))?;
        let to = SocketAddr::new(ip, self.port);
        let tcp = tokio::time::timeout(HANDSHAKE_WITHIN, TcpStream::connect(to))
            .await
            .with_context(|| format!("connecting to {to} timed out"))??;
        let connector = tokio_rustls::TlsConnector::from(self.tls.clone());
        let name = ServerName::try_from(peer::SERVER_NAME)?;
        let tls = tokio::time::timeout(HANDSHAKE_WITHIN, connector.connect(name, tcp))
            .await
            .context("TLS handshake timed out")??;
        let url = format!("wss://{}/peer", peer::SERVER_NAME);
        let (mut ws, _) =
            tokio::time::timeout(HANDSHAKE_WITHIN, tokio_tungstenite::client_async(url, tls))
                .await
                .context("WebSocket handshake timed out")??;
        send_frame(
            &mut ws,
            &Frame::Hello {
                replica: self.me,
                versions: peer::VERSIONS.to_vec(),
            },
        )
        .await?;
        let welcome = tokio::time::timeout(HANDSHAKE_WITHIN, next_frame(&mut ws))
            .await
            .context("no welcome")??;
        let Some(Frame::Welcome { replica, version }) = welcome else {
            anyhow::bail!("the peer didn't welcome the link (no version in common?)");
        };
        if replica != peer.replica {
            anyhow::bail!("{to} is replica {replica} now, not {}", peer.replica);
        }
        tracing::info!(peer = %replica, version, "linked to a peer");
        let (sink, mut stream) = ws.split();
        let pending: Arc<StdMutex<Option<Pending>>> = Arc::new(StdMutex::new(Some(HashMap::new())));
        let subscribed: Arc<StdMutex<Option<Subscribed>>> =
            Arc::new(StdMutex::new(Some(HashMap::new())));
        let out = writer(sink, Some(PING_EVERY));
        let link = Arc::new(Link {
            out: out.clone(),
            pending: pending.clone(),
            subscribed: subscribed.clone(),
            next: AtomicU64::new(1),
        });
        tokio::spawn(async move {
            loop {
                let message = match tokio::time::timeout(IDLE_FOR, stream.next()).await {
                    Ok(Some(Ok(message))) => message,
                    _ => break,
                };
                match message {
                    Message::Text(text) => {
                        let (id, result, error) = match serde_json::from_str(&text) {
                            Ok(Frame::Answer { id, result, error }) => (id, result, error),
                            Ok(Frame::Event { id, event }) => {
                                followed(&subscribed, &out, id, event);
                                continue;
                            }
                            Ok(Frame::Ended { id, lagged }) => {
                                let tx = subscribed
                                    .lock()
                                    .expect("peer lock")
                                    .as_mut()
                                    .and_then(|s| s.remove(&id));
                                if lagged && let Some(tx) = tx {
                                    let _ = tx.try_send(Followed::Lagged);
                                }
                                continue;
                            }
                            _ => continue,
                        };
                        let answer = match error {
                            Some(error) => Err(RpcError::from_value(&error)),
                            None => Ok(result.unwrap_or(Value::Null)),
                        };
                        let waiting = pending
                            .lock()
                            .expect("peer lock")
                            .as_mut()
                            .and_then(|p| p.remove(&id));
                        if let Some(waiting) = waiting {
                            let _ = waiting.send(answer);
                        }
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
            // Calls on their way are answered that the link dropped, as the senders' channels close.
            pending.lock().expect("peer lock").take();
            // Subscriptions end, as their channels close.
            subscribed.lock().expect("peer lock").take();
            drop(out);
            tracing::info!(peer = %replica, "the link to a peer ended");
        });
        Ok(link)
    }
}

/// The answer to a call whose link dropped before its answer came: the call may or may not have been made.
fn dropped() -> RpcError {
    RpcError::of(
        ErrorKind::Unavailable,
        "the link to the runtime replica that owns the session dropped; the call may not have been made",
    )
}

/// What a link that can't be made answers.
fn unreachable(peer: &Peer, e: anyhow::Error) -> RpcError {
    tracing::warn!(peer = %peer.replica, error = %e, "reaching another runtime replica");
    RpcError::of(
        ErrorKind::Unavailable,
        "the runtime replica that owns the session can't be reached; try again",
    )
}

/// Passes one of subscription `id`'s updates on to its UI. One whose UI takes them too slowly ends with
/// [`Followed::Lagged`], in the slot kept for it, and at the owner, rather than holding up the link's other calls.
fn followed(subscribed: &StdMutex<Option<Subscribed>>, out: &Out, id: u64, event: Value) {
    let Ok(event) = serde_json::from_value::<UiEvent>(event) else {
        tracing::warn!("an update on the peer link this replica doesn't know");
        return;
    };
    let mut subscribed = subscribed.lock().expect("peer lock");
    let Some(subscribed) = subscribed.as_mut() else {
        return;
    };
    let Some(tx) = subscribed.get(&id) else {
        return;
    };
    // The link's reader is the only sender, so the room it sees stays.
    if tx.capacity() > 1 {
        let _ = tx.try_send(Followed::Event(event));
        return;
    }
    let _ = tx.try_send(Followed::Lagged);
    subscribed.remove(&id);
    let _ = out.send(frame(&Frame::Unsubscribe { id }));
}

/// Ends a subscription at the owner as the subscriber drops it ([`Subscription::guard`]).
struct Unsubscribe {
    id: u64,
    out: Out,
    subscribed: Arc<StdMutex<Option<Subscribed>>>,
}

impl Drop for Unsubscribe {
    fn drop(&mut self) {
        if let Some(subscribed) = self.subscribed.lock().expect("peer lock").as_mut() {
            subscribed.remove(&self.id);
        }
        let _ = self.out.send(frame(&Frame::Unsubscribe { id: self.id }));
    }
}

/// [`Links`] as the hub reaches the other replicas through them.
struct Linked(Arc<Links>);

impl PeerLink for Linked {
    fn call(
        &self,
        peer: Peer,
        session: Uuid,
        call: Call,
    ) -> Pin<Box<dyn Future<Output = Result<Value, RpcError>> + Send>> {
        let links = self.0.clone();
        Box::pin(async move { links.call(&peer, session, &call).await })
    }

    fn subscribe(
        &self,
        peer: Peer,
        session: Uuid,
    ) -> Pin<Box<dyn Future<Output = Result<Subscription, RpcError>> + Send>> {
        let links = self.0.clone();
        Box::pin(async move { links.subscribe(&peer, session).await })
    }
}

/// Takes a call out of a link's pending calls as it's dropped, answered or not.
struct Forget {
    id: u64,
    pending: Arc<StdMutex<Option<Pending>>>,
}

impl Drop for Forget {
    fn drop(&mut self) {
        if let Some(pending) = self.pending.lock().expect("peer lock").as_mut() {
            pending.remove(&self.id);
        }
    }
}
