//! The agent's background tasks, as far as its updates tell: what keeps working after its turn ends though none of
//! its commands may be running. A Workflow, or an Agent call with `run_in_background`, runs inside Claude Code's own
//! process, so the supervisor's count of the agent's commands doesn't show it; the turn-end judgement asks here
//! instead, so it doesn't take "I started a workflow" for a promise nothing keeps.
//!
//! A task starts when its tool call completes, and ends when Claude Code takes in the notice of a background task's
//! end: a result whose origin is a `task-notification`, which claude-agent-acp passes on as the `usage_update` it
//! sends for each result. That notice doesn't say which task ended, so a background shell's is taken first (one
//! still running keeps the agent's commands above none anyway), then the oldest. A task whose notice never comes (its
//! pod restarted, say) is forgotten after [`FORGOTTEN_AFTER`], and when the agent's
//! link is replaced.

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use serde_json::Value;

/// How long a task is taken for running without word of its end.
pub const FORGOTTEN_AFTER: Duration = Duration::from_secs(2 * 60 * 60);
/// How many tasks are kept, the oldest dropped first.
const KEPT: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// A shell command in the background, which the supervisor sees as well.
    Shell,
    /// A task inside the agent's own process.
    InProcess,
}

#[derive(Debug, Default)]
pub struct Background {
    /// Tool calls that may start a task, by id: their tool's name once said, and the task once their input says so.
    starting: HashMap<String, (Option<String>, Option<Kind>)>,
    running: VecDeque<(Kind, Instant)>,
}

impl Background {
    /// Notes what an update of the agent's says about its background tasks.
    pub fn note(&mut self, update: &Value, now: Instant) {
        if update["sessionUpdate"] == "usage_update" {
            if ended_a_task(update) {
                self.ended();
            }
            return;
        }
        let Some(call) = update["toolCallId"].as_str() else {
            return;
        };
        let name = update["_meta"]["claudeCode"]["toolName"].as_str();
        if name.is_some_and(|name| may_start(name)) || self.starting.contains_key(call) {
            let (known, kind) = self.starting.entry(call.to_owned()).or_default();
            if let Some(name) = name {
                *known = Some(name.to_owned());
            }
            if let (Some(name), Some(input)) = (known.as_deref(), update.get("rawInput"))
                && input.is_object()
            {
                *kind = starts(name, input);
            }
        }
        match update["status"].as_str() {
            Some("completed") => {
                if let Some((_, Some(kind))) = self.starting.remove(call) {
                    self.running.push_back((kind, now));
                    if self.running.len() > KEPT {
                        self.running.pop_front();
                    }
                }
            }
            Some("failed") => {
                self.starting.remove(call);
            }
            _ => {}
        }
    }

    /// A turn ended: a call that didn't complete in it never will.
    pub fn turn_ended(&mut self) {
        self.starting.clear();
    }

    /// How many tasks in the agent's own process are running, as far as can be told at `now`.
    pub fn in_process(&mut self, now: Instant) -> usize {
        self.running
            .retain(|(_, since)| now.saturating_duration_since(*since) < FORGOTTEN_AFTER);
        self.running
            .iter()
            .filter(|(kind, _)| *kind == Kind::InProcess)
            .count()
    }

    fn ended(&mut self) {
        match self
            .running
            .iter()
            .position(|(kind, _)| *kind == Kind::Shell)
        {
            Some(shell) => {
                self.running.remove(shell);
            }
            None => {
                self.running.pop_front();
            }
        }
    }
}

fn may_start(tool: &str) -> bool {
    matches!(tool, "Workflow" | "Agent" | "Task" | "Bash")
}

/// The task a call of `tool` with `input` starts, if any. A Workflow always runs in the background.
fn starts(tool: &str, input: &Value) -> Option<Kind> {
    let background = input["run_in_background"] == true;
    match tool {
        "Workflow" => Some(Kind::InProcess),
        "Agent" | "Task" if background => Some(Kind::InProcess),
        "Bash" if background => Some(Kind::Shell),
        _ => None,
    }
}

