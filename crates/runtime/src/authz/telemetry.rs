//! What sessions' egress costs in time: the authorizer's own time per check (`sloppod.authz.duration`), and each
//! request's whole time and size as the listeners' access log reports it (`sloppod.egress.request.duration`,
//! `sloppod.egress.request.bytes`). The authorizer stamps its decision on the request as `ext_authz` dynamic
//! metadata, which the access log carries back, so both are labelled alike without a query per entry.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use opentelemetry::KeyValue;
use opentelemetry::metrics::{Histogram, MeterProvider};
use opentelemetry_sdk::metrics::SdkMeterProvider;
use sloppod_observe::traces::{Traces, Written};
use uuid::Uuid;

use super::access_log::{HttpAccessLogEntry, ProtoDuration};
use super::ext_authz::ProtoStruct;

/// The namespace Envoy keeps `ext_authz`'s dynamic metadata in.
pub const EXT_AUTHZ: &str = "envoy.filters.http.ext_authz";

pub const DECISION: &str = "sloppod.egress.decision";
pub const DECIDED_BY: &str = "sloppod.egress.decided_by";
pub const OWNER: &str = "sloppod.session.owner";
pub const SESSION_KIND: &str = "sloppod.session.kind";

/// A check slower than this gets a span even when it's allowed.
pub const SLOW: Duration = Duration::from_millis(100);

/// Seconds, from a millisecond to five minutes.
const SECONDS: [f64; 17] = [
    0.001, 0.0025, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0,
    120.0, 300.0,
];

/// Bytes, from 256 B to 256 MiB.
const BYTES: [f64; 11] = [
    256.0,
    1024.0,
    4096.0,
    16384.0,
    65536.0,
    262144.0,
    1048576.0,
    4194304.0,
    16777216.0,
    67108864.0,
    268435456.0,
];

/// What the authorizer decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Allow,
    Deny,
    /// A refusal that's ours, not the request's: a query or a policy failed.
    Error,
}

impl Verdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Verdict::Allow => "allow",
            Verdict::Deny => "deny",
            Verdict::Error => "error",
        }
    }
}

/// What decided a check, as a kind with few values: a request policy's name (`github`, `model-anthropic`, …), `link`
/// for a link the user sent, `no_grant` and `no_policy` for a host the session reaches by neither, `session` for a
/// session that can't act or wasn't named.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decided {
    pub verdict: Verdict,
    pub by: String,
    /// A refusal the agent is known to meet and get past, or one of a session that can't act any more, whose agent
    /// retries until its turn ends: counted, but not worth a span.
    pub expected: bool,
}

impl Decided {
    pub fn new(verdict: Verdict, by: impl Into<String>) -> Self {
        Self {
            verdict,
            by: by.into(),
            expected: false,
        }
    }

    /// The same, for an expected refusal.
    pub fn expected(mut self) -> Self {
        self.expected = true;
        self
    }
}

/// The few-valued attributes of the session a check is for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Of {
    pub owner: String,
    pub kind: &'static str,
}

/// The labels a check's time and its request's carry.
fn labels(decided: &Decided, of: Option<&Of>) -> Vec<KeyValue> {
    let mut labels = vec![
        KeyValue::new(DECISION, decided.verdict.as_str()),
        KeyValue::new(DECIDED_BY, decided.by.clone()),
    ];
    if let Some(of) = of {
        labels.push(KeyValue::new(OWNER, of.owner.clone()));
        labels.push(KeyValue::new(SESSION_KIND, of.kind));
    }
    labels
}

/// The decision as `ext_authz` dynamic metadata, for the access log to label the request by.
pub fn metadata(decided: &Decided, of: Option<&Of>) -> ProtoStruct {
    let labels = labels(decided, of);
    ProtoStruct::strings(
        labels
            .iter()
            .map(|kv| (kv.key.as_str(), kv.value.to_string())),
    )
}

/// Whether a check gets a span of its own: hundreds of allowed ones a turn would bury the rest, as would the expected
/// refusals, unless they're slow.
pub fn spanned(decided: &Decided, took: Duration) -> bool {
    (decided.verdict != Verdict::Allow && !decided.expected) || took >= SLOW
}

