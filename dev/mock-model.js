// A scripted Anthropic Messages server for dev/e2e.sh (#477): sessions run Claude Code on it as an endpoint model, so
// the end-to-end tests make no real model calls. Plain Node, no dependencies: it runs from the session image.
//
// The script is in the user's message: `e2e:{"tools": [[name, input], ...], "say": "..."}:e2e`. The answers to it
// call each tool in turn, then say `say`, with `{result}` replaced by the last tool's result and `{prompts}` by how
// many scripted messages the conversation holds (one after another, it shows the conversation was kept). In a tool's
// input, `{file}` is the path of the first `file://` link in the scripted message, as the agent's adapter rendered an
// attached file (left as it is when there's none). With
// `"hold": true`, the first answer to the script is held until `POST /e2e/release`; `GET /e2e/held` says how many
// answers are held, and their ids (`ids`), which stay unique across releases. A tool is
// named as Claude Code knows it or by its MCP name alone (`spawn_session` for `mcp__sloppod__spawn_session`).
// Anything else, such as Claude Code's own side requests, gets a short answer (WebFetch's over a page, when its prompt
// says `e2e-webfetch`, the request's text back); its auto-mode classifier is told
// that nothing is blocked. It also fakes the little of GitHub's REST API the runtime needs to wait on a webhook event and
// propose a pull request (`/github`, below), and serves a git repository of its own over dumb HTTP (below), which is
// what the session dev/e2e.sh starts on clones — the one that has the runtime's installer install tools for real.

const http = require("node:http");
const fs = require("node:fs");
const path = require("node:path");
const { execFileSync } = require("node:child_process");

const MARKER = /e2e:(\{[\s\S]*\}):e2e/;

function texts(content) {
  if (typeof content === "string") return [content];
  return (content || []).filter((b) => b.type === "text").map((b) => b.text);
}

function resultText(block) {
  return texts(block.content).join("\n").trim();
}

function scriptOf(message) {
  if (message.role !== "user") return null;
  for (const text of texts(message.content)) {
    const match = MARKER.exec(text);
    if (match) {
      try {
        return JSON.parse(match[1]);
      } catch {
        return null;
      }
    }
  }
  return null;
}

/// The path of the first `file://` link in a message's text, if it has one.
function fileLink(message) {
  for (const text of texts(message.content)) {
    const match = /file:\/\/(\/[^\s)\]>"']+)/.exec(text);
    if (match) return match[1];
  }
  return null;
}

/// What to answer:`{text}` or `{tool: {name, input}}`.
function answer(body) {
  const messages = body.messages || [];
  // The classifier's prompt says which verdict format it wants; both mean "allow".
  const asked = JSON.stringify([body.system || "", messages.length ? messages[messages.length - 1].content : ""]);
  if (asked.includes("security monitor for autonomous")) {
    return { text: asked.includes("<severity>") ? "<severity>0</severity>" : "<block>no</block>" };
  }
  let start = -1;
  for (let i = messages.length - 1; i >= 0; i--) {
    if (scriptOf(messages[i])) {
      start = i;
      break;
    }
  }
  if (start < 0) {
    // WebFetch's own call over the page it fetched carries no script: the answer echoes what it was given, so the
    // tool's result shows the page.
    const last = messages.length ? texts(messages[messages.length - 1].content).join("\n") : "";
    return { text: JSON.stringify(body).includes("e2e-webfetch") ? last.slice(0, 4000) : "ok" };
  }
  const script = scriptOf(messages[start]);
  const steps = script.tools || [];
  const tools = body.tools || [];
  let called = 0;
  let searched = false;
  let result = "";
  for (const message of messages.slice(start + 1)) {
    if (!Array.isArray(message.content)) continue;
    for (const block of message.content) {
      if (block.type === "tool_use") {
        searched = block.name === "ToolSearch";
        if (!searched) called++;
      }
      if (block.type === "tool_result") result = resultText(block);
    }
  }
  const file = fileLink(messages[start]);
  const reply = pick(script, steps.length > called && steps[called], tools, searched, result, messages, file);
  // Only the script's first answer in the conversation itself, not a side request carrying the same message.
  if (script.hold && start === messages.length - 1 && tools.length) reply.hold = true;
  return reply;
}

