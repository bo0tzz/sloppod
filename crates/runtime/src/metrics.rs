//! The runtime's own metrics (#487), exported over OTLP to where the deployment collects metrics, the same URL
//! sessions' agents export theirs to. For now each usage-limited account's quota: how much of each window it has
//! used and when that resets, whether its provider refuses it now, how many sessions are in a turn on it, and how many
//! hold the slots of the autopilot run going on it; what sessions' volumes hold and what keeps parked ones from being
//! archived (ADR 25); and what each replica holds (ADR 38). Graph autopilot (#543) reads
//! its per-session rate back from the quotas, rather than the runtime keeping a history of its own.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use opentelemetry::KeyValue;
use opentelemetry::metrics::{Meter, MeterProvider};
use opentelemetry_otlp::WithExportConfig;
use opentelemetry_sdk::metrics::SdkMeterProvider;
use sloppod_protocol::api::Quota;
use uuid::Uuid;

use crate::config::Config;
use crate::telemetry::{Signal, account};
use crate::{AppState, db};

/// How often what the gauges say is read again. The exporter sends every minute.
const REFRESH: Duration = Duration::from_secs(30);

/// How often what sessions' volumes hold is read again: a scan of the sessions, for what changes slowly.
const STORAGE_REFRESH: Duration = Duration::from_secs(300);

/// One value of a gauge, with its attributes.
#[derive(Debug, Clone, PartialEq)]
struct Reading {
    attributes: Vec<KeyValue>,
    value: f64,
}

/// What the quota gauges say, as last read.
#[derive(Debug, Default, Clone, PartialEq)]
struct Readings {
    utilization: Vec<Reading>,
    resets_at: Vec<Reading>,
    started_at: Vec<Reading>,
    limited: Vec<Reading>,
    in_turn: Vec<Reading>,
    slots_taken: Vec<Reading>,
    /// Each endpoint model's price per token of each type, as its endpoint publishes it.
    prices: Vec<Reading>,
    storage: Storage,
}

/// What the gauges of sessions' volumes say, by phase and what holds a parked one from archiving
/// ([`db::session_storage`]), as last read.
#[derive(Debug, Default, Clone, PartialEq)]
struct Storage {
    sessions: Vec<Reading>,
    disk_reported: Vec<Reading>,
    disk_size: Vec<Reading>,
    disk_used: Vec<Reading>,
}

/// The runtime's meter provider, when the deployment collects metrics. The export stops once every clone is dropped.
pub fn provider(config: &Config) -> Option<SdkMeterProvider> {
    let url = Signal::Metrics.upstream(&config.otlp)?;
    let exporter = match opentelemetry_otlp::MetricExporter::builder()
        .with_http()
        .with_endpoint(url)
        .with_timeout(Duration::from_secs(10))
        .build()
    {
        Ok(exporter) => exporter,
        Err(e) => {
            tracing::warn!(error = %e, "the runtime's metrics are off: building their exporter");
            return None;
        }
    };
    Some(
        SdkMeterProvider::builder()
            .with_resource(crate::telemetry::runtime_resource(config))
            .with_periodic_exporter(exporter)
            .build(),
    )
}

/// How often the replica confirms it still holds the gauges' job.
const CONFIRM_EVERY: Duration = Duration::from_secs(5);

/// How long a confirmation lets the replica report the gauges: no other replica can take the job within it, whatever
/// happens to this one's heartbeat.
const REPORT_FOR: Duration = Duration::from_secs(10);

/// Whether this replica reports the gauges whose series must come from one replica (ADR 38): the quota and slot
/// gauges and the autopilot paces.
#[derive(Debug, Default)]
struct Holding {
    /// When it last confirmed it holds the gauges' job for at least [`REPORT_FOR`].
    confirmed: Option<std::time::Instant>,
    /// It's stopping, and reports them no more.
    stopped: bool,
}

impl Holding {
    fn confirm(&mut self, at: std::time::Instant) {
        if !self.stopped {
            self.confirmed = Some(at);
        }
    }

    fn reports(&self) -> bool {
        !self.stopped && self.confirmed.is_some_and(|at| at.elapsed() < REPORT_FOR)
    }
}

type Held = Arc<Mutex<Holding>>;

/// This process's holding of the gauges' job.
static HOLDING: std::sync::LazyLock<Held> = std::sync::LazyLock::new(Held::default);

/// Held by the gauges' loop while it takes their job, so stopping can wait for a claim going.
static TURN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Stops reporting the gauges another replica takes over, as this one stops: before it gives up the job. Waits, up to
/// `within`, for a claim of the job going, after which it takes the job no more, so the lease it may hold is released
/// with the others. Says whether it did; if not, its leases are left to lapse.
pub async fn stop_reporting(within: std::time::Duration) -> bool {
    {
        let mut holding = HOLDING.lock().unwrap();
        holding.stopped = true;
        holding.confirmed = None;
    }
    tokio::time::timeout(within, TURN.lock()).await.is_ok()
}

