//! A wait's check (#72, ADR 5): a wasm module the session wrote, which the runtime runs on a schedule, through Extism
//! on wasmtime, to say whether to wake it. The module exports `check`, which is given the wait's config (JSON) as its
//! input and outputs `{"wake": bool, "note"?: string}`.
//!
//! Agent-written code runs in the process that holds the credentials, so a run reaches nothing but this:
//! - HTTP, through its PDK's own HTTP functions, which are replaced by ones that ask the session's egress decision of
//!   every request (the authorizer's, as for its pod: [`crate::authz::decide`]) and attach what it attaches. Only
//!   https to a public address, no redirects followed, a few requests a run and a bounded answer each.
//! - WASI without preopened directories, environment, arguments, output or sleeping: clocks and randomness only.
//!
//! and within limits: a timeout, a memory cap, tables with a bound, no wasm proposals beyond 2.0's but tail calls and
//! extended constants (no GC, threads, memory64 or exceptions), and a few runs at a time.

use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use base64::Engine as _;
use chrono::{DateTime, Utc};
use extism::{CurrentPlugin, Manifest, PluginBuilder, UserData, Val, ValType, Wasm};
use futures::StreamExt;
use serde::Deserialize;
use serde_json::{Value, json};
use sloppod_contracts::{Decision, HttpRequest, header_ops};
use sloppod_db::waits::{self, WaitRow};
use sloppod_protocol::api::{Phase, WaitCheckRun};
use tokio::sync::Semaphore;
use uuid::Uuid;

use super::OVER;
use crate::fetch::is_public;
use crate::{AppState, db};

/// The largest module a check may have.
pub const MODULE_LIMIT: usize = 5 << 20;
/// The largest config, as JSON.
const CONFIG_LIMIT: usize = 64 << 10;
/// How long a run's note may be, in characters.
const NOTE_LIMIT: usize = 500;
/// How much of a run's error is kept, in characters.
const ERROR_LIMIT: usize = 1000;
/// How many elements a module's tables may have at the most, all of them together: Extism's memory cap doesn't count
/// them, and a table without a maximum would grow without one.
const TABLE_LIMIT: u64 = 1 << 20;
/// The largest body a check's request may have.
const REQUEST_BODY_LIMIT: usize = 1 << 20;
/// How much a run may keep in Extism's vars.
const VAR_LIMIT: u64 = 64 << 10;
/// How long one of a check's requests may take at the most, within the run's own time.
const REQUEST_TIME: Duration = Duration::from_secs(10);
/// How long reading a module from the session's pod may take.
const READ_TIME: Duration = Duration::from_secs(30);
/// How much a module may do as it's set up, before `check` and its timeout: a few seconds of work at the most.
const INIT_FUEL: u64 = 5_000_000_000;
/// How much `check` may do, more than the timeout lets it.
const CALL_FUEL: u64 = 1 << 50;
/// How many runs in a row may fail before the wait ends and wakes the session.
pub const FAILURES: i32 = 3;
/// How often the runtime looks for checks that are due.
const EVERY: Duration = Duration::from_secs(30);

/// A check as `wait_for` is given it.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Given {
    module: String,
    every: String,
    #[serde(default)]
    config: Value,
}

/// How a run is bounded, as the deployment sets it.
#[derive(Debug, Clone, Copy)]
pub struct Settings {
    pub timeout: Duration,
    pub memory_bytes: u64,
    pub requests: u32,
    pub response_bytes: usize,
}

impl Settings {
    pub fn of(state: &AppState) -> Self {
        let config = &state.config;
        Self {
            timeout: config
                .wait_check_timeout
                .to_std()
                .unwrap_or(Duration::from_secs(10)),
            memory_bytes: u64::from(config.wait_check_memory_mib) << 20,
            requests: config.wait_check_requests,
            response_bytes: (config.wait_check_response_kib as usize) << 10,
        }
    }
}