function pick(script, step, tools, searched, result, messages, file) {
  if (step) {
    const [wanted, raw] = step;
    const input = file ? JSON.parse(JSON.stringify(raw).replaceAll("{file}", file)) : raw;
    const known = tools.find((t) => t.name === wanted || t.name.endsWith(`__${wanted}`));
    if (known) return { tool: { name: known.name, input } };
    // Claude Code's own tools (WebFetch, which it may defer) are PascalCase; sloppod's are named by their MCP name alone.
    const full = wanted.includes("__") || /^[A-Z]/.test(wanted) ? wanted : `mcp__sloppod__${wanted}`;
    // A deferred tool is loaded first.
    if (tools.some((t) => t.name === "ToolSearch") && !searched) {
      return { tool: { name: "ToolSearch", input: { query: `select:${full}`, max_results: 5 } } };
    }
    return { tool: { name: full, input } };
  }
  const prompts = messages.filter((m) => scriptOf(m)).length;
  const say = (script.say || "done").replaceAll("{result}", result).replaceAll("{prompts}", String(prompts));
  return { text: say };
}

let count = 0;
/// Answers held back, each `{id, send, gone}`: its id, the function that sends it, and whether its caller hung up
/// meanwhile (a runtime replica killed mid-turn), which `held` doesn't count and `release` skips.
let held = [];
let holds = 0;

function message(body, reply) {
  const id = `msg_mock_${++count}`;
  const content = reply.tool
    ? [{ type: "tool_use", id: `toolu_mock_${count}`, name: reply.tool.name, input: reply.tool.input }]
    : [{ type: "text", text: reply.text }];
  return {
    id,
    type: "message",
    role: "assistant",
    model: body.model || "mock",
    content,
    stop_reason: reply.tool ? "tool_use" : "end_turn",
    stop_sequence: null,
    usage: { input_tokens: 10, output_tokens: 5 },
  };
}

function stream(res, msg) {
  res.writeHead(200, { "content-type": "text/event-stream", "cache-control": "no-cache" });
  const send = (type, data) => res.write(`event: ${type}\ndata: ${JSON.stringify({ type, ...data })}\n\n`);
  send("message_start", { message: { ...msg, content: [], stop_reason: null, usage: { input_tokens: 10, output_tokens: 1 } } });
  msg.content.forEach((block, index) => {
    if (block.type === "text") {
      send("content_block_start", { index, content_block: { type: "text", text: "" } });
      send("content_block_delta", { index, delta: { type: "text_delta", text: block.text } });
    } else {
      send("content_block_start", { index, content_block: { ...block, input: {} } });
      send("content_block_delta", { index, delta: { type: "input_json_delta", partial_json: JSON.stringify(block.input) } });
    }
    send("content_block_stop", { index });
  });
  send("message_delta", { delta: { stop_reason: msg.stop_reason, stop_sequence: null }, usage: { output_tokens: 5 } });
  send("message_stop", {});
  res.end();
}

// A fake of GitHub's REST API under `/github`, for the runtime's GitHub App calls when it's pointed here
// (`SLOPPOD_GITHUB_API`): one installation, on the repository `e2e/repo`, whose App subscribes to a few webhook events,
// and one user, whose token reaches the same repository (`/user` and `/user/repos`). Enough for a session to be
// granted the repository and wait on its events, to file issues, and to propose a pull request from any branch:
// each is one commit adding `e2e.txt` on `main`, and `POST /e2e/push` moves every branch but `main` to a new commit.
// Nothing a session pod reads.
const GITHUB_REPO = "e2e/repo";
let pushes = 0;
/// Issues filed, which `GET /e2e/issues` says, so a proposal carried out twice shows.
let filed = 0;
const MAIN_SHA = "a".repeat(40);
let mintPlaceholder = true;
const branchSha = (branch) => (branch === "main" ? MAIN_SHA : `${"b".repeat(32)}${String(pushes).padStart(8, "0")}`);
const sha = (ref) => (/^[0-9a-f]{40}$/.test(ref) ? ref : branchSha(ref));

