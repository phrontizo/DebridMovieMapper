// Fix round 2 of task 7: every spec runs behind the proxy playwright.config.js gives the browsers,
// a closed port on loopback, with loopback let through, so that a request to any other address
// fails at once, before it leaves the machine. The one address asked for here is 192.0.2.1, in the
// range kept for documentation (RFC 5737), which no machine answers. A network may say at once
// that it cannot reach it, so the spec holds the refusal to the engine's own words for a proxy it
// cannot reach, and to coming at once. No other spec asks for an address off loopback.
import { test, expect } from '@playwright/test';

/** How long the browser is given to answer; a refusal comes long before. */
const GIVEN = 10_000;

/** What each engine says when its proxy cannot be reached, by the project's browser. */
const PROXY_REFUSED = {
  chromium: /net::ERR_PROXY_CONNECTION_FAILED/,
  firefox: /NS_ERROR_PROXY_CONNECTION_REFUSED/,
  webkit: /Could not connect to proxy server 127\.0\.0\.1/,
};

test('a request to an address off loopback is refused by the proxy at once, in every engine', async ({ page, browserName }, testInfo) => {
  const started = Date.now();
  const refusal = await page.goto('http://192.0.2.1/', { timeout: GIVEN }).then(
    () => null,
    (e) => e.message.split('\n')[0],
  );
  const ms = Date.now() - started;
  testInfo.annotations.push({ type: 'refused', description: `${refusal ?? 'not refused'} after ${ms} ms` });
  expect(refusal, 'the request was answered').not.toBeNull();
  expect(refusal).toMatch(PROXY_REFUSED[browserName]);
  expect(ms).toBeLessThan(GIVEN / 2);
});