/// What a run said.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Said {
    pub wake: bool,
    #[serde(default)]
    pub note: Option<String>,
}

/// What a check's requests go through: the session's egress decision.
#[async_trait]
pub trait Egress: Send + Sync {
    /// What the session's request gets, on its way to `destination`, if it resolved to one it may reach.
    async fn decide(&self, request: &HttpRequest, destination: Option<IpAddr>) -> Decision;
}

/// Where a check's requests may connect.
#[derive(Clone, Copy)]
pub struct Network {
    allowed: fn(IpAddr) -> bool,
    /// Plain http and any port, for tests' servers.
    plain: bool,
}

impl Network {
    /// https to public addresses.
    pub fn public() -> Self {
        Self {
            allowed: is_public,
            plain: false,
        }
    }

    #[cfg(test)]
    pub fn local() -> Self {
        Self {
            allowed: |_| true,
            plain: true,
        }
    }
}

/// Why `module` can't be a check's, if it can't: its size, its format, the wasm features it uses, or a table without
/// a bound.
pub fn validate(module: &[u8]) -> Result<(), String> {
    use wasmparser::{Validator, WasmFeatures};
    if module.len() > MODULE_LIMIT {
        return Err(format!(
            "the module is {} bytes, over the limit of {MODULE_LIMIT}",
            module.len()
        ));
    }
    if !module.starts_with(b"\0asm") {
        return Err("that isn't a compiled WebAssembly module (a .wasm file)".into());
    }
    let features = WasmFeatures::WASM2
        | WasmFeatures::TAIL_CALL
        | WasmFeatures::EXTENDED_CONST
        | WasmFeatures::BULK_MEMORY_OPT
        | WasmFeatures::CALL_INDIRECT_OVERLONG;
    let types = Validator::new_with_features(features)
        .validate_all(module)
        .map_err(|e| {
            format!(
                "the module isn't one a check can be (WebAssembly 2.0, with tail calls and extended constants, and no \
                 GC, threads, memory64 or exceptions): {e}"
            )
        })?;
    let types = types.as_ref();
    let mut elements: u64 = 0;
    for table in 0..types.table_count() {
        let Some(max) = types.table_at(table).maximum else {
            return Err(format!("the module's table {table} has no maximum"));
        };
        elements = elements.saturating_add(max);
    }
    if elements > TABLE_LIMIT {
        return Err(format!(
            "the module's tables may have {elements} elements, over the limit of {TABLE_LIMIT} for all of them"
        ));
    }
    Ok(())
}

/// Runs `module`'s `check` on `config`, bounded by `settings`, its requests decided by `egress`.
pub async fn run(
    module: Arc<[u8]>,
    config: &Value,
    settings: Settings,
    network: Network,
    egress: Arc<dyn Egress>,
) -> Result<Said, String> {
    let input = config.to_string();
    let http = Http {
        egress,
        network,
        handle: tokio::runtime::Handle::current(),
        // Requests made while the module is set up, before the timeout starts, count against it too.
        deadline: Instant::now() + settings.timeout,
        settings,
        made: 0,
        status: 0,
        headers: BTreeMap::new(),
    };
    let output = tokio::task::spawn_blocking(move || call(&module, &input, settings, http))
        .await
        .map_err(|e| format!("the run stopped: {e}"))??;
    let said: Said = serde_json::from_slice(&output).map_err(|e| {
        format!(
            "`check` has to output JSON like {{\"wake\": false, \"note\": \"...\"}}, not {:?}: {e}",
            cut(&String::from_utf8_lossy(&output), 200)
        )
    })?;
    Ok(Said {
        wake: said.wake,
        note: said
            .note
            .map(|n| cut(n.trim(), NOTE_LIMIT))
            .filter(|n| !n.is_empty()),
    })
}