/// Whether `authorization` is a JWT signed with the key `MOCK_GITHUB_APP_PUBKEY` names and issued by App 1: what the
/// runtime's own minting sends, and nothing a session that reaches this mock can make. `false` without a key to check
/// against, which is a cluster that was given no real token to hand out.
function isAppJwt(authorization) {
  const key = process.env.MOCK_GITHUB_APP_PUBKEY;
  const jwt = (authorization || "").replace(/^(Bearer|token) /i, "");
  const parts = jwt.split(".");
  if (!key || parts.length !== 3) return false;
  try {
    if (!require("node:crypto").verify("RSA-SHA256", `${parts[0]}.${parts[1]}`, key, Buffer.from(parts[2], "base64url"))) {
      return false;
    }
    return JSON.parse(Buffer.from(parts[1], "base64url").toString()).iss === "1";
  } catch {
    return false;
  }
}

/// The `github-user` token dev/e2e.sh grants the session on the fake repository by.
const E2E_USER_TOKEN = "github_pat_e2e_user_token";

function github(method, path, accept, authorization) {
  const route = path.slice("/github".length);
  const installation = { id: 1, permissions: { metadata: "read", contents: "write", pull_requests: "write", issues: "write" } };
  if (method === "GET" && route === "/app") {
    return { slug: "e2e", events: ["pull_request", "issues", "issue_comment", "release", "workflow_run"] };
  }
  if (method === "GET" && route === "/app/installations") return [installation];
  // A `github-user` token is inspected with these: whose it is, and what it reaches. Only `e2e/repo`, writable, and
  // only for the run's own token (`e2e-token` in dev/e2e.sh): a real token of the user's that the runtime refreshes
  // here while the run points it at this mock gets an error, which leaves what the runtime keeps of it as it was.
  if (method === "GET" && (route === "/user" || route === "/user/repos")) {
    if ((authorization || "").replace(/^(Bearer|token) /i, "") !== E2E_USER_TOKEN) return { httpStatus: 503 };
    if (route === "/user") return { login: "e2e" };
    return [{ full_name: GITHUB_REPO, private: true, permissions: { push: true } }];
  }
  if (method === "POST" && route === "/app/installations/1/access_tokens") {
    // The token the runtime mints and hands the installer's Job for its mise calls, which go to the real GitHub: the
    // one the cluster was given (`MOCK_GITHUB_TOKEN`, which dev/e2e.sh puts in a Secret from its own `GITHUB_TOKEN` —
    // CI's own, so those calls carry a token instead of sharing the anonymous rate limit), or this placeholder, which
    // GitHub refuses. With a real one to hand out, only the runtime's own minting gets it: the mock's port is one
    // every session of this cluster may reach (`SLOPPOD_EGRESS_PODS` names its pod), and a token lying open there would
    // be any agent's to take. The runtime signs its JWT with the App's key, which no session has.
    // Without a real one, `POST /e2e/mint-off` refuses the placeholder until `/e2e/mint-on`: while the installer's Job
    // runs for a user whose own App the runtime mints from, so its calls go to GitHub without a token, not a refused one.
    const token = process.env.MOCK_GITHUB_TOKEN;
    if (token && !isAppJwt(authorization)) return null;
    if (!token && !mintPlaceholder) return null;
    return {
      token: token || "e2e-installation-token",
      expires_at: new Date(Date.now() + 3600_000).toISOString(),
    };
  }
  if (method === "GET" && route === "/installation/repositories") {
    return { total_count: 1, repositories: [{ name: GITHUB_REPO.split("/")[1], full_name: GITHUB_REPO, private: true }] };
  }
  const repo = `/repos/${GITHUB_REPO}`;
  if (method === "POST" && route === `${repo}/issues`) {
    filed++;
    return { number: 100 + filed, html_url: `https://github.com/${GITHUB_REPO}/issues/${100 + filed}` };
  }
  if (method !== "GET" || !route.startsWith(repo)) return null;
  const rest = decodeURIComponent(route.slice(repo.length));
  if (rest === "/installation") return installation;
  if (rest === "/labels") return [];
  if (rest === "") return { full_name: GITHUB_REPO, default_branch: "main", private: true };
  if (rest.startsWith("/branches/")) {
    const name = rest.slice("/branches/".length);
    return { name, commit: { sha: branchSha(name) } };
  }
  if (rest.startsWith("/commits/")) return { sha: sha(rest.slice("/commits/".length)) };
  const compare = rest.match(/^\/compare\/(.+?)\.\.\.(.+)$/);
  if (compare) {
    const [base, head] = [sha(compare[1]), sha(compare[2])];
    if (base === head) return { status: "identical", ahead_by: 0, behind_by: 0, commits: [], files: [] };
    if (head === MAIN_SHA) return { status: "behind", ahead_by: 0, behind_by: 1, commits: [], files: [] };
    if (accept.includes("diff")) {
      return { diff: `diff --git a/e2e.txt b/e2e.txt\nnew file mode 100644\n--- /dev/null\n+++ b/e2e.txt\n@@ -0,0 +1,2 @@\n+hi\n+push ${pushes}\n` };
    }
    return {
      status: "ahead",
      ahead_by: 1,
      behind_by: 0,
      merge_base_commit: { sha: MAIN_SHA },
      commits: [{ sha: head, commit: { message: "e2e change" } }],
      files: [{ filename: "e2e.txt", status: "added" }],
    };
  }
  return null;
}

