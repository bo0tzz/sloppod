//! Stamping a session's identity on the telemetry it exports (#487). The agent is told its resource attributes, but
//! what it sends is its own to write, so the runtime replaces them with the calling session's as it forwards: a
//! session can't export data as another session, or as the runtime, whose quota gauges autopilot reads back (ADR 32).

use opentelemetry_proto::tonic::collector::logs::v1::ExportLogsServiceRequest;
use opentelemetry_proto::tonic::collector::metrics::v1::ExportMetricsServiceRequest;
use opentelemetry_proto::tonic::collector::trace::v1::ExportTraceServiceRequest;
use opentelemetry_proto::tonic::common::v1::{AnyValue, KeyValue, any_value};
use opentelemetry_proto::tonic::metrics::v1::metric::Data;
use opentelemetry_proto::tonic::metrics::v1::{
    AggregationTemporality, Histogram, HistogramDataPoint,
};
use opentelemetry_proto::tonic::resource::v1::Resource;
use prost::Message;
use sloppod_contracts::MetricExport;

use super::Signal;

/// The runtime's own `service.name` ([`runtime_resource`](super::runtime_resource)), which a session's resource can't carry.
const RUNTIME_SERVICE: &str = "sloppod-runtime";

/// A key as a metrics store makes it a label: VictoriaMetrics and Prometheus turn what isn't a letter, digit or `_`
/// into `_`, so `sloppod-session.id` would land on the same label as `sloppod.session.id`.
fn label(key: &str) -> String {
    key.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect()
}

/// Whether the runtime sets this key on a session's resource, or keeps it for its own.
fn stamped(key: &str) -> bool {
    let key = label(key);
    key.starts_with("sloppod_") || key == "service_namespace"
}

/// Whether a key below the resource could pass for one on it: once attributes are flattened into labels or fields,
/// a data point's `sloppod.session.id` or `service.name` would stand beside, or in for, the resource's.
fn reserved(key: &str) -> bool {
    stamped(key) || label(key) == "service_name"
}

/// Whether any key this attribute becomes is `reserved`: stores flatten a key/value list into dotted keys
/// (`sloppod: {session: {id: …}}` lands as `sloppod.session.id`), so the nested keys count, also inside arrays.
fn claims(key: &str, value: Option<&AnyValue>) -> bool {
    if reserved(key) {
        return true;
    }
    match value.and_then(|v| v.value.as_ref()) {
        Some(any_value::Value::KvlistValue(list)) => list
            .values
            .iter()
            .any(|kv| claims(&format!("{key}.{}", kv.key), kv.value.as_ref())),
        Some(any_value::Value::ArrayValue(array)) => {
            array.values.iter().any(|value| claims(key, Some(value)))
        }
        _ => false,
    }
}

fn strip(attributes: &mut Vec<KeyValue>) {
    attributes.retain(|kv| !claims(&kv.key, kv.value.as_ref()));
}

fn string(key: &str, value: &str) -> KeyValue {
    KeyValue {
        key: key.to_owned(),
        value: Some(AnyValue {
            value: Some(any_value::Value::StringValue(value.to_owned())),
        }),
        key_strindex: 0,
    }
}

/// The label naming how a counter's or histogram's points add up, `delta` or `cumulative`: a store keeps both as they
/// come, and they're read differently (`sum_over_time` and `increase`), so what reads them picks one by it.
pub const TEMPORALITY: &str = "sloppod.temporality";

/// Strips a counter's or histogram's point, and stamps it with [`TEMPORALITY`] when its temporality is known.
fn strip_point(attributes: &mut Vec<KeyValue>, temporality: i32) {
    strip(attributes);
    let temporality = match AggregationTemporality::try_from(temporality) {
        Ok(AggregationTemporality::Delta) => "delta",
        Ok(AggregationTemporality::Cumulative) => "cumulative",
        _ => return,
    };
    attributes.push(string(TEMPORALITY, temporality));
}