/// Starts the quota gauges on the runtime's meter provider, if it has one.
pub fn start(state: &AppState, provider: Option<SdkMeterProvider>) {
    let Some(provider) = provider else {
        return;
    };
    let readings = Arc::new(Mutex::new(Readings::default()));
    let held = HOLDING.clone();
    register(&provider.meter("sloppod"), readings.clone(), held.clone());
    register_replica(&provider.meter("sloppod"), state);
    register_pod_memory(&provider.meter("sloppod"), state);
    register_egress(
        &provider.meter("sloppod"),
        state.replica,
        &DECISIONS,
        crate::session::last_turn_started,
    );
    let state = state.clone();
    tokio::spawn(async move {
        // Held here: dropping the provider would stop the export.
        let _provider = provider;
        let mut every = tokio::time::interval(CONFIRM_EVERY);
        let mut read_at: Option<std::time::Instant> = None;
        let mut storage_at: Option<std::time::Instant> = None;
        loop {
            every.tick().await;
            // Reported by the replica that holds their job (ADR 38), so their series aren't doubled; the others report
            // none. That includes the autopilot paces: every replica passes every run until 2d claims runs per pass, so
            // the holder has each run's pace; once a run's passes can be elsewhere, its pace has to reach the holder.
            let taken = {
                let _turn = TURN.lock().await;
                if held.lock().unwrap().stopped {
                    break;
                }
                crate::jobs::take(&state.db, state.replica, crate::jobs::Job::Gauges).await
            };
            let Some(lease) = taken else {
                read_at = None;
                storage_at = None;
                continue;
            };
            if read_at.is_none_or(|at| at.elapsed() >= REFRESH) {
                match read(&state).await {
                    Ok(read) => {
                        let mut readings = readings.lock().unwrap();
                        *readings = Readings {
                            storage: std::mem::take(&mut readings.storage),
                            ..read
                        };
                        read_at = Some(std::time::Instant::now());
                    }
                    Err(e) => tracing::warn!(error = %e, "reading the quotas for their gauges"),
                }
            }
            if storage_at.is_none_or(|at| at.elapsed() >= STORAGE_REFRESH) {
                let quiet_since = crate::lifecycle::archive_quiet_since(&state);
                match db::session_storage(&state.db, quiet_since).await {
                    Ok(rows) => {
                        readings.lock().unwrap().storage = storage(&rows);
                        storage_at = Some(std::time::Instant::now());
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "reading sessions' volumes for their gauges")
                    }
                }
            }
            // Confirmed after it's asked, so the time it may report from counts from before the answer.
            let asked = std::time::Instant::now();
            if lease.holds_for(REPORT_FOR).await {
                held.lock().unwrap().confirm(asked);
            }
        }
        // The replica's own metrics are still exported until the process goes.
        std::future::pending::<()>().await;
    });
}

/// The quota gauges, each observing what `readings` last said.
fn register(meter: &Meter, readings: Arc<Mutex<Readings>>, held: Held) {
    let gauge = |name: &'static str,
                 description: &'static str,
                 unit: &'static str,
                 pick: fn(&Readings) -> &Vec<Reading>| {
        let (readings, held) = (readings.clone(), held.clone());
        meter
            .f64_observable_gauge(name)
            .with_description(description)
            .with_unit(unit)
            .with_callback(move |observer| {
                if !held.lock().unwrap().reports() {
                    return;
                }
                for reading in pick(&readings.lock().unwrap()) {
                    observer.observe(reading.value, &reading.attributes);
                }
            })
            .build()
    };
    gauge(
        "sloppod.quota.utilization",
        "How much of a usage window an account has used, as its provider last said, from 0 to 1",
        "1",
        |r| &r.utilization,
    );
    gauge(
        "sloppod.quota.resets_at",
        "When an account's usage window starts over, in seconds since the epoch",
        "s",
        |r| &r.resets_at,
    );
    gauge(
        "sloppod.quota.started_at",
        "When an account's usage window started, in seconds since the epoch: its reset less its length, unless it started over early",
        "s",
        |r| &r.started_at,
    );
    gauge(
        "sloppod.quota.limited",
        "Whether an account's provider refuses its requests now: 1 if so, 0 if not",
        "1",
        |r| &r.limited,
    );
    gauge(
        "sloppod.quota.sessions_in_turn",
        "How many sessions are in a turn on an account",
        "{session}",
        |r| &r.in_turn,
    );
    gauge(
        "sloppod.autopilot.slots_taken",
        "How many sessions hold the slots of the autopilot run going on an account",
        "{session}",
        |r| &r.slots_taken,
    );
    gauge(
        "sloppod.endpoint.price",
        "What an endpoint model costs per token of a type of Claude Code's token counter, in dollars, as its endpoint publishes it",
        "USD",
        |r| &r.prices,
    );
    gauge(
        "sloppod.sessions",
        "How many sessions have a volume, by phase and what holds a parked one from being archived",
        "{session}",
        |r| &r.storage.sessions,
    );
    gauge(
        "sloppod.sessions.disk_reported",
        "How many of the sessions with a volume have a disk report, by phase and what holds a parked one from being archived",
        "{session}",
        |r| &r.storage.disk_reported,
    );
    gauge(
        "sloppod.sessions.disk_size",
        "How many bytes sessions' volumes are provisioned with, by phase and what holds a parked one from being archived",
        "By",
        |r| &r.storage.disk_size,
    );
    gauge(
        "sloppod.sessions.disk_used",
        "How many bytes of sessions' volumes are used, by phase and what holds a parked one from being archived",
        "By",
        |r| &r.storage.disk_used,
    );
    register_paces(meter, held);
}

