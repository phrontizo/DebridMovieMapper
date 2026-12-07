// The browser suite's configuration. It runs inside the suite's Docker image, started by the Rust
// test `ui::browser`, which serves the pages and passes the control endpoint's address in
// DMM_CONTROL. Everything the run writes goes under DMM_OUT, which is target/ui-tests on the host.
import os from 'node:os';
import { defineConfig, devices } from '@playwright/test';

const out = process.env.DMM_OUT ?? '/out';

// Six browsers at once on a machine of eight cores, two on a CI runner of four.
const workers = Math.min(6, Math.max(2, os.availableParallelism() - 2));

// The two desktops share one window size.
const desktop = { width: 1280, height: 800 };

export default defineConfig({
  testDir: './specs',
  outputDir: `${out}/results`,
  fullyParallel: true,
  forbidOnly: true,
  retries: 0,
  // The whole run may take no more than 45 minutes. On 7 December 2026 six workers on a machine of
  // eight cores ran it in 16 minutes, and two workers, as on a hosted runner, in 20 at that
  // machine's speed, which leaves room for a runner's cores to be about 2.3 times slower.
  globalTimeout: 45 * 60_000,
  // Once every test is over, the record of every control the walk pressed is joined into one file
  // a project, and the page for people, clickthrough.md, is written from them (lib/record.js).
  globalTeardown: './lib/record.js',
  workers,
  // The JSON report keeps the error of every test, also of one that failed as it was expected to.
  reporter: [
    ['list'],
    ['html', { outputFolder: `${out}/report`, open: 'never' }],
    ['json', { outputFile: `${out}/results.json` }],
  ],
  use: {
    trace: 'retain-on-failure',
    screenshot: 'only-on-failure',
    // Every browser sends what is not for loopback to a proxy on a closed port of loopback, so a
    // request to any other address fails at once, before it leaves the machine, in every spec;
    // the scenarios and their stubs, all on 127.0.0.1, are let through. specs/loopback.spec.js
    // shows it holds in each engine.
    proxy: { server: 'http://127.0.0.1:9', bypass: '127.0.0.1,localhost' },
  },
  projects: [
    { name: 'chromium', use: { ...devices['Desktop Chrome'], viewport: desktop } },
    { name: 'firefox', use: { ...devices['Desktop Firefox'], viewport: desktop } },
    // WebKit with an iPhone's screen, the nearest thing to Safari on an iPhone.
    { name: 'iphone', use: { ...devices['iPhone 13'] } },
    // Chromium with an Android phone's screen, density, touch and user agent: the newest Pixel
    // profile this Playwright release has.
    { name: 'android', use: { ...devices['Pixel 10'] } },
  ],
});
