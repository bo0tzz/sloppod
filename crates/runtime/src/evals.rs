//! The texts the evals run on (#447, `dev/evals`), rendered from the live code: a fully granted work session's prompt
//! and sloppod tools, the turn-end judge's prompt for each of the judge cases, and the reviewer's instructions and
//! round prompt for each of the review cases.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use sloppod_contracts::AgentContext;
use sloppod_protocol::api::SessionKind;

use crate::inference::InFlight;

fn evals_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../dev/evals")
}

/// The cases, from each file in `dev/evals/cases`.
fn cases() -> Vec<Value> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(evals_dir().join("cases"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|e| e == "json"))
        .collect();
    files.sort();
    files
        .iter()
        .flat_map(|path| {
            let text = std::fs::read_to_string(path).unwrap();
            let cases: Vec<Value> =
                serde_json::from_str(&text).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
            cases
        })
        .collect()
}

/// A work session's prompt as Claude Code gets it: the first sample session (every grant, about its repository),
/// with subagents and memory, not on autopilot and linked to no item.
/// With `repository` false, as a session started without one (`"repository": false` in a case) is told it.
fn session_prompt(repository: bool) -> String {
    let (_, mut session) = crate::texts::sample_sessions().swap_remove(0);
    if !repository {
        session
            .grants
            .retain(|g| g.capability != sloppod_contracts::capability::REPO);
    }
    let work = crate::work::agent::prompt_for(&session, Vec::new(), false);
    let context = AgentContext {
        session,
        workdir: "/workspace".into(),
        repo: repository.then(|| crate::texts::SAMPLE_REPO.to_owned()),
        repo_dir: if repository {
            "/workspace/repo"
        } else {
            "/workspace/work"
        }
        .into(),
        repos_dir: "/workspace/repos".into(),
        tools_url: String::new(),
        endpoints: String::new(),
        instructions: None,
        model: None,
        inference: None,
        memory: None,
        work,
        telemetry: None,
        request_memory: true,
    };
    crate::adapter::session_prompt(&context, true, true)
}

/// That session's sloppod tools, with the proposal kinds the runtime registers, the secret tools and `request_memory`.
async fn tools() -> Vec<Value> {
    let proposals = crate::texts::builtin_proposals().await;
    let (_, session) = crate::texts::sample_sessions().swap_remove(0);
    let mut tools = crate::mcp::listed(&proposals, SessionKind::Work, &session, false, &[], true);
    tools.extend(crate::secrets::tools(&crate::secrets::Sealers::builtin()));
    // Where pods are resized, as the session prompt above says (ADR 39).
    tools.push(crate::moves::tool());
    tools
}

/// The judge's prompt for a judge case, from its message, its task (a sub-session's) or what the user `asked` with the
/// agent's `earlier` messages and `highlights` since, and what's in flight.
fn judge_prompt(case: &Value) -> String {
    let id = &case["id"];
    let in_flight = &case["in_flight"];
    let strings = |v: &Value| -> Vec<String> {
        v.as_array()
            .into_iter()
            .flatten()
            .map(|s| s.as_str().unwrap().to_owned())
            .collect()
    };
    let in_flight = InFlight {
        // A sub-session at work, or a proposal in review, skips the check: the cases name only those that don't.
        children: in_flight["children"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|child| {
                let [title, doing] = &strings(child)[..] else {
                    panic!("case {id}: a child is [title, doing]");
                };
                (title.clone(), false, doing.clone())
            })
            .collect(),
        proposals: strings(&in_flight["proposals"])
            .into_iter()
            .map(|about| (about, false))
            .collect(),
        questions: in_flight["questions"].as_u64().unwrap_or(0) as usize,
        waits: in_flight["waits"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|wait| match &wait.as_array().map(Vec::as_slice) {
                Some([reason, Value::Number(minutes)]) => (
                    reason.as_str().unwrap().to_owned(),
                    chrono::TimeDelta::minutes(minutes.as_i64().unwrap()),
                ),
                _ => panic!("case {id}: a wait is [reason, minutes left]"),
            })
            .collect(),
        background: 0,
    };
    let message = case["message"]
        .as_str()
        .unwrap_or_else(|| panic!("case {id} has no message"));
    match (case["task"].as_str(), case["asked"].as_str()) {
        (Some(task), _) => crate::inference::sub_session_turn_end_prompt(task, message, &in_flight),
        (None, Some(asked)) => {
            let mut shown = strings(&case["earlier"]);
            shown.push(message.to_owned());
            crate::inference::asked_turn_end_prompt(
                asked,
                &shown,
                &strings(&case["highlights"]),
                &in_flight,
            )
        }
        (None, None) => crate::inference::turn_end_prompt(message, &in_flight),
    }
}