/// The gauges of each autopilot run's pace as its last pass decided, read from the controller's own.
/// Reported only while this replica holds the gauges' job (`held`).
fn register_paces(meter: &Meter, held: Held) {
    let gauge = |name: &'static str,
                 description: &'static str,
                 unit: &'static str,
                 pick: fn(&crate::autopilot::pace::Pace) -> Option<f64>| {
        let held = held.clone();
        meter
            .f64_observable_gauge(name)
            .with_description(description)
            .with_unit(unit)
            .with_callback(move |observer| {
                if !held.lock().unwrap().reports() {
                    return;
                }
                for (run, paced) in crate::autopilot::pace::paces() {
                    if let Some(value) = pick(&paced.pace) {
                        observer.observe(value, &pace_attributes(run, &paced));
                    }
                }
            })
            .build()
    };
    gauge(
        "sloppod.autopilot.rate",
        "How much of the five-hour window a session of an autopilot run takes an hour, as its last pass measured",
        "1/h",
        |p| p.rate,
    );
    gauge(
        "sloppod.autopilot.others",
        "How much of the five-hour window an hour an account's use other than its autopilot run's sessions takes",
        "1/h",
        |p| p.others,
    );
    gauge(
        "sloppod.autopilot.target",
        "How many sessions the five-hour window has room for, by an autopilot run's last pass",
        "{session}",
        |p| p.target.map(|t| t as f64),
    );
    gauge(
        "sloppod.autopilot.need",
        "How much of the five-hour window a session of an autopilot run takes to see it through",
        "1",
        |p| p.need,
    );
    gauge(
        "sloppod.autopilot.fit.per_dollar",
        "How much of the five-hour window a dollar an autopilot run's account's sessions spend takes, by its last pass's fit",
        "1/USD",
        |p| p.per_dollar,
    );
    gauge(
        "sloppod.autopilot.fit.baseline",
        "How much of the five-hour window an hour an autopilot run's account's use outside sloppod takes, by its last pass's fit",
        "1/h",
        |p| p.baseline,
    );
}

fn pace_attributes(run: Uuid, paced: &crate::autopilot::pace::Paced) -> Vec<KeyValue> {
    vec![
        KeyValue::new("sloppod.credential.id", paced.account.to_string()),
        KeyValue::new("sloppod.credential.owner", paced.owner.clone()),
        KeyValue::new("sloppod.autopilot.run.id", run.to_string()),
    ]
}

/// What the gauges say now: every reported quota, as it stands, and the sessions in a turn on each account.
async fn read(state: &AppState) -> anyhow::Result<Readings> {
    let quotas = crate::quota::all(&state.db, Utc::now()).await?;
    let mut in_turn: HashMap<Uuid, u64> = HashMap::new();
    for session in db::active_sessions(&state.db).await? {
        if session.phase != sloppod_protocol::api::Phase::Working {
            continue;
        }
        if let Some(account) = account(state, &session).await? {
            *in_turn.entry(account).or_default() += 1;
        }
    }
    let slots_taken: HashMap<Uuid, u64> = sqlx::query_as::<_, (Uuid, i64)>(
        "select a.account, count(s.id) from autopilot_runs a \
         left join sessions s on s.autopilot_run = a.id and s.deleted_at is null \
           and s.phase not in ('parked', 'stopped') \
         where a.stopped_at is null group by a.account",
    )
    .fetch_all(&state.db)
    .await?
    .into_iter()
    .map(|(account, taken)| (account, taken as u64))
    .collect();
    Ok(Readings {
        prices: prices(&crate::prices::all(&state.db).await?),
        ..readings(&quotas, &in_turn, &slots_taken)
    })
}

/// The price gauge's values: each priced model's price for each token type, by `sloppod.model` (its id) and `type`,
/// as Claude Code's token counter labels its series, so a query multiplies one by the other. An unpriced model has
/// none.
fn prices(models: &[(String, crate::prices::Prices)]) -> Vec<Reading> {
    let mut readings = Vec::new();
    for (model, prices) in models {
        for kind in crate::prices::KINDS {
            if let Some(price) = prices.of(kind) {
                readings.push(Reading {
                    attributes: vec![
                        KeyValue::new("sloppod.model", model.clone()),
                        KeyValue::new("type", kind),
                    ],
                    value: price,
                });
            }
        }
    }
    readings
}

/// The gauges' values from each owner's quotas, the number of sessions in a turn on each account, and the slots taken
/// of the run going on each. An account with none in a turn says 0, so a series doesn't just stop.
fn readings(
    quotas: &[(String, Quota)],
    in_turn: &HashMap<Uuid, u64>,
    slots_taken: &HashMap<Uuid, u64>,
) -> Readings {
    let mut readings = Readings::default();
    for (owner, quota) in quotas {
        let account = vec![
            KeyValue::new("sloppod.credential.id", quota.credential_id.to_string()),
            KeyValue::new("sloppod.credential.kind", quota.kind.clone()),
            KeyValue::new("sloppod.credential.owner", owner.clone()),
        ];
        for window in &quota.windows {
            let mut attributes = account.clone();
            attributes.push(KeyValue::new("sloppod.quota.window", window.window.clone()));
            if let Some(utilization) = window.utilization {
                readings.utilization.push(Reading {
                    attributes: attributes.clone(),
                    value: utilization,
                });
            }
            if let Some(started_at) = window.started_at.as_deref().and_then(epoch_seconds) {
                readings.started_at.push(Reading {
                    attributes: attributes.clone(),
                    value: started_at,
                });
            }
            if let Some(resets_at) = window.resets_at.as_deref().and_then(epoch_seconds) {
                readings.resets_at.push(Reading {
                    attributes,
                    value: resets_at,
                });
            }
        }
        readings.limited.push(Reading {
            attributes: account.clone(),
            value: if quota.limited { 1.0 } else { 0.0 },
        });
        if let Some(taken) = slots_taken.get(&quota.credential_id) {
            readings.slots_taken.push(Reading {
                attributes: account.clone(),
                value: *taken as f64,
            });
        }
        readings.in_turn.push(Reading {
            attributes: account,
            value: in_turn.get(&quota.credential_id).copied().unwrap_or(0) as f64,
        });
    }
    readings
}

