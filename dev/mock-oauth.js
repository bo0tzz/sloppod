// An MCP server that only takes OAuth, with its authorization server, for dev/e2e.sh (ADR 21, 2026-12-08): the
// runtime signs in to it as the OAuth client, and sessions reach it through `/servers/<name>`. Plain Node, no
// dependencies: it runs from the session image, like dev/mock-model.js.
//
// Each scenario is its own server and authorization server, under `/<scenario>`, so the fallback order shows:
// - `cimd`: its `401` names its resource metadata (`/cimd/prm`), and the authorization server takes a client ID
//   metadata document and dynamic registration both, so CIMD is chosen;
// - `dcr`: no `resource_metadata` in its `401`, so the well-known URI with its path is used; registration only;
// - `manual`: neither, so a client registered by hand (`by-hand`) is needed.
// Every issuer has a path (`http://<host>/<scenario>`), so its metadata is found at RFC 8414's place with the path
// inserted. The MCP server answers `initialize`, `tools/list` and `tools/call` of `whoami`, whose result says which
// token it got.
//
// `GET /admin/state` says what it saw: the authorization requests, registrations, token requests and the
// `Authorization` of each MCP request. `POST /admin/expire` stops taking the access tokens issued so far, so the next
// request is refreshed; `POST /admin/revoke` does that and refuses the refresh tokens too (`invalid_grant`).

const http = require("node:http");
const crypto = require("node:crypto");

const PORT = 8000;
const SCENARIOS = {
  cimd: { challenge: true, cimd: true, dcr: true },
  dcr: { challenge: false, cimd: false, dcr: true },
  manual: { challenge: false, cimd: false, dcr: false },
};

const seen = { authorize: [], registrations: [], tokens: [], mcp: [] };
const codes = new Map(); // code -> {scenario, client_id, challenge, resource, redirect_uri, scope}
const access = new Map(); // token -> {scenario, label}
const refresh = new Map(); // token -> {scenario, client_id}
let issued = 0;
let registered = 0;
let revoked = false;

function send(res, status, body, headers = {}) {
  const text = typeof body === "string" ? body : JSON.stringify(body);
  res.writeHead(status, { "content-type": typeof body === "string" ? "text/plain" : "application/json", ...headers });
  res.end(text);
}

function read(req) {
  return new Promise((resolve) => {
    let body = "";
    req.on("data", (c) => (body += c));
    req.on("end", () => resolve(body));
  });
}

function base(req) {
  return `http://${req.headers.host}`;
}

function issue(scenario, clientId) {
  issued += 1;
  const token = `access-${scenario}-${issued}`;
  const refreshToken = `refresh-${scenario}-${issued}`;
  access.set(token, { scenario, label: `${scenario}-${issued}` });
  refresh.set(refreshToken, { scenario, client_id: clientId });
  return { access_token: token, token_type: "Bearer", expires_in: 3600, refresh_token: refreshToken };
}

function mcp(req, res, scenario, body) {
  const auth = req.headers.authorization || null;
  seen.mcp.push({ scenario, authorization: auth, cookie: req.headers.cookie || null });
  const token = auth && auth.startsWith("Bearer ") ? auth.slice(7) : null;
  const known = token && access.get(token);
  if (!known || known.scenario !== scenario) {
    const at = base(req);
    const challenge = SCENARIOS[scenario].challenge
      ? `Bearer resource_metadata="${at}/${scenario}/prm", scope="files:read"`
      : "Bearer";
    return send(res, 401, { error: "unauthorized" }, { "www-authenticate": challenge });
  }
  let message;
  try {
    message = JSON.parse(body);
  } catch {
    return send(res, 400, { error: "not JSON" });
  }
  const reply = (result) => send(res, 200, { jsonrpc: "2.0", id: message.id, result });
  switch (message.method) {
    case "initialize":
      return reply({
        protocolVersion: message.params?.protocolVersion || "2025-06-18",
        capabilities: { tools: {} },
        serverInfo: { name: `mock-oauth-${scenario}`, version: "1" },
      });
    case "tools/list":
      return reply({
        tools: [{ name: "whoami", description: "Says which token it got", inputSchema: { type: "object", properties: {} } }],
      });
    case "tools/call":
      return reply({ content: [{ type: "text", text: `token=${known.label}` }] });
    default:
      if (message.id === undefined) return send(res, 202, "");
      return send(res, 200, { jsonrpc: "2.0", id: message.id, error: { code: -32601, message: "unknown method" } });
  }
}

function metadata(req, scenario) {
  const at = base(req);
  const issuer = `${at}/${scenario}`;
  const document = {
    issuer,
    authorization_endpoint: `${issuer}/authorize`,
    token_endpoint: `${issuer}/token`,
    revocation_endpoint: `${issuer}/revoke`,
    response_types_supported: ["code"],
    code_challenge_methods_supported: ["S256"],
    scopes_supported: ["files:read", "files:write", "offline_access"],
    token_endpoint_auth_methods_supported: ["none", "client_secret_basic"],
    authorization_response_iss_parameter_supported: true,
  };
  if (SCENARIOS[scenario].cimd) document.client_id_metadata_document_supported = true;
  if (SCENARIOS[scenario].dcr) document.registration_endpoint = `${issuer}/register`;
  return document;
}

