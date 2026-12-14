//! The agent's background tasks, as far as its updates tell: what keeps working after its turn ends though none of
//! its commands may be running. A Workflow, or an Agent call with `run_in_background`, runs inside Claude Code's own
//! process, so the supervisor's count of the agent's commands doesn't show it; the turn-end judgement asks here
//! instead, so it doesn't take "I started a workflow" for a promise nothing keeps.
//!
//! A task starts when its tool call completes. It ends when Claude Code takes in the notice of a background task's
//! end: a result whose origin is a `task-notification`, which claude-agent-acp passes on as the `usage_update` it
//! sends for each result. That notice doesn't say which task ended, so a background shell's is taken first (one
//! still running keeps the agent's commands above none anyway), then the oldest. A task stopped with `TaskStop` gets
//! no notice: it ends when that call completes, found by the id its launch's result gave it. A task whose end is
//! never heard of (its pod restarted, say) is forgotten after [`FORGOTTEN_AFTER`], and when the agent's link is
//! replaced.

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use serde_json::Value;

/// How long a task is taken for running without word of its end.
pub const FORGOTTEN_AFTER: Duration = Duration::from_secs(2 * 60 * 60);
/// How long a task holds off parking the session, or replacing its pod, without word of its end: shorter than
/// [`FORGOTTEN_AFTER`], so a task whose end went unheard keeps the pod up for less long, while one started in the
/// last turn still holds off the parks that come after minutes of quiet.
pub const HOLDS_PARK_FOR: Duration = Duration::from_secs(60 * 60);
/// How many tasks are kept, the oldest dropped first.
const KEPT: usize = 16;
const TASK_STOP: &str = "TaskStop";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// A shell command in the background, which the supervisor sees as well.
    Shell,
    /// A task inside the agent's own process.
    InProcess,
}

/// A tool call that may start or stop a task, until it completes.
#[derive(Debug, Default)]
struct Call {
    tool: Option<String>,
    /// The task it starts, once its input says so.
    starts: Option<Kind>,
    /// The id of the task it started, from its result.
    task: Option<String>,
    /// The id of the task a `TaskStop` call stops, from its input.
    stops: Option<String>,
}

#[derive(Debug)]
struct Task {
    kind: Kind,
    /// The tool call that started it, which its id may come with after it completed.
    call: String,
    id: Option<String>,
    since: Instant,
}

#[derive(Debug, Default)]
pub struct Background {
    calls: HashMap<String, Call>,
    running: VecDeque<Task>,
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
        let response = &update["_meta"]["claudeCode"]["toolResponse"];
        let failed = update["status"] == "failed";
        if name == Some(TASK_STOP)
            && !failed
            && let Some(stopped) = response["task_id"].as_str()
        {
            self.stopped(stopped);
        }
        let started = started_id(response);
        if let Some(id) = started
            && let Some(task) = self.running.iter_mut().find(|task| task.call == call)
        {
            task.id = Some(id.to_owned());
        }
        if name.is_some_and(followed) || self.calls.contains_key(call) {
            let known = self.calls.entry(call.to_owned()).or_default();
            if let Some(name) = name {
                known.tool = Some(name.to_owned());
            }
            if let (Some(tool), Some(input)) = (known.tool.as_deref(), update.get("rawInput"))
                && input.is_object()
            {
                known.starts = starts(tool, input);
                if tool == TASK_STOP {
                    known.stops = input["task_id"]
                        .as_str()
                        .or(input["shell_id"].as_str())
                        .map(str::to_owned);
                }
            }
            if let Some(id) = started {
                known.task = Some(id.to_owned());
            }
        }
        match update["status"].as_str() {
            Some("completed") => {
                let Some(known) = self.calls.remove(call) else {
                    return;
                };
                if let Some(kind) = known.starts {
                    self.running.push_back(Task {
                        kind,
                        call: call.to_owned(),
                        id: known.task,
                        since: now,
                    });
                    if self.running.len() > KEPT {
                        self.running.pop_front();
                    }
                }
                if let Some(stopped) = known.stops {
                    self.stopped(&stopped);
                }
            }
            Some("failed") => {
                self.calls.remove(call);
            }
            _ => {}
        }
    }

    /// A turn ended: a call that didn't complete in it never will.
    pub fn turn_ended(&mut self) {
        self.calls.clear();
    }

    /// How many tasks in the agent's own process are running, as far as can be told at `now`.
    pub fn in_process(&mut self, now: Instant) -> usize {
        self.running
            .retain(|task| now.saturating_duration_since(task.since) < FORGOTTEN_AFTER);
        self.running
            .iter()
            .filter(|task| task.kind == Kind::InProcess)
            .count()
    }

    /// Whether a task in the agent's own process started within [`HOLDS_PARK_FOR`] of `now` is running, as far as
    /// can be told.
    pub fn holds_park(&self, now: Instant) -> bool {
        self.running.iter().any(|task| {
            task.kind == Kind::InProcess
                && now.saturating_duration_since(task.since) < HOLDS_PARK_FOR
        })
    }

    fn ended(&mut self) {
        match self
            .running
            .iter()
            .position(|task| task.kind == Kind::Shell)
        {
            Some(shell) => {
                self.running.remove(shell);
            }
            None => {
                self.running.pop_front();
            }
        }
    }

    fn stopped(&mut self, id: &str) {
        self.running.retain(|task| task.id.as_deref() != Some(id));
    }
}