fn call(module: &[u8], input: &str, settings: Settings, http: Http) -> Result<Vec<u8>, String> {
    validate(module)?;
    let mut manifest = Manifest::new([Wasm::data(module.to_vec())])
        .with_memory_max(u32::try_from(settings.memory_bytes >> 16).unwrap_or(u32::MAX))
        .with_timeout(settings.timeout);
    manifest.memory.max_var_bytes = Some(VAR_LIMIT);
    let http = UserData::new(http);
    let mut plugin = PluginBuilder::new(manifest)
        // WASI without preopens, environment, arguments or output, which PDKs like the JS one need.
        .with_wasi(true)
        .with_cache_disabled()
        // The timeout covers `check` only: what runs as the module is set up (its start function, WASI's
        // `_initialize`) is bounded by fuel instead. `check` gets as much as the timeout leaves it.
        .with_fuel_limit(CALL_FUEL)
        .with_initialization_fuel_limit(INIT_FUEL)
        .with_function_in_namespace(
            extism::EXTISM_ENV_MODULE,
            "http_request",
            [ValType::I64, ValType::I64],
            [ValType::I64],
            http.clone(),
            http_request,
        )
        .with_function_in_namespace(
            extism::EXTISM_ENV_MODULE,
            "http_status_code",
            [],
            [ValType::I32],
            http.clone(),
            |_, _, output, http: UserData<Http>| {
                output[0] = Val::I32(i32::from(with_http(&http, |h| h.status)?));
                Ok(())
            },
        )
        .with_function_in_namespace(
            extism::EXTISM_ENV_MODULE,
            "http_headers",
            [],
            [ValType::I64],
            http,
            |plugin, _, output, http: UserData<Http>| {
                let headers = with_http(&http, |h| serde_json::to_string(&h.headers))??;
                plugin.memory_set_val(&mut output[0], headers)?;
                Ok(())
            },
        )
        // A module's logs would be the runtime's, as many as it can write in its time: there are none.
        .with_functions(
            [
                "log_trace",
                "log_debug",
                "log_info",
                "log_warn",
                "log_error",
            ]
            .map(|name| {
                extism::Function::new(
                    name,
                    [ValType::I64],
                    [],
                    UserData::new(()),
                    |plugin, input, _, _| {
                        if let Some(handle) = plugin.memory_handle(input[0].unwrap_i64() as u64) {
                            plugin.memory_free(handle)?;
                        }
                        Ok(())
                    },
                )
                .with_namespace(extism::EXTISM_ENV_MODULE)
            }),
        )
        .with_function_in_namespace(
            extism::EXTISM_ENV_MODULE,
            "get_log_level",
            [],
            [ValType::I32],
            UserData::new(()),
            |_, _, output, _| {
                output[0] = Val::I32(i32::MAX);
                Ok(())
            },
        )
        // A sleep isn't stopped by the timeout, which only interrupts the module's own code.
        .with_function_in_namespace(
            "wasi_snapshot_preview1",
            "poll_oneoff",
            [ValType::I32, ValType::I32, ValType::I32, ValType::I32],
            [ValType::I32],
            UserData::new(()),
            |_, _, _, _| Err(extism::Error::msg("a check can't sleep")),
        )
        .build()
        .map_err(|e| format!("the module couldn't be loaded: {}", error_text(&e)))?;
    if !plugin.function_exists("check") {
        return Err("the module exports no `check` function".into());
    }
    plugin
        .call::<&str, &[u8]>("check", input)
        .map(<[u8]>::to_vec)
        .map_err(|e| match error_text(&e) {
            e if e == "timeout" => format!("it took longer than {}s", settings.timeout.as_secs()),
            e => e,
        })
}

/// What went wrong, without the wasm backtrace wasmtime wraps it in: the module's own error, a trap, or a refusal of
/// sloppod's.
fn error_text(e: &extism::Error) -> String {
    cut(e.root_cause().to_string().trim(), ERROR_LIMIT)
}

fn cut(text: &str, limit: usize) -> String {
    match text.char_indices().nth(limit) {
        Some((at, _)) => format!("{}…", &text[..at]),
        None => text.to_owned(),
    }
}