// A fake git host: `/e2e/repo.git`, the repository dev/e2e.sh starts a session on, as dumb HTTP (a static file server
// is enough once `git update-server-info` has been run), so the session's supervisor clones it as it clones any
// repository. The files beside this script that are a repository's (`mise.toml`, `mise.lock`) are committed to it at
// startup: what they lock is what the runtime's installer installs into the tool store, from GitHub, for real. Only
// what a clone reads is served: no pushes, no other repository. It's on the port the mock runs on, and a session
// reaches it by the mock pod's identity (`SLOPPOD_EGRESS_PODS`): a host's DNS rules don't select Cilium's own
// endpoints, and a Service's address is translated to an endpoint's before the session's egress policy sees it.
const GIT_ROOT = process.env.MOCK_GIT_ROOT || "/tmp/mock-git";
const GIT_FILES = ["mise.toml", "mise.lock"];

function git(dir, args) {
  return execFileSync("git", args, { cwd: dir, stdio: ["ignore", "pipe", "pipe"] }).toString();
}

/// Builds `<root>/e2e/repo.git`, one commit of `GIT_FILES` on `main`, with `info/refs` a dumb clone reads.
function buildRepo() {
  const bare = path.join(GIT_ROOT, "e2e", "repo.git");
  const work = path.join(GIT_ROOT, "work");
  fs.rmSync(GIT_ROOT, { recursive: true, force: true });
  fs.mkdirSync(bare, { recursive: true });
  fs.mkdirSync(work);
  git(GIT_ROOT, ["init", "-q", "--bare", "-b", "main", bare]);
  git(work, ["init", "-q", "-b", "main"]);
  for (const name of GIT_FILES) {
    fs.copyFileSync(path.join(__dirname, name), path.join(work, name));
  }
  git(work, ["add", ...GIT_FILES]);
  git(work, [
    "-c",
    "user.name=e2e",
    "-c",
    "user.email=e2e@e2e.invalid",
    "commit",
    "-q",
    "-m",
    "the e2e repository",
  ]);
  // Pushed locally, so the objects land loose: a clone of them needs no pack and no ranges.
  git(work, ["push", "-q", bare, "main:refs/heads/main"]);
  git(bare, ["update-server-info"]);
  return bare;
}