/// The runtime's egress instruments, or none when it exports no metrics.
#[derive(Clone, Default)]
pub struct Telemetry {
    authz: Option<Histogram<f64>>,
    duration: Option<Histogram<f64>>,
    bytes: Option<Histogram<f64>>,
    /// `sloppod.runtime.replica`: each replica exports its own series, which queries sum after `rate` or `increase`.
    replica: Option<KeyValue>,
}

impl Telemetry {
    pub fn new(meters: Option<&SdkMeterProvider>, replica: Uuid) -> Self {
        let Some(meter) = meters.map(|provider| provider.meter("sloppod")) else {
            return Self::default();
        };
        Self {
            replica: Some(KeyValue::new("sloppod.runtime.replica", replica.to_string())),
            authz: Some(
                meter
                    .f64_histogram("sloppod.authz.duration")
                    .with_description("How long the authorizer took to decide a session's request")
                    .with_unit("s")
                    .with_boundaries(SECONDS.to_vec())
                    .build(),
            ),
            duration: Some(
                meter
                    .f64_histogram("sloppod.egress.request.duration")
                    .with_description(
                        "A session's request through its listener, by phase: total, before_upstream (the authorizer, \
                         the upstream connection and Envoy) and upstream (from its first byte sent upstream to the \
                         first byte back)",
                    )
                    .with_unit("s")
                    .with_boundaries(SECONDS.to_vec())
                    .build(),
            ),
            bytes: Some(
                meter
                    .f64_histogram("sloppod.egress.request.bytes")
                    .with_description(
                        "A session's request through its listener, headers and body, by direction",
                    )
                    .with_unit("By")
                    .with_boundaries(BYTES.to_vec())
                    .build(),
            ),
        }
    }

    fn with_replica(&self, mut labels: Vec<KeyValue>) -> Vec<KeyValue> {
        labels.extend(self.replica.clone());
        labels
    }

    /// Records a check that took `took`.
    pub fn checked(&self, decided: &Decided, of: Option<&Of>, took: Duration) {
        if let Some(authz) = &self.authz {
            authz.record(took.as_secs_f64(), &self.with_replica(labels(decided, of)));
        }
    }

    /// Records what an access-log entry says.
    pub fn logged(&self, samples: &[Sample]) {
        for sample in samples {
            let histogram = match sample.name {
                REQUEST_DURATION => &self.duration,
                _ => &self.bytes,
            };
            if let Some(histogram) = histogram {
                histogram.record(sample.value, &self.with_replica(sample.labels.clone()));
            }
        }
    }
}

/// A span for a check worth one ([`spanned`]), under the session's running turn.
pub fn span(
    traces: &Traces,
    session: Uuid,
    decided: &Decided,
    host: &str,
    started: DateTime<Utc>,
    took: Duration,
) {
    let end = started + chrono::Duration::from_std(took).unwrap_or_default();
    traces.finished_in_turn(
        session,
        Written::new("sloppod.authz.check", started, end)
            .attribute(DECISION, decided.verdict.as_str())
            .attribute(DECIDED_BY, decided.by.clone())
            .attribute("server.address", host.to_owned()),
    );
}

pub const REQUEST_DURATION: &str = "sloppod.egress.request.duration";
pub const REQUEST_BYTES: &str = "sloppod.egress.request.bytes";

/// One value an access-log entry gives an instrument.
#[derive(Debug, Clone, PartialEq)]
pub struct Sample {
    pub name: &'static str,
    pub value: f64,
    pub labels: Vec<KeyValue>,
}

/// The upstream connections an access-log stream has seen, by their local and remote addresses: Envoy says nothing of
/// whether a request's connection was new, but each open one has its own pair. A stream is one Envoy worker's, as are
/// its connections, so a pair first seen is a new connection. A pair seen again after [`IDLE`] is taken as new too,
/// Envoy having closed the connection it was by then. What's left ambiguous: a connection closed and a new one opened
/// on the same pair within that time counts as reused, and after the runtime restarts, the first request on each
/// connection still open counts as new.
#[derive(Debug, Default)]
pub struct Connections(HashMap<String, Instant>);