/// Does `f` with a run's HTTP state.
fn with_http<T>(http: &UserData<Http>, f: impl FnOnce(&mut Http) -> T) -> Result<T, extism::Error> {
    let http = http.get()?;
    let mut http = http
        .lock()
        .map_err(|_| extism::Error::msg("a run's HTTP state is poisoned"))?;
    Ok(f(&mut http))
}

/// A run's HTTP: its requests so far, and the last one's answer, which the PDK reads after.
struct Http {
    egress: Arc<dyn Egress>,
    network: Network,
    handle: tokio::runtime::Handle,
    deadline: Instant,
    settings: Settings,
    made: u32,
    status: u16,
    headers: BTreeMap<String, String>,
}

/// A PDK's request, as `http_request` is given it.
#[derive(Deserialize)]
struct PdkRequest {
    url: String,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    #[serde(default)]
    method: Option<String>,
}

/// Extism's `http_request(request, body) -> body`, through the session's egress decision rather than its own.
fn http_request(
    plugin: &mut CurrentPlugin,
    input: &[Val],
    output: &mut [Val],
    http: UserData<Http>,
) -> Result<(), extism::Error> {
    let request = plugin
        .memory_handle(input[0].unwrap_i64() as u64)
        .ok_or_else(|| extism::Error::msg("http_request: no request"))?;
    let parsed = serde_json::from_slice::<PdkRequest>(plugin.memory_bytes(request)?);
    plugin.memory_free(request)?;
    let request = parsed?;
    // Like Extism's own, this takes both handles over.
    let body = match plugin.memory_handle(input[1].unwrap_i64() as u64) {
        Some(handle) if input[1].unwrap_i64() > 0 => {
            let body = plugin.memory_bytes(handle)?.to_vec();
            plugin.memory_free(handle)?;
            body
        }
        _ => Vec::new(),
    };
    let http = http.get()?;
    let mut http = http.lock().map_err(|_| extism::Error::msg("http state"))?;
    let left = http.deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err(extism::Error::msg("the run is out of time"));
    }
    http.status = 0;
    http.headers.clear();
    if http.made >= http.settings.requests {
        return Err(extism::Error::msg(format!(
            "a run makes at most {} requests",
            http.settings.requests
        )));
    }
    http.made += 1;
    let time = left.min(REQUEST_TIME);
    // All of it, resolving and deciding too: the timeout doesn't interrupt a host function.
    let answer = http
        .handle
        .block_on(async {
            tokio::time::timeout(
                time,
                fetch(
                    &*http.egress,
                    http.network,
                    request,
                    body,
                    http.settings.response_bytes,
                    time,
                ),
            )
            .await
            .unwrap_or_else(|_| {
                Err(format!(
                    "the request took longer than {}s",
                    time.as_secs_f32()
                ))
            })
        })
        .map_err(extism::Error::msg)?;
    http.status = answer.status;
    http.headers = answer.headers;
    let body = plugin.memory_new(&answer.body)?;
    output[0] = Val::I64(body.offset() as i64);
    Ok(())
}