/// The gauges of sessions' volumes from their groups, each with its phase and hold.
fn storage(rows: &[db::SessionStorage]) -> Storage {
    let mut storage = Storage::default();
    for row in rows {
        let attributes = vec![
            KeyValue::new("sloppod.session.phase", row.phase.clone()),
            KeyValue::new("sloppod.session.hold", row.hold.clone()),
        ];
        for (gauge, value) in [
            (&mut storage.sessions, row.sessions),
            (&mut storage.disk_reported, row.reported),
            (&mut storage.disk_size, row.disk_size),
            (&mut storage.disk_used, row.disk_used),
        ] {
            gauge.push(Reading {
                attributes: attributes.clone(),
                value: value as f64,
            });
        }
    }
    storage
}

fn epoch_seconds(at: &str) -> Option<f64> {
    DateTime::parse_from_rfc3339(at)
        .ok()
        .map(|at| at.timestamp() as f64)
}

/// How many requests this replica's authorizer has allowed and denied since it started, and when the replica last saw a
/// session's request out: one its authorizer decided, or one to an endpoint model, which comes to the runtime instead.
#[derive(Debug, Default)]
struct Decisions {
    allowed: AtomicU64,
    denied: AtomicU64,
    /// In milliseconds since the epoch, or 0.
    last_at: AtomicU64,
}

static DECISIONS: Decisions = Decisions {
    allowed: AtomicU64::new(0),
    denied: AtomicU64::new(0),
    last_at: AtomicU64::new(0),
};

/// Counts one of the authorizer's decisions. A turn started after the last of them (or of an endpoint model's requests), with none
/// since, is how an egress outage shows (`SloppodAuthorizerSilent`): Envoy then refuses every request itself, and the runtime never sees them.
pub fn decided(allowed: bool) {
    let count = if allowed {
        &DECISIONS.allowed
    } else {
        &DECISIONS.denied
    };
    count.fetch_add(1, Ordering::Relaxed);
    seen();
}

/// Notes a request a session sent out that reached the runtime.
pub fn seen() {
    let now = Utc::now().timestamp_millis().max(0) as u64;
    DECISIONS.last_at.fetch_max(now, Ordering::Relaxed);
}

/// What an egress outage shows in (`SloppodAuthorizerSilent`): the authorizer's decisions, by whether it allowed the
/// request, when it last decided one, and when the replica last started a turn, which would have asked it. The times
/// are taken as things happen, not as they're exported, so replicas exporting at different moments compare fairly.
/// Every replica reports its own, by its id, zeros included.
fn register_egress(
    meter: &Meter,
    replica: Uuid,
    decisions: &'static Decisions,
    last_turn_started: fn() -> u64,
) {
    let time = |name: &'static str,
                description: &'static str,
                read: Box<dyn Fn() -> u64 + Send + Sync>| {
        meter
            .f64_observable_gauge(name)
            .with_description(description)
            .with_unit("s")
            .with_callback(move |observer| {
                observer.observe(
                    read() as f64 / 1000.0,
                    &[KeyValue::new(
                        "sloppod.runtime.replica",
                        replica.to_string(),
                    )],
                );
            })
            .build()
    };
    time(
        "sloppod.turns.last_started_at",
        "When the replica last started a turn, in seconds since the epoch; 0 if it hasn't",
        Box::new(last_turn_started),
    );
    time(
        "sloppod.egress.last_seen_at",
        "When the replica last saw a session's request out, decided by its authorizer or to an endpoint model, in seconds since the epoch; 0 if it hasn't",
        Box::new(|| decisions.last_at.load(Ordering::Relaxed)),
    );
    meter
        .u64_observable_counter("sloppod.authz.decisions")
        .with_description(
            "How many egress requests the authorizer has decided, by whether it allowed them",
        )
        .with_unit("{request}")
        .with_callback(move |observer| {
            for (decision, count) in [("allow", &decisions.allowed), ("deny", &decisions.denied)] {
                observer.observe(
                    count.load(Ordering::Relaxed),
                    &[
                        KeyValue::new("sloppod.runtime.replica", replica.to_string()),
                        KeyValue::new("sloppod.authz.decision", decision),
                    ],
                );
            }
        })
        .build();
}