fn followed(tool: &str) -> bool {
    matches!(tool, "Workflow" | "Agent" | "Task" | "Bash" | TASK_STOP)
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

/// The id of the task a launch's result names: a Workflow's `taskId`, a background Agent's `agentId` (its task's
/// id), a background shell's `backgroundTaskId`. `TaskStop` takes these.
fn started_id(response: &Value) -> Option<&str> {
    ["taskId", "agentId", "backgroundTaskId"]
        .into_iter()
        .find_map(|key| response[key].as_str())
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
    fn a_task_holds_off_parking_for_less_than_it_is_kept() {
        let now = Instant::now();
        let mut background = Background::default();
        assert!(!background.holds_park(now));
        background.note(&call("s", "Bash", json!({"run_in_background": true})), now);
        background.note(&done("s", "completed"), now);
        assert!(!background.holds_park(now), "the supervisor counts a shell");
        background.note(&call("w", "Workflow", json!({})), now);
        background.note(&done("w", "completed"), now);
        assert!(background.holds_park(now));
        let later = now + HOLDS_PARK_FOR;
        assert!(
            !background.holds_park(later),
            "its end may have gone unheard"
        );
        assert_eq!(background.in_process(later), 1, "still taken for running");
        background.note(&notified(), now);
        background.note(&notified(), now);
        assert!(!background.holds_park(now));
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

    fn result(id: &str, tool: &str, response: Value) -> Value {
        json!({
            "sessionUpdate": "tool_call_update", "toolCallId": id,
            "_meta": {"claudeCode": {"toolName": tool, "toolResponse": response}},
        })
    }

    #[test]
    fn a_stopped_task_ends_without_a_notice() {
        let now = Instant::now();
        let mut background = Background::default();
        background.note(
            &call(
                "a",
                "Agent",
                json!({"prompt": "x", "run_in_background": true}),
            ),
            now,
        );
        background.note(
            &result(
                "a",
                "Agent",
                json!({"status": "async_launched", "agentId": "agent-1"}),
            ),
            now,
        );
        background.note(&done("a", "completed"), now);
        // A Workflow's result can come after its call completed.
        background.note(&call("w", "Workflow", json!({})), now);
        background.note(&done("w", "completed"), now);
        background.note(
            &result(
                "w",
                "Workflow",
                json!({"status": "async_launched", "taskId": "w-1"}),
            ),
            now,
        );
        assert_eq!(background.in_process(now), 2);

        // A stop that failed stops nothing.
        background.note(&call("s1", "TaskStop", json!({"task_id": "agent-1"})), now);
        background.note(&done("s1", "failed"), now);
        assert_eq!(background.in_process(now), 2);

        background.note(&call("s2", "TaskStop", json!({"task_id": "agent-1"})), now);
        background.note(&done("s2", "completed"), now);
        assert_eq!(background.in_process(now), 1);
        // Its result says which task it stopped, whatever its input said.
        background.note(
            &call("s3", "TaskStop", json!({"task_id": "my-workflow"})),
            now,
        );
        background.note(
            &result(
                "s3",
                "TaskStop",
                json!({"task_id": "w-1", "task_type": "local_workflow"}),
            ),
            now,
        );
        background.note(&done("s3", "completed"), now);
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
