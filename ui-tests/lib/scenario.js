// The scenarios the Rust test serves. Each is the real UI on a loopback port, over a store of its
// own, started by the control endpoint whose address is in DMM_CONTROL.

const control = process.env.DMM_CONTROL;

/** Start a fresh scenario, `household` or `setup`, and return what the control endpoint says of it. */
export async function start(name) {
  if (!control) {
    throw new Error(
      'DMM_CONTROL is not set: run the suite with `cargo test --lib ui::browser -- --ignored --show-output`.',
    );
  }
  const resp = await fetch(`${control}/scenario/${name}`, { method: 'POST' });
  if (!resp.ok) {
    throw new Error(`The control endpoint answered ${resp.status} for the scenario ${name}.`);
  }
  return resp.json();
}

/**
 * End scenario `s`, which the spec is done with: the control endpoint closes every port it opened
 * and frees what it holds. A spec that starts a scenario for each of many presses ends each one.
 */
export async function end(s) {
  const port = new URL(s.base).port;
  const resp = await fetch(`${control}/end/${port}`, { method: 'POST' });
  if (!resp.ok) throw new Error(`The control endpoint answered ${resp.status} to the end of the scenario on ${port}.`);
}

/**
 * A scenario for one spec file, started before the file's first test in each worker, so the file
 * starts from a known state whatever ran before it and in whichever project. The tests of a file
 * share it, so a test that changes a list changes a title no other test of the file looks at.
 */
export function scenario(test, name) {
  const s = {};
  test.beforeAll(async () => {
    Object.assign(s, await start(name));
  });
  return s;
}

/** Sign `who` (`admin` or `member`) in to `context` with the session the scenario made for them. */
export async function signIn(context, s, who) {
  await context.addCookies([
    {
      name: 'dmm_session',
      value: s.users[who].session,
      domain: new URL(s.base).hostname,
      path: '/ui',
      httpOnly: true,
      sameSite: 'Strict',
    },
  ]);
}

/** The address of `path` in scenario `s`. */
export function at(s, path) {
  return `${s.base}${path}`;
}