/// The gauges of what this replica holds (ADR 38): its hub's entries and its open connections, each with the
/// replica's id, so replicas can be told apart and their spread of sessions seen.
fn register_replica(meter: &Meter, state: &AppState) {
    let gauge = |name: &'static str,
                 description: &'static str,
                 unit: &'static str,
                 read: Box<dyn Fn(&AppState) -> usize + Send + Sync>| {
        let state = state.clone();
        meter
            .u64_observable_gauge(name)
            .with_description(description)
            .with_unit(unit)
            .with_callback(move |observer| {
                let replica = [KeyValue::new(
                    "sloppod.runtime.replica",
                    state.replica.to_string(),
                )];
                observer.observe(read(&state) as u64, &replica);
            })
            .build()
    };
    gauge(
        "sloppod.runtime.hub_sessions",
        "How many sessions the replica's hub holds live state for",
        "{session}",
        Box::new(|state| state.hub.entries()),
    );
    gauge(
        "sloppod.runtime.links",
        "How many supervisor links are open to the replica",
        "{connection}",
        Box::new(|state| state.connections.links.get()),
    );
    gauge(
        "sloppod.runtime.acp_connections",
        "How many UI connections (/acp) are open to the replica",
        "{connection}",
        Box::new(|state| state.connections.acp.get()),
    );
    gauge(
        "sloppod.runtime.mcp_streams",
        "How many sessions' /mcp streams of tool changes are open to the replica",
        "{connection}",
        Box::new(|state| state.connections.mcp_streams.get()),
    );
    gauge(
        "sloppod.runtime.pod_streams",
        "How many streams from session pods to their ports and files are open to the replica",
        "{connection}",
        Box::new(|state| state.connections.pod_streams.get()),
    );
}

