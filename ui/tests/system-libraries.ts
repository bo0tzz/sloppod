import { existsSync, readFileSync } from 'node:fs';
import { setTimeout as sleep } from 'node:timers/promises';

// CI installs the browsers' system libraries in the background while the page builds (.github/actions/ui-deps); the
// tests wait here for that to finish, and fail if it did. Elsewhere there's nothing to wait for.
export default async function () {
  const at = process.env.SLOPPOD_SYSTEM_LIBRARIES;
  if (!at) return;
  while (!existsSync(`${at}.status`)) await sleep(500);
  if (readFileSync(`${at}.status`, 'utf8').trim() !== '0') {
    throw new Error(`installing the browser's system libraries failed:\n${readFileSync(`${at}.log`, 'utf8')}`);
  }
}