/// The notice a review that asks for changes sends its author, for an agent case whose last message is that notice:
/// its `changes_requested` gives the proposal's summary, the round, the reviewer's summary and its findings.
fn changes_requested_notice(case: &Value) -> Option<String> {
    let review = case.get("changes_requested")?;
    let id = &case["id"];
    let text = |key: &str| {
        review[key]
            .as_str()
            .unwrap_or_else(|| panic!("case {id}: changes_requested has no {key}"))
    };
    let findings = review["findings"]
        .as_array()
        .unwrap_or_else(|| panic!("case {id}: changes_requested has no findings"));
    let proposal = text("proposal")
        .parse()
        .unwrap_or_else(|e| panic!("case {id}: changes_requested.proposal: {e}"));
    Some(crate::reviews::changes_requested_notice(
        text("about"),
        review["round"].as_i64().unwrap_or(1) as i32,
        text("summary"),
        findings,
        proposal,
    ))
}

/// The notice an agent case ends with, rendered from the live code: a review's request for changes
/// (`changes_requested`), autopilot's wrap-up (`wrap_up`: the minutes left and the linked items as `[id, title]`), or
/// the nudge to push work only in the workspace (`unpushed`: the checkouts as the supervisor reports them).
fn notice(case: &Value) -> Option<String> {
    let id = &case["id"];
    if let Some(wrap_up) = case.get("wrap_up") {
        let minutes = wrap_up["minutes"]
            .as_i64()
            .unwrap_or_else(|| panic!("case {id}: wrap_up has no minutes"));
        let items: Vec<(uuid::Uuid, String)> = wrap_up["items"]
            .as_array()
            .unwrap_or_else(|| panic!("case {id}: wrap_up has no items"))
            .iter()
            .map(|item| {
                let id = item[0].as_str().and_then(|i| i.parse().ok());
                let title = item[1].as_str().map(str::to_owned);
                id.zip(title)
                    .unwrap_or_else(|| panic!("case {id:?}: an item is [id, title]"))
            })
            .collect();
        // At a fixed time, so the notice reads the same on every run and the case's input hash holds (dev/evals).
        let now = chrono::DateTime::UNIX_EPOCH + chrono::TimeDelta::hours(18);
        let ends_at = now + chrono::TimeDelta::minutes(minutes);
        return Some(crate::autopilot::wrap_up_notice_at(now, ends_at, &items));
    }
    if let Some(unpushed) = case.get("unpushed") {
        let checkouts: Vec<sloppod_protocol::link::Checkout> =
            serde_json::from_value(unpushed.clone())
                .unwrap_or_else(|e| panic!("case {id}: unpushed: {e}"));
        return Some(sloppod_provisions::checkouts::nudge_text(&checkouts));
    }
    changes_requested_notice(case)
}

/// The round's prompt for a review case (ADR 24): the first round's, or, given `previous` (the last round's head and
/// findings) and the author's `replies`, the next one's. A later round's case gives the rounds before the last as
/// `earlier`, oldest first, each with its `findings` and `resolved`.
fn review_prompt(case: &Value) -> String {
    let id = &case["id"];
    let review = &case["review"];
    let text = |v: &Value, key: &str| {
        v[key]
            .as_str()
            .unwrap_or_else(|| panic!("review case {id} has no {key}"))
            .to_owned()
    };
    let subject = sloppod_contracts::ReviewSubject {
        repo: crate::texts::SAMPLE_REPO.to_owned(),
        base: "main".into(),
        head: "sloppod/0a1b2c3d".into(),
        head_sha: text(review, "head_sha"),
        title: text(review, "title"),
        body: text(review, "body"),
        describes_change: true,
        whole: false,
    };
    let previous = &review["previous"];
    if previous.is_null() {
        return crate::reviews::first_round_prompt(&subject);
    }
    assert!(
        previous["findings"]
            .as_array()
            .is_some_and(|f| !f.is_empty()),
        "review case {id}: the previous round has findings"
    );
    // The rounds before the last, for a later round's case, then the last, numbered from 1.
    let rounds: Vec<_> = review["earlier"]
        .as_array()
        .into_iter()
        .flatten()
        .chain([previous])
        .zip(1..)
        .map(|(round, number)| crate::db::ReviewRow {
            round: number,
            head_sha: text(round, "head_sha"),
            replies: None,
            verdict: Some("changes".into()),
            summary: Some(String::new()),
            findings: round["findings"].clone(),
            resolved: round.get("resolved").cloned().unwrap_or(json!([])),
            created_at: chrono::DateTime::UNIX_EPOCH,
            finished_at: None,
            paused_seconds: 0,
            paused_since: None,
            edited: false,
        })
        .collect();
    crate::reviews::next_round_prompt(
        &subject,
        rounds.len() as i32 + 1,
        &rounds,
        review["replies"].as_str(),
        None,
    )
}

