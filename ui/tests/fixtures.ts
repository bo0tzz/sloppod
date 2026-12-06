import { spawn } from 'node:child_process';
import { test as base } from '@playwright/test';

export * from '@playwright/test';

/**
 * Each worker gets a mock runtime of its own: the mock keeps state between requests (its sessions, and one-shot
 * switches like `/_mock/drop-next-prompt`), so workers sharing one would trip over each other's tests.
 */
export const test = base.extend<object, { mockURL: string }>({
  mockURL: [
    async ({}, use) => {
      const mock = spawn('node', ['mock/server.mjs', '--port', '0', '--static', 'build', '--delay', '25'], {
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
