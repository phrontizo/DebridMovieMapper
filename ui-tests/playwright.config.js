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
  // The whole run may take no more than 45 minutes. Its tests add up to about 36, which six workers
  // on a machine of eight cores run in six and a half; a hosted runner's two workers need at least
  // 18 at that machine's speed, and its cores may be about two and a half times slower.
  globalTimeout: 45 * 60_000,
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
