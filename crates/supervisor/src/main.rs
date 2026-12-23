//! The session pod's entrypoint (ADR 17): connects outward to the runtime, prepares the pod and bridges the
//! agent's ACP stdio over the link.

mod checkouts;
mod connect;
mod endpoints;
mod git_identity;
mod guard;
mod input;
mod kube;
mod linked;
mod memory;
mod proxy;
mod retries;
mod sealed;
mod shutdown;
mod streams;
mod tool_store;
mod tools;
mod uploads;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, bail};
use base64::Engine;
use clap::Parser;
use futures::stream::{SplitSink, SplitStream};
use futures::{SinkExt, StreamExt};
use serde_json::Value;
use sloppod_protocol::link::{
    AgentReady, File, FromSupervisor, Launch, PATH, RUNTIME_INFO, Repo, RunningAgent, ToSupervisor,
    TranscriptRef,
};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncSeekExt, AsyncWriteExt, BufReader, Lines};
use tokio::net::TcpStream;
use tokio::process::{Child, ChildStdout, Command};
use tokio::signal::unix::{SignalKind, signal};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

const SYSTEM_BUNDLE: &str = "/etc/ssl/certs/ca-certificates.crt";

#[derive(Parser, Clone)]
#[command(version, about)]
struct Args {
    /// The runtime's Service, where the link starts.
    #[arg(long, env = "SLOPPOD_URL")]
    url: String,

    /// Where the pod's traffic to the runtime goes: set from `url` once parsed.
    #[arg(skip = linked::Runtime::new(""))]
    runtime: linked::Runtime,

    #[arg(
        long,
        env = "SLOPPOD_TOKEN_FILE",
        default_value = "/var/run/secrets/sloppod/token"
    )]
    token_file: PathBuf,

    #[arg(long, env = "SLOPPOD_WORKDIR", default_value = "/workspace")]
    workdir: PathBuf,

    /// Exit successfully only if the runtime was heard from recently; for the liveness probe.
    #[arg(long)]
    check: bool,

    /// The pod's HTTPS proxy and its CA (ADR 11), made at startup.
    #[arg(skip)]
    connect: connect::Started,
}

enum Ending {
    /// The link dropped or the agent exited; reconnect.
    Reconnect,
    /// The runtime asked for a fresh launch (`RetryLaunch`) while preparing waited to try again: relink at once.
    Relaunch,
    /// The pod is being terminated.
    Terminate,
    /// Another runtime replica owns the session (ADR 38): link to it at this address.
    Redirect(String),
}

/// The link's sending half, shared with what reports on it from a task of its own: the pod's memory, which is read
/// while the pod is prepared too.
#[derive(Clone)]
struct Sink(std::sync::Arc<tokio::sync::Mutex<SplitSink<Socket, Message>>>);

impl Sink {
    fn new(sink: SplitSink<Socket, Message>) -> Self {
        Self(std::sync::Arc::new(tokio::sync::Mutex::new(sink)))
    }

    async fn send(&self, message: Message) -> Result<(), tokio_tungstenite::tungstenite::Error> {
        self.0.lock().await.send(message).await
    }

    async fn close(&self) -> Result<(), tokio_tungstenite::tungstenite::Error> {
        self.0.lock().await.close().await
    }
}

/// Reports the pod's memory (ADR 39) from the cgroup at `cgroup` on the link, from when the runtime's launch or attach
/// is accepted, so a pod being prepared (cloning, installing tools, waiting to try again) is reported too. Ends when a
/// send fails, or once dropped.
struct MemoryReports(tokio::task::JoinHandle<()>);

impl MemoryReports {
    fn start(
        mut sink: Sink,
        cgroup: PathBuf,
        thresholds: Option<sloppod_protocol::link::MemoryThresholds>,
    ) -> Self {
        Self(tokio::spawn(async move {
            let mut every = memory::interval();
            let mut reports = memory::Reporter::default();
            reports.linked(thresholds);
            loop {
                every.tick().await;
                if let Some(reading) = memory::read(&cgroup).await
                    && reports.report(&reading, std::time::Instant::now())
                    && send(&mut sink, &FromSupervisor::Memory(reading))
                        .await
                        .is_err()
                {
                    return;
                }
            }
        }))
    }

    /// Once a send failed: the link is gone.
    async fn failed(&mut self) {
        let _ = (&mut self.0).await;
    }
}

impl Drop for MemoryReports {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// How long the link may be silent before it counts as dead; the runtime pings every 20 s.
const LINK_TIMEOUT: Duration = Duration::from_secs(60);
/// How long opening the TCP connection may take, apart from the handshake: in a runtime rollout a
/// connection can reach the old pod as it goes away and be dropped without an answer.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Touched whenever the runtime is heard from; the pod's liveness probe (`--check`) reads it.
const HEARTBEAT: &str = "/tmp/sloppod-link";
/// How long the link may stay down before the pod counts as broken and the kubelet restarts it.
const LINK_GRACE: Duration = Duration::from_secs(600);

fn heartbeat() {
    if let Err(e) = std::fs::write(HEARTBEAT, b"") {
        tracing::warn!(error = %e, "writing the heartbeat");
    }
}

/// The liveness probe: healthy while the runtime was heard from within the grace period.
fn check() -> anyhow::Result<()> {
    let age = std::fs::metadata(HEARTBEAT)?.modified()?.elapsed()?;
    if age > LINK_GRACE {
        bail!("no word from the runtime for {}s", age.as_secs());
    }
    Ok(())
}

/// The agent runs until it exits or the pod is terminated, across links (ADR 17).
struct Agent {
    child: Child,
    stdin: input::Input,
    stdout: Lines<BufReader<ChildStdout>>,
    transcript_dir: String,
    /// Set once the runtime has the agent's session up; until then a new runtime launches afresh.
    ready: Option<AgentReady>,
    /// Requests the runtime sent the agent that it hasn't answered, by id.
    open: HashMap<String, Value>,
    /// Requests the agent sent the runtime that weren't answered, by id.
    waiting: HashMap<String, Value>,
    /// A message from the agent that the last link failed to send.
    unsent: Option<Value>,
    /// How much of each transcript file the runtime has, so syncs send only what was appended.
    synced: HashMap<String, u64>,
    /// What ran under the agent when its session came up, before any turn: its helpers, not commands.
    helpers: Option<shutdown::Helpers>,
    /// The agent's environment and working directory, for commands the runtime runs beside it.
    env: Vec<(String, String)>,
    cwd: String,
    /// Whether the endpoints the agent started without, as they didn't answer, answer now.
    late: Option<tokio::sync::watch::Receiver<bool>>,
    /// Who commits are by, for the task that keeps git's config up to date with them.
    git_identities: Option<git_identity::Keeper>,
}

impl Agent {
    fn running(&self) -> Option<RunningAgent> {
        Some(RunningAgent {
            ready: self.ready.clone()?,
            open: self.open.values().cloned().collect(),
            waiting: self.waiting.values().cloned().collect(),
        })
    }
}

/// Notes a message sent one way: a request the other side now owes an answer to, or an answer it was owed.
fn track(sent: &mut HashMap<String, Value>, owed: &mut HashMap<String, Value>, message: &Value) {
    let Some(id) = message.get("id") else { return };
    if message.get("method").is_some() {
        sent.insert(id.to_string(), message.clone());
    } else {
        owed.remove(&id.to_string());
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Claude Code's hook for shell commands (#339), before anything a supervisor needs: it runs as the agent.
    if std::env::args().nth(1).as_deref() == Some("guard") {
        std::process::exit(guard::run());
    }
    // The tool store's installer (ADR 12), in the pod the runtime starts for it: no link, no agent.
    if std::env::args().nth(1).as_deref() == Some(sloppod_protocol::tool_store::INSTALL_COMMAND) {
        return tool_store::main().await;
    }
    let logs = tracing_subscriber::fmt().with_env_filter(
        tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
    );
    if std::io::IsTerminal::is_terminal(&std::io::stdout()) {
        logs.init();
    } else {
        logs.with_ansi(false).init();
    }
    rustls::crypto::aws_lc_rs::default_provider()
        .install_default()
        .map_err(|_| anyhow::anyhow!("installing the rustls crypto provider"))?;
    let mut args = Args::parse();
    args.runtime = linked::Runtime::new(&args.url);
    if args.check {
        return check();
    }
    heartbeat();
    // The agent reaches the runtime only through this, which says which session it is (#196); without it there's no
    // point starting, so the container restarts.
    let listener = proxy::bind()
        .await
        .context("binding the local endpoint for the agent")?;
    {
        let (runtime, token_file) = (args.runtime.clone(), args.token_file.clone());
        tokio::spawn(async move {
            if let Err(e) = proxy::serve(listener, runtime, token_file).await {
                tracing::error!(error = %format!("{e:#}"), "serving the runtime's endpoints locally");
            }
        });
    }
    args.connect = connect::start().await;
    let mut terminate = signal(SignalKind::terminate())?;
    keep_linked(&args, &mut terminate).await
}

/// Links to the runtime again and again, until the pod is terminated: to the Service, or where a redirect sends it.
async fn keep_linked(
    args: &Args,
    terminate: &mut tokio::signal::unix::Signal,
) -> anyhow::Result<()> {
    let mut agent = None;
    // Across links, so a link that drops while waiting to try preparing again doesn't make it sooner.
    let mut retries = retries::Retries::default();
    let mut backoff = Duration::from_secs(1);
    let mut redirects = linked::Redirects::default();
    // Where the next link goes: the Service, unless a redirect named a replica.
    let mut to = None;
    loop {
        let started = std::time::Instant::now();
        let target = to
            .take()
            .unwrap_or_else(|| args.runtime.service().to_owned());
        let ended = run(
            args,
            &target,
            &mut redirects,
            &mut agent,
            &mut retries,
            terminate,
        )
        .await;
        args.runtime.unlink();
        match ended {
            Ok(Ending::Terminate) => return Ok(()),
            Ok(Ending::Reconnect) => tracing::info!("link ended; reconnecting"),
            Ok(Ending::Relaunch) => {
                tracing::info!("relinking for a fresh launch");
                continue;
            }
            Ok(Ending::Redirect(address)) => {
                if let Some(address) = redirects.redirected(&address) {
                    tracing::info!(%address, "redirected to the replica that owns the session");
                    to = Some(address);
                    continue;
                }
            }
            Err(e) => tracing::warn!(error = format!("{e:#}"), "link failed"),
        }
        if started.elapsed() > Duration::from_secs(60) {
            backoff = Duration::from_secs(1);
        }
        tokio::select! {
            _ = tokio::time::sleep(backoff) => {}
            _ = terminate.recv() => {
                if let Some(mut agent) = agent.take() {
                    stop(&mut agent.child).await;
                }
                return Ok(());
            }
        }
        backoff = (backoff * 2).min(Duration::from_secs(30));
    }
}

fn ws_url(base: &str, path: &str) -> String {
    let base = base.trim_end_matches('/');
    let base = base
        .strip_prefix("https://")
        .map(|rest| format!("wss://{rest}"))
        .or_else(|| {
            base.strip_prefix("http://")
                .map(|rest| format!("ws://{rest}"))
        })
        .unwrap_or_else(|| base.to_owned());
    format!("{base}{path}")
}

/// The host and port to open the link's connection to, with an IPv6 literal's brackets taken off.
fn link_addr(uri: &tokio_tungstenite::tungstenite::http::Uri) -> anyhow::Result<(String, u16)> {
    let host = uri.host().context("the runtime's URL has no host")?;
    let host = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host);
    let port = uri
        .port_u16()
        .unwrap_or(if uri.scheme_str() == Some("wss") {
            443
        } else {
            80
        });
    Ok((host.to_owned(), port))
}

async fn send(sink: &mut Sink, message: &FromSupervisor) -> anyhow::Result<()> {
    let text = serde_json::to_string(message)?;
    sink.send(Message::Text(text.into())).await?;
    Ok(())
}

/// Reads the link while the supervisor is busy preparing the pod, until the runtime asks for a fresh launch
/// (`RetryLaunch`), handing over the tool store's answers meanwhile; fails once it closes. With `heard`, which it
/// keeps, also once it's silent for [`LINK_TIMEOUT`] since then: while waiting to try again, when nothing would be
/// cut off.
async fn listen(
    stream: &mut SplitStream<WebSocketStream<MaybeTlsStream<TcpStream>>>,
    mut heard: Option<&mut tokio::time::Instant>,
) -> anyhow::Result<()> {
    loop {
        let message = match heard.as_deref_mut() {
            Some(heard) => {
                let message = tokio::time::timeout_at(*heard + LINK_TIMEOUT, stream.next())
                    .await
                    .context("no word from the runtime")?;
                *heard = tokio::time::Instant::now();
                message
            }
            None => stream.next().await,
        };
        heartbeat();
        match message {
            Some(Ok(Message::Text(text))) => match serde_json::from_str(&text) {
                Ok(ToSupervisor::RetryLaunch) => return Ok(()),
                Ok(ToSupervisor::ToolsInstalled { id, tools, error }) => {
                    tools::answered(id, tools, error);
                }
                _ => {}
            },
            Some(Ok(Message::Close(_))) | None => bail!("the link closed"),
            Some(Err(e)) => return Err(e.into()),
            Some(Ok(_)) => {}
        }
    }
}

/// Does `work` while listening to the link, noting in `relaunch` that the runtime asked for a fresh launch.
async fn listening<T>(
    work: impl std::future::Future<Output = T>,
    stream: &mut SplitStream<WebSocketStream<MaybeTlsStream<TcpStream>>>,
    relaunch: &mut bool,
) -> anyhow::Result<T> {
    tokio::pin!(work);
    loop {
        tokio::select! {
            done = &mut work => return Ok(done),
            asked = listen(stream, None) => {
                asked?;
                *relaunch = true;
            }
        }
    }
}

type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// Opens a WebSocket to `path` on the runtime, with the pod's token: the link, or a stream dialled back.
async fn connect(args: &Args, base: &str, path: &str) -> anyhow::Result<Socket> {
    let token = std::fs::read_to_string(&args.token_file).context("reading the pod's token")?;
    let mut request = ws_url(base, path).into_client_request()?;
    request
        .headers_mut()
        .insert("authorization", format!("Bearer {}", token.trim()).parse()?);
    let config = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
        .max_message_size(Some(256 << 20))
        .max_frame_size(Some(256 << 20));
    let (host, port) = link_addr(request.uri())?;
    let tcp = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect((host.as_str(), port)))
        .await
        .context("connecting timed out")??;
    let (socket, _) = tokio::time::timeout(
        LINK_TIMEOUT,
        tokio_tungstenite::client_async_tls_with_config(request, tcp, Some(config), None),
    )
    .await
    .context("the handshake timed out")??;
    Ok(socket)
}