function authorize(req, res, scenario, url) {
  const q = Object.fromEntries(url.searchParams);
  seen.authorize.push({ scenario, ...q });
  const issuer = `${base(req)}/${scenario}`;
  const back = new URL(q.redirect_uri);
  if (q.code_challenge_method !== "S256" || !q.code_challenge || q.response_type !== "code") {
    back.searchParams.set("error", "invalid_request");
  } else {
    const code = crypto.randomBytes(16).toString("hex");
    codes.set(code, { scenario, ...q });
    back.searchParams.set("code", code);
  }
  back.searchParams.set("state", q.state || "");
  back.searchParams.set("iss", issuer);
  res.writeHead(302, { location: back.toString() });
  res.end();
}

async function token(req, res, scenario) {
  const form = Object.fromEntries(new URLSearchParams(await read(req)));
  const basic = req.headers.authorization;
  const clientId =
    form.client_id ||
    (basic && basic.startsWith("Basic ")
      ? decodeURIComponent(Buffer.from(basic.slice(6), "base64").toString().split(":")[0])
      : undefined);
  seen.tokens.push({ scenario, grant_type: form.grant_type, client_id: clientId, resource: form.resource });
  const refuse = (error) => send(res, 400, { error });
  if (form.resource !== `${base(req)}/${scenario}/mcp`) return refuse("invalid_target");
  if (form.grant_type === "authorization_code") {
    const code = codes.get(form.code);
    codes.delete(form.code);
    if (!code || code.scenario !== scenario || code.client_id !== clientId || code.redirect_uri !== form.redirect_uri) {
      return refuse("invalid_grant");
    }
    const challenge = crypto.createHash("sha256").update(form.code_verifier || "").digest("base64url");
    if (challenge !== code.code_challenge) return refuse("invalid_grant");
    return send(res, 200, issue(scenario, clientId));
  }
  if (form.grant_type === "refresh_token") {
    const known = refresh.get(form.refresh_token);
    if (revoked || !known || known.scenario !== scenario || known.client_id !== clientId) return refuse("invalid_grant");
    refresh.delete(form.refresh_token);
    return send(res, 200, issue(scenario, clientId));
  }
  return refuse("unsupported_grant_type");
}

async function register(req, res, scenario) {
  const body = JSON.parse((await read(req)) || "{}");
  seen.registrations.push({ scenario, ...body });
  if (!SCENARIOS[scenario].dcr) return send(res, 404, "no registration here");
  registered += 1;
  return send(res, 201, { client_id: `dcr-${registered}`, ...body });
}

http
  .createServer(async (req, res) => {
    const url = new URL(req.url, "http://localhost");
    const path = url.pathname;
    try {
      if (path === "/admin/state") return send(res, 200, seen);
      if (path === "/admin/expire" && req.method === "POST") {
        access.clear();
        return send(res, 200, { expired: true });
      }
      if (path === "/admin/revoke" && req.method === "POST") {
        access.clear();
        revoked = true;
        return send(res, 200, { revoked: true });
      }
      let match = path.match(/^\/\.well-known\/oauth-protected-resource\/(\w+)\/mcp$/);
      if (match && SCENARIOS[match[1]] && !SCENARIOS[match[1]].challenge) {
        const at = base(req);
        return send(res, 200, {
          resource: `${at}/${match[1]}/mcp`,
          authorization_servers: [`${at}/${match[1]}`],
          scopes_supported: ["files:read"],
        });
      }
      match = path.match(/^\/\.well-known\/oauth-authorization-server\/(\w+)$/);
      if (match && SCENARIOS[match[1]]) return send(res, 200, metadata(req, match[1]));
      match = path.match(/^\/(\w+)\/(mcp|prm|authorize|token|register|revoke)$/);
      if (!match || !SCENARIOS[match[1]]) return send(res, 404, "not found");
      const [, scenario, what] = match;
      switch (what) {
        case "mcp":
          if (req.method !== "POST") return send(res, 405, "POST only");
          return mcp(req, res, scenario, await read(req));
        case "prm": {
          if (!SCENARIOS[scenario].challenge) return send(res, 404, "not found");
          const at = base(req);
          return send(res, 200, {
            resource: `${at}/${scenario}/mcp`,
            authorization_servers: [`${at}/${scenario}`],
          });
        }
        case "authorize":
          return authorize(req, res, scenario, url);
        case "token":
          return token(req, res, scenario);
        case "register":
          return register(req, res, scenario);
        case "revoke":
          await read(req);
          return send(res, 200, "");
      }
    } catch (e) {
      send(res, 500, String(e));
    }
  })
  .listen(PORT, () => console.log(`mock OAuth on ${PORT}`));
