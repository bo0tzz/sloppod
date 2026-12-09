//! The texts the evals run on (#447, `dev/evals`), rendered from the live code: a fully granted work session's prompt
//! and sloppod tools, and the turn-end judge's prompt for each of the judge cases.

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
fn session_prompt() -> String {
    let (_, session) = crate::texts::sample_sessions().swap_remove(0);
    let work = crate::work::agent::prompt_for(&session, Vec::new(), false);
    let context = AgentContext {
        session,
        workdir: "/workspace".into(),
        repo: Some(crate::texts::SAMPLE_REPO.to_owned()),
        repo_dir: "/workspace/repo".into(),
        repos_dir: "/workspace/repos".into(),
        tools_url: String::new(),
        endpoints: String::new(),
        instructions: None,
        model: None,
        inference: None,
        memory: None,
        work,
        telemetry: None,
    };
    crate::adapter::session_prompt(&context, true, true)
}

/// That session's sloppod tools, with the proposal kinds the runtime registers and the secret tools.
async fn tools() -> Vec<Value> {
    let proposals = crate::texts::builtin_proposals().await;
    let (_, session) = crate::texts::sample_sessions().swap_remove(0);
    let mut tools = crate::mcp::listed(&proposals, SessionKind::Work, &session, false, &[], true);
    tools.extend(crate::secrets::tools(&crate::secrets::Sealers::builtin()));
    tools
}

/// The judge's prompt for a judge case, from its message, its task (a sub-session's) and what's in flight.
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
        background: 0,
    };
    let message = case["message"]
        .as_str()
        .unwrap_or_else(|| panic!("case {id} has no message"));
    match case["task"].as_str() {
        Some(task) => crate::inference::sub_session_turn_end_prompt(task, message, &in_flight),
        None => crate::inference::turn_end_prompt(message, &in_flight),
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
            let notice = changes_requested_notice(case)?;
            Some((case["id"].as_str().unwrap().to_owned(), notice.into()))
        })
        .collect();
    let texts = json!({
        "session": session_prompt(),
        "notices": notices,
        "tools": tools().await,
        "judge_model": crate::inference::MODEL,
        "judge": judge,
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
        } else {
            changes_requested_notice(case);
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
