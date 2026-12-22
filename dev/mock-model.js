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
// propose a pull request (`/github`, below).

const http = require("node:http");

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
// (`SLOPPOD_GITHUB_API`): one installation, on the repository `e2e/repo`, whose App subscribes to a few webhook events.
// Enough for a session to be granted the repository and wait on its events, to file issues, and to propose a pull
// request from any branch: each is one commit adding `e2e.txt` on `main`, and `POST /e2e/push` moves every branch but
// `main` to a new commit. Nothing a session pod reads.
const GITHUB_REPO = "e2e/repo";
let pushes = 0;
/// Issues filed, which `GET /e2e/issues` says, so a proposal carried out twice shows.
let filed = 0;
const MAIN_SHA = "a".repeat(40);
const branchSha = (branch) => (branch === "main" ? MAIN_SHA : `${"b".repeat(32)}${String(pushes).padStart(8, "0")}`);
const sha = (ref) => (/^[0-9a-f]{40}$/.test(ref) ? ref : branchSha(ref));
function github(method, path, accept) {
  const route = path.slice("/github".length);
  const installation = { id: 1, permissions: { metadata: "read", contents: "write", pull_requests: "write", issues: "write" } };
  if (method === "GET" && route === "/app") {
    return { slug: "e2e", events: ["pull_request", "issues", "issue_comment", "release", "workflow_run"] };
  }
  if (method === "GET" && route === "/app/installations") return [installation];
  if (method === "POST" && route === "/app/installations/1/access_tokens") {
    return { token: "e2e-installation-token", expires_at: new Date(Date.now() + 3600_000).toISOString() };
  }
  if (method === "GET" && route === "/installation/repositories") {
    return { total_count: 1, repositories: [{ full_name: GITHUB_REPO, private: true }] };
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

http
  .createServer((req, res) => {
    const chunks = [];
    req.on("data", (c) => chunks.push(c));
    req.on("end", () => {
      const path = req.url.split("?")[0];
      if (path === "/e2e/held" || path === "/e2e/release") {
        if (path === "/e2e/release" && req.method === "POST") {
          held.forEach((h) => h.gone || h.send());
          held = [];
        }
        res.writeHead(200, { "content-type": "application/json" });
        const live = held.filter((h) => !h.gone);
        return res.end(JSON.stringify({ held: live.length, ids: live.map((h) => h.id) }));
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
        const found = github(req.method, path, req.headers.accept || "");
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
  .listen(Number(process.env.PORT || 8000), () => console.log("mock model listening"));