/// Writes the texts to `$SLOPPOD_EVAL_TEXTS` for `dev/evals/run.mjs`; `mise run evals` runs it.
#[tokio::test]
#[ignore = "run by `mise run evals`"]
async fn writes_the_texts_for_the_evals() {
    let out = std::env::var("SLOPPOD_EVAL_TEXTS").expect("SLOPPOD_EVAL_TEXTS names the file");
    let mut judge = serde_json::Map::new();
    for case in cases().iter().filter(|c| c["message"].is_string()) {
        judge.insert(
            case["id"].as_str().unwrap().to_owned(),
            judge_prompt(case).into(),
        );
    }
    let notices: serde_json::Map<String, Value> = cases()
        .iter()
        .filter_map(|case| {
            let notice = notice(case)?;
            Some((case["id"].as_str().unwrap().to_owned(), notice.into()))
        })
        .collect();
    let mut review = serde_json::Map::new();
    for case in cases().iter().filter(|c| c["review"].is_object()) {
        review.insert(
            case["id"].as_str().unwrap().to_owned(),
            review_prompt(case).into(),
        );
    }
    let texts = json!({
        "session": session_prompt(true),
        "session_without_repository": session_prompt(false),
        "notices": notices,
        "tools": tools().await,
        "judge_model": crate::inference::MODEL,
        "judge": judge,
        "review_instructions": crate::reviews::INSTRUCTIONS,
        "review": review,
    });
    std::fs::write(&out, serde_json::to_string_pretty(&texts).unwrap()).unwrap();
}

#[test]
fn each_case_is_well_formed() {
    let cases = cases();
    assert!(!cases.is_empty());
    let mut ids = std::collections::HashSet::new();
    for case in &cases {
        let id = case["id"].as_str().expect("each case has an id");
        assert!(ids.insert(id), "two cases are {id}");
        assert!(case["about"].is_string(), "case {id} says what it's about");
        let expect = &case["expect"];
        if case["message"].is_string() {
            assert!(expect["ok"].is_boolean(), "judge case {id} expects ok");
            judge_prompt(case);
        } else if case["review"].is_object() {
            assert!(
                case["review"]["code"].is_string(),
                "review case {id} has the code its reviewer reads"
            );
            let wants = |key: &str| {
                let want = &expect[key];
                want["matching"].is_string() && want["at"].as_array().is_some_and(|a| !a.is_empty())
            };
            assert!(
                wants("raises") || wants("not_raises"),
                "review case {id} expects raises or not_raises, each {{matching, at}}"
            );
            assert!(
                expect["verdict"].is_null()
                    || matches!(expect["verdict"].as_str(), Some("pass" | "changes")),
                "review case {id} expects the verdict pass or changes"
            );
            review_prompt(case);
        } else {
            notice(case);
            let messages = case["messages"].as_array();
            assert!(
                messages.is_some_and(|m| !m.is_empty()),
                "case {id} has messages or a message"
            );
            // Claude Code resumes a session only at a turn's start, so the case ends with the user's message.
            let last = messages.unwrap().last().unwrap();
            let text = |b: &Value| b["type"] == "text";
            assert!(
                last["role"] == "user"
                    && (last["content"].is_string()
                        || last["content"]
                            .as_array()
                            .is_some_and(|c| c.iter().all(text))),
                "agent case {id} ends with the user's message"
            );
            assert!(
                expect["calls"].is_array()
                    || expect["not_calls"].is_array()
                    || expect["says"].is_string(),
                "agent case {id} expects calls, not_calls or says"
            );
        }
    }
}