/// Whether a `usage_update` is for a result Claude Code produced on taking in a background task's end. A
/// `task-notification` with a `subkind` delivers a prompt (a scheduled one, another session's message), not an end.
fn ended_a_task(update: &Value) -> bool {
    let origin = &update["_meta"]["_claude/origin"];
    origin["kind"] == "task-notification" && origin.get("subkind").is_none_or(Value::is_null)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn call(id: &str, tool: &str, input: Value) -> Value {
        json!({
            "sessionUpdate": "tool_call", "toolCallId": id, "status": "pending", "rawInput": input,
            "_meta": {"claudeCode": {"toolName": tool}},
        })
    }

    fn done(id: &str, status: &str) -> Value {
        json!({"sessionUpdate": "tool_call_update", "toolCallId": id, "status": status})
    }

    fn notified() -> Value {
        json!({"sessionUpdate": "usage_update", "used": 1, "size": 2, "_meta": {"_claude/origin": {"kind": "task-notification"}}})
    }

    #[test]
    fn a_workflow_runs_until_its_notice() {
        let now = Instant::now();
        let mut background = Background::default();
        background.note(&call("w", "Workflow", json!({"script": "..."})), now);
        assert_eq!(
            background.in_process(now),
            0,
            "not started before it completes"
        );
        background.note(&done("w", "completed"), now);
        assert_eq!(background.in_process(now), 1);
        // A result of the user's turn isn't the notice.
        background.note(&json!({"sessionUpdate": "usage_update", "used": 1}), now);
        let prompt = json!({"sessionUpdate": "usage_update", "_meta": {"_claude/origin": {"kind": "task-notification", "subkind": "scheduled-trigger"}}});
        background.note(&prompt, now);
        assert_eq!(background.in_process(now), 1);
        background.note(&notified(), now);
        assert_eq!(background.in_process(now), 0);
    }

    #[test]
    fn only_background_agents_count() {
        let now = Instant::now();
        let mut background = Background::default();
        background.note(&call("a", "Agent", json!({"prompt": "x"})), now);
        background.note(&done("a", "completed"), now);
        background.note(&call("b", "Read", json!({"run_in_background": true})), now);
        background.note(&done("b", "completed"), now);
        assert_eq!(background.in_process(now), 0);
        // The input can come in a later update than the tool's name.
        background.note(&call("c", "Agent", json!({})), now);
        let input = json!({"sessionUpdate": "tool_call_update", "toolCallId": "c", "rawInput": {"run_in_background": true}});
        background.note(&input, now);
        background.note(&done("c", "completed"), now);
        assert_eq!(background.in_process(now), 1);
        // One that failed to start started nothing.
        background.note(&call("d", "Workflow", json!({})), now);
        background.note(&done("d", "failed"), now);
        assert_eq!(background.in_process(now), 1);
    }

    #[test]
    fn a_notice_ends_a_shell_first() {
        let now = Instant::now();
        let mut background = Background::default();
        background.note(&call("w", "Workflow", json!({})), now);
        background.note(&done("w", "completed"), now);
        background.note(
            &call(
                "s",
                "Bash",
                json!({"command": "cargo test", "run_in_background": true}),
            ),
            now,
        );
        background.note(&done("s", "completed"), now);
        background.note(&notified(), now);
        assert_eq!(background.in_process(now), 1);
        background.note(&notified(), now);
        assert_eq!(background.in_process(now), 0);
        background.note(&notified(), now);
        assert_eq!(background.in_process(now), 0);
    }

    #[test]
    fn tasks_are_forgotten_in_time() {
        let now = Instant::now();
        let mut background = Background::default();
        for i in 0..=KEPT {
            let id = i.to_string();
            background.note(&call(&id, "Workflow", json!({})), now);
            background.note(&done(&id, "completed"), now);
        }
        assert_eq!(background.in_process(now), KEPT);
        assert_eq!(background.in_process(now + FORGOTTEN_AFTER), 0);
    }
}