/// One link, to the runtime at `to`: the Service, or the replica a redirect named.
async fn run(
    args: &Args,
    to: &str,
    redirects: &mut linked::Redirects,
    agent: &mut Option<Agent>,
    retries: &mut retries::Retries,
    terminate: &mut tokio::signal::unix::Signal,
) -> anyhow::Result<Ending> {
    let socket = connect(args, to, PATH).await?;
    let (sink, mut stream) = socket.split();
    let mut sink = Sink::new(sink);
    heartbeat();

    // An agent that exited while the link was down isn't read from then, so check before saying it's running.
    if let Some(a) = agent.as_mut()
        && let Ok(Some(status)) = a.child.try_wait()
    {
        tracing::info!(%status, "the agent exited while the link was down");
        *agent = None;
    }
    send(
        &mut sink,
        &FromSupervisor::Hello {
            version: env!("CARGO_PKG_VERSION").to_owned(),
            agent: agent.as_ref().and_then(Agent::running),
            local_proxy: true,
            fetch_transcript: true,
            restart: true,
            restart_in_turn: true,
            git_identities: true,
            late_git_identities: true,
            write_files: true,
            streams: true,
            uploads: true,
            redirect: true,
            streams_to: true,
            listings: true,
            memory: true,
        },
    )
    .await?;

    // The runtime asked for a fresh launch before sending this one.
    let mut relaunch = false;
    let mut memory_reports;
    loop {
        let message = tokio::time::timeout(LINK_TIMEOUT, stream.next())
            .await
            .context("no launch or attach from the runtime")?;
        let Some(message) = message else {
            bail!("link closed before launch");
        };
        let Message::Text(text) = message? else {
            continue;
        };
        let message = match serde_json::from_str(&text) {
            Ok(message) => message,
            Err(e) => {
                tracing::warn!(error = %e, "bad message from runtime");
                continue;
            }
        };
        match message {
            ToSupervisor::Redirect { address } => return Ok(Ending::Redirect(address)),
            ToSupervisor::Attach {
                runtime_build,
                address,
                memory_thresholds,
            } => {
                memory_reports =
                    MemoryReports::start(sink.clone(), memory::CGROUP.into(), memory_thresholds);
                if agent.is_none() {
                    bail!("the runtime attached, but no agent is running");
                }
                args.runtime.link(address.as_deref());
                redirects.linked();
                write_runtime_info(args, runtime_build.as_deref());
                tracing::info!("attached to the running agent");
                break;
            }
            ToSupervisor::Launch(launch) => {
                // Before preparing, whose transcript fetches go to the replica too.
                args.runtime.link(launch.address.as_deref());
                memory_reports = MemoryReports::start(
                    sink.clone(),
                    memory::CGROUP.into(),
                    launch.memory_thresholds,
                );
                redirects.linked();
                if let Some(mut old) = agent.take() {
                    tracing::info!("replacing the running agent");
                    stop(&mut old.child).await;
                    // Before the new launch clears or writes the identities, so this one's can't come after.
                    if let Some(keeper) = old.git_identities.take() {
                        keeper.stop().await;
                    }
                }
                // Terminating ends preparing, or waiting to prepare again, as nothing else would hear the signal.
                let launched = tokio::select! {
                    launched = launch_agent(args, &launch, &mut sink, &mut stream, retries, relaunch) => match launched {
                        Ok(agent) => agent,
                        Err(e) if e.is::<Relaunch>() => return Ok(Ending::Relaunch),
                        Err(e) => return Err(e),
                    },
                    _ = terminate.recv() => {
                        tracing::info!("terminating before the agent started");
                        return Ok(Ending::Terminate);
                    }
                };
                *agent = Some(launched);
                break;
            }
            // Before the launch, which may have been built from the grants before they changed.
            ToSupervisor::RetryLaunch => relaunch = true,
            _ => {}
        }
    }
    let a = agent.as_mut().expect("an agent is running");
    if let Some(message) = a.unsent.take() {
        if send(
            &mut sink,
            &FromSupervisor::Acp {
                message: message.clone(),
            },
        )
        .await
        .is_err()
        {
            a.unsent = Some(message);
            return Ok(Ending::Reconnect);
        }
        track(&mut a.waiting, &mut a.open, &message);
    }

    enum Event {
        LinkEnded,
        Redirected(String),
        AgentExited,
        Terminate,
        Restart,
    }
    let mut ping = tokio::time::interval(sloppod_protocol::link::COMMANDS_EVERY);
    let mut disk = tokio::time::interval(sloppod_protocol::link::DISK_EVERY);
    // What the runtime was last told about the agent's commands; a new link starts out telling it.
    let mut commands_told = None;
    // Whether this link was told that the endpoints the agent started without answer now.
    let mut late_told = false;
    // Results of commands the runtime asked to run, sent back on this link.
    // Streams that couldn't be opened, said on this link.
    let (failed_tx, mut failed) = tokio::sync::mpsc::unbounded_channel::<FromSupervisor>();
    let (results_tx, mut results) =
        tokio::sync::mpsc::unbounded_channel::<(u64, Result<String, String>)>();
    // Checkout reports, made off the loop since git may take a while; with whether the runtime asked for them.
    let (checkouts_tx, mut checkouts) = tokio::sync::mpsc::unbounded_channel::<FromSupervisor>();
    let (checkout_env, workdir) = (a.env.clone(), args.workdir.clone());
    let report_checkouts = |requested: bool| {
        let (env, workdir, tx) = (checkout_env.clone(), workdir.clone(), checkouts_tx.clone());
        tokio::spawn(async move {
            let _ = tx.send(checkouts::message(&env, &workdir, requested, false).await);
        });
    };
    let mut uploads = uploads::Uploads::new(&home(args));
    let deadline = tokio::time::sleep(LINK_TIMEOUT);
    tokio::pin!(deadline);
    let event = loop {
        tokio::select! {
            line = a.stdout.next_line() => match line {
                Ok(Some(line)) => {
                    if line.trim().is_empty() { continue; }
                    let Ok(message) = serde_json::from_str::<Value>(&line) else {
                        tracing::warn!(line = %line.chars().take(200).collect::<String>(), "non-JSON line from agent");
                        continue;
                    };
                    if send(&mut sink, &FromSupervisor::Acp { message: message.clone() }).await.is_err() {
                        a.unsent = Some(message);
                        break Event::LinkEnded;
                    }
                    track(&mut a.waiting, &mut a.open, &message);
                }
                Ok(None) | Err(_) => break Event::AgentExited,
            },
            () = a.stdin.closed() => break Event::AgentExited,
            message = stream.next() => {
                deadline.as_mut().reset(tokio::time::Instant::now() + LINK_TIMEOUT);
                heartbeat();
                match message {
                    Some(Ok(Message::Text(text))) => match serde_json::from_str::<ToSupervisor>(&text) {
                        Ok(ToSupervisor::Acp { message }) => {
                            let mut line = serde_json::to_vec(&message)?;
                            line.push(b'\n');
                            if !a.stdin.write(line) {
                                break Event::AgentExited;
                            }
                            track(&mut a.open, &mut a.waiting, &message);
                        }
                        Ok(ToSupervisor::AgentReady(ready)) => {
                            // Before any turn: what runs under the agent now are its own helpers, not commands.
                            if a.helpers.is_none() {
                                a.helpers = a.child.id().map(shutdown::helpers);
                            }
                            a.ready = Some(ready);
                        }
                        Ok(ToSupervisor::SyncTranscript) => sync_transcript(&a.transcript_dir, &mut a.synced, &mut sink).await,
                        Ok(ToSupervisor::ResyncTranscript { name }) => {
                            a.synced.remove(&name);
                            sync_transcript(&a.transcript_dir, &mut a.synced, &mut sink).await;
                        }
                        Ok(ToSupervisor::Run { id, command, env, input, timeout_secs }) => {
                            let (base, cwd, results) = (a.env.clone(), a.cwd.clone(), results_tx.clone());
                            tokio::spawn(async move {
                                let result = run_command(
                                    &command,
                                    base.into_iter().chain(env),
                                    &cwd,
                                    &input,
                                    Duration::from_secs(timeout_secs),
                                )
                                .await;
                                let _ = results.send((id, result));
                            });
                        }
                        Ok(ToSupervisor::Restart) => break Event::Restart,
                        // The replica hands the session over: the agent carries on, linked there.
                        Ok(ToSupervisor::Redirect { address }) => break Event::Redirected(address),
                        Ok(ToSupervisor::RestartInTurn) => {
                            // Stopping the agent stops only its own process: a command it started since the runtime
                            // last heard would run on beside the next agent. It stays, and the runtime hears why.
                            let lines = match (a.child.id(), &a.helpers) {
                                (Some(pid), Some(helpers)) => shutdown::command_lines(pid, helpers),
                                _ => Vec::new(),
                            };
                            if lines.is_empty() {
                                break Event::Restart;
                            }
                            tracing::info!(commands = lines.len(), "not restarting the agent: its commands are running");
                            let told = FromSupervisor::RestartRefused { running: lines.len(), lines: lines.clone() };
                            if send(&mut sink, &told).await.is_err() {
                                break Event::LinkEnded;
                            }
                            commands_told = Some(lines);
                        }
                        Ok(ToSupervisor::ReportCheckouts) => report_checkouts(true),
                        Ok(ToSupervisor::KubeConfig(config)) => {
                            if let Err(e) = kube::write_kubeconfig(&home(args), config.as_ref(), &kube_ca(args)) {
                                tracing::warn!(error = %e, "writing the kubeconfig");
                            }
                            let namespace = config.as_ref().and_then(|c| c.namespace.as_deref());
                            if let Err(e) = kube::write_in_cluster_namespace(Path::new(kube::IN_CLUSTER), namespace) {
                                tracing::warn!(error = %e, "writing the in-cluster namespace");
                            }
                        }
                        Ok(ToSupervisor::GitIdentities(identities)) => match &a.git_identities {
                            Some(keeper) => {
                                keeper.set(identities);
                            }
                            // Launched before the runtime could read them: its git includes the file they go in.
                            None => {
                                a.git_identities =
                                    Some(git_identity::keep(args.workdir.clone(), a.env.clone(), identities));
                            }
                        },
                        Ok(ToSupervisor::WriteFile { id, dir, path, content }) => {
                            let (replaced, error) = match sealed::write(Path::new(&dir), &path, &content) {
                                Ok(replaced) => (replaced, None),
                                Err(e) => {
                                    tracing::warn!(%path, error = %e, "writing a sealed file");
                                    (false, Some(e))
                                }
                            };
                            if send(&mut sink, &FromSupervisor::FileWritten { id, replaced, error }).await.is_err() {
                                break Event::LinkEnded;
                            }
                        }
                        Ok(ToSupervisor::OpenStream { id, target, to }) => {
                            // Where the stream is awaited: the replica the runtime names (ADR 38), or else the one this
                            // link is on, even if the link drops meanwhile.
                            let runtime = linked::dial_back_to(to.as_deref(), &args.runtime);
                            let (args, failed) = (args.clone(), failed_tx.clone());
                            tokio::spawn(async move {
                                let opened = match streams::open(&args.workdir, &target).await {
                                    Ok(opened) => opened,
                                    Err(reason) => {
                                        tracing::info!(%id, ?target, %reason, "a stream couldn't be opened");
                                        let _ = failed.send(FromSupervisor::StreamFailed { id, reason });
                                        return;
                                    }
                                };
                                let path = format!("{}/{id}", sloppod_protocol::link::STREAM_PATH);
                                let socket = match connect(&args, &runtime, &path).await {
                                    Ok(socket) => socket,
                                    Err(e) => {
                                        let reason = format!("the session's pod couldn't dial the stream back: {e:#}");
                                        tracing::warn!(%id, %reason, "a stream wasn't dialled back");
                                        let _ = failed.send(FromSupervisor::StreamFailed { id, reason });
                                        return;
                                    }
                                };
                                if let Err(e) = streams::carry(socket, opened).await {
                                    tracing::warn!(%id, error = format!("{e:#}"), "a stream failed");
                                }
                            });
                        }
                        Ok(ToSupervisor::ToolsInstalled { id, tools, error }) => tools::answered(id, tools, error),
                        Ok(ToSupervisor::Upload { id, name, offset, content_b64, last }) => {
                            if let Some(answer) = uploads.piece(id, &name, offset, &content_b64, last)
                                && send(&mut sink, &answer).await.is_err()
                            {
                                break Event::LinkEnded;
                            }
                        }
                        Ok(ToSupervisor::Launch(_) | ToSupervisor::Attach { .. } | ToSupervisor::RetryLaunch) => {}
                        Err(e) => tracing::warn!(error = %e, "bad message from runtime"),
                    },
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break Event::LinkEnded,
                    Some(Ok(_)) => {}
                }
            },
            Some(message) = failed.recv() => {
                if send(&mut sink, &message).await.is_err() {
                    break Event::LinkEnded;
                }
            }
            Some(report) = checkouts.recv() => {
                if send(&mut sink, &report).await.is_err() {
                    break Event::LinkEnded;
                }
            }
            Some((id, result)) = results.recv() => {
                let (output, error) = match result {
                    Ok(output) => (Some(output), None),
                    Err(error) => (None, Some(error)),
                };
                if send(&mut sink, &FromSupervisor::RunResult { id, output, error }).await.is_err() {
                    break Event::LinkEnded;
                }
            }
            _ = ping.tick() => {
                if sink.send(Message::Ping(Vec::new().into())).await.is_err() {
                    break Event::LinkEnded;
                }
                let lines = match (a.child.id(), &a.helpers) {
                    (Some(pid), Some(helpers)) => shutdown::command_lines(pid, helpers),
                    // Not up yet, so nothing it runs is a command.
                    _ => Vec::new(),
                };
                if commands_told.as_ref() != Some(&lines) {
                    let running = lines.len();
                    let told = FromSupervisor::Commands { running, lines: lines.clone() };
                    if send(&mut sink, &told).await.is_err() {
                        break Event::LinkEnded;
                    }
                    commands_told = Some(lines);
                }
            }
            _ = memory_reports.failed() => break Event::LinkEnded,
            _ = disk.tick() => {
                report_checkouts(false);
                if let Some((used, size)) = disk_use(&args.workdir).await
                    && send(&mut sink, &FromSupervisor::Disk { used, size }).await.is_err()
                {
                    break Event::LinkEnded;
                }
            }
            up = late_up(a.late.as_mut()), if !late_told => {
                late_told = true;
                if up && send(&mut sink, &FromSupervisor::EndpointsUp).await.is_err() {
                    break Event::LinkEnded;
                }
            }
            _ = &mut deadline => {
                tracing::warn!("no word from the runtime; dropping the link");
                break Event::LinkEnded;
            }
            _ = terminate.recv() => break Event::Terminate,
        }
    };
    let ending = match event {
        Event::LinkEnded => Ending::Reconnect,
        Event::Redirected(address) => Ending::Redirect(address),
        Event::AgentExited => {
            let mut a = agent.take().expect("an agent is running");
            // Its stdin or stdout closing usually means it exited; one that lingers on is stopped.
            let status = match tokio::time::timeout(Duration::from_secs(5), a.child.wait()).await {
                Ok(status) => status.ok(),
                Err(_) => {
                    stop(&mut a.child).await;
                    None
                }
            };
            let _ = send(
                &mut sink,
                &FromSupervisor::AgentExited {
                    code: status.and_then(|s| s.code()),
                },
            )
            .await;
            sync_transcript(&a.transcript_dir, &mut a.synced, &mut sink).await;
            Ending::Reconnect
        }
        Event::Terminate => {
            tracing::info!("terminating");
            let mut a = agent.take().expect("an agent is running");
            // Before the agent is stopped, which ends what it started.
            let running = match (a.child.id(), &a.helpers) {
                (Some(pid), Some(helpers)) => shutdown::running(pid, helpers),
                _ => Vec::new(),
            };
            if !running.is_empty() {
                let _ = send(&mut sink, &FromSupervisor::ShutdownReport { running }).await;
            }
            stop(&mut a.child).await;
            // A last measurement once the agent has stopped writing, so a parked session shows what it keeps (#455).
            // `df` reads the filesystem's counters, so it takes milliseconds, well inside the grace period.
            if let Some((used, size)) = disk_use(&args.workdir).await {
                let _ = send(&mut sink, &FromSupervisor::Disk { used, size }).await;
            }
            // And of the checkouts, which the runtime keeps to decide whether the session can be archived (ADR 25).
            // Before the transcript, whose sync can be long, so the report doesn't wait on it.
            let report = checkouts::message(&a.env, &args.workdir, false, true).await;
            let _ = send(&mut sink, &report).await;
            sync_transcript(&a.transcript_dir, &mut a.synced, &mut sink).await;
            Ending::Terminate
        }
        // The runtime asks when the agent is quiet, or when its owner restarts it mid-turn, having gone quiet. The next
        // link launches it again.
        Event::Restart => {
            tracing::info!("restarting the agent");
            let mut a = agent.take().expect("an agent is running");
            stop(&mut a.child).await;
            sync_transcript(&a.transcript_dir, &mut a.synced, &mut sink).await;
            Ending::Reconnect
        }
    };
    let _ = tokio::time::timeout(Duration::from_secs(10), sink.close()).await;
    Ok(ending)
}