/// The file `pathname` names in the served repositories, or none: `/<owner>/<name>.git/<what>`.
function gitFile(pathname) {
  const match = /^\/([^/]+)\/([^/]+)\.git\/?(.*)$/.exec(pathname);
  if (!match) return null;
  const file = path.join(GIT_ROOT, match[1], `${match[2]}.git`, match[3]);
  if (file !== GIT_ROOT && !file.startsWith(GIT_ROOT + path.sep)) return null;
  return fs.existsSync(file) && fs.statSync(file).isFile() ? file : null;
}

// Built before the server takes requests: what a clone reads, every time.
const repo = buildRepo();

http
  .createServer((req, res) => {
    const chunks = [];
    req.on("data", (c) => chunks.push(c));
    req.on("end", () => {
      const path = req.url.split("?")[0];
      if (req.method === "GET" || req.method === "HEAD") {
        const file = gitFile(path);
        if (file) {
          res.writeHead(200, {
            // Not the smart protocol's content type, so git asks for the dumb one.
            "content-type": "application/octet-stream",
            "content-length": fs.statSync(file).size,
          });
          if (req.method === "HEAD") return res.end();
          return fs.createReadStream(file).pipe(res);
        }
      }
      if (path === "/e2e/held" || path === "/e2e/release") {
        if (path === "/e2e/release" && req.method === "POST") {
          held.forEach((h) => h.gone || h.send());
          held = [];
        }
        res.writeHead(200, { "content-type": "application/json" });
        const live = held.filter((h) => !h.gone);
        return res.end(JSON.stringify({ held: live.length, ids: live.map((h) => h.id) }));
      }
      if ((path === "/e2e/mint-on" || path === "/e2e/mint-off") && req.method === "POST") {
        mintPlaceholder = path === "/e2e/mint-on";
        res.writeHead(200, { "content-type": "application/json" });
        return res.end(JSON.stringify({ mint: mintPlaceholder }));
      }
      if (path === "/e2e/issues") {
        res.writeHead(200, { "content-type": "application/json" });
        return res.end(JSON.stringify({ filed }));
      }
      if (path === "/e2e/push" && req.method === "POST") {
        pushes++;
        res.writeHead(200, { "content-type": "application/json" });
        return res.end(JSON.stringify({ sha: branchSha("e2e") }));
      }
      if (path.startsWith("/github/")) {
        const found = github(req.method, path, req.headers.accept || "", req.headers.authorization);
        if (found?.httpStatus !== undefined) {
          res.writeHead(found.httpStatus, { "content-type": "application/json" });
          return res.end(JSON.stringify({ message: "not the e2e token" }));
        }
        if (found?.diff !== undefined) {
          res.writeHead(200, { "content-type": "text/plain" });
          return res.end(found.diff);
        }
        res.writeHead(found ? 200 : 404, { "content-type": "application/json" });
        return res.end(JSON.stringify(found ?? { message: "Not Found" }));
      }
      let body = {};
      try {
        body = JSON.parse(Buffer.concat(chunks).toString() || "{}");
      } catch {}
      if (req.method === "POST" && path === "/v1/messages/count_tokens") {
        res.writeHead(200, { "content-type": "application/json" });
        return res.end(JSON.stringify({ input_tokens: Math.ceil(JSON.stringify(body).length / 4) }));
      }
      if (req.method !== "POST" || path !== "/v1/messages") {
        res.writeHead(404, { "content-type": "application/json" });
        return res.end(JSON.stringify({ type: "error", error: { type: "not_found_error", message: path } }));
      }
      if (process.env.MOCK_DEBUG) console.log(JSON.stringify(body));
      const reply = answer(body);
      console.log(JSON.stringify({ tools: (body.tools || []).length, reply }));
      const msg = message(body, reply);
      const send = () => {
        if (body.stream) return stream(res, msg);
        res.writeHead(200, { "content-type": "application/json" });
        res.end(JSON.stringify(msg));
      };
      if (!reply.hold) return send();
      const h = { id: ++holds, send, gone: false };
      res.on("close", () => (h.gone = !res.writableEnded));
      held.push(h);
    });
  })
  .listen(Number(process.env.PORT || 8000), () =>
    console.log(
      `mock listening on ${Number(process.env.PORT || 8000)}, serving the repository ${repo}`,
    ),
  );
