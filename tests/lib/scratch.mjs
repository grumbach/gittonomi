// Disposable directories for the node:test files, under .poc/test-runs (as
// the Rust tests' `forge_archive::scratch`): removed once every test of the
// file has passed, kept when one failed (to be looked at), and always kept
// with FORGE_POC_KEEP_TEST_DIRS set. Importing this module registers
// node:test hooks: import it from node:test files only (web/tests,
// tests/scripts), not from the Gitea suites or the modules they load.
import { after, afterEach } from 'node:test';
import { mkdirSync, rmSync } from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', '..');
const made = [];
let failed = false;

afterEach((t) => {
  if (!t.passed) failed = true;
});

after(() => {
  if (failed || process.env.FORGE_POC_KEEP_TEST_DIRS) {
    for (const dir of made) console.log(`test directory kept: ${dir}`);
    return;
  }
  for (const dir of made) rmSync(dir, { recursive: true, force: true });
});

/** A new, empty directory `label-<pid>-<time>-<n>` under .poc/test-runs. */
export function scratchDir(label) {
  const dir = path.join(ROOT, '.poc', 'test-runs', `${label}-${process.pid}-${Date.now()}-${made.length}`);
  mkdirSync(dir, { recursive: true });
  made.push(dir);
  return dir;
}