/// Whether the endpoints an agent started without answer now; never, for one that started with them all.
async fn late_up(late: Option<&mut tokio::sync::watch::Receiver<bool>>) -> bool {
    match late {
        Some(late) => late.wait_for(|up| *up).await.is_ok(),
        None => std::future::pending().await,
    }
}

/// What preparing the pod took, part by part, for the runtime's trace of the session's start.
struct Stages {
    from: u64,
    done: Vec<sloppod_protocol::link::Stage>,
}

impl Stages {
    fn new() -> Self {
        Self {
            from: epoch_ms(),
            done: Vec::new(),
        }
    }

    /// Ends the part since the last one ended (or since preparing began), as `name`.
    fn done(&mut self, name: &str) {
        let now = epoch_ms();
        self.done.push(sloppod_protocol::link::Stage {
            name: name.to_owned(),
            start_ms: self.from,
            end_ms: now,
        });
        self.from = now;
    }
}

fn epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64)
}

/// Prepares the pod and starts the agent; the link stays read meanwhile, so the runtime sees it's alive. Preparing that
/// fails is tried again on the link, after the wait `retries` says.
async fn launch_agent(
    args: &Args,
    launch: &Launch,
    sink: &mut Sink,
    stream: &mut SplitStream<WebSocketStream<MaybeTlsStream<TcpStream>>>,
    retries: &mut retries::Retries,
    mut relaunch: bool,
) -> anyhow::Result<Agent> {
    // Asked for a fresh launch before or while an attempt ran: if it fails, the next comes from the next link's
    // launch, at once.
    let (mut child, mut stages, missing, agent_env, client) = loop {
        if let Some(due) = retries.due() {
            if relaunch || wait_to_retry(due, sink, stream).await? {
                // The next link's launch has what changed, e.g. the grants, and is tried at once.
                retries.now();
                return Err(Relaunch.into());
            }
            // Not every stage says what it does, and the countdown no longer holds.
            send(
                sink,
                &FromSupervisor::Status {
                    message: "preparing the pod again".into(),
                },
            )
            .await?;
        }
        let mut stages = Stages::new();
        let prepared = listening(
            prepare(args, launch, sink, &mut stages),
            stream,
            &mut relaunch,
        )
        .await
        .context("the link failed while preparing the pod")?;
        let client = endpoints::client();
        let missing = if prepared.is_ok() {
            let missing = listening(
                wait_for_endpoints(&client, &launch.wait_for, sink),
                stream,
                &mut relaunch,
            )
            .await
            .context("the link failed while waiting for the agent's endpoints")?;
            stages.done("endpoints");
            missing
        } else {
            Vec::new()
        };
        let mut agent_env = Vec::new();
        let spawned = prepared.and_then(|env| {
            agent_env = env.clone();
            let [program, args @ ..] = &launch.command[..] else {
                bail!("the runtime sent no command to run");
            };
            Command::new(program)
                .args(args)
                .envs(env)
                .current_dir(&launch.cwd)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit())
                .kill_on_drop(true)
                .spawn()
                .with_context(|| format!("starting {:?} in {}", launch.command, launch.cwd))
        });
        match spawned {
            Ok(child) => break (child, stages, missing, agent_env, client),
            Err(e) => {
                let delay = retries.failed(stages.done.len(), tokio::time::Instant::now());
                tracing::warn!(error = format!("{e:#}"), retry_in = ?delay, "preparing the pod failed");
                send(
                    sink,
                    &FromSupervisor::Error {
                        message: format!("preparing the pod: {e:#}"),
                        retry_in_secs: Some(delay.as_secs()),
                    },
                )
                .await?;
            }
        }
    };
    retries.succeeded();
    let stdin = input::Input::new(child.stdin.take().context("agent stdin")?);
    let stdout = BufReader::new(child.stdout.take().context("agent stdout")?).lines();
    stages.done("spawn");
    let started = FromSupervisor::AgentStarted {
        missing: missing
            .iter()
            .map(|endpoint| endpoint.name.clone())
            .collect(),
        stages: stages.done,
    };
    send(sink, &started).await?;
    tracing::info!(session = %launch.session_id, "agent started");
    Ok(Agent {
        child,
        stdin,
        stdout,
        transcript_dir: launch.transcript_dir.clone(),
        ready: None,
        open: HashMap::new(),
        waiting: HashMap::new(),
        unsent: None,
        // The runtime has these already: what's synced from them is what's appended.
        synced: launch
            .transcript_files
            .iter()
            .map(|f| (f.name.clone(), f.len))
            .collect(),
        helpers: None,
        env: agent_env.clone(),
        cwd: launch.cwd.clone(),
        late: (!missing.is_empty())
            .then(|| endpoints::watch(client, missing, endpoints::WATCH_EVERY)),
        git_identities: launch
            .git_identities
            .clone()
            .map(|identities| git_identity::keep(args.workdir.clone(), agent_env, identities)),
    })
}

/// The runtime asked for a fresh launch while preparing the pod waited to try again (`RetryLaunch`).
#[derive(Debug)]
struct Relaunch;

impl std::fmt::Display for Relaunch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the runtime asked for a fresh launch")
    }
}

impl std::error::Error for Relaunch {}

/// Waits until `due` to prepare the pod again, saying how long in the session's status; whether the runtime asked for
/// a fresh launch sooner (`RetryLaunch`), as the user sent a message or the grants changed. Fails if the link closes or
/// is silent for [`LINK_TIMEOUT`] meanwhile.
async fn wait_to_retry(
    due: tokio::time::Instant,
    sink: &mut Sink,
    stream: &mut SplitStream<WebSocketStream<MaybeTlsStream<TcpStream>>>,
) -> anyhow::Result<bool> {
    let mut heard = tokio::time::Instant::now();
    loop {
        let remaining = due.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Ok(false);
        }
        send(
            sink,
            &FromSupervisor::Status {
                message: retries::waiting(remaining),
            },
        )
        .await?;
        tokio::select! {
            _ = tokio::time::sleep(retries::until_told(remaining)) => {}
            asked = listen(stream, Some(&mut heard)) => {
                asked.context("the link failed while waiting to prepare the pod again")?;
                tracing::info!("asked to prepare the pod again now");
                return Ok(true);
            }
        }
    }
}

/// Waits up to [`endpoints::WAIT`] for the agent's endpoints to answer, saying what it waits for; the ones that
/// still don't.
async fn wait_for_endpoints(
    client: &reqwest::Client,
    wanted: &[sloppod_protocol::link::Endpoint],
    sink: &mut Sink,
) -> Vec<sloppod_protocol::link::Endpoint> {
    let until = tokio::time::Instant::now() + endpoints::WAIT;
    let mut told = false;
    loop {
        let missing = endpoints::down(client, wanted).await;
        if missing.is_empty() {
            return missing;
        }
        if tokio::time::Instant::now() >= until {
            let names = endpoints::names(&missing);
            tracing::warn!(endpoints = %names, "starting the agent without endpoints that don't answer");
            let _ = send(
                sink,
                &FromSupervisor::Status {
                    message: format!("{names} didn't answer; the agent starts without them, and is restarted once they do"),
                },
            )
            .await;
            return missing;
        }
        if !told {
            told = true;
            let _ = send(
                sink,
                &FromSupervisor::Status {
                    message: format!("waiting for {} to answer", endpoints::names(&missing)),
                },
            )
            .await;
        }
        tokio::time::sleep(endpoints::WAIT_EVERY).await;
    }
}

/// Runs a command the runtime asked for, apart from the agent; what it printed, or why it failed.
async fn run_command(
    command: &[String],
    env: impl IntoIterator<Item = (String, String)>,
    cwd: &str,
    input: &str,
    timeout: Duration,
) -> Result<String, String> {
    let [program, args @ ..] = command else {
        return Err("no command to run".into());
    };
    let mut child = Command::new(program)
        .args(args)
        .envs(env)
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("starting {program}: {e}"))?;
    let mut stdin = child.stdin.take().ok_or("no stdin")?;
    // The input is written while the output is read, so neither waits on the other, and the timeout covers both.
    // A command that doesn't read all its input just leaves the rest unwritten.
    let write = async move {
        let _ = stdin.write_all(input.as_bytes()).await;
    };
    let io = async move { tokio::join!(write, child.wait_with_output()).1 };
    let output = tokio::time::timeout(timeout, io)
        .await
        .map_err(|_| format!("it took longer than {}s", timeout.as_secs()))?
        .map_err(|e| e.to_string())?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "it exited with {}: {}",
            output.status,
            stderr.trim()
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

async fn stop(child: &mut Child) {
    if let Some(pid) = child.id() {
        let _ = Command::new("kill")
            .arg("-TERM")
            .arg(pid.to_string())
            .status()
            .await;
        if tokio::time::timeout(Duration::from_secs(10), child.wait())
            .await
            .is_ok()
        {
            return;
        }
    }
    let _ = child.kill().await;
}

/// Fetches a transcript file from the runtime into `path`, through a partial file so a fetch cut off midway isn't
/// taken for the whole file next time.
/// Where the runtime serves a transcript file; the name is one path segment, whatever it contains.
fn transcript_url(base: &str, name: &str) -> anyhow::Result<reqwest::Url> {
    let mut url = reqwest::Url::parse(base)?;
    url.path_segments_mut()
        .map_err(|()| anyhow::anyhow!("the runtime URL {base} can't have a path"))?
        .pop_if_empty()
        .extend(
            sloppod_protocol::link::TRANSCRIPT_PATH
                .split('/')
                .filter(|s| !s.is_empty()),
        )
        .push(name);
    Ok(url)
}

async fn fetch_transcript(args: &Args, name: &str, path: &Path) -> anyhow::Result<()> {
    let token = std::fs::read_to_string(&args.token_file).context("reading the pod's token")?;
    let mut response = reqwest::Client::new()
        .get(transcript_url(&args.runtime.url(), name)?)
        .bearer_auth(token.trim())
        .send()
        .await?
        .error_for_status()
        .with_context(|| format!("fetching the transcript file {name}"))?;
    let partial = path.with_extension("jsonl.partial");
    let mut file = tokio::fs::File::create(&partial).await?;
    while let Some(chunk) = response.chunk().await? {
        file.write_all(&chunk).await?;
    }
    file.flush().await?;
    drop(file);
    tokio::fs::rename(&partial, path).await?;
    Ok(())
}

/// Where to sync a transcript file of `len` bytes from, given how much the runtime has; `None` when it's up to date.
/// A file that shrank (or one the runtime has none of) is sent whole.
fn sync_from(len: u64, synced: Option<u64>) -> Option<u64> {
    match synced {
        Some(have) if have == len => None,
        Some(have) if have < len => Some(have),
        _ => Some(0),
    }
}

/// Sends the runtime what was appended to each transcript file since the last sync (ADR 1). It stops at the first
/// send that fails, since the link is gone then.
/// The most of a transcript file one sync message carries.
const SYNC_CHUNK: usize = 4 << 20;

/// What's to sync, in pieces, so a file sent whole isn't one message the size of the file. Nothing to send is still
/// one piece: a file that became empty replaces the runtime's copy with nothing.
fn sync_pieces(content: &[u8]) -> Vec<&[u8]> {
    if content.is_empty() {
        return vec![content];
    }
    content.chunks(SYNC_CHUNK).collect()
}

async fn sync_transcript(dir: &str, synced: &mut HashMap<String, u64>, sink: &mut Sink) {
    let Ok(mut entries) = tokio::fs::read_dir(dir).await else {
        return;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name().to_string_lossy().into_owned();
        // Only names the runtime stores and a later pod restores.
        if !sloppod_protocol::link::is_transcript_file_name(&name) {
            continue;
        }
        let Ok(appended) = read_appended(&entry.path(), synced.get(&name).copied()).await else {
            continue;
        };
        let Some((offset, content)) = appended else {
            continue;
        };
        let pieces = sync_pieces(&content);
        // A replacement counts as synced only once all of it is sent; one cut off is sent whole again.
        let replacing = offset == 0 && pieces.len() > 1;
        let mut sent = offset;
        for piece in pieces {
            let message = FromSupervisor::TranscriptAppend {
                name: name.clone(),
                offset: sent,
                content_b64: base64::engine::general_purpose::STANDARD.encode(piece),
                replaces: (replacing && sent == 0).then_some(content.len() as u64),
            };
            if let Err(e) = send(sink, &message).await {
                tracing::warn!(error = %e, file = %name, "syncing the transcript failed");
                return;
            }
            sent += piece.len() as u64;
            if !replacing {
                synced.insert(name.clone(), sent);
            }
        }
        synced.insert(name, sent);
    }
}

/// What was appended to `path` since `synced` bytes of it were sent, with the offset it starts at; `None` if
/// nothing was. Only that part is read.
async fn read_appended(
    path: &Path,
    synced: Option<u64>,
) -> std::io::Result<Option<(u64, Vec<u8>)>> {
    let mut file = tokio::fs::File::open(path).await?;
    let len = file.metadata().await?.len();
    let Some(offset) = sync_from(len, synced) else {
        return Ok(None);
    };
    file.seek(std::io::SeekFrom::Start(offset)).await?;
    let mut content = Vec::new();
    file.read_to_end(&mut content).await?;
    Ok(Some((offset, content)))
}

/// Tells the agent which runtime build it's connected to. It's informational, so a failure doesn't stop anything.
fn write_runtime_info(args: &Args, build: Option<&str>) {
    let content = serde_json::to_vec_pretty(&serde_json::json!({ "build": build }))
        .expect("a JSON object serializes");
    if let Err(e) = write_file(&args.workdir.join(RUNTIME_INFO), &content) {
        tracing::warn!(error = %format!("{e:#}"), "writing the runtime info");
    }
}

fn write_file(path: &Path, content: &[u8]) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, content).with_context(|| format!("writing {}", path.display()))
}

/// gh extensions that come with the image; gh only finds extensions in its data directory, which is on the volume.
const GH_EXTENSIONS: &[&str] = &["/usr/local/bin/gh-stack"];