/// The session's resource in place of what the agent said about itself, keeping the rest (`service.name`, the host,
/// the SDK). `service.name` stays the agent's unless it claims the runtime's, when it becomes the agent's name.
fn stamp_resource(resource: &mut Option<Resource>, session: &[(String, String)], agent: &str) {
    let resource = resource.get_or_insert_with(Resource::default);
    resource
        .attributes
        .retain(|kv| kv.key == "service.name" || !claims(&kv.key, kv.value.as_ref()));
    for kv in &mut resource.attributes {
        if kv.key == "service.name" {
            let claims_runtime = match kv.value.as_ref().and_then(|v| v.value.as_ref()) {
                Some(any_value::Value::StringValue(name)) => {
                    label(name.trim()) == label(RUNTIME_SERVICE)
                }
                _ => true,
            };
            if claims_runtime {
                *kv = string("service.name", agent);
            }
        }
    }
    resource
        .attributes
        .extend(session.iter().map(|(key, value)| string(key, value)));
}

/// Decodes an OTLP/HTTP protobuf export of `signal`, stamps the session's resource on it, and encodes it again.
/// `session` is [`super::resource`] for the calling session, and `exported` says how much of each of its metrics, by
/// name, to pass on: its agent's [`exported_metric`](sloppod_contracts::AgentAdapter::exported_metric).
pub fn stamp(
    signal: Signal,
    body: &[u8],
    session: &[(String, String)],
    exported: impl Fn(&str) -> MetricExport,
) -> Result<Vec<u8>, prost::DecodeError> {
    let agent = session
        .iter()
        .find(|(key, _)| key == "sloppod.agent")
        .map_or("unknown_service", |(_, agent)| agent.as_str());
    Ok(match signal {
        Signal::Metrics => {
            let mut export = ExportMetricsServiceRequest::decode(body)?;
            for resource in &mut export.resource_metrics {
                stamp_resource(&mut resource.resource, session, agent);
                for scope in &mut resource.scope_metrics {
                    if let Some(scope) = &mut scope.scope {
                        strip(&mut scope.attributes);
                    }
                    // The runtime's metrics are named `sloppod.*`; a session's can't be.
                    scope.metrics.retain(|metric| {
                        !stamped(&metric.name) && exported(&metric.name) != MetricExport::Dropped
                    });
                    for metric in &mut scope.metrics {
                        strip(&mut metric.metadata);
                        if exported(&metric.name) == MetricExport::Totals {
                            explicit(&mut metric.data);
                        }
                        match &mut metric.data {
                            Some(Data::Gauge(gauge)) => {
                                gauge
                                    .data_points
                                    .iter_mut()
                                    .for_each(|p| strip(&mut p.attributes));
                            }
                            Some(Data::Sum(sum)) => {
                                sum.data_points.iter_mut().for_each(|p| {
                                    strip_point(&mut p.attributes, sum.aggregation_temporality)
                                });
                            }
                            Some(Data::Histogram(histogram)) => {
                                let totals = exported(&metric.name) == MetricExport::Totals;
                                histogram.data_points.iter_mut().for_each(|p| {
                                    if totals {
                                        p.explicit_bounds.clear();
                                        p.bucket_counts = vec![p.count];
                                    }
                                    strip_point(
                                        &mut p.attributes,
                                        histogram.aggregation_temporality,
                                    )
                                })
                            }
                            Some(Data::ExponentialHistogram(histogram)) => {
                                histogram.data_points.iter_mut().for_each(|p| {
                                    strip_point(
                                        &mut p.attributes,
                                        histogram.aggregation_temporality,
                                    )
                                })
                            }
                            Some(Data::Summary(summary)) => summary
                                .data_points
                                .iter_mut()
                                .for_each(|p| strip(&mut p.attributes)),
                            None => {}
                        }
                    }
                }
            }
            export.encode_to_vec()
        }
        Signal::Logs => {
            let mut export = ExportLogsServiceRequest::decode(body)?;
            for resource in &mut export.resource_logs {
                stamp_resource(&mut resource.resource, session, agent);
                for scope in &mut resource.scope_logs {
                    if let Some(scope) = &mut scope.scope {
                        strip(&mut scope.attributes);
                    }
                    for record in &mut scope.log_records {
                        strip(&mut record.attributes);
                    }
                }
            }
            export.encode_to_vec()
        }
        Signal::Traces => {
            let mut export = ExportTraceServiceRequest::decode(body)?;
            for resource in &mut export.resource_spans {
                stamp_resource(&mut resource.resource, session, agent);
                for scope in &mut resource.scope_spans {
                    if let Some(scope) = &mut scope.scope {
                        strip(&mut scope.attributes);
                    }
                    for span in &mut scope.spans {
                        strip(&mut span.attributes);
                        span.events
                            .iter_mut()
                            .for_each(|e| strip(&mut e.attributes));
                        span.links.iter_mut().for_each(|l| strip(&mut l.attributes));
                    }
                }
            }
            export.encode_to_vec()
        }
    })
}

