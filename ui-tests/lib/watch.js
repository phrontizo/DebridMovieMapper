// What a page does wrong while it loads: console errors, script errors, requests that fail or
// answer 400 or more, and violations of the content security policy.

/**
 * Start recording what goes wrong on `page`, before it navigates. Returns the list the problems go
 * into, one sentence each. A URL that contains one of `allow` is not a problem: the household's
 * poster that fails on purpose.
 *
 * A violation of the policy is caught with the `securitypolicyviolation` event, which every engine
 * fires, from a script Playwright adds to each document before the page's own; the policy the app
 * sends is not changed for it.
 */
export async function watchPage(page, { allow = [] } = {}) {
  const problems = [];
  const allowed = (text) => allow.some((part) => text.includes(part));
  page.on('console', (msg) => {
    if (msg.type() !== 'error') return;
    if (allowed(msg.location()?.url ?? '') || allowed(msg.text())) return;
    problems.push(`console error: ${msg.text()}`);
  });
  page.on('pageerror', (err) => problems.push(`script error: ${err.message}`));
  page.on('requestfailed', (req) => {
    if (allowed(req.url())) return;
    problems.push(`request failed: ${req.method()} ${req.url()}: ${req.failure()?.errorText}`);
  });
  page.on('response', (resp) => {
    if (resp.status() < 400 || allowed(resp.url())) return;
    if (resp.request().isNavigationRequest()) return;
    problems.push(`request refused: ${resp.request().method()} ${resp.url()}: ${resp.status()}`);
  });
  await page.exposeBinding('dmmPolicyViolation', (_source, text) => {
    problems.push(`policy violation: ${text}`);
  });
  await page.addInitScript(() => {
    document.addEventListener('securitypolicyviolation', (event) => {
      window.dmmPolicyViolation(
        `${event.effectiveDirective} refused ${event.blockedURI || 'an inline source'}` +
          ` (${event.sourceFile || 'the page'}:${event.lineNumber})`,
      );
    });
  });
  return problems;
}