fn link_gh_extensions(home: &Path, extensions: &[&str]) -> anyhow::Result<()> {
    for binary in extensions.iter().map(Path::new).filter(|b| b.exists()) {
        let Some(name) = binary.file_name() else {
            continue;
        };
        let dir = home.join(".local/share/gh/extensions").join(name);
        let link = dir.join(name);
        if link.symlink_metadata().is_err() {
            std::fs::create_dir_all(&dir)?;
            std::os::unix::fs::symlink(binary, &link)?;
        }
    }
    Ok(())
}

/// The agent's home, on the workspace volume.
/// The runtime's CA as the pod has it, which the kubeconfig trusts for the kube listener.
fn kube_ca(args: &Args) -> PathBuf {
    args.workdir.join(".sloppod").join("ca.crt")
}

fn home(args: &Args) -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| args.workdir.join("home"))
}

/// Prepares the pod for the agent and returns its environment.
async fn prepare(
    args: &Args,
    launch: &Launch,
    sink: &mut Sink,
    stages: &mut Stages,
) -> anyhow::Result<Vec<(String, String)>> {
    let home = home(args).display().to_string();
    std::fs::create_dir_all(&home)?;
    if let Ok(tmp) = std::env::var("TMPDIR") {
        std::fs::create_dir_all(tmp)?;
    }
    link_gh_extensions(Path::new(&home), GH_EXTENSIONS)?;
    let mut env: Vec<(String, String)> = Vec::new();
    let path = std::env::var("PATH").unwrap_or_default();
    env.push((
        "PATH".into(),
        format!("{home}/.local/share/mise/shims:{home}/.local/bin:{path}"),
    ));
    env.push(("MISE_YES".into(), "1".into()));
    env.push(("GH_STACK_NO_UPDATE_NOTIFIER".into(), "1".into()));
    let store = tools::mounted();
    if let Some(store) = &store {
        env.extend(tools::env(Path::new(&home)));
        // All of it until the installer says which of its entries to hide.
        if let Err(e) = tools::build_view(store, Path::new(&home), &[], &[]) {
            tracing::warn!(
                error = format!("{e:#}"),
                "making the view of the tool store"
            );
        }
    }
    let mut git_config = vec![
        (
            "credential.helper".to_owned(),
            "!f() { echo username=x-access-token; echo password=sloppod-placeholder; }; f"
                .to_owned(),
        ),
        ("push.default".to_owned(), "current".to_owned()),
    ];
    // This launch's identities replace an earlier launch's, which may name someone the session no longer acts as, and
    // are written again with the checkouts' destinations once they're in place. Without them yet, the runtime sends
    // them once it can read them (`late_git_identities`); until then git refuses to commit rather than make one up
    // from the pod's user and host. A missing include is skipped.
    if let Some(identities) = &launch.git_identities {
        git_identity::write(&args.workdir.join(git_identity::DIR), identities, &[])?;
    } else {
        match std::fs::remove_file(git_identity::main_file(&args.workdir)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(e).context("removing the identities of an earlier launch");
            }
            _ => {}
        }
    }
    git_config.extend([
        (
            "include.path".to_owned(),
            git_identity::main_file(&args.workdir).display().to_string(),
        ),
        ("user.useConfigOnly".to_owned(), "true".to_owned()),
    ]);
    env.push(("GIT_CONFIG_COUNT".into(), git_config.len().to_string()));
    for (i, (key, value)) in git_config.into_iter().enumerate() {
        env.push((format!("GIT_CONFIG_KEY_{i}"), key));
        env.push((format!("GIT_CONFIG_VALUE_{i}"), value));
    }

    write_runtime_info(args, launch.runtime_build.as_deref());

    // The runtime's CA, for its listener, and the pod's, for the HTTPS proxy.
    args.connect.trust(launch.ca_pem.as_deref());
    let cas: Vec<&str> = [launch.ca_pem.as_deref(), args.connect.ca_pem.as_deref()]
        .into_iter()
        .flatten()
        .collect();
    if !cas.is_empty() {
        let dir = args.workdir.join(".sloppod");
        let ca_file = dir.join("ca.crt");
        let bundle_file = dir.join("ca-bundle.crt");
        let ca = cas.join("\n");
        write_file(&ca_file, ca.as_bytes())?;
        let mut bundle = std::fs::read(SYSTEM_BUNDLE).unwrap_or_default();
        bundle.push(b'\n');
        bundle.extend_from_slice(ca.as_bytes());
        write_file(&bundle_file, &bundle)?;
        let bundle = bundle_file.display().to_string();
        env.push(("NODE_EXTRA_CA_CERTS".into(), ca_file.display().to_string()));
        for var in [
            "SSL_CERT_FILE",
            "CURL_CA_BUNDLE",
            "GIT_SSL_CAINFO",
            "REQUESTS_CA_BUNDLE",
            "CARGO_HTTP_CAINFO",
            "PIP_CERT",
            "npm_config_cafile",
        ] {
            env.push((var.into(), bundle.clone()));
        }
    }
    // Where kube clients reach the API server: through the session's kube listener, with no token in the pod.
    let namespace = launch.kube.as_ref().and_then(|k| k.namespace.as_deref());
    if let Err(e) = kube::write_kubeconfig(Path::new(&home), launch.kube.as_ref(), &kube_ca(args)) {
        tracing::warn!(error = %e, "writing the kubeconfig");
    }
    if let Some(ca) = &launch.ca_pem
        && let Err(e) = kube::write_in_cluster(Path::new(kube::IN_CLUSTER), ca, namespace)
    {
        tracing::warn!(error = %e, "writing the in-cluster Kubernetes files");
    }
    if args.connect.proxied {
        env.extend(connect::proxy_env());
    }
    env.extend(launch.env.iter().cloned());

    write_launch_files(
        Path::new(&home),
        &args.workdir,
        &launch.files,
        launch.workspace_copied,
    )?;
    if let Some(skills) = &launch.skills {
        write_skills(skills)?;
    }

    std::fs::create_dir_all(&launch.transcript_dir)?;
    // Sessions without a repository work in an empty directory of their own.
    if launch.repo.is_none() {
        std::fs::create_dir_all(&launch.cwd)?;
    }
    stages.done("files");
    for file in &launch.transcript {
        if !sloppod_protocol::link::is_transcript_file_name(&file.name) {
            tracing::warn!(file = %file.name, "not restoring a transcript file with that name");
            continue;
        }
        let path = Path::new(&launch.transcript_dir).join(&file.name);
        if !path.exists() {
            let content = base64::engine::general_purpose::STANDARD.decode(&file.content_b64)?;
            write_file(&path, &content)?;
            tracing::info!(file = %file.name, "restored transcript");
        }
    }

    for TranscriptRef { name, .. } in &launch.transcript_files {
        if !sloppod_protocol::link::is_transcript_file_name(name) {
            tracing::warn!(file = %name, "not restoring a transcript file with that name");
            continue;
        }
        let path = Path::new(&launch.transcript_dir).join(name);
        if !path.exists() {
            fetch_transcript(args, name, &path).await?;
            tracing::info!(file = %name, "restored transcript");
        }
    }
    stages.done("transcript");

    if let Some(repo) = &launch.repo {
        let dir = Path::new(&repo.path);
        if !dir.join(".git").exists() {
            let _ = send(
                sink,
                &FromSupervisor::Status {
                    message: format!("cloning {}", repo.clone_url),
                },
            )
            .await;
            clone_checkout(&env, &home, repo).await?;
            stages.done("clone");
        } else if launch.workspace_copied {
            let _ = send(
                sink,
                &FromSupervisor::Status {
                    message: "resetting the copied checkout".into(),
                },
            )
            .await;
            let repaired = match take_over_copied_checkout(&env, &home, repo).await? {
                TakenOver::AsIs => None,
                TakenOver::Repaired => Some(
                    "the copied checkout was missing objects; dropped its remote-tracking refs and fetched again",
                ),
                TakenOver::Recloned => Some(
                    "the copied checkout was missing objects; cloned the repository afresh instead",
                ),
            };
            if let Some(message) = repaired {
                let _ = send(
                    sink,
                    &FromSupervisor::Status {
                        message: message.into(),
                    },
                )
                .await;
            }
            stages.done("copy");
        }
        if let Some(commit) = &repo.commit {
            // The commit itself, which the branch may have moved away from since; the branch if the remote won't
            // serve a commit by name.
            if run_cmd(&env, &repo.path, "git", &["fetch", "origin", commit])
                .await
                .is_err()
            {
                let Some(branch) = &repo.branch else {
                    bail!("couldn't fetch {commit}, and there's no branch to fetch it with");
                };
                let remote_branch = format!("refs/heads/{branch}");
                run_cmd(
                    &env,
                    &repo.path,
                    "git",
                    &["fetch", "origin", &remote_branch],
                )
                .await?;
            }
            run_cmd(&env, &repo.path, "git", &["checkout", "--detach", commit]).await?;
            stages.done("checkout");
        }
        let problem = if launch.install_tools && has_mise_config(dir) {
            let _ = send(
                sink,
                &FromSupervisor::Status {
                    message: match store {
                        Some(_) => "getting tools from the tool store".into(),
                        None => "installing tools with mise".into(),
                    },
                },
            )
            .await;
            let problem = if !dir.join("mise.lock").exists() {
                Some(
                    "the repository has no mise.lock, so its tools weren't installed; add one with `mise lock`"
                        .to_owned(),
                )
            } else if let Err(e) =
                run_cmd(&env, &repo.path, "mise", &["trust", "--yes", "--all"]).await
            {
                Some(format!("mise install failed: {e:#}"))
            } else if let Some(store) = &store {
                tools_from_store(
                    store,
                    &env,
                    Path::new(&home),
                    repo,
                    launch.runtime_build.as_deref(),
                    sink,
                )
                .await
            } else {
                run_cmd(&locked_install_env(&env), &repo.path, "mise", &["install"])
                    .await
                    .err()
                    .map(|e| format!("mise install failed: {e:#}"))
            };
            if let Some(message) = &problem {
                let _ = send(
                    sink,
                    &FromSupervisor::Status {
                        message: message.clone(),
                    },
                )
                .await;
            }
            stages.done("tools");
            problem
        } else {
            None
        };
        // Kept past the agent being ready, so a problem stays shown, and one a start before had is cleared.
        let _ = send(sink, &FromSupervisor::Tools { problem }).await;
    }
    // Toolchains land in the store while sessions run, so the links are made again on every start.
    if let Some(store) = &store
        && let Err(e) = tools::link_rust(store, Path::new(&home))
    {
        tracing::warn!(
            error = format!("{e:#}"),
            "linking the tool store's rust toolchains"
        );
    }
    if let Some(identities) = &launch.git_identities {
        git_identity::write_for_launch(&args.workdir, &env, identities).await?;
    }
    Ok(env)
}

/// How long a session waits for the tool store's installer, which may first wait for other sessions' installs.
const STORE_WAIT: Duration = Duration::from_secs(60 * 60);

/// Asks the runtime's installer for the repository's locked tools (ADR 12), unless an earlier start was given a settled
/// answer to the same request ([`tools::kept`]), and makes shims for what the store holds; the tools the store doesn't
/// take by design install into the session's own volume, locked and verified as without a store. Why any tool isn't
/// there, if one isn't: tools refused for cause aren't installed into the volume instead.
async fn tools_from_store(
    store: &Path,
    env: &[(String, String)],
    home: &Path,
    repo: &Repo,
    build: Option<&str>,
    sink: &mut Sink,
) -> Option<String> {
    let request = match tools::request(Path::new(&repo.path), &tool_store::platform()) {
        Ok(request) => request,
        Err(e) => return Some(format!("the repository's tools weren't installed: {e:#}")),
    };
    let (outcomes, error) = match tools::kept(home, store, &request, build) {
        Some(outcomes) => {
            tracing::info!("the tools are as at the last start; not asking the tool store again");
            (outcomes, None)
        }
        None => {
            let id = uuid::Uuid::new_v4();
            let waiting = tools::expect(id);
            if let Err(e) = send(
                sink,
                &FromSupervisor::InstallTools {
                    id,
                    request: request.clone(),
                },
            )
            .await
            {
                return Some(format!("asking the tool store failed: {e:#}"));
            }
            let (outcomes, error) = waiting.answer(STORE_WAIT).await;
            tools::keep(home, &request, build, &outcomes, error.as_deref());
            (outcomes, error)
        }
    };
    let aliases = tools::aliases(&request);
    let hidden = hidden_entries(store, env, repo, &outcomes, &aliases).await;
    if let Err(e) = tools::build_view(store, home, &hidden, &aliases) {
        tracing::warn!(
            error = format!("{e:#}"),
            "making the view of the tool store"
        );
    }
    // Before making shims: rust's come from the proxies the links put in the session's `CARGO_HOME`.
    if let Err(e) = tools::link_rust(store, home) {
        tracing::warn!(
            error = format!("{e:#}"),
            "linking the tool store's rust toolchains"
        );
    }
    let mut local_failure = None;
    if tools::local_enabled_tools(&outcomes).is_some() {
        let _ = send(
            sink,
            &FromSupervisor::Status {
                message:
                    "installing the tools the tool store doesn't take into the session's volume"
                        .into(),
            },
        )
        .await;
        local_failure = install_not_taken(store, home, env, &repo.path, &outcomes)
            .await
            .err()
            .map(|e| format!("{e:#}"));
    }
    if let Err(e) = run_cmd(env, &repo.path, "mise", &["reshim"]).await {
        tracing::warn!(
            error = format!("{e:#}"),
            "making shims for the tool store's tools"
        );
    }
    tools::report(&outcomes, error.as_deref(), local_failure.as_deref())
}

/// Installs the tools the store doesn't take ([`tools::local_installs`]) into the session's volume, from the
/// repository's config at `dir`, with a rustup of the session's own when rust is among them.
async fn install_not_taken(
    store: &Path,
    home: &Path,
    env: &[(String, String)],
    dir: &str,
    outcomes: &[sloppod_protocol::tool_store::ToolOutcome],
) -> anyhow::Result<()> {
    let Some(enabled) = tools::local_enabled_tools(outcomes) else {
        return Ok(());
    };
    if let Err(e) = tools::own_rustup(store, home, outcomes) {
        tracing::warn!(
            error = format!("{e:#}"),
            "giving the session a rustup of its own"
        );
    }
    run_cmd(&local_install_env(env, &enabled), dir, "mise", &["install"]).await
}

/// `env` for installing the repository's tools the store doesn't take into the session's volume: a locked install, as
/// without a store, of only the tools in `enabled` ([`tools::local_enabled_tools`]).
fn local_install_env(env: &[(String, String)], enabled: &str) -> Vec<(String, String)> {
    let mut env = locked_install_env(env);
    env.push(("MISE_ENABLE_TOOLS".into(), enabled.to_owned()));
    env
}

/// `env` for installing the repository's tools: only locked versions, verified against the lockfile's checksums and
/// provenance (ADR 12). Only for that install: the agent may still add tools and lock them. Quiet, so a failure's
/// error, which the session keeps and tells the agent of when it differs from the last start's, has no progress lines
/// with timings that differ on every start.
fn locked_install_env(env: &[(String, String)]) -> Vec<(String, String)> {
    let mut env = env.to_vec();
    env.push(("MISE_LOCKED".into(), "1".into()));
    env.push(("MISE_LOCKED_VERIFY_PROVENANCE".into(), "1".into()));
    env.push(("MISE_QUIET".into(), "1".into()));
    env
}