/// What a request got.
#[derive(Debug)]
struct Answer {
    status: u16,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

/// Headers a check's request doesn't set itself: the request line and its framing are the runtime's.
const OWN_HEADERS: &[&str] = &[
    "host",
    "content-length",
    "transfer-encoding",
    "connection",
    "upgrade",
    "te",
    "trailer",
    "keep-alive",
    "proxy-connection",
];

/// Makes a check's request, if the session's egress lets it, to the address it was decided for.
async fn fetch(
    egress: &dyn Egress,
    network: Network,
    request: PdkRequest,
    body: Vec<u8>,
    response_bytes: usize,
    time: Duration,
) -> Result<Answer, String> {
    let url = reqwest::Url::parse(&request.url)
        .map_err(|e| format!("{:?} isn't a URL: {e}", request.url))?;
    if url.scheme() != "https" && !(network.plain && url.scheme() == "http") {
        return Err(format!("{url}: a check's requests are https only"));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(format!("{url}: credentials don't go in the URL"));
    }
    if url.port().is_some() && !network.plain {
        return Err(format!("{url}: a check's requests go to port 443 only"));
    }
    let host = url
        .host_str()
        .ok_or_else(|| format!("{url} has no host"))?
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase();
    let port = url.port_or_known_default().unwrap_or(443);
    let method = request
        .method
        .as_deref()
        .unwrap_or("GET")
        .to_ascii_uppercase();
    let method = reqwest::Method::from_bytes(method.as_bytes())
        .map_err(|_| format!("{method:?} isn't an HTTP method"))?;
    if body.len() > REQUEST_BODY_LIMIT {
        return Err(format!(
            "a check's request body is at most {REQUEST_BODY_LIMIT} bytes"
        ));
    }
    let mut headers = BTreeMap::new();
    for (name, value) in request.headers {
        let name = name.to_ascii_lowercase();
        if OWN_HEADERS.contains(&name.as_str()) || name.starts_with(':') {
            continue;
        }
        headers.insert(name, value);
    }
    // Some APIs (GitHub's) refuse a request without one.
    headers
        .entry("user-agent".to_owned())
        .or_insert_with(|| "sloppod-check".to_owned());
    // The address is decided with the request (a link the user sent is fetched only from a public one) and connected
    // to after, so a name can't move elsewhere in between. One that doesn't resolve is still decided, so a refusal
    // says why.
    let resolved = match host.parse::<IpAddr>() {
        Ok(ip) => Ok(Some(ip)),
        Err(_) => tokio::net::lookup_host((host.as_str(), port))
            .await
            .map(|addrs| {
                addrs
                    .map(|addr| addr.ip())
                    .find(|ip| (network.allowed)(*ip))
            })
            .map_err(|e| format!("{host} didn't resolve: {e}")),
    }
    .and_then(|ip| {
        ip.filter(|ip| (network.allowed)(*ip))
            .ok_or_else(|| format!("{host} has no public address"))
    });
    let path = match url.query() {
        Some(query) => format!("{}?{query}", url.path()),
        None => url.path().to_owned(),
    };
    let decided = HttpRequest {
        method: method.to_string(),
        host: host.clone(),
        path,
        headers,
        body,
        body_truncated: false,
    };
    let (set, remove) = match egress.decide(&decided, resolved.clone().ok()).await {
        Decision::Allow {
            set_headers,
            remove_headers,
        } => header_ops(set_headers, remove_headers),
        Decision::Deny {
            status, message, ..
        } => {
            return Err(format!(
                "{method} {url} was refused ({status}): {}",
                message.trim()
            ));
        }
    };
    let ip = resolved?;
    let mut headers = reqwest::header::HeaderMap::new();
    for (name, value) in decided
        .headers
        .iter()
        .filter(|(name, _)| !remove.contains(name))
        .chain(set.iter().map(|(n, v)| (n, v)))
    {
        let name = reqwest::header::HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| format!("{name:?} isn't a header name"))?;
        let value = reqwest::header::HeaderValue::from_str(value)
            .map_err(|_| format!("the {name} header's value isn't one"))?;
        headers.insert(name, value);
    }
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .resolve(&host, SocketAddr::new(ip, port))
        .timeout(time)
        .build()
        .map_err(|e| e.to_string())?;
    let response = client
        .request(method, url.clone())
        .headers(headers)
        .body(decided.body)
        .send()
        .await
        .map_err(|e| format!("{url}: {}", reason(&e)))?;
    let status = response.status().as_u16();
    let mut headers = BTreeMap::new();
    for (name, value) in response.headers() {
        if let Ok(value) = value.to_str() {
            headers
                .entry(name.as_str().to_owned())
                .and_modify(|v: &mut String| {
                    v.push_str(", ");
                    v.push_str(value)
                })
                .or_insert_with(|| value.to_owned());
        }
    }
    let too_big = || format!("{url}: the answer is over {response_bytes} bytes");
    if response
        .content_length()
        .is_some_and(|length| length > response_bytes as u64)
    {
        return Err(too_big());
    }
    let mut body = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| format!("{url}: {}", reason(&e)))?;
        if body.len() + chunk.len() > response_bytes {
            return Err(too_big());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(Answer {
        status,
        headers,
        body,
    })
}