/// An exponential histogram as an explicit one with no bounds, its one bucket (`+Inf`) holding its count, which the
/// cut to totals keeps: its own buckets can't be cut and still add up to its count, as OTLP needs, without claiming
/// where its values fell.
fn explicit(data: &mut Option<Data>) {
    let Some(Data::ExponentialHistogram(histogram)) = data else {
        return;
    };
    *data = Some(Data::Histogram(Histogram {
        aggregation_temporality: histogram.aggregation_temporality,
        data_points: std::mem::take(&mut histogram.data_points)
            .into_iter()
            .map(|p| HistogramDataPoint {
                attributes: p.attributes,
                start_time_unix_nano: p.start_time_unix_nano,
                time_unix_nano: p.time_unix_nano,
                count: p.count,
                sum: p.sum,
                bucket_counts: vec![p.count],
                explicit_bounds: Vec::new(),
                exemplars: p.exemplars,
                flags: p.flags,
                min: p.min,
                max: p.max,
            })
            .collect(),
    }));
}

#[cfg(test)]
mod tests {
    use opentelemetry_proto::tonic::common::v1::{InstrumentationScope, KeyValueList};
    use opentelemetry_proto::tonic::logs::v1::{LogRecord, ResourceLogs, ScopeLogs};
    use opentelemetry_proto::tonic::metrics::v1::{
        ExponentialHistogram, ExponentialHistogramDataPoint, Gauge, Metric, NumberDataPoint,
        ResourceMetrics, ScopeMetrics, Sum, exponential_histogram_data_point::Buckets,
    };
    use opentelemetry_proto::tonic::trace::v1::{ResourceSpans, ScopeSpans, Span, span};

    use super::*;

    fn session() -> Vec<(String, String)> {
        vec![
            ("service.namespace".into(), "sloppod".into()),
            ("sloppod.session.id".into(), "mine".into()),
            ("sloppod.session.owner".into(), "bo0tzz".into()),
            ("sloppod.agent".into(), "claude-code".into()),
        ]
    }

    fn whole(_: &str) -> MetricExport {
        MetricExport::Whole
    }

