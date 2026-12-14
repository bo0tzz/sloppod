import { existsSync } from 'node:fs';
import { defineConfig, devices } from '@playwright/test';

// Use the system Chromium when there is one, so no browser download is needed.
const executablePath = process.env.CHROMIUM_PATH ?? (existsSync('/usr/bin/chromium') ? '/usr/bin/chromium' : undefined);

export default defineConfig({
  testDir: 'tests',
  // Each worker runs its own mock runtime (tests/fixtures.ts). CI's runners have four cores and 16 GB; a session pod has
  // 4 GiB, and a browser holding the longest test histories takes over a gigabyte, so more than one worker there thrashes.
  workers: process.env.CI ? 4 : 1,
  // No retries: a test that fails sometimes is a test to fix, and a retry hides it.
  retries: 0,
  fullyParallel: true,
  globalSetup: './tests/system-libraries.ts',
  timeout: 45_000,
  expect: { timeout: 15_000 },
  reporter: [['list']],
  outputDir: 'test-results',
  use: {
    headless: true,
    launchOptions: { executablePath },
    trace: 'retain-on-failure',
  },
  projects: [
    { name: 'e2e', testMatch: 'e2e.spec.ts', use: { ...devices['Desktop Chrome'] } },
    // The scrolling tests again in Firefox, whose scroll and resize timing differ from Chromium's (the browser the
    // user reads the chat in), tagged `@scroll`, and the tests of what differs in Firefox otherwise (its PDF viewer in
    // the pane), tagged `@firefox`. Needs the browser's system libraries, so it runs in CI.
    {
      name: 'firefox',
      testMatch: 'e2e.spec.ts',
      grep: /@scroll|@firefox/,
      // Playwright's Firefox turns its PDF viewer off (pdf.js), which the pane shows a PDF in for Firefox users.
      use: { ...devices['Desktop Firefox'], launchOptions: { firefoxUserPrefs: { 'pdfjs.disabled': false } } },
    },
    // And a Firefox whose PDF viewer is off, which gets the new tab as other browsers do.
    {
      name: 'firefox-pdf-off',
      testMatch: 'e2e.spec.ts',
      grep: /@pdf-off/,
      use: { ...devices['Desktop Firefox'], launchOptions: { firefoxUserPrefs: { 'pdfjs.disabled': true } } },
    },
    { name: 'screenshots', testMatch: 'screenshots.spec.ts' },
  ],
});