/// The innermost cause of a failed request, which says what went wrong.
fn reason(e: &reqwest::Error) -> String {
    if e.is_timeout() {
        return "it took too long".into();
    }
    let mut source: &dyn std::error::Error = e;
    while let Some(inner) = source.source() {
        source = inner;
    }
    source.to_string()
}

/// What a session's checks' requests go through: what its pod's would, while the session is there to act for. A
/// parked one's are decided too, since checks are what wake it; a stopped or deleted one's aren't.
struct SessionEgress {
    state: AppState,
    session: Uuid,
}

#[async_trait]
impl Egress for SessionEgress {
    async fn decide(&self, request: &HttpRequest, destination: Option<IpAddr>) -> Decision {
        let session = match db::get_session(&self.state.db, self.session).await {
            Ok(Some(session))
                if session.deleted_at.is_none() && session.phase() != Phase::Stopped =>
            {
                session
            }
            Ok(_) => return Decision::deny("sloppod: the session is gone.\n"),
            Err(e) => {
                tracing::error!(session = %self.session, error = %e, "loading the session to decide a check's request");
                return Decision::Deny {
                    status: 503,
                    message: "sloppod: couldn't load the session.\n".into(),
                    content_type: None,
                };
            }
        };
        let context = session.context();
        // The hosts the pod reaches directly, without the authorizer and without credentials, unless a policy
        // intercepts the host.
        let intercepted = self
            .state
            .policies
            .hosts_for(&context)
            .contains(&request.host);
        let direct = match crate::lifecycle::direct_hosts(&self.state, &context).await {
            Ok(direct) => direct,
            Err(e) => {
                tracing::error!(session = %self.session, error = %e, "reading the hosts a check reaches directly");
                return Decision::Deny {
                    status: 503,
                    message: "sloppod: couldn't read the session's hosts.\n".into(),
                    content_type: None,
                };
            }
        };
        if !intercepted
            && direct
                .iter()
                .any(|pattern| crate::sent_links::host_matches(pattern, &request.host))
        {
            tracing::info!(session = %self.session, method = %request.method, host = %request.host, path = %request.path_only(), "allow a check's request to a direct host");
            return Decision::allow();
        }
        crate::authz::decide(&self.state, &session, request, destination).await
    }
}

static PERMITS: std::sync::OnceLock<Arc<Semaphore>> = std::sync::OnceLock::new();

/// How many runs go at once, `wait_for`'s first runs too.
fn permits(state: &AppState) -> Arc<Semaphore> {
    PERMITS
        .get_or_init(|| {
            Arc::new(Semaphore::new(
                state.config.wait_check_concurrency.max(1) as usize
            ))
        })
        .clone()
}

/// Runs a session's check, when one of the runs at once is free.
async fn run_for(
    state: &AppState,
    session: Uuid,
    module: Arc<[u8]>,
    config: &Value,
) -> Result<Said, String> {
    let _permit = permits(state)
        .acquire_owned()
        .await
        .map_err(|e| e.to_string())?;
    let egress = Arc::new(SessionEgress {
        state: state.clone(),
        session,
    });
    run(
        module,
        config,
        Settings::of(state),
        Network::public(),
        egress,
    )
    .await
}

/// A run as it's kept on the wait.
fn kept(at: DateTime<Utc>, said: &Result<Said, String>) -> WaitCheckRun {
    match said {
        Ok(said) => WaitCheckRun {
            at: at.to_rfc3339(),
            wake: said.wake,
            note: said.note.clone(),
            error: None,
        },
        Err(e) => WaitCheckRun {
            at: at.to_rfc3339(),
            wake: false,
            note: None,
            error: Some(e.clone()),
        },
    }
}