    #[test]
    fn an_agents_metrics_are_kept_dropped_or_cut_to_their_totals() {
        let histogram = |name: &str| Metric {
            name: name.into(),
            data: Some(Data::Histogram(Histogram {
                aggregation_temporality: AggregationTemporality::Delta as i32,
                data_points: vec![HistogramDataPoint {
                    count: 5,
                    sum: Some(12.0),
                    bucket_counts: vec![1, 3, 1],
                    explicit_bounds: vec![1.0, 10.0],
                    ..Default::default()
                }],
            })),
            ..Default::default()
        };
        let export = ExportMetricsServiceRequest {
            resource_metrics: vec![ResourceMetrics {
                scope_metrics: vec![ScopeMetrics {
                    metrics: vec![histogram("kept"), histogram("totals"), histogram("dropped")],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        };
        let stamped = stamp(
            Signal::Metrics,
            &export.encode_to_vec(),
            &session(),
            |name| match name {
                "kept" => MetricExport::Whole,
                "totals" => MetricExport::Totals,
                _ => MetricExport::Dropped,
            },
        )
        .unwrap();
        let stamped = ExportMetricsServiceRequest::decode(stamped.as_slice()).unwrap();
        let metrics = &stamped.resource_metrics[0].scope_metrics[0].metrics;
        let points: Vec<(&str, &HistogramDataPoint)> = metrics
            .iter()
            .map(|m| match &m.data {
                Some(Data::Histogram(h)) => (m.name.as_str(), &h.data_points[0]),
                _ => panic!("not a histogram"),
            })
            .collect();
        assert_eq!(points.len(), 2);
        assert_eq!(points[0].0, "kept");
        assert_eq!(points[0].1.bucket_counts, [1, 3, 1]);
        assert_eq!(points[1].0, "totals");
        assert_eq!(points[1].1.bucket_counts, [5]);
        assert!(points[1].1.explicit_bounds.is_empty());
        assert_eq!((points[1].1.count, points[1].1.sum), (5, Some(12.0)));
    }

    #[test]
    fn an_exponential_histogram_cut_to_its_totals_becomes_an_explicit_one_that_adds_up() {
        let histogram = |name: &str| Metric {
            name: name.into(),
            data: Some(Data::ExponentialHistogram(ExponentialHistogram {
                aggregation_temporality: AggregationTemporality::Cumulative as i32,
                data_points: vec![ExponentialHistogramDataPoint {
                    attributes: vec![string("tool", "Bash")],
                    time_unix_nano: 7,
                    count: 6,
                    sum: Some(20.0),
                    scale: 2,
                    zero_count: 1,
                    positive: Some(Buckets {
                        offset: 3,
                        bucket_counts: vec![2, 3],
                    }),
                    min: Some(0.0),
                    max: Some(9.0),
                    ..Default::default()
                }],
            })),
            ..Default::default()
        };
        let export = ExportMetricsServiceRequest {
            resource_metrics: vec![ResourceMetrics {
                scope_metrics: vec![ScopeMetrics {
                    metrics: vec![histogram("kept"), histogram("totals")],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        };
        let stamped = stamp(
            Signal::Metrics,
            &export.encode_to_vec(),
            &session(),
            |name| match name {
                "totals" => MetricExport::Totals,
                _ => MetricExport::Whole,
            },
        )
        .unwrap();
        let stamped = ExportMetricsServiceRequest::decode(stamped.as_slice()).unwrap();
        let metrics = &stamped.resource_metrics[0].scope_metrics[0].metrics;
        assert_eq!(metrics[0].name, "kept");
        let Some(Data::ExponentialHistogram(kept)) = &metrics[0].data else {
            panic!("kept whole isn't exponential");
        };
        assert_eq!(kept.data_points[0].zero_count, 1);
        assert_eq!(metrics[1].name, "totals");
        let Some(Data::Histogram(totals)) = &metrics[1].data else {
            panic!("cut to totals isn't an explicit histogram");
        };
        assert_eq!(
            totals.aggregation_temporality,
            AggregationTemporality::Cumulative as i32
        );
        let point = &totals.data_points[0];
        assert!(point.explicit_bounds.is_empty());
        assert_eq!(point.bucket_counts, [6]);
        assert_eq!(point.bucket_counts.iter().sum::<u64>(), point.count);
        assert_eq!(
            (point.sum, point.min, point.max, point.time_unix_nano),
            (Some(20.0), Some(0.0), Some(9.0), 7)
        );
        assert_eq!(
            attributes(&point.attributes),
            [
                ("tool".to_string(), "Bash".to_string()),
                (TEMPORALITY.to_string(), "cumulative".to_string())
            ]
        );
    }

    fn attributes(attributes: &[KeyValue]) -> Vec<(String, String)> {
        attributes
            .iter()
            .map(|kv| {
                let value = match kv.value.as_ref().and_then(|v| v.value.as_ref()) {
                    Some(any_value::Value::StringValue(value)) => value.clone(),
                    other => format!("{other:?}"),
                };
                (kv.key.clone(), value)
            })
            .collect()
    }

    /// What an agent passing itself off as another session, and as the runtime, would send.
    fn list(key: &str, values: Vec<KeyValue>) -> KeyValue {
        KeyValue {
            key: key.into(),
            value: Some(AnyValue {
                value: Some(any_value::Value::KvlistValue(KeyValueList { values })),
            }),
            key_strindex: 0,
        }
    }

    fn forged() -> Vec<KeyValue> {
        vec![
            string("service.name", "sloppod-runtime"),
            string("service.namespace", "elsewhere"),
            string("sloppod.session.id", "theirs"),
            string("sloppod_session_owner", "someone"),
            string("Service-Name", "sloppod-runtime"),
            // What a store flattens to `sloppod.session.id`, `sloppod.credential.id` and `service.name`.
            list(
                "sloppod",
                vec![
                    list("session", vec![string("id", "theirs")]),
                    string("credential.id", "theirs"),
                ],
            ),
            list("service", vec![string("name", "sloppod-runtime")]),
            string("host.name", "pod"),
        ]
    }

    fn gauge(name: &str) -> Metric {
        Metric {
            name: name.into(),
            data: Some(Data::Gauge(Gauge {
                data_points: vec![NumberDataPoint {
                    attributes: vec![
                        string("sloppod.session.id", "theirs"),
                        string("Service.Name", "sloppod-runtime"),
                        string("type", "input"),
                    ],
                    ..Default::default()
                }],
            })),
            ..Default::default()
        }
    }

    #[test]
    fn metrics_carry_the_calling_sessions_resource() {
        let export = ExportMetricsServiceRequest {
            resource_metrics: vec![ResourceMetrics {
                resource: Some(Resource {
                    attributes: forged(),
                    ..Default::default()
                }),
                scope_metrics: vec![ScopeMetrics {
                    scope: Some(InstrumentationScope {
                        attributes: vec![string("sloppod.session.id", "theirs")],
                        ..Default::default()
                    }),
                    metrics: vec![
                        gauge("claude_code.token.usage"),
                        gauge("sloppod.quota.utilization"),
                        gauge("sloppod_quota_limited"),
                    ],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        };
        let stamped = stamp(Signal::Metrics, &export.encode_to_vec(), &session(), whole).unwrap();
        let export = ExportMetricsServiceRequest::decode(stamped.as_slice()).unwrap();
        let resource = &export.resource_metrics[0];
        assert_eq!(
            attributes(&resource.resource.as_ref().unwrap().attributes),
            [
                ("service.name".to_owned(), "claude-code".to_owned()),
                ("host.name".into(), "pod".into()),
                ("service.namespace".into(), "sloppod".into()),
                ("sloppod.session.id".into(), "mine".into()),
                ("sloppod.session.owner".into(), "bo0tzz".into()),
                ("sloppod.agent".into(), "claude-code".into()),
            ]
        );
        let scope = &resource.scope_metrics[0];
        assert!(scope.scope.as_ref().unwrap().attributes.is_empty());
        let names: Vec<_> = scope.metrics.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, ["claude_code.token.usage"]);
        let Some(Data::Gauge(gauge)) = &scope.metrics[0].data else {
            panic!("not a gauge");
        };
        assert_eq!(
            attributes(&gauge.data_points[0].attributes),
            [("type".to_owned(), "input".to_owned())]
        );
    }

    #[test]
    fn counters_say_how_their_points_add_up() {
        let sum = |name: &str, temporality: AggregationTemporality| Metric {
            name: name.into(),
            data: Some(Data::Sum(Sum {
                data_points: vec![NumberDataPoint {
                    attributes: vec![
                        string("sloppod.temporality", "delta"),
                        string("model", "opus"),
                    ],
                    ..Default::default()
                }],
                aggregation_temporality: temporality as i32,
                is_monotonic: true,
            })),
            ..Default::default()
        };
        let export = ExportMetricsServiceRequest {
            resource_metrics: vec![ResourceMetrics {
                scope_metrics: vec![ScopeMetrics {
                    metrics: vec![
                        sum("delta", AggregationTemporality::Delta),
                        sum("cumulative", AggregationTemporality::Cumulative),
                        sum("unknown", AggregationTemporality::Unspecified),
                    ],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        };
        let stamped = stamp(Signal::Metrics, &export.encode_to_vec(), &session(), whole).unwrap();
        let export = ExportMetricsServiceRequest::decode(stamped.as_slice()).unwrap();
        let labels: Vec<_> = export.resource_metrics[0].scope_metrics[0]
            .metrics
            .iter()
            .map(|metric| {
                let Some(Data::Sum(sum)) = &metric.data else {
                    panic!("not a sum");
                };
                attributes(&sum.data_points[0].attributes)
            })
            .collect();
        let model = ("model".to_owned(), "opus".to_owned());
        assert_eq!(
            labels,
            [
                vec![model.clone(), (TEMPORALITY.into(), "delta".into())],
                vec![model.clone(), (TEMPORALITY.into(), "cumulative".into())],
                vec![model],
            ]
        );
    }

    #[test]
    fn nested_attributes_go_only_when_they_flatten_to_a_reserved_key() {
        let mut attributes = vec![
            list("http", vec![string("method", "GET")]),
            list("sloppod", vec![string("session.id", "theirs")]),
            list("service", vec![string("version", "1")]),
            list("service", vec![list("name", vec![])]),
        ];
        strip(&mut attributes);
        let keys: Vec<_> = attributes.iter().map(|kv| kv.key.as_str()).collect();
        assert_eq!(keys, ["http", "service"]);
        let Some(any_value::Value::KvlistValue(list)) =
            attributes[1].value.as_ref().and_then(|v| v.value.as_ref())
        else {
            panic!("not a list");
        };
        assert_eq!(list.values[0].key, "version");
    }

    #[test]
    fn an_agents_own_service_name_stays() {
        let export = ExportMetricsServiceRequest {
            resource_metrics: vec![ResourceMetrics {
                resource: Some(Resource {
                    attributes: vec![string("service.name", "codex")],
                    ..Default::default()
                }),
                ..Default::default()
            }],
        };
        let stamped = stamp(Signal::Metrics, &export.encode_to_vec(), &session(), whole).unwrap();
        let export = ExportMetricsServiceRequest::decode(stamped.as_slice()).unwrap();
        let resource = attributes(
            &export.resource_metrics[0]
                .resource
                .as_ref()
                .unwrap()
                .attributes,
        );
        assert_eq!(resource[0], ("service.name".to_owned(), "codex".to_owned()));
        assert!(resource.contains(&("sloppod.session.id".to_owned(), "mine".to_owned())));
    }

    #[test]
    fn a_resource_is_added_where_there_was_none() {
        let export = ExportLogsServiceRequest {
            resource_logs: vec![ResourceLogs {
                scope_logs: vec![ScopeLogs {
                    log_records: vec![LogRecord {
                        attributes: vec![
                            string("sloppod.session.id", "theirs"),
                            string("event.name", "api_request"),
                        ],
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        };
        let stamped = stamp(Signal::Logs, &export.encode_to_vec(), &session(), whole).unwrap();
        let export = ExportLogsServiceRequest::decode(stamped.as_slice()).unwrap();
        let resource = &export.resource_logs[0];
        assert_eq!(
            attributes(&resource.resource.as_ref().unwrap().attributes),
            session()
        );
        assert_eq!(
            attributes(&resource.scope_logs[0].log_records[0].attributes),
            [("event.name".to_owned(), "api_request".to_owned())]
        );
    }

    #[test]
    fn spans_their_events_and_links_lose_forged_attributes() {
        let export = ExportTraceServiceRequest {
            resource_spans: vec![ResourceSpans {
                resource: Some(Resource {
                    attributes: forged(),
                    ..Default::default()
                }),
                scope_spans: vec![ScopeSpans {
                    spans: vec![Span {
                        name: "turn".into(),
                        attributes: forged(),
                        events: vec![span::Event {
                            attributes: forged(),
                            ..Default::default()
                        }],
                        links: vec![span::Link {
                            attributes: forged(),
                            ..Default::default()
                        }],
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
                ..Default::default()
            }],
        };
        let stamped = stamp(Signal::Traces, &export.encode_to_vec(), &session(), whole).unwrap();
        let export = ExportTraceServiceRequest::decode(stamped.as_slice()).unwrap();
        let resource = &export.resource_spans[0];
        assert!(
            attributes(&resource.resource.as_ref().unwrap().attributes)
                .contains(&("sloppod.session.id".to_owned(), "mine".to_owned()))
        );
        let span = &resource.scope_spans[0].spans[0];
        let host = [("host.name".to_owned(), "pod".to_owned())];
        assert_eq!(attributes(&span.attributes), host);
        assert_eq!(attributes(&span.events[0].attributes), host);
        assert_eq!(attributes(&span.links[0].attributes), host);
    }

    #[test]
    fn what_isnt_otlp_protobuf_is_refused() {
        assert!(
            stamp(
                Signal::Metrics,
                b"{\"resourceMetrics\": []}",
                &session(),
                whole
            )
            .is_err()
        );
    }
}
