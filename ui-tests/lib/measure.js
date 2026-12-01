// The measurements of the specs for the audit's findings, kept where people and later tasks can
// read them: target/ui-tests/measure/<finding>-<project>.json on the host, and in the report.
import fs from 'node:fs';
import path from 'node:path';

const out = process.env.DMM_OUT ?? '/out';

/** Keep `data`, measured by the spec for `finding` in the current project. */
export async function keep(testInfo, finding, data) {
  const dir = path.join(out, 'measure');
  fs.mkdirSync(dir, { recursive: true });
  const body = JSON.stringify(data, null, 2);
  fs.writeFileSync(path.join(dir, `${finding}-${testInfo.project.name}.json`), `${body}\n`);
  await testInfo.attach(finding, { body, contentType: 'application/json' });
}

/** Where the screenshot of page `name` in `scheme` goes: shots/<project>/<light|dark>/<name>.png. */
export function shotPath(testInfo, scheme, name) {
  return path.join(out, 'shots', testInfo.project.name, scheme, `${name}.png`);
}