/// A check `wait_for` sets, its module read from the session's pod and its first run made.
pub struct Prepared {
    pub module: Vec<u8>,
    pub every: chrono::Duration,
    pub config: Value,
    pub first: WaitCheckRun,
    said: Result<Said, String>,
}

impl Prepared {
    /// The check's record, for the wait it's set with.
    pub fn new_check(&self, now: DateTime<Utc>) -> waits::NewCheck<'_> {
        waits::NewCheck {
            module: &self.module,
            every_secs: self.every.num_seconds() as i32,
            config: &self.config,
            next_at: now + self.every,
            first_run: &self.first,
        }
    }

    /// What `wait_for` says of the check.
    pub fn describe(&self) -> String {
        let every = super::period(self.every);
        let first = match &self.said {
            Ok(Said { wake: false, note }) => format!(
                "said not to wake yet{}",
                note.as_ref().map(|n| format!(" ({n})")).unwrap_or_default()
            ),
            Ok(Said { wake: true, note }) => format!(
                "already said to wake{}. The wait is set anyway and fires at the next run that says so; if that's what you wait for, act on it now and `stop_waiting`",
                note.as_ref().map(|n| format!(": {n}")).unwrap_or_default()
            ),
            Err(e) => format!(
                "failed: {}. Fix the module and set a new wait (`stop_waiting` this one), or it wakes you after {FAILURES} failed runs in a row",
                e.trim_end_matches('.')
            ),
        };
        format!(" Its check runs every {every}; its first run, just now, {first}.")
    }
}

/// Reads `wait_for`'s `check`, reads its module from the session's pod, and makes its first run.
pub async fn prepare(state: &AppState, session: Uuid, given: &Value) -> Result<Prepared, String> {
    let given: Given = serde_json::from_value(given.clone())
        .map_err(|e| format!("`check` is {{module, every, config?}}: {e}"))?;
    let every = super::parse_span(given.every.trim()).map_err(|_| {
        format!(
            "`every` is a duration like 15m, 1h or 1d, not {:?}",
            given.every
        )
    })?;
    let min = state.config.wait_check_every_min;
    if every < min {
        return Err(format!(
            "a check runs every {} at the most often",
            super::period(min)
        ));
    }
    if every > state.config.wait_max {
        return Err(format!(
            "a check runs at least every {}",
            super::period(state.config.wait_max)
        ));
    }
    if given.config.to_string().len() > CONFIG_LIMIT {
        return Err(format!("keep `config` under {CONFIG_LIMIT} bytes of JSON"));
    }
    let module = read_module(state, session, given.module.trim()).await?;
    validate(&module)?;
    let now = Utc::now();
    let said = run_for(state, session, module.clone().into(), &given.config).await;
    Ok(Prepared {
        module,
        every,
        config: given.config,
        first: kept(now, &said),
        said,
    })
}

/// The file at `path` in the session's pod, through its supervisor, up to [`MODULE_LIMIT`].
async fn read_module(state: &AppState, session: Uuid, path: &str) -> Result<Vec<u8>, String> {
    const READ: &str = r#"f=$1; max=$2
[ -f "$f" ] || { echo "there's no file at $f" >&2; exit 1; }
size=$(wc -c < "$f")
[ "$size" -le "$max" ] || { echo "$f is $size bytes, over the limit of $max" >&2; exit 1; }
base64 -w0 < "$f""#;
    if path.is_empty() {
        return Err("give the path of the check's `module`, a .wasm file in your workspace".into());
    }
    let agent = state
        .hub
        .agent(session)
        .await
        .ok_or("the session's pod isn't connected, so its module can't be read; try again")?;
    let read = agent
        .run(
            ["sh", "-c", READ, "sh", path, &MODULE_LIMIT.to_string()]
                .map(str::to_owned)
                .to_vec(),
            Vec::new(),
            String::new(),
            READ_TIME,
        )
        .await
        .map_err(|e| format!("reading {path}: {e}"))?;
    base64::engine::general_purpose::STANDARD
        .decode(read.trim())
        .map_err(|e| format!("reading {path}: {e}"))
}