/// Whether the session's view of the store leaves out the store's entry for `outcome`'s tool, if it has one: an entry
/// the installer refused as differing from upstream, or the build without options of a tool the store doesn't take
/// because it has options, which then installs into the session's volume rather than resolving to that build. Rust
/// stays: the session's rust toolchains link to the store's whatever the view holds.
fn hidden_in_view(outcome: &sloppod_protocol::tool_store::ToolOutcome) -> bool {
    use sloppod_protocol::tool_store::{Refusal, ToolResult};
    match &outcome.result {
        ToolResult::Refused {
            reason: Refusal::StoreDiffers,
            ..
        } => true,
        ToolResult::Refused {
            reason: Refusal::Unsupported,
            ..
        } => !matches!(outcome.tool.as_str(), "rust" | "core:rust"),
        _ => false,
    }
}

/// Where in the store (`<tool dir>/<version>`) the entries are that [`hidden_in_view`] leaves out of the session's
/// view, as mise finds them there, or under the directory the installer names by the tool's backend (`aliases`).
async fn hidden_entries(
    store: &Path,
    env: &[(String, String)],
    repo: &Repo,
    outcomes: &[sloppod_protocol::tool_store::ToolOutcome],
    aliases: &[(PathBuf, PathBuf)],
) -> Vec<PathBuf> {
    let mut env = env.to_vec();
    env.push((
        "MISE_SHARED_INSTALL_DIRS".into(),
        store.display().to_string(),
    ));
    let mut hidden = Vec::new();
    for outcome in outcomes {
        let Some(version) = &outcome.version else {
            continue;
        };
        if !hidden_in_view(outcome) {
            continue;
        }
        // A tool the store doesn't take is usually not in it at all, or only in the session's own volume.
        let expected = matches!(
            outcome.result,
            sloppod_protocol::tool_store::ToolResult::Refused {
                reason: sloppod_protocol::tool_store::Refusal::StoreDiffers,
                ..
            }
        );
        let named = tools::install_dir(&outcome.tool);
        let installed: Vec<PathBuf> = aliases
            .iter()
            .filter(|(n, _)| *n == named)
            .map(|(_, i)| i.join(version))
            .filter(|entry| store.join(entry).exists())
            .collect();
        if !installed.is_empty() {
            hidden.extend(installed);
            continue;
        }
        let spec = format!("{}@{version}", outcome.tool);
        let found = Command::new("mise")
            .args(["where", &spec])
            .envs(env.iter().cloned())
            .current_dir(&repo.path)
            .stdin(Stdio::null())
            .output()
            .await;
        match found {
            Ok(output) if output.status.success() => {
                let path = String::from_utf8_lossy(&output.stdout).trim().to_owned();
                match Path::new(&path).strip_prefix(store) {
                    Ok(entry) => hidden.push(entry.to_owned()),
                    Err(_) if expected => {
                        tracing::warn!(%spec, %path, "a refused store entry isn't in the store")
                    }
                    Err(_) => {}
                }
            }
            Ok(output) if expected => {
                tracing::warn!(%spec, stderr = %String::from_utf8_lossy(&output.stderr), "finding a refused store entry")
            }
            Ok(_) => {}
            Err(e) => tracing::warn!(%spec, error = %e, "running mise where"),
        }
    }
    hidden
}

/// Clones the session's repository into its path and puts it on the session's branch.
async fn clone_checkout(env: &[(String, String)], home: &str, repo: &Repo) -> anyhow::Result<()> {
    run_cmd(env, home, "git", &["clone", &repo.clone_url, &repo.path]).await?;
    check_out_session_branch(env, repo, false).await
}

/// What taking over a copied checkout took.
#[derive(Debug, PartialEq, Eq)]
enum TakenOver {
    AsIs,
    /// Its remote-tracking refs pointed at objects it didn't have; they were dropped.
    Repaired,
    /// It was missing more than that, so it was replaced with a fresh clone, without the caches.
    Recloned,
}

/// [`reset_copied_checkout`], mending the copy when it's damaged (#512). A volume cloned while the other session ran
/// holds what had reached its disk, not what was still in that pod's page cache, so the objects of a fetch made just
/// before can be missing while the refs to them are there. Remote-tracking refs are dropped, since a fetch brings
/// them back; a checkout that's still not whole after that is cloned afresh. A failure that isn't damage (the origin
/// unreachable, say) is returned as it is, and the checkout is left alone.
async fn take_over_copied_checkout(
    env: &[(String, String)],
    home: &str,
    repo: &Repo,
) -> anyhow::Result<TakenOver> {
    let Err(e) = reset_copied_checkout(env, repo).await else {
        return Ok(TakenOver::AsIs);
    };
    if is_whole(env, repo).await {
        return Err(e);
    }
    tracing::warn!(
        error = format!("{e:#}"),
        "the copied checkout is missing objects; repairing it"
    );
    let repaired = async {
        let refs = git_output(
            env,
            &repo.path,
            &["for-each-ref", "--format=%(refname)", "refs/remotes"],
        )
        .await?;
        for name in refs.lines() {
            run_cmd(
                env,
                &repo.path,
                "git",
                &["update-ref", "--no-deref", "-d", name],
            )
            .await?;
        }
        if !is_whole(env, repo).await {
            bail!("it's still missing objects without its remote-tracking refs");
        }
        reset_copied_checkout(env, repo).await
    }
    .await;
    match repaired {
        Ok(()) => Ok(TakenOver::Repaired),
        Err(e) => {
            tracing::warn!(
                error = format!("{e:#}"),
                "repairing the copied checkout; cloning afresh"
            );
            std::fs::remove_dir_all(&repo.path)
                .with_context(|| format!("removing {}", repo.path))?;
            clone_checkout(env, home, repo).await?;
            Ok(TakenOver::Recloned)
        }
    }
}

/// Whether every object the checkout's refs, reflogs and index reach is there.
async fn is_whole(env: &[(String, String)], repo: &Repo) -> bool {
    run_cmd(
        env,
        &repo.path,
        "git",
        &[
            "fsck",
            "--connectivity-only",
            "--no-dangling",
            "--no-progress",
        ],
    )
    .await
    .is_ok()
}

/// Puts the checkout on the session's branch: the branch itself if the origin has it, else a new one from `from` if
/// that's given and there, else from the origin's default branch. `copied` says the directory is a copy of another
/// session's checkout, whose own branch `HEAD` is, so the default branch is fetched rather than assumed. A session that
/// names its own branches (ADR 2, 2026-12-10) has none yet: its checkout is left on `from`, detached, or the default
/// branch, and it checks out a branch once one is granted.
async fn check_out_session_branch(
    env: &[(String, String)],
    repo: &Repo,
    copied: bool,
) -> anyhow::Result<()> {
    let exists = match &repo.branch {
        Some(branch) => Command::new("git")
            .envs(env.iter().cloned())
            .current_dir(&repo.path)
            .args([
                "ls-remote",
                "--exit-code",
                "--heads",
                "origin",
                &format!("refs/heads/{branch}"),
            ])
            .stdout(Stdio::null())
            .status()
            .await?
            .success(),
        None => false,
    };
    let start = if let (true, Some(branch)) = (exists, &repo.branch) {
        run_cmd(
            env,
            &repo.path,
            "git",
            &["fetch", "origin", &format!("refs/heads/{branch}")],
        )
        .await?;
        "FETCH_HEAD"
    } else {
        let from = match &repo.from {
            Some(from) => run_cmd(
                env,
                &repo.path,
                "git",
                &["fetch", "origin", &format!("refs/heads/{from}")],
            )
            .await
            .is_ok(),
            None => false,
        };
        if from {
            "FETCH_HEAD"
        } else if copied {
            run_cmd(env, &repo.path, "git", &["fetch", "origin", "HEAD"]).await?;
            "FETCH_HEAD"
        } else {
            "HEAD"
        }
    };
    match &repo.branch {
        Some(branch) => {
            run_cmd(
                env,
                &repo.path,
                "git",
                &["checkout", "-f", "-B", branch, start],
            )
            .await
        }
        // A fresh clone is on the default branch already.
        None if start == "HEAD" => Ok(()),
        None => {
            run_cmd(
                env,
                &repo.path,
                "git",
                &["checkout", "-f", "--detach", start],
            )
            .await
        }
    }
}

/// Git's half-finished operations, which a forced checkout leaves in place.
const GIT_OPERATION_STATE: &[&str] = &[
    "rebase-merge",
    "rebase-apply",
    "MERGE_HEAD",
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
    "BISECT_LOG",
    "sequencer",
];

/// Removes the `*.lock` files in a git directory (`index.lock`, `config.lock`, `HEAD.lock`, those on refs and
/// reflogs): the process that held them was the other session's, on a volume that was copied while it ran, so
/// nothing here will ever release them.
fn remove_git_locks(git_dir: &Path) -> anyhow::Result<()> {
    fn walk(dir: &Path, recurse: bool) -> anyhow::Result<()> {
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e).with_context(|| format!("reading {}", dir.display())),
        };
        for entry in entries {
            let path = entry?.path();
            if path.is_dir() {
                if recurse {
                    walk(&path, true)?;
                }
            } else if path.extension().is_some_and(|e| e == "lock") {
                std::fs::remove_file(&path)
                    .with_context(|| format!("removing {}", path.display()))?;
            }
        }
        Ok(())
    }
    walk(git_dir, false)?;
    walk(&git_dir.join("refs"), true)?;
    walk(&git_dir.join("logs"), true)
}

/// Takes a checkout copied from another session's volume over as this session's: its branch, the origin it points
/// at, and nothing of the other session's work in it. Ignored files stay: they are the build caches the copy is for.
async fn reset_copied_checkout(env: &[(String, String)], repo: &Repo) -> anyhow::Result<()> {
    let git_dir = Path::new(&repo.path).join(".git");
    remove_git_locks(&git_dir)?;
    for name in GIT_OPERATION_STATE {
        let path = git_dir.join(name);
        let removed = if path.is_dir() {
            std::fs::remove_dir_all(&path)
        } else {
            std::fs::remove_file(&path)
        };
        if let Err(e) = removed
            && e.kind() != std::io::ErrorKind::NotFound
        {
            return Err(e).with_context(|| format!("removing {}", path.display()));
        }
    }
    // Only the session's repository, at the URL the runtime gave: the other session may have added or changed remotes.
    let remotes = git_output(env, &repo.path, &["remote"]).await?;
    for remote in remotes.lines().filter(|r| *r != "origin") {
        run_cmd(env, &repo.path, "git", &["remote", "remove", remote]).await?;
    }
    if remotes.lines().any(|r| r == "origin") {
        run_cmd(
            env,
            &repo.path,
            "git",
            &["remote", "set-url", "origin", &repo.clone_url],
        )
        .await?;
    } else {
        run_cmd(
            env,
            &repo.path,
            "git",
            &["remote", "add", "origin", &repo.clone_url],
        )
        .await?;
    }
    check_out_session_branch(env, repo, true).await?;
    run_cmd(env, &repo.path, "git", &["clean", "-ffd"]).await?;
    run_cmd(env, &repo.path, "git", &["stash", "clear"]).await?;
    // The other session's branches, which would otherwise be offered here as if they were this one's.
    let branches = git_output(
        env,
        &repo.path,
        &["for-each-ref", "--format=%(refname)", "refs/heads"],
    )
    .await?;
    let own = repo.branch.as_ref().map(|b| format!("refs/heads/{b}"));
    for branch in branches.lines().filter(|b| own.as_deref() != Some(*b)) {
        run_cmd(env, &repo.path, "git", &["update-ref", "-d", branch]).await?;
    }
    run_cmd(
        env,
        &repo.path,
        "git",
        &["reflog", "expire", "--expire=now", "--all"],
    )
    .await
}

/// What `git` prints on stdout, for a command that succeeds.
async fn git_output(env: &[(String, String)], cwd: &str, args: &[&str]) -> anyhow::Result<String> {
    let output = Command::new("git")
        .args(args)
        .envs(env.iter().cloned())
        .current_dir(cwd)
        .stdin(Stdio::null())
        .output()
        .await
        .context("running git")?;
    if !output.status.success() {
        bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Writes the files the launch asks for. On a copied volume the other session's agent state goes first, so nothing
/// of it is there for the files, or the transcript restored after them, to mix with.
fn write_launch_files(
    home: &Path,
    workdir: &Path,
    files: &[File],
    copied: bool,
) -> anyhow::Result<()> {
    if copied {
        forget_copied_session(home, workdir, files)?;
    }
    for file in files {
        let path = Path::new(&file.path);
        if file.overwrite || !path.exists() {
            write_file(path, file.content.as_bytes())?;
        }
    }
    Ok(())
}

/// The file in a skills directory naming the skills the supervisor wrote there, one per line, so it takes away
/// those the owner no longer has and leaves the rest (the agent's own) alone.
const SKILLS_WRITTEN: &str = ".sloppod-skills";

/// Writes the owner's skills where the agent loads them (#403), each into a directory of its own that's emptied
/// first, and removes the ones it wrote before that aren't among them now.
fn write_skills(skills: &sloppod_protocol::link::Skills) -> anyhow::Result<()> {
    use sloppod_protocol::link::{is_skill_file_path, is_skill_name};
    use std::os::unix::fs::PermissionsExt;

    let dir = Path::new(&skills.dir);
    std::fs::create_dir_all(dir)?;
    let record = dir.join(SKILLS_WRITTEN);
    let before = std::fs::read_to_string(&record).unwrap_or_default();
    let now: Vec<&str> = skills
        .skills
        .iter()
        .map(|s| s.name.as_str())
        .filter(|name| is_skill_name(name))
        .collect();
    for gone in before
        .lines()
        .filter(|name| is_skill_name(name) && !now.contains(name))
    {
        remove_dir_if_there(&dir.join(gone))?;
    }
    for skill in &skills.skills {
        if !is_skill_name(&skill.name) {
            tracing::warn!(skill = %skill.name, "not writing a skill with that name");
            continue;
        }
        let skill_dir = dir.join(&skill.name);
        remove_dir_if_there(&skill_dir)?;
        let written = skill.files.iter().try_for_each(|file| {
            if !is_skill_file_path(&file.path) {
                tracing::warn!(skill = %skill.name, file = %file.path, "not writing a skill file with that path");
                return Ok(());
            }
            let path = skill_dir.join(&file.path);
            let content = base64::engine::general_purpose::STANDARD.decode(&file.content_b64)?;
            write_file(&path, &content)?;
            let mode = if file.executable { 0o755 } else { 0o644 };
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode))?;
            anyhow::Ok(())
        });
        // One skill that can't be written leaves the agent without it, not without a start.
        if let Err(e) = written {
            tracing::warn!(skill = %skill.name, error = %e, "leaving out a skill that couldn't be written");
            remove_dir_if_there(&skill_dir)?;
        }
    }
    let mut written = now.join("\n");
    written.push('\n');
    write_file(&record, written.as_bytes())
}

fn remove_dir_if_there(dir: &Path) -> anyhow::Result<()> {
    match std::fs::remove_dir_all(dir) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("removing {}", dir.display())),
    }
}

/// Where the agents sloppod runs keep their state and transcripts, under the workdir.
const AGENT_STATE_DIRS: &[&str] = &[".claude", ".codex"];

/// Files in the home directory that record what a session did there.
const HOME_TRACES: &[&str] = &[
    ".claude.json",
    ".config/gh/hosts.yml",
    ".bash_history",
    ".zsh_history",
    ".python_history",
    ".node_repl_history",
    ".lesshst",
    ".viminfo",
    ".git-credentials",
];

