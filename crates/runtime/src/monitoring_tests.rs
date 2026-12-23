//! The chart's Grafana dashboards and alert rules (#563) query only what the runtime and sessions' agents emit, so
//! renaming a metric, an event or an attribute without them fails here rather than leaving a panel empty.

use std::collections::HashSet;
use std::path::Path;

use sqlx::PgPool;

use crate::db;

/// Claude Code's metrics (its monitoring docs), which the dashboards query by name.
const CLAUDE_CODE: [&str; 8] = [
    "claude_code.session.count",
    "claude_code.lines_of_code.count",
    "claude_code.pull_request.count",
    "claude_code.commit.count",
    "claude_code.cost.usage",
    "claude_code.token.usage",
    "claude_code.code_edit_tool.decision",
    "claude_code.active_time.total",
];

/// The `sloppod.` and `claude_code.` names in `text`: metrics, events and attributes alike.
fn names(text: &str) -> Vec<&str> {
    let mut found = Vec::new();
    for prefix in ["sloppod.", "claude_code."] {
        for (at, _) in text.match_indices(prefix) {
            let before = text[..at].chars().next_back();
            if before.is_some_and(|c| c.is_ascii_alphanumeric() || "_.-".contains(c)) {
                continue;
            }
            let len = text[at..]
                .find(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit() || "_.".contains(c)))
                .unwrap_or(text.len() - at);
            found.push(text[at..at + len].trim_end_matches('.'));
        }
    }
    found
}

/// The template without its `{{ … }}` actions, which name the chart's helpers (`sloppod.fullname`), not telemetry.
fn without_actions(template: &str) -> String {
    let mut text = String::new();
    let mut rest = template;
    while let Some(start) = rest.find("{{") {
        text.push_str(&rest[..start]);
        rest = &rest[start..];
        // A raw string passes Prometheus' own `{{ … }}` through.
        let end = if rest.starts_with("{{`") { "`}}" } else { "}}" };
        rest = rest.find(end).map_or("", |at| &rest[at + end.len()..]);
    }
    text.push_str(rest);
    text
}

#[sqlx::test(migrator = "db::MIGRATOR")]
async fn the_charts_dashboards_and_alerts_query_what_is_emitted(db: PgPool) {
    let mut known: HashSet<String> = CLAUDE_CODE.iter().map(|&n| n.to_owned()).collect();
    // Stamped on sessions' counters as they're forwarded.
    known.insert(crate::telemetry::TEMPORALITY.to_owned());
    let mut metrics = crate::metrics::tests::emitted(&db).await;
    let emitted = crate::events::test_util::emitted(
        db.clone(),
        [crate::autopilot::pace::test_util::a_pass_event()],
    )
    .await;
    metrics.extend(emitted.metrics);
    metrics.extend(crate::authz::telemetry::tests::emitted());
    for (name, keys) in metrics {
        // A histogram is queried by its series: VictoriaMetrics keeps OTLP's names, adding these.
        for suffix in ["_bucket", "_sum", "_count"] {
            known.insert(format!("{name}{suffix}"));
        }
        known.insert(name);
        known.extend(keys);
    }
    for (name, keys) in emitted.events {
        known.insert(name);
        known.extend(keys);
    }
    // A turn's trace, which the traces panel searches for.
    let (traces, exporter) = crate::traces::Traces::in_memory();
    let mut turn = traces.turn(uuid::Uuid::now_v7());
    turn.send();
    turn.end("ended", None);
    drop(turn);
    // An autopilot run's span and a question's, which the work dashboard searches for.
    let now = chrono::Utc::now();
    let run = crate::autopilot::Run {
        id: uuid::Uuid::now_v7(),
        graph_id: uuid::Uuid::now_v7(),
        owner: "dev".into(),
        account: uuid::Uuid::now_v7(),
        started_at: now,
        ends_at: now,
        stopped_at: Some(now),
        stop_reason: Some("ended".into()),
        released: false,
        stop_requested_at: None,
        target: None,
        groomer: None,
        waiting_on: None,
        stuck_since: None,
        quota_at_start: None,
        quota_at_stop: None,
        digest_session: None,
        digest: None,
        digest_at: None,
        digest_error: None,
        auto_approve: true,
    };
    traces.write(crate::autopilot::run_span(&run, &[]));
    traces.write(crate::session::question_span(now, now, "accept"));
    // A refused egress check's span.
    crate::authz::telemetry::span(
        &traces,
        uuid::Uuid::now_v7(),
        &crate::authz::telemetry::Decided::new(crate::authz::telemetry::Verdict::Deny, "no_policy"),
        "example.com",
        now,
        std::time::Duration::from_millis(3),
    );
    for span in exporter.get_finished_spans().unwrap() {
        known.insert(span.name.to_string());
        known.extend(span.attributes.iter().map(|kv| kv.key.to_string()));
    }

    let chart = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../charts/sloppod");
    let mut files = Vec::new();
    for entry in std::fs::read_dir(chart.join("dashboards")).unwrap() {
        let path = entry.unwrap().path();
        let text = std::fs::read_to_string(&path).unwrap();
        let dashboard: serde_json::Value = serde_json::from_str(&text)
            .unwrap_or_else(|e| panic!("{} isn't JSON: {e}", path.display()));
        assert!(
            dashboard["panels"]
                .as_array()
                .is_some_and(|p| !p.is_empty()),
            "{} has no panels",
            path.display()
        );
        files.push((path, text));
    }
    assert!(files.len() >= 3, "the dashboards are missing");
    let rules = chart.join("templates/monitoring.yaml");
    let template = std::fs::read_to_string(&rules).unwrap();
    files.push((rules, without_actions(&template)));

    let mut used = HashSet::new();
    for (path, text) in &files {
        for name in names(text) {
            assert!(
                known.contains(name),
                "{} queries {name}, which nothing emits",
                path.display()
            );
            used.insert(name.to_owned());
        }
    }
    for name in [
        "claude_code.cost.usage",
        "sloppod.events",
        "sloppod.quota.utilization",
    ] {
        assert!(used.contains(name), "nothing queries {name}");
    }
}

#[test]
fn names_are_found_whole_and_only_where_they_start() {
    assert_eq!(
        names(
            r#"sum(sloppod.events{event.name="sloppod.session.parked"}) {{sloppod.model}}. x.sloppod.y"#
        ),
        ["sloppod.events", "sloppod.session.parked", "sloppod.model"]
    );
    assert_eq!(
        without_actions(r#"a {{ include "sloppod.fullname" $ }} b {{`{{ $value }}`}} c"#),
        "a  b  c"
    );
}