/// More connections than a worker holds at once; past it, those idle for [`IDLE`] are forgotten, then the least recently
/// seen half if that isn't enough.
const REMEMBERED: usize = 8192;

/// Envoy's default idle timeout for an upstream HTTP connection, after which it has closed it.
const IDLE: Duration = Duration::from_secs(3600);

impl Connections {
    /// `new` or `reused`, for a request on the connection between `local` and `remote`, at `now`.
    fn on(&mut self, local: &str, remote: &str, now: Instant) -> &'static str {
        let pair = format!("{local}>{remote}");
        let seen = self.0.insert(pair, now);
        if self.0.len() > REMEMBERED {
            self.0.retain(|_, at| now.duration_since(*at) < IDLE);
            if self.0.len() > REMEMBERED {
                // Still too many: keep the half seen most recently.
                let mut seen: Vec<Instant> = self.0.values().copied().collect();
                seen.sort_unstable();
                let oldest_kept = seen[seen.len() / 2];
                self.0.retain(|_, at| *at >= oldest_kept);
            }
        }
        match seen {
            Some(at) if now.duration_since(at) < IDLE => "reused",
            _ => "new",
        }
    }
}

/// `2xx`, `4xx` and so on, or `none` when no response was sent.
fn status_class(code: Option<u32>) -> String {
    match code {
        Some(code @ 100..=599) => format!("{}xx", code / 100),
        _ => "none".to_owned(),
    }
}

/// `UNAUTHORIZED_EXTERNAL_SERVICE`'s reason: the authorizer refused or failed.
const EXTERNAL_SERVICE: i32 = 1;

/// What an access-log entry gives the egress instruments: the request's times and sizes, labelled by the authorizer's
/// decision as its dynamic metadata says, its status class and whether its upstream connection was new.
pub fn samples(entry: &HttpAccessLogEntry, connections: &mut Connections) -> Vec<Sample> {
    let none = Default::default();
    let common = entry.common_properties.as_ref().unwrap_or(&none);
    let code = entry
        .response
        .as_ref()
        .and_then(|r| r.response_code)
        .map(|c| c.value)
        .filter(|c| *c != 0);
    let stamped = common
        .metadata
        .as_ref()
        .and_then(|m| m.filter_metadata.get(EXT_AUTHZ));
    let read = |key: &str| stamped.and_then(|s| s.string(key)).map(str::to_owned);
    let mut labels = match (read(DECISION), read(DECIDED_BY)) {
        (Some(decision), Some(by)) => vec![
            KeyValue::new(DECISION, decision),
            KeyValue::new(DECIDED_BY, by),
        ],
        // Refused with no decision of the authorizer's on it: it couldn't be reached, or didn't answer in time.
        _ => {
            let refused = common
                .response_flags
                .as_ref()
                .and_then(|f| f.unauthorized_details.as_ref())
                .is_some_and(|u| u.reason == EXTERNAL_SERVICE);
            let decision = match (refused, code) {
                (true, Some(503)) => "error",
                (true, _) => "deny",
                (false, _) => "unknown",
            };
            vec![
                KeyValue::new(DECISION, decision),
                KeyValue::new(DECIDED_BY, "unknown"),
            ]
        }
    };
    for key in [OWNER, SESSION_KIND] {
        if let Some(value) = read(key) {
            labels.push(KeyValue::new(key, value));
        }
    }
    labels.push(KeyValue::new("sloppod.egress.status", status_class(code)));
    let socket = |address: &Option<super::ext_authz::Address>| {
        address
            .as_ref()
            .and_then(|a| a.socket_address.as_ref())
            .filter(|a| !a.address.is_empty())
            .map(|a| format!("{}:{}", a.address, a.port_value))
    };
    let connection = match (
        socket(&common.upstream_local_address),
        socket(&common.upstream_remote_address),
    ) {
        (Some(local), Some(remote)) => connections.on(&local, &remote, Instant::now()),
        _ => "none",
    };
    labels.push(KeyValue::new(
        "sloppod.egress.upstream_connection",
        connection,
    ));

    let seconds = |d: Option<ProtoDuration>| d.map(|d| d.seconds());
    let mut samples = Vec::new();
    let mut duration = |phase: &'static str, value: f64| {
        let mut labels = labels.clone();
        labels.push(KeyValue::new("sloppod.egress.phase", phase));
        samples.push(Sample {
            name: REQUEST_DURATION,
            value: value.max(0.0),
            labels,
        });
    };
    if let Some(total) =
        seconds(common.duration).or(seconds(common.time_to_last_downstream_tx_byte))
    {
        duration("total", total);
    }
    let sent = seconds(common.time_to_first_upstream_tx_byte);
    if let Some(sent) = sent {
        duration("before_upstream", sent);
    }
    if let (Some(sent), Some(answered)) = (sent, seconds(common.time_to_first_upstream_rx_byte)) {
        duration("upstream", answered - sent);
    }
    let request = entry.request.clone().unwrap_or_default();
    let response = entry.response.clone().unwrap_or_default();
    for (direction, bytes) in [
        (
            "sent",
            request.request_headers_bytes + request.request_body_bytes,
        ),
        (
            "received",
            response.response_headers_bytes + response.response_body_bytes,
        ),
    ] {
        let mut labels = labels.clone();
        labels.push(KeyValue::new("sloppod.egress.direction", direction));
        samples.push(Sample {
            name: REQUEST_BYTES,
            value: bytes as f64,
            labels,
        });
    }
    samples
}

