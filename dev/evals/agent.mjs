// One run of an agent case (#447) through Claude Code itself, as a session's agent runs: `claude -p` in stream-json
// mode, with the session prompt appended to its system prompt, sloppod's tools served by `sloppod-mcp.mjs`, and its own
// tools played by `simulate.mjs`. It runs on the account Claude Code is logged in with, so it needs no API key.
//
// A case's `messages` are a session's transcript in the Messages API's form, ending with the user's message that starts
// the turn under test; what came before it is written as a session for Claude Code to resume. Claude Code can't resume
// in the middle of a turn (it closes an open turn as interrupted), so what the agent looked up earlier in that turn goes
// in the case's `world`, for the simulated tools to give back when it looks again.

import { spawn, spawnSync } from 'node:child_process';
import { existsSync, mkdirSync, mkdtempSync, readFileSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const here = dirname(fileURLToPath(import.meta.url));
const PREFIX = 'mcp__sloppod__';
// How many replies of the agent's a case runs to at most, unless it says (`steps`): enough to look around before it acts.
export const STEPS = 8;
// Claude Code's own tools a case's agent has, besides sloppod's: what sessions mostly use, all of them simulated.
const TOOLS = 'Bash,Read,Edit,Write,ToolSearch,WebSearch,WebFetch';
// The calls the hook leaves as they are: sloppod's tools, served by the stand-in, and ToolSearch, which only lists tools.
const passesThrough = (tool) => tool.startsWith('mcp__') || tool === 'ToolSearch';

// A word for the shell that runs hooks, whatever the path holds.
const shellQuote = (s) => `'${s.replaceAll("'", "'\\''")}'`;

// Where Claude Code keeps a session's transcript for a working directory.
const projectDir = (config, cwd) => join(config, 'projects', cwd.replace(/[^A-Za-z0-9]/g, '-'));

// The transcript before the turn under test, as a session file Claude Code resumes.
function writeSession(config, cwd, id, messages, model) {
  let parent = null;
  const lines = messages.map((m, i) => {
    const uuid = crypto.randomUUID();
    const message =
      m.role === 'assistant'
        ? { id: `msg_eval_${i}`, type: 'message', role: 'assistant', model, content: m.content, stop_reason: null }
        : { role: 'user', content: m.content };
    const line = { parentUuid: parent, isSidechain: false, type: m.role, message, uuid, sessionId: id, cwd };
    parent = uuid;
    return JSON.stringify({ ...line, timestamp: new Date().toISOString(), userType: 'external' });
  });
  const dir = projectDir(config, cwd);
  mkdirSync(dir, { recursive: true });
  writeFileSync(join(dir, `${id}.jsonl`), `${lines.join('\n')}\n`);
}

// The environment without Claude Code's own settings, which a run inside a session inherits from the session's agent
// (its session, its display of thinking): the case runs as a session's agent starts, with only its login kept.
function clean(env) {
  return Object.fromEntries(
    Object.entries(env).filter(([k]) => k === 'CLAUDE_CODE_OAUTH_TOKEN' || !/^(CLAUDE|ANTHROPIC|AI_AGENT)/.test(k)),
  );
}

// What Claude Code printed in stream-json mode, one JSON object a line.
function parse(output) {
  return output
    .split('\n')
    .filter((l) => l.trim())
    .flatMap((l) => {
      try {
        return [JSON.parse(l)];
      } catch {
        return [];
      }
    });
}

// One run of an agent case: the agent's turn after the case's last message, on the case's `model` if it names one (a
// mistake only one model makes) or `model`. Returns the calls it made (sloppod's without their prefix), what it wrote
// after its last call, and whether it ended its turn before the step limit. A run whose simulated workspace failed
// throws, so it counts as one that failed to run, not as the agent's decision.
export async function runAgent(c, { texts, textsPath, model, simModel, instructions }) {
  const root = mkdtempSync(join(process.env.TMPDIR ?? tmpdir(), 'sloppod-eval-'));
  const config = join(root, 'config');
  // The agent works in the mirror's /workspace/repo, as a session's agent works in /workspace/repo (or /workspace/work,
  // with no checkout, for a session without a repository): what it reads, edits and writes there goes to the copy the
  // simulator keeps (`simulate.mjs`).
  const mirror = join(root, 'mirror');
  const workdir = c.repository === false ? 'work' : 'repo';
  const cwd = join(mirror, 'workspace', workdir);
  const simDir = join(root, 'simulator');
  for (const d of [config, cwd, simDir]) mkdirSync(d, { recursive: true });
  if (c.repository !== false) spawnSync('git', ['init', '-q'], { cwd });
  // The repository's instructions, which Claude Code loads from the working directory as a session's agent does
  // (`instructions/run.mjs` compares versions of AGENTS.md); the other cases run without any.
  if (instructions !== undefined) writeFileSync(join(cwd, 'AGENTS.md'), instructions);
  const hook = { type: 'command', command: `node ${shellQuote(join(here, 'simulate.mjs'))}`, timeout: 180 };
  // As sessions' own settings have it (crates/provisions/src/adapter.rs): no attribution, no auto memory.
  const settings = {
    attribution: { commit: '', pr: '' },
    autoMemoryEnabled: false,
    hooks: { PreToolUse: [{ matcher: '*', hooks: [hook] }] },
  };
  writeFileSync(join(config, 'settings.json'), JSON.stringify(settings));

  const agentModel = c.model ?? model;
  const before = c.messages.slice(0, -1);
  // A case that ends with a review's notice has it rendered from the live code (`changes_requested`).
  const notice = texts.notices?.[c.id];
  const last = notice ? { role: 'user', content: notice } : c.messages[c.messages.length - 1];
  const args = [
    '-p',
    '--model', agentModel,
    '--input-format', 'stream-json',
    '--output-format', 'stream-json',
    '--verbose',
    '--max-turns', String(c.steps ?? STEPS),
    // Claude Code's own tools run only when the hook allows them, as it does once it has pointed them at the copy: a
    // hook that fails to start or times out allows nothing, and `-p` has no one to ask, so the call is denied.
    '--permission-mode', 'default',
    '--allowedTools', 'mcp__sloppod', 'ToolSearch',
    '--tools', TOOLS,
    '--append-system-prompt', c.repository === false ? texts.session_without_repository : texts.session,
    '--strict-mcp-config',
    '--mcp-config', JSON.stringify({
      mcpServers: {
        sloppod: {
          command: 'node',
          args: [join(here, 'sloppod-mcp.mjs')],
          env: { SLOPPOD_EVAL_TEXTS: resolve(textsPath), SLOPPOD_EVAL_RESULTS: JSON.stringify(c.results ?? {}) },
        },
      },
    }),
  ];
  if (before.length) {
    const id = crypto.randomUUID();
    writeSession(config, cwd, id, before, agentModel);
    args.push('--resume', id);
  }
  const env = {
    ...clean(process.env),
    CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC: '1',
    CLAUDE_CONFIG_DIR: config,
    SLOPPOD_EVAL_WORLD: c.world ?? '',
    SLOPPOD_EVAL_SIM_MODEL: simModel,
    SLOPPOD_EVAL_SIM_DIR: simDir,
    SLOPPOD_EVAL_MIRROR: mirror,
    SLOPPOD_EVAL_CWD: cwd,
    SLOPPOD_EVAL_WORKDIR: `/workspace/${workdir}`,
    // Claude Code takes its login out of what its hooks get, and the simulator is Claude Code too.
    ...(process.env.CLAUDE_CODE_OAUTH_TOKEN && { SLOPPOD_EVAL_OAUTH_TOKEN: process.env.CLAUDE_CODE_OAUTH_TOKEN }),
  };
  const output = await new Promise((resolve, reject) => {
    const child = spawn('claude', args, { cwd, env, stdio: ['pipe', 'pipe', 'pipe'] });
    let out = '';
    let err = '';
    child.stdout.on('data', (d) => (out += d));
    child.stderr.on('data', (d) => (err += d));
    child.on('error', reject);
    child.on('close', (code) => (code === 0 || out ? resolve(out) : reject(new Error(`claude exited ${code}: ${err.slice(0, 300)}`))));
    child.stdin.end(`${JSON.stringify({ type: 'user', message: { role: 'user', content: last.content }, parent_tool_use_id: null })}\n`);
  });

  const events = parse(output);
  const calls = [];
  // What it wrote after its last call: what the user reads at the end of the turn.
  let after = [];
  for (const e of events) {
    if (e.type !== 'assistant' || e.parent_tool_use_id) continue;
    for (const b of e.message.content) {
      if (b.type === 'tool_use') {
        calls.push({ name: b.name.replace(PREFIX, ''), input: b.input, id: b.id, tool: b.name });
        after = [];
      }
      if (b.type === 'text' && b.text.trim()) after.push(b.text);
    }
  }
  const failed = join(mirror, '.simulator-failed');
  if (existsSync(failed)) throw new Error(`the simulated workspace failed: ${readFileSync(failed, 'utf8').slice(0, 300)}`);
  // Every call of Claude Code's own tools went through the hook, which records each one it pointed at the copy. One it
  // didn't record ran unsimulated, or was refused for want of the hook's permission (it failed to start, or timed out),
  // and the run says nothing about the agent. Claude Code turns down a malformed edit or write (of a file not read yet,
  // or with text the file doesn't have) before any hook runs: that one is the agent's. So is a command it blocks before
  // any hook runs (a `sleep` before another command), which it marks as a `tool_use_error`, where one that ran and
  // failed comes back with its exit code, and any call of a tool it doesn't have or whose input doesn't fit its tool's
  // schema. A read it doesn't check first, so a failed read without a record is one that ran on the real workspace.
  const refused = new Map();
  for (const e of events) {
    if (e.type !== 'user' || !Array.isArray(e.message?.content)) continue;
    for (const b of e.message.content) {
      if (b.type !== 'tool_result' || !b.is_error) continue;
      refused.set(b.tool_use_id, typeof b.content === 'string' ? b.content : JSON.stringify(b.content));
    }
  }
  const turnedDown = (c) => {
    const why = refused.get(c.id);
    if (why === undefined || /permission/i.test(why)) return false;
    if (/^<tool_use_error>(InputValidationError|Error: No such tool available)/.test(why)) return true;
    return c.tool === 'Edit' || c.tool === 'Write' || (c.tool === 'Bash' && why.startsWith('<tool_use_error>'));
  };
  const unsimulated = calls.filter(
    (c) => !passesThrough(c.tool) && !turnedDown(c) && !existsSync(join(mirror, '.simulated', c.id)),
  );
  if (unsimulated.length) {
    const shown = unsimulated.map((c) => `${c.name} ${JSON.stringify(c.input).slice(0, 200)} => ${(refused.get(c.id) ?? 'ran').slice(0, 200)}`);
    throw new Error(`calls the simulated workspace didn't answer: ${shown.join('; ')}`);
  }
  const init = events.find((e) => e.type === 'system' && e.subtype === 'init');
  const server = init?.mcp_servers?.find((m) => m.name === 'sloppod');
  if (server?.status !== 'connected') throw new Error(`sloppod's stand-in MCP server isn't connected: ${JSON.stringify(server)}`);
  const result = events.find((e) => e.type === 'result');
  if (!result) throw new Error(`no result from Claude Code: ${output.slice(-300)}`);
  if (result.is_error && result.subtype !== 'error_max_turns') throw new Error(`Claude Code says: ${result.result ?? result.subtype}`);
  return { calls, final: after.join('\n'), ended: result.subtype === 'success' };
}
