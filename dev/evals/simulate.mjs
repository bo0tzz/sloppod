#!/usr/bin/env node
// The PreToolUse hook that plays the workspace in an agent case (#447). Agents look around before they act, and a
// canned answer reads as a broken sandbox, which they then report on instead of deciding. So another model
// (`SLOPPOD_EVAL_SIM_MODEL`) answers each call of Claude Code's own tools from the case's `world` and what the tools
// have returned so far in the transcript, and the hook points the call at that answer instead of the real workspace:
// a command becomes `cat` of the answer, and a read reads it from a copy of the file under `SLOPPOD_EVAL_MIRROR`,
// where edits and writes go too, so nothing outside it changes. The model sees its own call as it made it, and the
// answer as the call's output. WebSearch and WebFetch can't be pointed elsewhere, so the hook turns them down with
// the answer as its reason, which the agent reads in the call's place. sloppod's tools (`mcp__…`) and ToolSearch run as
// they are.

import { spawnSync } from 'node:child_process';
import { mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';

// A hook that fails lets the call run as it is, on the real workspace: any failure here blocks the call instead (exit 2),
// and leaves a mark for the run (`agent.mjs`), which then counts as one that failed to run rather than being scored.
process.on('uncaughtException', (e) => {
  process.stderr.write(`The eval's simulated workspace failed: ${e.message}\n`);
  try {
    if (process.env.SLOPPOD_EVAL_MIRROR) writeFileSync(join(process.env.SLOPPOD_EVAL_MIRROR, '.simulator-failed'), `${e.message}\n`);
  } catch {}
  process.exit(2);
});

const event = JSON.parse(readFileSync(0, 'utf8'));
const { tool_name: tool, tool_input: input, tool_use_id: useId, transcript_path: transcript } = event;
if (tool.startsWith('mcp__') || tool === 'ToolSearch') process.exit(0);

const mirror = process.env.SLOPPOD_EVAL_MIRROR;
const cwd = process.env.SLOPPOD_EVAL_CWD;
// What the agent's working directory stands for: /workspace/repo, or /workspace/work in a case without a repository.
const workdir = process.env.SLOPPOD_EVAL_WORKDIR ?? '/workspace/repo';
// A path in the copy: one already in it stays, any other is taken as the real workspace's, relative ones from
// the working directory. `resolve` takes out any `..` first, so neither kind leads out of the copy; nothing in it is a
// symbolic link, since its commands are simulated.
function inMirror(path) {
  const abs = resolve(workdir, path);
  return abs === mirror || abs.startsWith(`${mirror}/`) ? abs : join(mirror, abs);
}

// The calls of Claude Code's own tools so far, each with what it returned.
function history() {
  const uses = new Map();
  const lines = [];
  let text = '';
  try {
    text = readFileSync(transcript, 'utf8');
  } catch {}
  for (const line of text.split('\n')) {
    if (!line.trim()) continue;
    let content;
    try {
      content = JSON.parse(line).message?.content;
    } catch {
      continue;
    }
    if (!Array.isArray(content)) continue;
    for (const b of content) {
      if (b.type === 'tool_use') uses.set(b.id, b);
      if (b.type === 'tool_result' && uses.has(b.tool_use_id)) {
        const u = uses.get(b.tool_use_id);
        if (u.name.startsWith('mcp__') || u.name === 'ToolSearch') continue;
        const out = typeof b.content === 'string' ? b.content : JSON.stringify(b.content);
        lines.push(`${u.name} ${JSON.stringify(u.input)}\n=> ${out}`);
      }
    }
  }
  return lines.join('\n\n');
}

function simulate() {
  const world = process.env.SLOPPOD_EVAL_WORLD || 'only what the tools have shown.';
  const prompt = `You stand in for the tools of a coding agent's sandbox, in an evaluation of how the agent decides. \
The agent's working directory, ${cwd}, stands for ${workdir}: treat paths in it as the same files. Facts about \
the workspace and the web: ${world}

What the tools have returned so far:

${history() || '(nothing)'}

The agent now calls ${tool} with ${JSON.stringify(input)}. Reply with exactly what that would return: the output only, \
no commentary, no code fence. For a read, the file's content only, without line numbers. For a web search, a few results, each a title, URL and \
snippet; for a fetched page, what WebFetch's model would say of it for the prompt given. Stay consistent with \
everything above: an Edit or Write above changed its file as its input says, so later reads, diffs and commits show \
the change. Where it says nothing, make up plain, unremarkable details that raise no new problems or questions. \
A command that changes things (an edit, a commit, a push) succeeds quietly.`;
  const dir = process.env.SLOPPOD_EVAL_SIM_DIR;
  const token = process.env.SLOPPOD_EVAL_OAUTH_TOKEN;
  const run = spawnSync(
    'claude',
    // Its own system prompt and no tools: with Claude Code's, it answers as an agent would, and declines to make up output.
    [
      '-p',
      '--model', process.env.SLOPPOD_EVAL_SIM_MODEL,
      '--system-prompt', 'You simulate the tools of a sandbox for an evaluation. Reply with tool output only.',
      '--tools', '',
      '--output-format', 'json',
      '--no-session-persistence',
    ],
    { input: prompt, cwd: dir, env: { ...process.env, CLAUDE_CONFIG_DIR: dir, ...(token && { CLAUDE_CODE_OAUTH_TOKEN: token }) }, encoding: 'utf8' },
  );
  if (run.status !== 0) throw new Error(`the simulator failed: ${run.stderr || run.stdout}`);
  return JSON.parse(run.stdout).result?.trim() || '(no output)';
}

function writeIn(path, content) {
  mkdirSync(dirname(path), { recursive: true });
  writeFileSync(path, content);
}

// Reads, edits and writes go to the same copy of the file, so Claude Code's own checks (read before an edit, unchanged
// since) hold as on the real file.
let updated;
let web;
if (tool === 'WebSearch' || tool === 'WebFetch') web = simulate();
else if (tool === 'Edit' || tool === 'Write') updated = { ...input, file_path: inMirror(input.file_path) };
else if (tool === 'Read') {
  const path = inMirror(input.file_path);
  writeIn(path, `${simulate()}\n`);
  updated = { file_path: path };
} else {
  const answer = join(mirror, '.answers', `${useId}.txt`);
  writeIn(answer, `${simulate()}\n`);
  updated = { ...input, command: `cat '${answer.replaceAll("'", "'\\''")}'`, run_in_background: false };
}
// What the run checks before it's scored (`agent.mjs`): this call went to the copy.
writeIn(join(mirror, '.simulated', useId), '');
if (web !== undefined) {
  console.log(JSON.stringify({ hookSpecificOutput: { hookEventName: 'PreToolUse', permissionDecision: 'deny', permissionDecisionReason: web } }));
} else if (updated) {
  console.log(
    JSON.stringify({ hookSpecificOutput: { hookEventName: 'PreToolUse', permissionDecision: 'allow', updatedInput: updated } }),
  );
}
