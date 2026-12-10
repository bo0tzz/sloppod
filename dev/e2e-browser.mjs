// The browser half of dev/e2e.sh's preview step (ADR 34): on a preview host, an app's service worker can't register,
// and a later login on that host still lands. Chromium treats `*.localhost` as loopback and a secure context, so
// service workers and the `Secure` `__Host-` login cookie work over plain http on the port-forward.
//
// Usage: node dev/e2e-browser.mjs <login URL> <login URL landing on /again> <port-forward port>
// It uses the UI's Playwright (`cd ui && npm ci && npx playwright install chromium`).
import { createRequire } from 'node:module';
import { fileURLToPath } from 'node:url';

const require = createRequire(fileURLToPath(new URL('../ui/package.json', import.meta.url)));
const { chromium } = require('@playwright/test');

const [first, second, port] = process.argv.slice(2);
if (!first || !second || !port) {
  console.error('usage: node dev/e2e-browser.mjs <login URL> <login URL> <port>');
  process.exit(2);
}
// The runtime names `https://<host>/…`; the port-forward serves it as http on `port`.
const local = (url) => {
  const u = new URL(url);
  u.protocol = 'http:';
  u.port = port;
  return u;
};
const fail = (why) => {
  throw new Error(why);
};

const browser = await chromium.launch();
try {
  const page = await browser.newPage();
  const login = async (url) => {
    const target = local(url);
    const landing = await page.goto(target.href);
    const landed = new URL(page.url());
    if (landed.host !== target.host || landed.pathname === '/_sloppod/auth') {
      fail(`the login didn't land: at ${page.url()}, ${landing?.status()}: ${await page.content()}`);
    }
    return { landed, body: (await page.textContent('body')) ?? '' };
  };

  const one = await login(first);
  if (!one.body.includes('e2e preview from')) fail(`the session's server wasn't reached: ${one.body}`);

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
  if (!registered.secure || !registered.supported) fail('the preview host isn\'t a secure context with service workers');
  if (!registered.script.includes('onfetch')) fail(`the session didn't serve its worker: ${registered.script}`);
  if (registered.registered) fail('a service worker registered on the preview host');
  if (!registered.error.includes('403')) fail(`registering failed, but not by the runtime's 403: ${registered.error}`);
  if (registered.registrations !== 0) fail(`${registered.registrations} service workers are registered`);

  const two = await login(second);
  const wanted = '/again';
  if (two.landed.pathname !== wanted) fail(`the second login landed on ${two.landed.pathname}, not ${wanted}`);
  if (!two.body.includes('e2e preview from')) fail(`the second login didn't reach the session's server: ${two.body}`);
  console.log('a later login landed on', two.landed.pathname);
} finally {
  await browser.close();
}