/// Removes what a copied volume holds of the session it was copied from: each agent's own directory (the parent
/// directories of the files sloppod writes for it, where it keeps its state and transcripts too) and the traces of
/// its use in `home`. The directories in `keep` are never removed, whatever a launch asks for.
fn forget_copied_session(home: &Path, workdir: &Path, files: &[File]) -> anyhow::Result<()> {
    // The state directories of the agents sloppod knows, whichever one this session runs: a child may use another
    // agent than its parent, and then its launch files name only its own.
    let known: Vec<PathBuf> = AGENT_STATE_DIRS.iter().map(|d| workdir.join(d)).collect();
    let mut dirs: Vec<&Path> = files
        .iter()
        .filter_map(|f| Path::new(&f.path).parent())
        .chain(known.iter().map(PathBuf::as_path))
        .filter(|dir| dir.components().count() > 1 && *dir != workdir && !home.starts_with(dir))
        .collect();
    dirs.sort();
    dirs.dedup();
    for dir in dirs {
        match std::fs::remove_dir_all(dir) {
            Ok(()) => {
                tracing::info!(dir = %dir.display(), "removed the copied session's agent state")
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("removing {}", dir.display())),
        }
    }
    for name in HOME_TRACES {
        match std::fs::remove_file(home.join(name)) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("removing ~/{name}")),
        }
    }
    Ok(())
}

fn has_mise_config(dir: &Path) -> bool {
    [
        "mise.toml",
        ".mise.toml",
        "mise/config.toml",
        ".mise/config.toml",
        ".tool-versions",
    ]
    .iter()
    .any(|f| dir.join(f).exists())
}