/// Runs the checks that are due, every [`EVERY`] (or `wait_tick`), a few at once.
pub async fn run_due(state: AppState) {
    let mut every = tokio::time::interval(state.config.wait_tick.unwrap_or(EVERY));
    every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        every.tick().await;
        let limit = i64::from(state.config.wait_check_concurrency.max(1)) * 4;
        let due = match waits::take_due_checks(&state.db, Utc::now(), limit).await {
            Ok(due) => due,
            Err(e) => {
                tracing::warn!(error = %e, "listing wait checks that are due");
                continue;
            }
        };
        for wait in due {
            let state = state.clone();
            tokio::spawn(async move { run_one(&state, wait).await });
        }
    }
}

/// Runs a wait's check and keeps what came of it: a run that says to wake fires the wait, as does the last of
/// [`FAILURES`] failed runs in a row, with the error, for the agent to act on.
async fn run_one(state: &AppState, wait: WaitRow) {
    let module = match waits::module(&state.db, wait.id).await {
        Ok(Some(module)) => module,
        Ok(None) => return,
        Err(e) => {
            tracing::warn!(wait = %wait.id, error = %e, "reading a wait's check module");
            return;
        }
    };
    let config = wait.check_config.clone().unwrap_or(Value::Null);
    let at = Utc::now();
    let said = run_for(state, wait.session_id, module.into(), &config).await;
    tracing::info!(session = %wait.session_id, wait = %wait.id, said = ?said, "ran a wait's check");
    state.events.emit(
        wait.session_id,
        crate::events::wait(if said.is_ok() {
            "check_ran"
        } else {
            "check_failed_run"
        }),
    );
    let run = kept(at, &said);
    let wait = match waits::record_check(&state.db, wait.id, &run).await {
        Ok(Some(wait)) => wait,
        // It ended meanwhile.
        Ok(None) => return,
        Err(e) => {
            tracing::warn!(wait = %wait.id, error = %e, "keeping a wait's check run");
            return;
        }
    };
    let (how, fired, notice) = match &said {
        Ok(Said { wake: true, note }) => (
            "check",
            json!({"check": "wake", "note": note}),
            woke_notice(&wait, note.as_deref()),
        ),
        Err(e) if wait.check_failures >= FAILURES => (
            "check_failed",
            json!({"check": "failed", "error": e}),
            failed_notice(&wait, e),
        ),
        _ => {
            state.hub.broadcast_session(wait.session_id).await;
            return;
        }
    };
    // A draining replica leaves the wait to another's check (ADR 38).
    let Some(_working) = sloppod_db::claims::working(state.replica) else {
        return;
    };
    match waits::end(
        &state.db,
        wait.session_id,
        wait.id,
        how,
        Some(&fired),
        Some(&notice),
    )
    .await
    {
        Ok(Some(wait)) => super::fired(state, &wait).await,
        Ok(None) => {}
        Err(e) => tracing::warn!(wait = %wait.id, error = %e, "ending a wait its check fired"),
    }
}

fn woke_notice(wait: &WaitRow, note: Option<&str>) -> String {
    format!(
        "sloppod: your wait {} (\"{}\") fired: its check said to wake{}. {OVER}",
        wait.id,
        wait.reason,
        note.map(|n| format!(": {n}")).unwrap_or_default()
    )
}

fn failed_notice(wait: &WaitRow, error: &str) -> String {
    format!(
        "sloppod: your wait {} (\"{}\") ended: its check failed {FAILURES} runs in a row, the last with: {error}\nFix the module, or check for yourself, and set a new wait if you still need one.",
        wait.id, wait.reason
    )
}

#[cfg(test)]
mod tests;
