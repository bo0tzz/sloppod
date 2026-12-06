import { spawn } from 'node:child_process';
import { test as base } from '@playwright/test';

export * from '@playwright/test';

/**
 * Each worker gets a mock runtime of its own: the mock keeps state between requests (its sessions, and one-shot
 * switches like `/_mock/drop-next-prompt`), so workers sharing one would trip over each other's tests.
 */
export const test = base.extend<{ mockDelay: number; mockDelayApplied: void }, { mockURL: string }>({
  // The mock's pause between the events of a turn, in milliseconds: none, unless a test needs to act while a turn is
  // still streaming (`test.use({ mockDelay: 25 })`). Waiting on it would be most of a test's time.
  mockDelay: [0, { option: true }],
  mockDelayApplied: [
    async ({ mockDelay, mockURL }, use) => {
      if (mockDelay === 0) return use();
      await fetch(`${mockURL}/_mock/delay?ms=${mockDelay}`, { method: 'POST' });
      await use();
      await fetch(`${mockURL}/_mock/delay?ms=0`, { method: 'POST' });
    },
    { auto: true },
  ],
  mockURL: [
    async ({}, use) => {
      const mock = spawn('node', ['mock/server.mjs', '--port', '0', '--static', 'build', '--delay', '0'], {
        stdio: ['ignore', 'pipe', 'inherit'],
      });
      const url = await new Promise<string>((resolve, reject) => {
        let out = '';
        mock.stdout.setEncoding('utf8');
        mock.stdout.on('data', (chunk: string) => {
          out += chunk;
          const found = out.match(/on (http:\/\/localhost:\d+)/);
          if (found) resolve(found[1]);
        });
        mock.on('exit', (code) => reject(new Error(`the mock runtime exited (${code}) before listening:\n${out}`)));
      });
      await use(url);
      mock.kill();
    },
    { scope: 'worker' },
  ],
  baseURL: async ({ mockURL }, use) => use(mockURL),
});