async fn run_cmd(
    env: &[(String, String)],
    cwd: &str,
    program: &str,
    args: &[&str],
) -> anyhow::Result<()> {
    let output = Command::new(program)
        .args(args)
        .envs(env.iter().cloned())
        .current_dir(cwd)
        .stdin(Stdio::null())
        .output()
        .await
        .with_context(|| format!("running {program}"))?;
    if !output.status.success() {
        bail!(
            "{program} {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

/// How much of the volume `path` is on is used, and its size, in bytes, as `df` says.
async fn disk_use(path: &std::path::Path) -> Option<(u64, u64)> {
    let output = tokio::process::Command::new("df")
        .args(["-B1", "--output=used,size"])
        .arg(path)
        .output()
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_df(&String::from_utf8_lossy(&output.stdout))
}

/// `df -B1 --output=used,size`'s numbers: a header line, then used and size.
fn parse_df(output: &str) -> Option<(u64, u64)> {
    let mut numbers = output.lines().nth(1)?.split_whitespace();
    Some((numbers.next()?.parse().ok()?, numbers.next()?.parse().ok()?))
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_sessions_own_installs_are_quiet() {
        // mise's progress lines carry timings, which made every pod start tell the agent of the same failure anew.
        let env = super::locked_install_env(&[]);
        assert!(env.contains(&("MISE_QUIET".into(), "1".into())));
    }

    #[test]
    fn a_sync_goes_in_bounded_pieces_and_an_empty_file_still_syncs() {
        let big = vec![b'x'; SYNC_CHUNK * 2 + 1];
        let lens: Vec<usize> = sync_pieces(&big).iter().map(|p| p.len()).collect();
        assert_eq!(lens, [SYNC_CHUNK, SYNC_CHUNK, 1]);
        assert_eq!(sync_pieces(b""), [b"" as &[u8]]);
    }

    #[test]
    fn the_link_connects_to_the_urls_host_and_port() {
        let addr = |url: &str| {
            link_addr(
                &ws_url(url, PATH)
                    .into_client_request()
                    .unwrap()
                    .uri()
                    .clone(),
            )
            .unwrap()
        };
        assert_eq!(addr("http://sloppod:8081"), ("sloppod".into(), 8081));
        assert_eq!(addr("http://sloppod"), ("sloppod".into(), 80));
        assert_eq!(
            addr("https://sloppod.example"),
            ("sloppod.example".into(), 443)
        );
        assert_eq!(addr("http://[::1]:8081"), ("::1".into(), 8081));
    }

    #[test]
    fn a_transcript_name_is_one_path_segment() {
        for (name, path) in [
            ("a.jsonl", "/link/v1/transcript/a.jsonl"),
            ("a#b.jsonl", "/link/v1/transcript/a%23b.jsonl"),
            ("a?b.jsonl", "/link/v1/transcript/a%3Fb.jsonl"),
            ("a%b.jsonl", "/link/v1/transcript/a%25b.jsonl"),
        ] {
            let url = transcript_url("http://sloppod:8080/", name).unwrap();
            assert_eq!(url.path(), path, "{name}");
            assert_eq!((url.query(), url.fragment()), (None, None));
        }
    }

    use super::*;
    use serde_json::json;

    #[test]
    fn requests_stay_open_until_answered() {
        let (mut open, mut waiting) = (HashMap::new(), HashMap::new());
        let prompt = json!({"jsonrpc": "2.0", "id": 7, "method": "session/prompt", "params": {}});
        track(&mut open, &mut waiting, &prompt);
        let question =
            json!({"jsonrpc": "2.0", "id": 7, "method": "elicitation/create", "params": {}});
        track(&mut waiting, &mut open, &question);
        track(
            &mut waiting,
            &mut open,
            &json!({"jsonrpc": "2.0", "method": "session/update", "params": {}}),
        );
        assert_eq!(open.values().collect::<Vec<_>>(), [&prompt]);
        assert_eq!(waiting.values().collect::<Vec<_>>(), [&question]);

        // The runtime answers the question; the agent's id 7 is a different request from the runtime's.
        track(
            &mut open,
            &mut waiting,
            &json!({"jsonrpc": "2.0", "id": 7, "result": {}}),
        );
        assert!(waiting.is_empty());
        assert_eq!(open.len(), 1);
        track(
            &mut waiting,
            &mut open,
            &json!({"jsonrpc": "2.0", "id": 7, "result": {}}),
        );
        assert!(open.is_empty());
    }
}

#[cfg(test)]
mod gh_extension_tests {
    use super::*;

    #[test]
    fn links_extensions_that_exist() {
        let root = std::env::temp_dir().join(format!("gh-ext-{}", std::process::id()));
        let binary = root.join("gh-stack");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(&binary, "").unwrap();
        let home = root.join("home");
        let extensions = [binary.to_str().unwrap(), "/nonexistent/gh-other"];

        link_gh_extensions(&home, &extensions).unwrap();
        // A second start finds the link already there.
        link_gh_extensions(&home, &extensions).unwrap();

        let link = home.join(".local/share/gh/extensions/gh-stack/gh-stack");
        assert_eq!(std::fs::read_link(&link).unwrap(), binary);
        assert!(!home.join(".local/share/gh/extensions/gh-other").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }
}

#[cfg(test)]
mod sync_tests {
    use super::{read_appended, sync_from};

    #[test]
    fn syncs_only_what_was_appended() {
        assert_eq!(sync_from(100, None), Some(0));
        assert_eq!(sync_from(100, Some(100)), None);
        assert_eq!(sync_from(150, Some(100)), Some(100));
        assert_eq!(sync_from(80, Some(100)), Some(0));
        assert_eq!(sync_from(0, Some(0)), None);
    }

    #[tokio::test]
    async fn reads_only_what_was_appended() {
        let path = std::env::temp_dir().join(format!("sloppod-sync-{}.jsonl", std::process::id()));
        std::fs::write(&path, b"one\ntwo\n").unwrap();
        assert_eq!(
            read_appended(&path, None).await.unwrap(),
            Some((0, b"one\ntwo\n".to_vec()))
        );
        assert_eq!(
            read_appended(&path, Some(4)).await.unwrap(),
            Some((4, b"two\n".to_vec()))
        );
        assert_eq!(read_appended(&path, Some(8)).await.unwrap(), None);
        assert_eq!(
            read_appended(&path, Some(20)).await.unwrap(),
            Some((0, b"one\ntwo\n".to_vec()))
        );
        std::fs::remove_file(&path).unwrap();
    }
}

#[cfg(test)]
mod run_tests {
    use super::*;

    fn sh(script: &str) -> Vec<String> {
        vec!["sh".into(), "-c".into(), script.into()]
    }

    #[tokio::test]
    async fn a_command_gets_its_input_and_the_agents_environment() {
        let env = [
            ("JUDGE".to_owned(), "base".to_owned()),
            ("JUDGE".to_owned(), "changed".to_owned()),
        ];
        let out = run_command(
            &sh("cat; echo \" $JUDGE\""),
            env,
            "/",
            "hello",
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        assert_eq!(out, "hello changed\n");
    }

    #[tokio::test]
    async fn a_failure_or_a_timeout_says_why() {
        let failed = run_command(
            &sh("echo oops >&2; exit 3"),
            [],
            "/",
            "",
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
        assert!(failed.contains("oops"), "{failed}");
        let slow = run_command(&sh("sleep 5"), [], "/", "", Duration::from_millis(100))
            .await
            .unwrap_err();
        assert!(slow.contains("longer than"), "{slow}");
        assert!(
            run_command(&[], [], "/", "", Duration::from_secs(1))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn input_larger_than_a_pipe_never_blocks() {
        let big = "x".repeat(4 << 20);
        // A command that doesn't read its input.
        let out = run_command(&sh("echo done"), [], "/", &big, Duration::from_secs(5))
            .await
            .unwrap();
        assert_eq!(out, "done\n");
        // One that writes more than a pipe holds before it reads.
        let out = run_command(
            &sh("head -c 1000000 /dev/zero | wc -c; wc -c"),
            [],
            "/",
            &big,
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        assert_eq!(
            out.split_whitespace().collect::<Vec<_>>(),
            ["1000000", "4194304"]
        );
        // And a timeout holds while input is still being written.
        let slow = run_command(&sh("sleep 5"), [], "/", &big, Duration::from_millis(200))
            .await
            .unwrap_err();
        assert!(slow.contains("longer than"), "{slow}");
    }
}

#[cfg(test)]
mod disk_tests {
    #[test]
    fn reads_dfs_used_and_size() {
        let output = "      Used  1B-blocks\n 734003200 21003583488\n";
        assert_eq!(super::parse_df(output), Some((734_003_200, 21_003_583_488)));
        assert_eq!(super::parse_df("Used 1B-blocks\n"), None);
    }
}

#[cfg(test)]
mod copied_workspace_tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    async fn git(env: &[(String, String)], cwd: &Path, args: &[&str]) {
        run_cmd(env, cwd.to_str().unwrap(), "git", args)
            .await
            .unwrap();
    }

    fn git_env() -> Vec<(String, String)> {
        [
            ("GIT_AUTHOR_NAME", "t"),
            ("GIT_AUTHOR_EMAIL", "t@example.com"),
            ("GIT_COMMITTER_NAME", "t"),
            ("GIT_COMMITTER_EMAIL", "t@example.com"),
        ]
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .to_vec()
    }

    /// An origin with `main` and a `feature` branch, and a clone of it as a parent session leaves it: on its own
    /// branch with a commit, a stash, an uncommitted change, an untracked file, an ignored cache and another remote.
    async fn parent_checkout(root: &Path) -> (PathBuf, PathBuf, Vec<(String, String)>) {
        let env = git_env();
        let origin = root.join("origin");
        std::fs::create_dir_all(&origin).unwrap();
        git(&env, &origin, &["init", "-b", "main"]).await;
        std::fs::write(origin.join(".gitignore"), "cache/\n").unwrap();
        std::fs::write(origin.join("tracked"), "origin\n").unwrap();
        git(&env, &origin, &["add", "."]).await;
        git(&env, &origin, &["commit", "-m", "first"]).await;
        git(&env, &origin, &["branch", "feature"]).await;

        let repo = root.join("repo");
        git(
            &env,
            root,
            &["clone", origin.to_str().unwrap(), repo.to_str().unwrap()],
        )
        .await;
        git(&env, &repo, &["checkout", "-b", "sloppod/parent"]).await;
        std::fs::write(repo.join("tracked"), "parent commit\n").unwrap();
        git(&env, &repo, &["commit", "-am", "parent"]).await;
        std::fs::write(repo.join("tracked"), "stashed\n").unwrap();
        git(&env, &repo, &["stash"]).await;
        std::fs::write(repo.join("tracked"), "uncommitted\n").unwrap();
        std::fs::write(repo.join("untracked"), "x").unwrap();
        std::fs::create_dir_all(repo.join("cache")).unwrap();
        std::fs::write(repo.join("cache/object"), "built").unwrap();
        git(&env, &repo, &["remote", "add", "other", "/nowhere"]).await;
        (origin, repo, env)
    }

    fn repo_for(origin: &Path, repo: &Path, branch: &str, from: Option<&str>) -> Repo {
        Repo {
            clone_url: origin.to_str().unwrap().to_owned(),
            branch: Some(branch.to_owned()),
            path: repo.to_str().unwrap().to_owned(),
            commit: None,
            from: from.map(str::to_owned),
        }
    }

    async fn out(env: &[(String, String)], repo: &Path, args: &[&str]) -> String {
        git_output(env, repo.to_str().unwrap(), args).await.unwrap()
    }

    #[tokio::test]
    async fn a_copied_checkout_loses_the_parents_work_and_keeps_its_caches() {
        let root = scratch("copied-checkout");
        let (origin, repo, env) = parent_checkout(&root).await;

        reset_copied_checkout(&env, &repo_for(&origin, &repo, "sloppod/child", None))
            .await
            .unwrap();

        assert_eq!(
            out(&env, &repo, &["branch", "--show-current"]).await.trim(),
            "sloppod/child"
        );
        // From the origin's default branch, not the parent's commit.
        assert_eq!(
            std::fs::read_to_string(repo.join("tracked")).unwrap(),
            "origin\n"
        );
        assert!(!repo.join("untracked").exists());
        assert!(repo.join("cache/object").exists());
        assert!(out(&env, &repo, &["stash", "list"]).await.is_empty());
        assert_eq!(out(&env, &repo, &["status", "--porcelain"]).await, "");
        assert_eq!(
            out(
                &env,
                &repo,
                &["for-each-ref", "--format=%(refname)", "refs/heads"]
            )
            .await
            .trim(),
            "refs/heads/sloppod/child"
        );
        assert_eq!(out(&env, &repo, &["remote"]).await.trim(), "origin");
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Removes the loose object `rev` names, as a copy taken before it reached the disk would lack it.
    async fn lose(env: &[(String, String)], repo: &Path, rev: &str) {
        let id = out(env, repo, &["rev-parse", rev]).await;
        let id = id.trim();
        std::fs::remove_file(repo.join(".git/objects").join(&id[..2]).join(&id[2..])).unwrap();
    }

    #[tokio::test]
    async fn a_copy_missing_what_a_fetch_brought_drops_its_remote_refs_and_carries_on() {
        let root = scratch("copied-missing-remote");
        let (origin, repo, env) = parent_checkout(&root).await;
        git(&env, &origin, &["checkout", "-q", "feature"]).await;
        git(&env, &origin, &["commit", "--allow-empty", "-m", "later"]).await;
        git(&env, &repo, &["fetch", "origin"]).await;
        lose(&env, &repo, "origin/feature").await;
        // A fetch that brings nothing doesn't check what it has, so the default branch moves on meanwhile.
        git(&env, &origin, &["checkout", "-q", "main"]).await;
        git(&env, &origin, &["commit", "--allow-empty", "-m", "since"]).await;
        let spec = repo_for(&origin, &repo, "sloppod/child", None);
        assert!(reset_copied_checkout(&env, &spec).await.is_err());

        let taken = take_over_copied_checkout(&env, root.to_str().unwrap(), &spec).await;

        assert_eq!(taken.unwrap(), TakenOver::Repaired);
        assert_eq!(
            out(&env, &repo, &["branch", "--show-current"]).await.trim(),
            "sloppod/child"
        );
        assert!(repo.join("cache/object").exists());
        assert!(is_whole(&env, &spec).await);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn a_copy_missing_its_own_commits_is_cloned_afresh() {
        let root = scratch("copied-missing-own");
        let (origin, repo, env) = parent_checkout(&root).await;
        lose(&env, &repo, "sloppod/parent").await;
        let spec = repo_for(&origin, &repo, "sloppod/child", None);

        let taken = take_over_copied_checkout(&env, root.to_str().unwrap(), &spec).await;

        assert_eq!(taken.unwrap(), TakenOver::Recloned);
        assert_eq!(
            out(&env, &repo, &["branch", "--show-current"]).await.trim(),
            "sloppod/child"
        );
        assert!(!repo.join("cache").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn a_whole_copy_that_cant_reach_its_origin_is_left_as_it_is() {
        let root = scratch("copied-unreachable");
        let (_, repo, env) = parent_checkout(&root).await;
        let spec = repo_for(&root.join("gone"), &repo, "sloppod/child", None);

        let taken = take_over_copied_checkout(&env, root.to_str().unwrap(), &spec).await;

        assert!(taken.is_err());
        assert!(repo.join("cache/object").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn locks_the_parent_left_do_not_stop_the_takeover() {
        let root = scratch("copied-locks");
        let (origin, repo, env) = parent_checkout(&root).await;
        let git_dir = repo.join(".git");
        for lock in [
            "index.lock",
            "config.lock",
            "HEAD.lock",
            "refs/heads/sloppod/parent.lock",
        ] {
            std::fs::write(git_dir.join(lock), "").unwrap();
        }

        reset_copied_checkout(&env, &repo_for(&origin, &repo, "sloppod/child", None))
            .await
            .unwrap();

        assert_eq!(
            out(&env, &repo, &["branch", "--show-current"]).await.trim(),
            "sloppod/child"
        );
        assert!(!git_dir.join("index.lock").exists());
        assert!(!git_dir.join("refs/heads/sloppod/parent.lock").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn a_copied_checkout_starts_from_the_parents_branch_when_it_is_given() {
        let root = scratch("copied-from");
        let (origin, repo, env) = parent_checkout(&root).await;
        git(&env, &origin, &["checkout", "feature"]).await;
        std::fs::write(origin.join("tracked"), "feature\n").unwrap();
        git(&env, &origin, &["commit", "-am", "feature"]).await;

        reset_copied_checkout(
            &env,
            &repo_for(&origin, &repo, "sloppod/child", Some("feature")),
        )
        .await
        .unwrap();

        assert_eq!(
            std::fs::read_to_string(repo.join("tracked")).unwrap(),
            "feature\n"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn where_the_session_names_its_branches_a_checkout_has_none_of_its_own() {
        let root = scratch("copied-named");
        let (origin, repo, env) = parent_checkout(&root).await;
        git(&env, &origin, &["checkout", "feature"]).await;
        std::fs::write(origin.join("tracked"), "feature\n").unwrap();
        git(&env, &origin, &["commit", "-am", "feature"]).await;
        let mut spec = repo_for(&origin, &repo, "unused", Some("feature"));
        spec.branch = None;

        reset_copied_checkout(&env, &spec).await.unwrap();

        // On the parent's branch, detached: no `sloppod/*` branch, and none of the parent's.
        assert_eq!(
            std::fs::read_to_string(repo.join("tracked")).unwrap(),
            "feature\n"
        );
        assert_eq!(
            out(&env, &repo, &["branch", "--show-current"]).await.trim(),
            ""
        );
        assert_eq!(
            out(
                &env,
                &repo,
                &["for-each-ref", "--format=%(refname)", "refs/heads"]
            )
            .await
            .trim(),
            ""
        );

        // A fresh clone stays on the default branch.
        let fresh = root.join("fresh");
        let mut spec = repo_for(&origin, &fresh, "unused", None);
        spec.branch = None;
        git(&env, &origin, &["checkout", "main"]).await;
        clone_checkout(&env, root.to_str().unwrap(), &spec)
            .await
            .unwrap();
        assert_eq!(
            out(&env, &fresh, &["branch", "--show-current"])
                .await
                .trim(),
            "main"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn a_copied_checkout_takes_the_childs_branch_from_the_origin_when_it_is_there() {
        let root = scratch("copied-existing");
        let (origin, repo, env) = parent_checkout(&root).await;
        git(&env, &origin, &["checkout", "feature"]).await;
        std::fs::write(origin.join("tracked"), "child pushed\n").unwrap();
        git(&env, &origin, &["commit", "-am", "pushed"]).await;
        // A detached HEAD and a rebase left half done, as a parent may leave it.
        git(&env, &repo, &["checkout", "--detach"]).await;
        std::fs::create_dir_all(repo.join(".git/rebase-merge")).unwrap();
        std::fs::write(repo.join(".git/MERGE_HEAD"), "0000\n").unwrap();

        reset_copied_checkout(&env, &repo_for(&origin, &repo, "feature", None))
            .await
            .unwrap();

        assert_eq!(
            out(&env, &repo, &["branch", "--show-current"]).await.trim(),
            "feature"
        );
        assert_eq!(
            std::fs::read_to_string(repo.join("tracked")).unwrap(),
            "child pushed\n"
        );
        assert!(!repo.join(".git/rebase-merge").exists());
        assert!(!repo.join(".git/MERGE_HEAD").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    fn launch_files(config: &Path) -> Vec<File> {
        vec![
            File {
                path: config.join("settings.json").display().to_string(),
                content: "{}".into(),
                overwrite: true,
            },
            File {
                path: config.join("CLAUDE.md").display().to_string(),
                content: "child".into(),
                overwrite: true,
            },
        ]
    }

    #[test]
    fn the_parents_agent_state_goes_and_the_caches_stay() {
        let root = scratch("copied-state");
        let home = root.join("home");
        let config = root.join(".claude");
        let codex = root.join(".codex");
        for dir in [
            config.join("projects/parent"),
            codex.join("sessions"),
            home.join(".cache/tool"),
            home.join(".config/gh"),
        ] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(config.join("projects/parent/log.jsonl"), "secret plans").unwrap();
        std::fs::write(config.join("CLAUDE.md"), "parent").unwrap();
        std::fs::write(codex.join("config.toml"), "").unwrap();
        std::fs::write(home.join(".bash_history"), "ls").unwrap();
        std::fs::write(home.join(".config/gh/hosts.yml"), "").unwrap();
        std::fs::write(home.join(".config/gh/config.yml"), "").unwrap();
        std::fs::write(home.join(".cache/tool/blob"), "").unwrap();

        // A Claude child of a Codex parent: its launch files name only `.claude`, and `.codex` goes all the same.
        let files = launch_files(&config);
        forget_copied_session(&home, &root, &files).unwrap();

        assert!(!config.exists());
        assert!(!codex.exists());
        assert!(!home.join(".bash_history").exists());
        assert!(!home.join(".config/gh/hosts.yml").exists());
        assert!(home.join(".config/gh/config.yml").exists());
        assert!(home.join(".cache/tool/blob").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_codex_child_of_a_claude_parent_loses_the_claude_state() {
        let root = scratch("copied-codex-child");
        let home = root.join("home");
        let config = root.join(".claude");
        let codex = root.join(".codex");
        std::fs::create_dir_all(config.join("projects/parent")).unwrap();
        std::fs::write(config.join("projects/parent/log.jsonl"), "old").unwrap();
        std::fs::create_dir_all(&codex).unwrap();
        let files = vec![File {
            path: codex.join("config.toml").display().to_string(),
            content: "child".into(),
            overwrite: true,
        }];

        write_launch_files(&home, &root, &files, true).unwrap();

        assert!(!config.exists());
        assert_eq!(
            std::fs::read_to_string(codex.join("config.toml")).unwrap(),
            "child"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_launch_cannot_make_it_remove_the_home_or_the_workdir() {
        let root = scratch("copied-protected");
        let home = root.join("home");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(home.join("keep"), "").unwrap();
        let files = vec![
            File {
                path: home.join("a").display().to_string(),
                content: String::new(),
                overwrite: true,
            },
            File {
                path: root.join("b").display().to_string(),
                content: String::new(),
                overwrite: true,
            },
            File {
                path: "/c".into(),
                content: String::new(),
                overwrite: true,
            },
        ];

        forget_copied_session(&home, &root, &files).unwrap();

        assert!(home.join("keep").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_launchs_files_are_written_after_the_parents_are_gone() {
        let root = scratch("copied-prepare");
        let home = root.join("home");
        let config = root.join(".claude");
        std::fs::create_dir_all(config.join("projects/parent")).unwrap();
        std::fs::write(config.join("projects/parent/log.jsonl"), "old").unwrap();
        std::fs::write(config.join("CLAUDE.md"), "parent").unwrap();
        let files = launch_files(&config);

        write_launch_files(&home, &root, &files, true).unwrap();

        assert_eq!(
            std::fs::read_to_string(config.join("CLAUDE.md")).unwrap(),
            "child"
        );
        assert!(config.join("settings.json").exists());
        assert!(!config.join("projects/parent").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }
}

#[cfg(test)]
mod skills_tests {
    use super::*;
    use sloppod_protocol::link::{Skill, SkillFile, Skills};
    use std::os::unix::fs::PermissionsExt;

    fn file(path: &str, content: &str, executable: bool) -> SkillFile {
        SkillFile {
            path: path.into(),
            content_b64: base64::engine::general_purpose::STANDARD.encode(content),
            executable,
        }
    }

    fn skill(name: &str, files: Vec<SkillFile>) -> Skill {
        Skill {
            name: name.into(),
            files,
        }
    }

    #[test]
    fn skills_replace_the_ones_written_before_and_leave_the_agents_own() {
        let dir = std::env::temp_dir().join(format!("skills-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("own")).unwrap();
        std::fs::write(dir.join("own/SKILL.md"), "the agent's own").unwrap();
        let skills = |list| Skills {
            dir: dir.display().to_string(),
            skills: list,
        };

        write_skills(&skills(vec![
            skill(
                "writing",
                vec![
                    file("SKILL.md", "v1", false),
                    file("scripts/check.py", "print()", true),
                    file("old.md", "dropped in v2", false),
                ],
            ),
            skill("gone-next", vec![file("SKILL.md", "x", false)]),
        ]))
        .unwrap();
        let script = dir.join("writing/scripts/check.py");
        assert_eq!(
            std::fs::metadata(&script).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert!(dir.join("gone-next/SKILL.md").exists());

        write_skills(&skills(vec![
            skill("writing", vec![file("SKILL.md", "v2", false)]),
            skill("bad--name", vec![file("SKILL.md", "x", false)]),
            skill("escape", vec![file("../outside", "x", false)]),
            skill(
                "clash",
                vec![
                    file("scripts", "a file", false),
                    file("scripts/x", "", false),
                ],
            ),
        ]))
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("writing/SKILL.md")).unwrap(),
            "v2"
        );
        assert!(!dir.join("writing/old.md").exists(), "emptied first");
        assert!(!dir.join("gone-next").exists(), "no longer the owner's");
        assert!(!dir.join("bad--name").exists());
        assert!(!dir.join("outside").exists());
        assert!(
            !dir.join("clash").exists(),
            "left out, without failing the rest"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("own/SKILL.md")).unwrap(),
            "the agent's own"
        );

        write_skills(&skills(Vec::new())).unwrap();
        assert!(!dir.join("writing").exists());
        assert!(dir.join("own").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(test)]
mod retry_tests {
    use super::*;

    /// A link to a fake runtime on loopback: the supervisor's ends, and the runtime's socket.
    async fn link() -> (Sink, SplitStream<Socket>, WebSocketStream<TcpStream>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accept = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            tokio_tungstenite::accept_async(tcp).await.unwrap()
        });
        let tcp = TcpStream::connect(addr).await.unwrap();
        let (socket, _) =
            tokio_tungstenite::client_async(format!("ws://{addr}/"), MaybeTlsStream::Plain(tcp))
                .await
                .unwrap();
        let (sink, stream) = socket.split();
        (Sink::new(sink), stream, accept.await.unwrap())
    }

    async fn status(runtime: &mut WebSocketStream<TcpStream>) -> String {
        let next = tokio::time::timeout(Duration::from_secs(5), runtime.next()).await;
        let Ok(Some(Ok(Message::Text(text)))) = next else {
            panic!("the runtime was told nothing");
        };
        match serde_json::from_str(&text).unwrap() {
            FromSupervisor::Status { message } => message,
            other => panic!("not a status: {other:?}"),
        }
    }

    async fn tell(runtime: &mut WebSocketStream<TcpStream>, message: &ToSupervisor) {
        let text = serde_json::to_string(message).unwrap();
        runtime.send(Message::Text(text.into())).await.unwrap();
    }

    #[tokio::test]
    async fn waiting_says_when_and_ends_when_due_or_asked() {
        let (mut sink, mut stream, mut runtime) = link().await;
        let past = tokio::time::Instant::now();
        assert!(!wait_to_retry(past, &mut sink, &mut stream).await.unwrap());

        let due = tokio::time::Instant::now() + Duration::from_secs(300);
        let waiting = tokio::spawn(async move { wait_to_retry(due, &mut sink, &mut stream).await });
        assert_eq!(
            status(&mut runtime).await,
            "preparing the pod failed; trying again in 5 min"
        );
        // Other messages don't end it; the runtime asking for a fresh launch does.
        tell(&mut runtime, &ToSupervisor::ReportCheckouts).await;
        tell(&mut runtime, &ToSupervisor::RetryLaunch).await;
        let asked = tokio::time::timeout(Duration::from_secs(5), waiting).await;
        assert!(asked.unwrap().unwrap().unwrap());
    }

    #[tokio::test]
    async fn memory_is_reported_while_preparing_waits_to_try_again() {
        let (mut sink, mut stream, mut runtime) = link().await;
        let cgroup = std::env::temp_dir().join(format!("cgroup-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&cgroup).unwrap();
        for (name, content) in [
            ("memory.current", "1024\n"),
            ("memory.max", "max\n"),
            ("memory.stat", "anon 512\n"),
            ("memory.events", "oom 0\n"),
        ] {
            std::fs::write(cgroup.join(name), content).unwrap();
        }
        let reports = MemoryReports::start(sink.clone(), cgroup.clone(), None);
        // Preparing holds the link's sink, waiting to try again, while the reports go out beside it.
        let due = tokio::time::Instant::now() + Duration::from_secs(300);
        let _waiting =
            tokio::spawn(async move { wait_to_retry(due, &mut sink, &mut stream).await });
        let (mut status, mut memory) = (false, None);
        while !status || memory.is_none() {
            let next = tokio::time::timeout(Duration::from_secs(5), runtime.next()).await;
            let Ok(Some(Ok(Message::Text(text)))) = next else {
                panic!("the runtime was told nothing");
            };
            match serde_json::from_str(&text).unwrap() {
                FromSupervisor::Status { .. } => status = true,
                FromSupervisor::Memory(reading) => memory = Some(reading),
                other => panic!("unexpected: {other:?}"),
            }
        }
        assert_eq!(memory.unwrap().current, 1024);
        // Dropped with the link, it stops.
        let task = reports.0.abort_handle();
        drop(reports);
        tokio::time::timeout(Duration::from_secs(5), async {
            while !task.is_finished() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        std::fs::remove_dir_all(&cgroup).unwrap();
    }

    #[tokio::test]
    async fn a_fresh_launch_asked_for_during_an_attempt_is_kept_for_after_it() {
        let (_sink, mut stream, mut runtime) = link().await;
        let mut relaunch = false;
        let (told_tx, told) = tokio::sync::oneshot::channel::<()>();
        let attempt = async move {
            tell(&mut runtime, &ToSupervisor::RetryLaunch).await;
            let _ = told_tx.send(());
            // The attempt ends a little after the runtime asked, so the request is read meanwhile.
            tokio::time::sleep(Duration::from_millis(500)).await;
            runtime
        };
        let mut runtime = listening(attempt, &mut stream, &mut relaunch)
            .await
            .unwrap();
        told.await.unwrap();
        assert!(relaunch);

        // Closing the link fails what's being done.
        runtime.close(None).await.unwrap();
        let failed = listening(std::future::pending::<()>(), &mut stream, &mut relaunch).await;
        assert!(failed.is_err());
    }

    #[tokio::test]
    async fn a_silent_link_counts_as_dead() {
        let (_sink, mut stream, _runtime) = link().await;
        let mut heard = tokio::time::Instant::now() - LINK_TIMEOUT;
        let silent = tokio::time::timeout(
            Duration::from_secs(5),
            listen(&mut stream, Some(&mut heard)),
        )
        .await;
        assert!(silent.unwrap().is_err());
    }
}

#[cfg(test)]
mod redirect_tests {
    use super::*;

    /// A fake runtime replica on loopback that answers the first link's hello with `answer`, then closes; with the
    /// hello it was sent.
    async fn replica(answer: ToSupervisor) -> (String, tokio::task::JoinHandle<FromSupervisor>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let served = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
            let hello = loop {
                if let Some(Ok(Message::Text(text))) = socket.next().await {
                    break serde_json::from_str(&text).unwrap();
                }
            };
            let text = serde_json::to_string(&answer).unwrap();
            socket.send(Message::Text(text.into())).await.unwrap();
            let _ = socket.close(None).await;
            hello
        });
        (format!("http://{addr}"), served)
    }

    /// An address nothing listens at.
    async fn gone() -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        format!("http://{}", listener.local_addr().unwrap())
    }

    fn args(service: &str) -> Args {
        let token_file =
            std::env::temp_dir().join(format!("redirect-token-{}", uuid::Uuid::new_v4()));
        std::fs::write(&token_file, "pod-token").unwrap();
        Args {
            url: service.to_owned(),
            token_file,
            workdir: std::env::temp_dir(),
            check: false,
            runtime: linked::Runtime::new(service),
            connect: connect::Started::default(),
        }
    }

    /// An agent that outlived an earlier link, for the runtime to attach to.
    fn running_agent() -> Agent {
        agent(Command::new("cat"))
    }

    /// An agent running `command`, with its stdin and stdout piped.
    fn agent(mut command: Command) -> Agent {
        let mut child = command
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let (stdin, stdout) = (child.stdin.take().unwrap(), child.stdout.take().unwrap());
        Agent {
            child,
            stdin: input::Input::new(stdin),
            stdout: BufReader::new(stdout).lines(),
            transcript_dir: std::env::temp_dir().display().to_string(),
            ready: None,
            open: HashMap::new(),
            waiting: HashMap::new(),
            unsent: None,
            synced: HashMap::new(),
            helpers: None,
            env: Vec::new(),
            cwd: std::env::temp_dir().display().to_string(),
            late: None,
            git_identities: None,
        }
    }

    async fn link(
        args: &Args,
        to: &str,
        redirects: &mut linked::Redirects,
        agent: &mut Option<Agent>,
    ) -> anyhow::Result<Ending> {
        let mut terminate = signal(SignalKind::terminate()).unwrap();
        let mut retries = retries::Retries::default();
        tokio::time::timeout(
            Duration::from_secs(10),
            run(args, to, redirects, agent, &mut retries, &mut terminate),
        )
        .await
        .expect("the link ended")
    }

    #[tokio::test]
    async fn a_redirect_is_followed_to_the_owner_whose_address_then_takes_the_pods_traffic() {
        let (owner, _) = replica(ToSupervisor::Attach {
            runtime_build: None,
            address: Some("http://10.0.0.5:8081".into()),
            memory_thresholds: None,
        })
        .await;
        let (service, hello) = replica(ToSupervisor::Redirect {
            address: owner.clone(),
        })
        .await;
        let args = args(&service);
        let (mut redirects, mut agent) = (linked::Redirects::default(), Some(running_agent()));

        let ended = link(&args, args.runtime.service(), &mut redirects, &mut agent).await;
        let Ok(Ending::Redirect(address)) = ended else {
            panic!("not redirected");
        };
        let FromSupervisor::Hello { redirect, .. } = hello.await.unwrap() else {
            panic!("no hello");
        };
        assert!(redirect, "the hello says it follows redirects");
        assert!(agent.is_some(), "the agent runs on");
        // Redirected before any answer, the pod's traffic still goes to the Service.
        assert_eq!(args.runtime.url(), service);
        let to = redirects.redirected(&address).expect("followed at once");
        assert_eq!(to, owner);

        // The owner attaches and names where it takes the pod's traffic, until the link ends.
        let ended = link(&args, &to, &mut redirects, &mut agent).await;
        assert!(matches!(ended, Ok(Ending::Reconnect)));
        assert_eq!(args.runtime.url(), "http://10.0.0.5:8081");
        args.runtime.unlink();
        assert_eq!(args.runtime.url(), service);
        std::fs::remove_file(&args.token_file).unwrap();
    }

    #[tokio::test]
    async fn an_owner_that_is_gone_or_no_address_sends_the_next_link_to_the_service() {
        let dead = gone().await;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let service = format!("http://{}", listener.local_addr().unwrap());
        let (hellos_tx, mut hellos) = tokio::sync::mpsc::unbounded_channel::<()>();
        // The Service redirects the first link to a replica that's gone, and the second to no address at all.
        tokio::spawn(async move {
            let answers = [Some(dead), Some("file:///etc/passwd".to_owned()), None];
            for answer in answers {
                let (tcp, _) = listener.accept().await.unwrap();
                let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
                loop {
                    match socket.next().await {
                        Some(Ok(Message::Text(_))) => break,
                        Some(Ok(_)) => {}
                        ended => panic!("the link ended before its hello: {ended:?}"),
                    }
                }
                hellos_tx.send(()).unwrap();
                let Some(address) = answer else {
                    std::future::pending::<()>().await;
                    return;
                };
                let text = serde_json::to_string(&ToSupervisor::Redirect { address }).unwrap();
                socket.send(Message::Text(text.into())).await.unwrap();
                let _ = socket.close(None).await;
            }
        });
        let args = args(&service);
        let linking = {
            let args = args.clone();
            tokio::spawn(async move {
                let mut terminate = signal(SignalKind::terminate()).unwrap();
                keep_linked(&args, &mut terminate).await
            })
        };
        for link in 1..=3 {
            tokio::time::timeout(Duration::from_secs(10), hellos.recv())
                .await
                .unwrap_or_else(|_| panic!("link {link} never reached the Service"))
                .unwrap();
        }
        linking.abort();
        assert_eq!(args.runtime.url(), service);
        std::fs::remove_file(&args.token_file).unwrap();
    }

    #[tokio::test]
    async fn a_restart_stops_an_agent_that_stopped_reading_its_stdin() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let service = format!("http://{}", listener.local_addr().unwrap());
        // The runtime attaches, sends the agent far more than its stdin's pipe holds, then restarts it.
        let served = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(tcp).await.unwrap();
            while !matches!(socket.next().await, Some(Ok(Message::Text(_)))) {}
            let attach = ToSupervisor::Attach {
                runtime_build: None,
                address: None,
                memory_thresholds: None,
            };
            let big = "x".repeat(64 * 1024);
            let prompts = (0..32).map(|id| ToSupervisor::Acp {
                message: serde_json::json!({"jsonrpc": "2.0", "id": id, "method": "session/prompt", "params": {"text": big}}),
            });
            for message in std::iter::once(attach)
                .chain(prompts)
                .chain([ToSupervisor::Restart])
            {
                let text = serde_json::to_string(&message).unwrap();
                socket.send(Message::Text(text.into())).await.unwrap();
            }
            while socket.next().await.is_some() {}
        });
        let args = args(&service);
        let mut stalled = Command::new("sleep");
        stalled.arg("600");
        let (mut redirects, mut agent) = (linked::Redirects::default(), Some(agent(stalled)));

        let ended = link(&args, args.runtime.service(), &mut redirects, &mut agent).await;
        assert!(matches!(ended, Ok(Ending::Reconnect)));
        assert!(agent.is_none(), "the agent was stopped");
        tokio::time::timeout(Duration::from_secs(10), served)
            .await
            .expect("the link was closed")
            .unwrap();
        std::fs::remove_file(&args.token_file).unwrap();
    }
}

#[cfg(test)]
mod local_tools_tests {
    use super::*;
    use sloppod_protocol::tool_store::{Refusal, ToolOutcome};

    /// The install of the tools the store doesn't take, as the session's mise does it (dry run, so offline): from the
    /// repository's config, locked, with lazy tools left for their first use and tools refused for cause left out.
    #[test]
    fn tools_the_store_doesnt_take_install_from_the_config_as_locked() {
        let root = std::env::temp_dir().join(format!("local-tools-{}", uuid::Uuid::new_v4()));
        let repo = root.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let lock_entry = |tool: &str, version: &str, backend: &str, asset: &str| {
            format!(
                "[[tools.{tool:?}]]\nversion = \"{version}\"\nbackend = \"{backend}\"\n\
                 [tools.{tool:?}.\"platforms.linux-x64\"]\nchecksum = \"sha256:{}\"\n\
                 url = \"https://github.com/{asset}\"\n",
                "0".repeat(64)
            )
        };
        let lock = [
            lock_entry("jq", "1.7.1", "aqua:jqlang/jq", "jqlang/jq/jq-linux-amd64"),
            lock_entry(
                "yq",
                "4.44.1",
                "aqua:mikefarah/yq",
                "mikefarah/yq/yq_linux_amd64",
            ),
            lock_entry(
                "age",
                "1.2.1",
                "aqua:FiloSottile/age",
                "FiloSottile/age/age.tar.gz",
            ),
        ]
        .join("\n");
        std::fs::write(repo.join("mise.lock"), &lock).unwrap();
        let env: Vec<(String, String)> = [
            ("MISE_DATA_DIR", root.join("data")),
            ("MISE_CACHE_DIR", root.join("cache")),
            ("MISE_STATE_DIR", root.join("state")),
            ("MISE_CONFIG_DIR", root.join("config")),
            ("MISE_GLOBAL_CONFIG_FILE", root.join("config/config.toml")),
            ("MISE_TRUSTED_CONFIG_PATHS", repo.clone()),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v.display().to_string()))
        .chain([
            ("MISE_SHARED_INSTALL_DIRS".to_owned(), String::new()),
            ("MISE_OFFLINE".to_owned(), "1".to_owned()),
            // CI forces colour, which splits `tool@version` with escapes.
            ("NO_COLOR".to_owned(), "1".to_owned()),
            ("CLICOLOR_FORCE".to_owned(), "0".to_owned()),
            ("MISE_COLOR".to_owned(), "0".to_owned()),
        ])
        .collect();
        let refused = |tool: &str, version: &str, reason| {
            ToolOutcome::refused(tool, Some(version), reason, "why")
        };
        let outcomes = [
            // Lazy: mise installs it the first time one of its commands runs.
            refused("jq", "1.7.1", Refusal::Unsupported),
            refused("yq", "4.44.1", Refusal::Unsupported),
            refused("age", "1.2.1", Refusal::NotLocked),
        ];
        let dry_run = |config: &str| {
            std::fs::write(repo.join("mise.toml"), config).unwrap();
            let enabled = tools::local_enabled_tools(&outcomes).unwrap();
            let output = std::process::Command::new("mise")
                .args(["install", "--dry-run"])
                .envs(local_install_env(&env, &enabled))
                // A dry run says what it would install only in the progress output that quiet hides.
                .env("MISE_QUIET", "0")
                .current_dir(&repo)
                .stdin(Stdio::null())
                .output()
                .expect("running mise");
            (
                output.status.success(),
                String::from_utf8_lossy(&output.stderr).into_owned(),
            )
        };

        let (ok, out) = dry_run(
            "[tools]\njq = { version = \"1.7.1\", lazy = true }\nyq = \"4.44.1\"\nage = \"1.2.1\"\n",
        );
        assert!(ok, "{out}");
        assert!(out.contains("yq@4.44.1"), "{out}");
        assert!(
            !out.contains("jq@"),
            "a lazy tool waits for its first use: {out}"
        );
        assert!(!out.contains("age@"), "refused for cause: {out}");

        // The repository asks for another version without locking it again: the lock's entry isn't what it asks for.
        let (ok, out) = dry_run("[tools]\nyq = \"4.44.2\"\n");
        assert!(!ok, "{out}");
        assert!(out.contains("not in the lockfile"), "{out}");
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// Rust the store doesn't take installs with a rustup the session owns: rustup writes beside itself as it installs
    /// (the real one's `updtest` file as it updates its proxies), which the read-only store refuses.
    #[tokio::test]
    async fn rust_the_store_doesnt_take_installs_through_the_sessions_own_rustup() {
        use sloppod_protocol::tool_store::{RUSTUP_BIN, RUSTUP_DIR};
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("local-rust-{}", uuid::Uuid::new_v4()));
        let (store, home, repo, bin) = (
            root.join("store"),
            root.join("home"),
            root.join("repo"),
            root.join("bin"),
        );
        std::fs::create_dir_all(
            store
                .join(RUSTUP_DIR)
                .join("toolchains/1.90.0-x86_64-unknown-linux-gnu"),
        )
        .unwrap();
        for dir in [&repo, &bin] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let script = |path: &Path, body: &str| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        script(
            &store.join(RUSTUP_BIN),
            "touch \"$(dirname \"$(readlink -f \"$0\")\")/updtest\"",
        );
        // mise's rust backend runs the rustup in the session's `CARGO_HOME`.
        script(
            &bin.join("mise"),
            "exec \"$CARGO_HOME/bin/rustup\" toolchain install",
        );
        let store_bin = store.join(RUSTUP_BIN).parent().unwrap().to_owned();
        std::fs::set_permissions(&store_bin, std::fs::Permissions::from_mode(0o555)).unwrap();
        tools::link_rust(&store, &home).unwrap();
        let mut env = tools::env(&home);
        env.push(("PATH".into(), format!("{}:/usr/bin:/bin", bin.display())));

        let not_taken = [ToolOutcome::refused(
            "rust",
            Some("1.90.0"),
            Refusal::Unsupported,
            "it has tool options",
        )];
        let installed =
            install_not_taken(&store, &home, &env, &repo.display().to_string(), &not_taken).await;
        std::fs::set_permissions(&store_bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        installed.unwrap();
        assert!(tools::cargo_home(&home).join("bin/updtest").exists());
        assert!(!store_bin.join("updtest").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }
}
