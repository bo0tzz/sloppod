# Replies that never reached the user (2026-12-07)

Now and then a session answered, called a tool such as `finish_session` and ended its turn, and the user saw no answer:
only a thought in a fold of tool calls and whatever the agent said after the tool.
Asked about it, the agent insisted it
had replied.
It happened twice in a row on one question (sessions `2d815e55` and `7e9dd420`), and once more in
`7e9dd420` before a plain Bash call.

## What happened

Nothing in sloppod, the supervisor or the adapter dropped anything.
The reply was never a text block:

- The events have, for the message (`msg_011ChnkPD5NxPr5f2UY4wGUx`), only `agent_thought_chunk`s, then the
  `tool_call`.
  No `agent_message_chunk`.
- Claude Code's own transcript has the same: an empty thinking block, a 308-character thinking block with
  `thinkingDisplay: "updates"`, and the tool call.
  833 output tokens, of which 112 thinking: about 580 tokens, the size
  of the reply the agent remembered writing, are in no visible block.
  The second thinking block's signature is about
  2.4k characters longer than a short one's.
- On later turns the API gives the model its hidden content back, so the agent sees a reply it wrote and believes the
  user got it.

Claude Code asks for `thinking.display: "updates"` (beta `thinking-display-updates-2026-08-18`) when it runs in the
SDK's stream-json mode, as it does under the adapter; plain `claude -p` asks for `"omitted"`.
Under "updates" the API
sometimes sends the prose the model writes before a tool call as a short thinking "update" instead of a text block.
What
decides it is on the API's side.
Replies that came through were real `text` blocks.

## How it was checked

- The adapter (claude-agent-acp 0.97.0) replayed in node with SDK-shaped messages: every message with a text block
  produced `agent_message_chunk`s; only [thinking, thinking update, tool_use] produced the pattern in the events.
- Claude Code (SDK 0.3.310) run in stream-json mode against a local server that records requests:

  | | `thinking` sent | updates beta |
  |---|---|---|
  | default | `{"type":"adaptive","display":"updates"}` | yes |
  | `CLAUDE_CODE_THINKING_DISPLAY_UPDATES=0` | `{"type":"adaptive"}` | no |

## What changed

The runtime sets `CLAUDE_CODE_THINKING_DISPLAY_UPDATES=0` for Claude Code (`crates/provisions/src/adapter.rs`).
Thoughts
in the transcript then show what the API gives without a display asked for, rather than the short updates; nothing in
sloppod reads thoughts other than the transcript itself.
The variable isn't documented, so a Claude Code release may
rename it: a session whose requests carry the updates beta again has lost the setting.

Not checked without a real model: what thoughts look like now, and that no reply goes missing again (the failure is
occasional, so only use will tell).

## Correction (2026-12-09)

The fix above made it worse.
A reply went missing again in session `cb11238e`: the request that should have carried the
answer (`req_011Chqxiucd…`) spent 733 output tokens, ended in a tool call and had no text block (Claude Code's telemetry
has no `assistant_response` for it).
This time not even a thought showed: under the default display the API returns
thinking blocks with empty text.

What decides it is documented behaviour of Claude Opus 5.5 (as of Claude Fable 5.1), not chance: prose the model writes
*before a tool call*, longer than a sentence or two, comes back as a progress-update `thinking` block, not a `text`
block.
Under `display: "updates"` that block carries a short summary of the prose; under the default `"omitted"` it is
empty.
Only text after a turn's last tool call comes back as `text`.
So "updates" wasn't hiding replies: it was the only
thing showing any of them.

What changed:
- The runtime no longer sets `CLAUDE_CODE_THINKING_DISPLAY_UPDATES=0`, so Claude Code asks for updates again and prose
  before a tool call shows at least as a summary in a thought.
- The session prompt tells the agent to put what the user must read in its turn's last message, after its last tool call
  (`finish_session` included).
  The eval case `reply/answer-after-closing-tools` (dev/evals) asks the question from
  `cb11238e` of Claude Opus 5.5 through Claude Code, as a session runs it: without the line, 4 runs in 10 lost the answer
  this way ("I've answered your question above"); with it, none in 10.
  Its control, `reply/control-still-finishes`, still
  calls `finish_session` in every run.

The turn-end check (ADR 26) is a backstop: for a turn the user started, it reads their message and every message of the turn they saw, and nudges an agent whose answer is in none of them to write it after its last tool call.