/// The gauges of each session pod's memory (ADR 39), as its last reading on a link to this replica said, by
/// `sloppod.session.id`. A session's series come from the replica that owns it, which is where its pod links.
fn register_pod_memory(meter: &Meter, state: &AppState) {
    use sloppod_protocol::link::Memory;
    type Values = Box<dyn Fn(&Memory) -> Vec<(Option<KeyValue>, f64)> + Send + Sync>;
    let gauge =
        |name: &'static str, description: &'static str, unit: &'static str, values: Values| {
            let state = state.clone();
            meter
                .f64_observable_gauge(name)
                .with_description(description)
                .with_unit(unit)
                .with_callback(move |observer| {
                    for (session, memory) in state.pod_memory.standing(std::time::Instant::now()) {
                        let id = KeyValue::new("sloppod.session.id", session.to_string());
                        for (attribute, value) in values(&memory) {
                            let attributes: Vec<KeyValue> =
                                std::iter::once(id.clone()).chain(attribute).collect();
                            observer.observe(value, &attributes);
                        }
                    }
                })
                .build()
        };
    let one =
        |read: fn(&Memory) -> u64| -> Values { Box::new(move |m| vec![(None, read(m) as f64)]) };
    gauge(
        "sloppod.session.memory.limit",
        "A session pod's memory limit (memory.max) as it is now; none while it has no limit",
        "By",
        Box::new(|m| m.limit.map(|l| (None, l as f64)).into_iter().collect()),
    );
    gauge(
        "sloppod.session.memory.current",
        "A session pod's memory (memory.current), page cache included",
        "By",
        one(|m| m.current),
    );
    gauge(
        "sloppod.session.memory.used",
        "A session pod's memory the kernel can't reclaim: memory.current less page cache, tmpfs counted back in",
        "By",
        one(Memory::used),
    );
    gauge(
        "sloppod.session.memory.stat",
        "A session pod's memory by memory.stat's anon, file, shmem and kernel",
        "By",
        Box::new(|m| {
            [
                ("anon", m.anon),
                ("file", m.file),
                ("shmem", m.shmem),
                ("kernel", m.kernel),
            ]
            .into_iter()
            .map(|(kind, v)| (Some(KeyValue::new("sloppod.memory.stat", kind)), v as f64))
            .collect()
        }),
    );
    gauge(
        "sloppod.session.memory.pressure",
        "A session pod's memory pressure, memory.pressure's some and full avg10, where the kernel has PSI",
        "%",
        Box::new(|m| {
            [("some", m.pressure_some), ("full", m.pressure_full)]
                .into_iter()
                .filter_map(|(kind, v)| {
                    Some((Some(KeyValue::new("sloppod.memory.pressure", kind)), v?))
                })
                .collect()
        }),
    );
    gauge(
        "sloppod.session.memory.events",
        "A session pod's memory.events counts since its container started: max (reclaim at the limit), oom, oom_kill",
        "{event}",
        Box::new(|m| {
            [
                ("max", m.events_max),
                ("oom", m.events_oom),
                ("oom_kill", m.events_oom_kill),
            ]
            .into_iter()
            .map(|(kind, v)| (Some(KeyValue::new("sloppod.memory.event", kind)), v as f64))
            .collect()
        }),
    );
}
#[cfg(test)]
pub(crate) mod tests {
    use chrono::Duration;
    use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData};
    use opentelemetry_sdk::metrics::{InMemoryMetricExporter, PeriodicReader};
    use sloppod_protocol::api::QuotaStatus;
    use sqlx::PgPool;

    /// A holding of the gauges' job just confirmed.
    fn reporting() -> Held {
        let held = Held::default();
        held.lock().unwrap().confirm(std::time::Instant::now());
        held
    }

    #[test]
    fn a_priced_model_has_a_price_per_token_type_and_an_unpriced_one_none() {
        let priced = crate::prices::Prices {
            input: Some(2.7e-7),
            output: Some(1.1e-6),
            cache_read: Some(7e-8),
            cache_creation: None,
        };
        let unpriced = crate::prices::Prices {
            input: Some(1e-6),
            ..Default::default()
        };
        let read = prices(&[
            ("endpoint:litellm/ai/main:flash".into(), priced),
            ("endpoint:litellm/ai/main:free".into(), unpriced),
        ]);
        let found: Vec<(String, String, f64)> = read
            .iter()
            .map(|r| {
                (
                    r.attributes[0].value.to_string(),
                    r.attributes[1].value.to_string(),
                    r.value,
                )
            })
            .collect();
        let flash = "endpoint:litellm/ai/main:flash".to_owned();
        assert_eq!(
            found,
            vec![
                (flash.clone(), "input".into(), 2.7e-7),
                (flash.clone(), "output".into(), 1.1e-6),
                (flash.clone(), "cacheRead".into(), 7e-8),
                (flash, "cacheCreation".into(), 2.7e-7),
            ]
        );
    }

    /// Every dashboard panel prices endpoint tokens at the prices kept now, as work items' costs do, so a timeline
    /// and the total over its range agree, tokens from before a model's first price included.
    #[test]
    fn the_dashboards_price_endpoint_tokens_at_one_time() {
        for (name, dashboard) in [
            (
                "spend",
                include_str!("../../../charts/sloppod/dashboards/spend.json"),
            ),
            (
                "work",
                include_str!("../../../charts/sloppod/dashboards/work.json"),
            ),
        ] {
            let queries: Vec<&str> = dashboard
                .lines()
                .filter(|line| line.trim_start().starts_with("\"expr\""))
                .collect();
            let count = |what: &str| {
                queries
                    .iter()
                    .map(|q| q.matches(what).count())
                    .sum::<usize>()
            };
            let uses = count("sloppod.endpoint.price");
            let fixed = count("last_over_time(sloppod.endpoint.price[1d] @ now())");
            assert!(uses > 0, "{name}");
            assert_eq!(uses, fixed, "{name}");
        }
    }

    #[test]
    fn the_gauges_are_reported_only_while_the_job_is_confirmed_and_not_once_stopping() {
        let mut holding = Holding::default();
        assert!(!holding.reports(), "never confirmed");
        holding.confirm(std::time::Instant::now());
        assert!(holding.reports());
        holding.confirm(std::time::Instant::now() - REPORT_FOR);
        assert!(
            !holding.reports(),
            "a confirmation as old as another could take the job"
        );
        holding.confirm(std::time::Instant::now());
        holding.stopped = true;
        assert!(!holding.reports(), "stopping, before it gives up the job");
        holding.confirm(std::time::Instant::now());
        assert!(
            !holding.reports(),
            "a confirmation that lands after doesn't bring it back"
        );
    }

    #[tokio::test]
    async fn a_replica_that_doesnt_hold_the_job_exports_none_of_them() {
        let readings = Arc::new(Mutex::new(Readings {
            limited: vec![Reading {
                attributes: Vec::new(),
                value: 1.0,
            }],
            ..Readings::default()
        }));
        let export = |held: Held| {
            let exporter = InMemoryMetricExporter::default();
            let provider = SdkMeterProvider::builder()
                .with_reader(PeriodicReader::builder(exporter.clone()).build())
                .build();
            register(&provider.meter("sloppod"), readings.clone(), held);
            provider.force_flush().unwrap();
            exported(&exporter)
        };
        assert!(export(reporting()).contains_key("sloppod.quota.limited"));
        assert!(!export(Held::default()).contains_key("sloppod.quota.limited"));
        let handing_off = reporting();
        handing_off.lock().unwrap().stopped = true;
        assert!(!export(handing_off).contains_key("sloppod.quota.limited"));
    }
    use super::*;
    use crate::quota::{self, Observation, Window};

    /// A gauge's values, as (attributes, value).
    type Points = Vec<(HashMap<String, String>, f64)>;

    /// Every value each gauge exported, by gauge.
    fn exported(exporter: &InMemoryMetricExporter) -> HashMap<String, Points> {
        let mut gauges = HashMap::new();
        for resource in exporter.get_finished_metrics().unwrap() {
            for scope in resource.scope_metrics() {
                for metric in scope.metrics() {
                    let AggregatedMetrics::F64(MetricData::Gauge(gauge)) = metric.data() else {
                        panic!("{} isn't a gauge", metric.name());
                    };
                    let values = gauge
                        .data_points()
                        .map(|point| {
                            let attributes = point
                                .attributes()
                                .map(|kv| (kv.key.to_string(), kv.value.to_string()))
                                .collect();
                            (attributes, point.value())
                        })
                        .collect();
                    gauges.insert(metric.name().to_owned(), values);
                }
            }
        }
        gauges
    }

    /// An account with a quota reported on two windows, the first with when it starts over: its id and that time.
    async fn reported(db: &PgPool) -> (Uuid, DateTime<Utc>) {
        let credential = Uuid::now_v7();
        sqlx::query(
            "insert into credentials (id, owner, kind, name, secret, is_default) \
             values ($1, 'dev', 'claude', 'mine', '\\x00', true)",
        )
        .bind(credential)
        .execute(db)
        .await
        .unwrap();
        let resets_at = Utc::now() + Duration::hours(3);
        let report = Observation {
            banked: None,
            observed_at: Utc::now(),
            limited: false,
            resets_at: None,
            windows: [
                (
                    "five_hour".to_owned(),
                    Window {
                        utilization: Some(0.4),
                        resets_at: Some(resets_at),
                        status: QuotaStatus::Allowed,
                        refused: None,
                    },
                ),
                (
                    "seven_day".to_owned(),
                    Window {
                        utilization: Some(0.9),
                        resets_at: None,
                        status: QuotaStatus::Warning,
                        refused: None,
                    },
                ),
            ]
            .into(),
        };
        quota::store(db, credential, &report).await.unwrap();
        (credential, resets_at)
    }

    /// The gauges' values for what's stored, with `in_turn` sessions in a turn on each account, as exported.
    async fn gauges(
        db: &PgPool,
        in_turn: &HashMap<Uuid, u64>,
        slots_taken: &HashMap<Uuid, u64>,
    ) -> HashMap<String, Points> {
        let quotas = quota::all(db, Utc::now()).await.unwrap();
        let read = Arc::new(Mutex::new(Readings {
            prices: prices(&crate::prices::all(db).await.unwrap()),
            ..readings(&quotas, in_turn, slots_taken)
        }));
        let exporter = InMemoryMetricExporter::default();
        let provider = SdkMeterProvider::builder()
            .with_reader(PeriodicReader::builder(exporter.clone()).build())
            .build();
        register(&provider.meter("sloppod"), read, reporting());
        provider.force_flush().unwrap();
        exported(&exporter)
    }

    /// Each metric's name and attribute keys, for checking what the chart's dashboards and alert rules query (#563).
    pub(crate) async fn emitted(db: &PgPool) -> Vec<(String, Vec<String>)> {
        let (credential, _) = reported(db).await;
        crate::autopilot::pace::test_util::a_pace_going();
        crate::prices::store(
            db,
            "endpoint:litellm/ai/main:glm-5.2",
            &crate::prices::Prices {
                input: Some(6e-7),
                output: Some(2.2e-6),
                ..Default::default()
            },
            Utc::now(),
        )
        .await
        .unwrap();
        let mut emitted: Vec<(String, Vec<String>)> =
            gauges(db, &HashMap::new(), &HashMap::from([(credential, 1)]))
                .await
                .into_iter()
                .map(|(name, points)| {
                    let keys = points
                        .into_iter()
                        .flat_map(|(a, _)| a.into_keys())
                        .collect();
                    (name, keys)
                })
                .collect();
        for (name, points) in egress(Uuid::now_v7(), Box::leak(Box::default()), || 0) {
            emitted.push((
                name,
                points
                    .into_iter()
                    .flat_map(|(a, _)| a.into_keys())
                    .collect(),
            ));
        }
        emitted
    }

    /// What the egress metrics export from `decisions` and `last_turn_started`, by name.
    fn egress(
        replica: Uuid,
        decisions: &'static Decisions,
        last_turn_started: fn() -> u64,
    ) -> HashMap<String, Points> {
        let exporter = InMemoryMetricExporter::default();
        let provider = SdkMeterProvider::builder()
            .with_reader(PeriodicReader::builder(exporter.clone()).build())
            .build();
        register_egress(
            &provider.meter("sloppod"),
            replica,
            decisions,
            last_turn_started,
        );
        provider.force_flush().unwrap();
        fn attributes<'a>(kvs: impl Iterator<Item = &'a KeyValue>) -> HashMap<String, String> {
            kvs.map(|kv| (kv.key.to_string(), kv.value.to_string()))
                .collect()
        }
        let mut metrics = HashMap::new();
        for resource in exporter.get_finished_metrics().unwrap() {
            for scope in resource.scope_metrics() {
                for metric in scope.metrics() {
                    let points: Points = match metric.data() {
                        AggregatedMetrics::U64(MetricData::Sum(sum)) => {
                            assert!(sum.is_monotonic());
                            sum.data_points()
                                .map(|p| (attributes(p.attributes()), p.value() as f64))
                                .collect()
                        }
                        AggregatedMetrics::F64(MetricData::Gauge(gauge)) => gauge
                            .data_points()
                            .map(|p| (attributes(p.attributes()), p.value()))
                            .collect(),
                        _ => panic!("{} isn't a counter or a gauge", metric.name()),
                    };
                    metrics.insert(metric.name().to_owned(), points);
                }
            }
        }
        metrics
    }

    #[test]
    fn the_authorizers_decisions_and_the_last_turn_are_reported_by_replica() {
        let counts: &'static Decisions = Box::leak(Box::default());
        counts.allowed.fetch_add(2, Ordering::Relaxed);
        counts.last_at.store(1_700_000_000_500, Ordering::Relaxed);
        let replica = Uuid::now_v7();
        let mut metrics = egress(replica, counts, || 1_700_000_001_000);
        let points = metrics.get_mut("sloppod.authz.decisions").unwrap();
        points.sort_by(|a, b| a.0["sloppod.authz.decision"].cmp(&b.0["sloppod.authz.decision"]));
        let of = |decision: &str| {
            HashMap::from([
                ("sloppod.runtime.replica".to_owned(), replica.to_string()),
                ("sloppod.authz.decision".to_owned(), decision.to_owned()),
            ])
        };
        // A replica that has denied nothing still says so.
        assert_eq!(*points, [(of("allow"), 2.0), (of("deny"), 0.0)]);
        let of_replica =
            HashMap::from([("sloppod.runtime.replica".to_owned(), replica.to_string())]);
        // Times as they happened, in seconds, whenever they're exported.
        assert_eq!(
            metrics["sloppod.egress.last_seen_at"],
            [(of_replica.clone(), 1_700_000_000.5)]
        );
        assert_eq!(
            metrics["sloppod.turns.last_started_at"],
            [(of_replica, 1_700_000_001.0)]
        );
    }

    #[sqlx::test(migrator = "db::MIGRATOR")]
    async fn a_runs_pace_has_gauges_by_run(db: PgPool) {
        let run = crate::autopilot::pace::test_util::a_pace_going().to_string();
        let gauges = gauges(&db, &HashMap::new(), &HashMap::new()).await;
        let of_run = |name: &str| -> Vec<f64> {
            gauges[name]
                .iter()
                .filter(|(a, _)| a.get("sloppod.autopilot.run.id") == Some(&run))
                .map(|(_, v)| *v)
                .collect()
        };
        assert_eq!(of_run("sloppod.autopilot.rate"), [0.1]);
        assert_eq!(of_run("sloppod.autopilot.others"), [0.03]);
        assert_eq!(of_run("sloppod.autopilot.target"), [3.0]);
        assert_eq!(of_run("sloppod.autopilot.need"), [0.05]);
        assert_eq!(of_run("sloppod.autopilot.fit.per_dollar"), [0.01]);
        assert_eq!(of_run("sloppod.autopilot.fit.baseline"), [0.02]);
    }

    #[test]
    fn sessions_volumes_are_reported_by_phase_and_hold() {
        let rows = [db::SessionStorage {
            phase: "parked".to_owned(),
            hold: "not_final".to_owned(),
            sessions: 3,
            reported: 2,
            disk_size: 30,
            disk_used: 10,
        }];
        let read = Arc::new(Mutex::new(Readings {
            storage: storage(&rows),
            ..Readings::default()
        }));
        let exporter = InMemoryMetricExporter::default();
        let provider = SdkMeterProvider::builder()
            .with_reader(PeriodicReader::builder(exporter.clone()).build())
            .build();
        register(&provider.meter("sloppod"), read, reporting());
        provider.force_flush().unwrap();
        let gauges = exported(&exporter);
        let labels = HashMap::from([
            ("sloppod.session.phase".to_owned(), "parked".to_owned()),
            ("sloppod.session.hold".to_owned(), "not_final".to_owned()),
        ]);
        for (name, value) in [
            ("sloppod.sessions", 3.0),
            ("sloppod.sessions.disk_reported", 2.0),
            ("sloppod.sessions.disk_size", 30.0),
            ("sloppod.sessions.disk_used", 10.0),
        ] {
            assert_eq!(gauges[name], [(labels.clone(), value)], "{name}");
        }
    }

    #[sqlx::test(migrator = "db::MIGRATOR")]
    async fn a_usage_report_sets_the_quota_gauges(db: PgPool) {
        let (credential, resets_at) = reported(&db).await;
        let gauges = gauges(&db, &HashMap::from([(credential, 2)]), &HashMap::new()).await;

        let account = |window: Option<&str>| {
            let mut attributes = HashMap::from([
                ("sloppod.credential.id".to_owned(), credential.to_string()),
                ("sloppod.credential.kind".to_owned(), "claude".to_owned()),
                ("sloppod.credential.owner".to_owned(), "dev".to_owned()),
            ]);
            if let Some(window) = window {
                attributes.insert("sloppod.quota.window".to_owned(), window.to_owned());
            }
            attributes
        };
        let mut utilization = gauges["sloppod.quota.utilization"].clone();
        utilization.sort_by(|a, b| a.1.total_cmp(&b.1));
        assert_eq!(
            utilization,
            [
                (account(Some("five_hour")), 0.4),
                (account(Some("seven_day")), 0.9)
            ]
        );
        assert_eq!(
            gauges["sloppod.quota.resets_at"],
            [(account(Some("five_hour")), resets_at.timestamp() as f64)]
        );
        assert_eq!(
            gauges["sloppod.quota.started_at"],
            [(
                account(Some("five_hour")),
                (resets_at - Duration::hours(5)).timestamp() as f64
            )]
        );
        assert_eq!(gauges["sloppod.quota.limited"], [(account(None), 0.0)]);
        assert_eq!(
            gauges["sloppod.quota.sessions_in_turn"],
            [(account(None), 2.0)]
        );

        // Refused now: the provider says so, and the gauge follows.
        quota::mark_limited(&db, credential, None, Utc::now())
            .await
            .unwrap();
        let quotas = quota::all(&db, Utc::now()).await.unwrap();
        let limited = readings(&quotas, &HashMap::new(), &HashMap::new());
        assert_eq!(limited.limited[0].value, 1.0);
        assert_eq!(limited.in_turn[0].value, 0.0);
        // Slots taken only while a run goes on the account.
        assert!(limited.slots_taken.is_empty());
        let running = readings(&quotas, &HashMap::new(), &HashMap::from([(credential, 3)]));
        assert_eq!(running.slots_taken[0].value, 3.0);
        assert_eq!(
            running.slots_taken[0].attributes,
            running.in_turn[0].attributes
        );
    }
}