/// An entry's labels and total time, as `key=value` pairs, for the runtime's log.
pub fn describe(samples: &[Sample]) -> Option<String> {
    let total = samples.iter().find(|s| {
        s.name == REQUEST_DURATION
            && s.labels
                .iter()
                .any(|kv| kv.key.as_str() == "sloppod.egress.phase" && kv.value.as_str() == "total")
    })?;
    let mut pairs: Vec<String> = total
        .labels
        .iter()
        .filter(|kv| kv.key.as_str() != "sloppod.egress.phase")
        .map(|kv| format!("{}={}", kv.key, kv.value))
        .collect();
    pairs.push(format!("seconds={:.3}", total.value));
    Some(pairs.join(" "))
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::HashMap;

    use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData};
    use opentelemetry_sdk::metrics::{InMemoryMetricExporter, PeriodicReader};
    use prost::Message;

    use super::super::access_log::{
        AccessLogCommon, HttpRequestProperties, HttpResponseProperties, Metadata, ResponseFlags,
        UInt32Value, Unauthorized,
    };
    use super::super::ext_authz::{Address, SocketAddress};
    use super::*;

    fn secs(seconds: f64) -> Option<ProtoDuration> {
        Some(ProtoDuration {
            seconds: seconds.trunc() as i64,
            nanos: (seconds.fract() * 1e9).round() as i32,
        })
    }

    fn of() -> Of {
        Of {
            owner: "dev".into(),
            kind: "work",
        }
    }

    /// An entry for an allowed request on the connection from local port `port`, as Envoy would send it, stamped by
    /// the authorizer.
    fn allowed(port: u32) -> HttpAccessLogEntry {
        let stamped = metadata(&Decided::new(Verdict::Allow, "github"), Some(&of()));
        HttpAccessLogEntry {
            common_properties: Some(AccessLogCommon {
                time_to_first_upstream_tx_byte: secs(0.03),
                time_to_first_upstream_rx_byte: secs(0.23),
                duration: secs(0.5),
                upstream_local_address: Some(Address {
                    socket_address: Some(SocketAddress {
                        address: "10.0.0.7".into(),
                        port_value: port,
                    }),
                }),
                upstream_remote_address: Some(Address {
                    socket_address: Some(SocketAddress {
                        address: "140.82.112.3".into(),
                        port_value: 443,
                    }),
                }),
                metadata: Some(Metadata {
                    filter_metadata: HashMap::from([(EXT_AUTHZ.to_owned(), stamped)]),
                }),
                ..Default::default()
            }),
            request: Some(HttpRequestProperties {
                request_headers_bytes: 300,
                request_body_bytes: 20,
            }),
            response: Some(HttpResponseProperties {
                response_code: Some(UInt32Value { value: 200 }),
                response_headers_bytes: 400,
                response_body_bytes: 5000,
            }),
        }
    }

    fn labels_of(sample: &Sample) -> HashMap<String, String> {
        sample
            .labels
            .iter()
            .map(|kv| (kv.key.to_string(), kv.value.to_string()))
            .collect()
    }

    fn find<'a>(samples: &'a [Sample], name: &str, key: &str, value: &str) -> &'a Sample {
        samples
            .iter()
            .find(|s| s.name == name && labels_of(s).get(key).is_some_and(|v| v == value))
            .unwrap_or_else(|| panic!("no {name} with {key}={value} in {samples:?}"))
    }

    #[test]
    fn an_allowed_request_gives_its_phases_and_sizes_labelled_by_the_decision() {
        let mut connections = Connections::default();
        // Through the wire, as the service reads it.
        let entry = HttpAccessLogEntry::decode(&allowed(40000).encode_to_vec()[..]).unwrap();
        let samples = samples(&entry, &mut connections);
        let total = find(&samples, REQUEST_DURATION, "sloppod.egress.phase", "total");
        assert_eq!(total.value, 0.5);
        assert_eq!(
            labels_of(total),
            HashMap::from([
                (DECISION.to_owned(), "allow".to_owned()),
                (DECIDED_BY.to_owned(), "github".to_owned()),
                (OWNER.to_owned(), "dev".to_owned()),
                (SESSION_KIND.to_owned(), "work".to_owned()),
                ("sloppod.egress.status".to_owned(), "2xx".to_owned()),
                (
                    "sloppod.egress.upstream_connection".to_owned(),
                    "new".to_owned()
                ),
                ("sloppod.egress.phase".to_owned(), "total".to_owned()),
            ])
        );
        let before = find(
            &samples,
            REQUEST_DURATION,
            "sloppod.egress.phase",
            "before_upstream",
        );
        assert!((before.value - 0.03).abs() < 1e-9);
        let upstream = find(
            &samples,
            REQUEST_DURATION,
            "sloppod.egress.phase",
            "upstream",
        );
        assert!((upstream.value - 0.2).abs() < 1e-9);
        assert_eq!(
            find(&samples, REQUEST_BYTES, "sloppod.egress.direction", "sent").value,
            320.0
        );
        assert_eq!(
            find(
                &samples,
                REQUEST_BYTES,
                "sloppod.egress.direction",
                "received"
            )
            .value,
            5400.0
        );
    }

    #[test]
    fn a_connection_seen_before_is_reused() {
        let mut connections = Connections::default();
        let connection = |samples: Vec<Sample>| {
            labels_of(&samples[0])["sloppod.egress.upstream_connection"].clone()
        };
        assert_eq!(
            connection(samples(&allowed(40000), &mut connections)),
            "new"
        );
        assert_eq!(
            connection(samples(&allowed(40000), &mut connections)),
            "reused"
        );
        assert_eq!(
            connection(samples(&allowed(40001), &mut connections)),
            "new"
        );
    }

    #[test]
    fn a_pair_seen_again_after_the_idle_timeout_is_a_new_connection() {
        let mut connections = Connections::default();
        let start = Instant::now();
        assert_eq!(connections.on("a:1", "b:443", start), "new");
        assert_eq!(
            connections.on("a:1", "c:443", start),
            "new",
            "another remote end"
        );
        assert_eq!(connections.on("a:1", "b:443", start + IDLE / 2), "reused");
        assert_eq!(
            connections.on("a:1", "b:443", start + IDLE / 2 + IDLE),
            "new"
        );
    }

    #[test]
    fn a_full_cache_keeps_the_connections_seen_most_recently() {
        let mut connections = Connections::default();
        let start = Instant::now();
        for i in 0..=REMEMBERED {
            let at = start + Duration::from_millis(i as u64);
            connections.on(&format!("a:{i}"), "b:443", at);
        }
        assert!(connections.0.len() <= REMEMBERED);
        let later = start + Duration::from_secs(60);
        assert_eq!(
            connections.on(&format!("a:{REMEMBERED}"), "b:443", later),
            "reused"
        );
        assert_eq!(connections.on("a:0", "b:443", later), "new");
    }

    #[test]
    fn a_denial_has_no_upstream_phases_or_connection() {
        let mut entry = allowed(0);
        let common = entry.common_properties.as_mut().unwrap();
        common.time_to_first_upstream_tx_byte = None;
        common.time_to_first_upstream_rx_byte = None;
        common.upstream_local_address = None;
        common.metadata = Some(Metadata {
            filter_metadata: HashMap::from([(
                EXT_AUTHZ.to_owned(),
                metadata(&Decided::new(Verdict::Deny, "no_grant"), Some(&of())),
            )]),
        });
        entry.response.as_mut().unwrap().response_code = Some(UInt32Value { value: 403 });
        let samples = samples(&entry, &mut Connections::default());
        let phases: Vec<String> = samples
            .iter()
            .filter(|s| s.name == REQUEST_DURATION)
            .map(|s| labels_of(s)["sloppod.egress.phase"].clone())
            .collect();
        assert_eq!(phases, ["total"]);
        let labels = labels_of(&samples[0]);
        assert_eq!(labels[DECISION], "deny");
        assert_eq!(labels[DECIDED_BY], "no_grant");
        assert_eq!(labels["sloppod.egress.status"], "4xx");
        assert_eq!(labels["sloppod.egress.upstream_connection"], "none");
        let described = describe(&samples).unwrap();
        assert!(
            described.contains("sloppod.egress.decided_by=no_grant")
                && described.contains("sloppod.egress.status=4xx")
                && described.ends_with("seconds=0.500"),
            "{described}"
        );
    }

    #[test]
    fn a_request_the_authorizer_never_answered_is_an_error_of_unknown_kind() {
        let mut entry = allowed(0);
        let common = entry.common_properties.as_mut().unwrap();
        common.metadata = None;
        common.upstream_local_address = None;
        common.response_flags = Some(ResponseFlags {
            unauthorized_details: Some(Unauthorized {
                reason: EXTERNAL_SERVICE,
            }),
        });
        entry.response.as_mut().unwrap().response_code = Some(UInt32Value { value: 503 });
        let labels = labels_of(&samples(&entry, &mut Connections::default())[0]);
        assert_eq!(labels[DECISION], "error");
        assert_eq!(labels[DECIDED_BY], "unknown");
        assert!(!labels.contains_key(OWNER));
        assert_eq!(labels["sloppod.egress.status"], "5xx");
    }

    #[test]
    fn only_refusals_and_slow_checks_get_spans() {
        let allowed = Decided::new(Verdict::Allow, "github");
        assert!(!spanned(&allowed, Duration::from_millis(5)));
        assert!(spanned(&allowed, SLOW));
        assert!(spanned(
            &Decided::new(Verdict::Deny, "no_policy"),
            Duration::from_millis(1)
        ));
        assert!(spanned(
            &Decided::new(Verdict::Error, "github"),
            Duration::from_millis(1)
        ));
        let expected = Decided::new(Verdict::Deny, "model-anthropic").expected();
        assert!(!spanned(&expected, Duration::from_millis(1)));
        assert!(spanned(&expected, SLOW), "slow, it's worth one still");
    }

    /// Every histogram point exported, as (instrument, attributes, count, sum).
    fn exported(
        exporter: &InMemoryMetricExporter,
    ) -> Vec<(String, HashMap<String, String>, u64, f64)> {
        let mut points = Vec::new();
        for resource in exporter.get_finished_metrics().unwrap() {
            for scope in resource.scope_metrics() {
                for metric in scope.metrics() {
                    let AggregatedMetrics::F64(MetricData::Histogram(histogram)) = metric.data()
                    else {
                        panic!("{} isn't a histogram", metric.name());
                    };
                    for point in histogram.data_points() {
                        let attributes = point
                            .attributes()
                            .map(|kv| (kv.key.to_string(), kv.value.to_string()))
                            .collect();
                        points.push((
                            metric.name().to_owned(),
                            attributes,
                            point.count(),
                            point.sum(),
                        ));
                    }
                }
            }
        }
        points
    }

    /// The egress metrics, each with the attribute keys it has, for the chart's dashboards to be checked against.
    pub(crate) fn emitted() -> Vec<(String, Vec<String>)> {
        let exporter = InMemoryMetricExporter::default();
        let provider = SdkMeterProvider::builder()
            .with_reader(PeriodicReader::builder(exporter.clone()).build())
            .build();
        let telemetry = Telemetry::new(Some(&provider), Uuid::nil());
        telemetry.checked(
            &Decided::new(Verdict::Allow, "github"),
            Some(&of()),
            Duration::from_millis(20),
        );
        telemetry.logged(&samples(&allowed(40000), &mut Connections::default()));
        provider.force_flush().unwrap();
        exported(&exporter)
            .into_iter()
            .map(|(name, attributes, ..)| (name, attributes.into_keys().collect()))
            .collect()
    }

    #[test]
    fn each_replica_exports_its_own_series() {
        let exporter = InMemoryMetricExporter::default();
        let provider = SdkMeterProvider::builder()
            .with_reader(PeriodicReader::builder(exporter.clone()).build())
            .build();
        let (a, b) = (Uuid::now_v7(), Uuid::now_v7());
        for replica in [a, b] {
            let telemetry = Telemetry::new(Some(&provider), replica);
            telemetry.checked(
                &Decided::new(Verdict::Allow, "github"),
                Some(&of()),
                Duration::from_millis(20),
            );
            telemetry.logged(&samples(&allowed(40000), &mut Connections::default()));
        }
        provider.force_flush().unwrap();
        let points = exported(&exporter);
        for name in ["sloppod.authz.duration", REQUEST_DURATION, REQUEST_BYTES] {
            let mut replicas: Vec<String> = points
                .iter()
                .filter(|(n, ..)| n == name)
                .map(|(_, attributes, ..)| attributes["sloppod.runtime.replica"].clone())
                .collect();
            replicas.sort();
            replicas.dedup();
            assert_eq!(replicas.len(), 2, "{name}");
        }
    }

    #[test]
    fn a_check_is_timed_by_decision_kind_and_session() {
        let exporter = InMemoryMetricExporter::default();
        let provider = SdkMeterProvider::builder()
            .with_reader(PeriodicReader::builder(exporter.clone()).build())
            .build();
        let telemetry = Telemetry::new(Some(&provider), Uuid::nil());
        telemetry.checked(
            &Decided::new(Verdict::Allow, "github"),
            Some(&of()),
            Duration::from_millis(20),
        );
        telemetry.checked(
            &Decided::new(Verdict::Deny, "session"),
            None,
            Duration::from_millis(2),
        );
        telemetry.logged(&samples(&allowed(40000), &mut Connections::default()));
        provider.force_flush().unwrap();
        let points = exported(&exporter);
        let authz: Vec<_> = points
            .iter()
            .filter(|(name, ..)| name == "sloppod.authz.duration")
            .collect();
        assert_eq!(authz.len(), 2);
        let github = authz
            .iter()
            .find(|(_, attributes, ..)| attributes[DECIDED_BY] == "github")
            .unwrap();
        assert_eq!(github.1[DECISION], "allow");
        assert_eq!(github.1[OWNER], "dev");
        assert_eq!(github.1[SESSION_KIND], "work");
        assert_eq!(github.2, 1);
        assert!((github.3 - 0.02).abs() < 1e-9);
        let session = authz
            .iter()
            .find(|(_, attributes, ..)| attributes[DECIDED_BY] == "session")
            .unwrap();
        assert_eq!(session.1[DECISION], "deny");
        assert!(!session.1.contains_key(OWNER));
        assert!(
            points.iter().any(|(name, ..)| name == REQUEST_DURATION),
            "the access log's entry is recorded too"
        );
        assert!(points.iter().any(|(name, ..)| name == REQUEST_BYTES));
    }
}
