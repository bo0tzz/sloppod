// The browser half of dev/e2e.sh's preview step (ADR 34): on a preview host, an app's service worker can't register,
// and a later login on that host still lands. Chromium treats `*.localhost` as loopback and a secure context, so
// service workers and the `Secure` `__Host-` login cookie work over plain http on the port-forward.
//
// Usage: node dev/e2e-browser.mjs <the session's previews API URL> <the previews port-forward's port>
// It uses the UI's Playwright (`cd ui && npm ci && npx playwright install chromium`). Without it, or its Chromium, it
// says so and skips, unless SLOPPOD_E2E_BROWSER=1 (as in CI), which makes that a failure.
import { existsSync } from 'node:fs';
import { createRequire } from 'node:module';
import { fileURLToPath } from 'node:url';

const [previews, port] = process.argv.slice(2);
if (!previews || !port) {
  console.error('usage: node dev/e2e-browser.mjs <previews API URL> <port>');
  process.exit(2);
}
const fail = (why) => {
  throw new Error(why);
};
const required = process.env.SLOPPOD_E2E_BROWSER === '1';
const skip = (why) => {
  if (required) fail(`${why}, and SLOPPOD_E2E_BROWSER=1 requires the browser half`);
  console.log(`skipped the browser half: ${why} (cd ui && npm ci && npx playwright install chromium)`);
  process.exit(0);
};

let chromium;
try {
  const require = createRequire(fileURLToPath(new URL('../ui/package.json', import.meta.url)));
  ({ chromium } = require('@playwright/test'));
} catch {
  skip('no Playwright in ui/node_modules');
}
if (!existsSync(chromium.executablePath())) skip("Playwright's Chromium isn't installed");

// A login URL for `path`, minted just before it's used (tokens are short-lived). The runtime names
// `https://<host>/…`; the port-forward serves it as http on `port`.
const mint = async (path) => {
  const response = await fetch(previews, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ port: 8765, path }),
  });
  if (!response.ok) fail(`minting a login for ${path}: ${response.status} ${await response.text()}`);
  const url = new URL((await response.json()).url);
  url.protocol = 'http:';
  url.port = port;
  return url;
};

const browser = await chromium.launch();
try {
  const context = await browser.newContext();
  const page = await context.newPage();
  const login = async (path) => {
    const target = await mint(path);
    const landing = await page.goto(target.href);
    const landed = new URL(page.url());
    if (landed.host !== target.host || landed.pathname !== path) {
      fail(`the login for ${path} didn't land: at ${page.url()}, ${landing?.status()}: ${await page.content()}`);
    }
    const body = (await page.textContent('body')) ?? '';
    if (!body.includes('e2e preview from')) fail(`the login for ${path} didn't reach the session's server: ${body}`);
  };

  await login('/hello');

  // The session serves a valid worker script at /sw.js, so only the runtime's refusal makes registering fail.
  const registered = await page.evaluate(async () => {
    if (!window.isSecureContext || !navigator.serviceWorker) {
      return { secure: window.isSecureContext, supported: !!navigator.serviceWorker };
    }
    const script = await fetch('/sw.js').then((r) => r.text());
    try {
      await navigator.serviceWorker.register('/sw.js');
      return { secure: true, supported: true, script, registered: true };
    } catch (e) {
      const registrations = await navigator.serviceWorker.getRegistrations();
      return { secure: true, supported: true, script, error: String(e), registrations: registrations.length };
    }
  });
  console.log('registering a service worker:', JSON.stringify(registered));
  if (!registered.secure || !registered.supported) fail("the preview host isn't a secure context with service workers");
  if (!registered.script.includes('onfetch')) fail(`the session didn't serve its worker: ${registered.script}`);
  if (registered.registered) fail('a service worker registered on the preview host');
  if (!registered.error.includes('403')) fail(`registering failed, but not by the runtime's 403: ${registered.error}`);
  if (registered.registrations !== 0) fail(`${registered.registrations} service workers are registered`);

  // Without the first login's cookie, so the page it lands on shows that the second one gave a login of its own.
  await context.clearCookies({ name: '__Host-sloppod-preview' });
  await login('/again');
  console.log('a later login landed on /again');
} finally {
  await browser.close();
}
