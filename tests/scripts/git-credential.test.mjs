// scripts/git-credential.sh, the helper ./run.sh gives Git for one forge's
// address: what it answers, and that Git asks it for that address alone,
// ahead of any other helper. No network; a scratch HOME and Git config.
// Run: node --test tests/scripts/*.test.mjs
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { randomBytes } from 'node:crypto';
import { mkdirSync, writeFileSync } from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { scratchDir } from '../lib/scratch.mjs';

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', '..');
const HELPER = path.join(ROOT, 'scripts', 'git-credential.sh');

/** An instance folder as ./run.sh leaves it: forge.env and the push token. */
function instance(label, { user = 'forge-admin', token = randomBytes(20).toString('hex'), withUser = true } = {}) {
  const home = path.join(scratchDir(label), 'forge');
  mkdirSync(path.join(home, 'secrets'), { recursive: true });
  writeFileSync(path.join(home, 'forge.env'), `AF_GITEA_PORT=3300\n${withUser ? `AF_ADMIN_USER='${user}'\n` : ''}`);
  if (token !== null) writeFileSync(path.join(home, 'secrets', 'push-token'), `${token}\n`, { mode: 0o600 });
  return { home, token, user };
}

const helper = (args, input = 'protocol=http\nhost=127.0.0.1:3300\n\n') => spawnSync('bash', [HELPER, ...args], { input, encoding: 'utf8' });

test('get answers with the admin and its push token; store and erase do nothing', () => {
  const i = instance('cred-get', { user: 'ops-admin' });
  const g = helper([i.home, 'get']);
  assert.equal(g.status, 0, g.stderr);
  assert.equal(g.stdout, `username=ops-admin\npassword=${i.token}\n`);
  for (const action of ['store', 'erase']) {
    const r = helper([i.home, action], `protocol=http\nhost=127.0.0.1:3300\nusername=x\npassword=y\n\n`);
    assert.equal(r.status, 0, r.stderr);
    assert.equal(r.stdout, '');
  }
});

test('with no admin named in forge.env, the user is forge-admin', () => {
  const i = instance('cred-default', { withUser: false });
  assert.equal(helper([i.home, 'get']).stdout, `username=forge-admin\npassword=${i.token}\n`);
});

test('without a push token (or an instance), it answers nothing and lets Git go on', () => {
  const i = instance('cred-none', { token: null });
  for (const args of [[i.home, 'get'], [path.join(i.home, 'missing'), 'get'], ['', 'get'], []]) {
    const r = helper(args);
    assert.equal(r.status, 0, r.stderr);
    assert.equal(r.stdout, '');
  }
});

test("Git asks it for the forge's address only, ahead of the user's own helper", () => {
  const i = instance('cred-git');
  const dir = scratchDir('cred-git-home');
  const config = path.join(dir, 'gitconfig');
  const forge = 'http://127.0.0.1:3300';
  // The user's own helper first (as in a real ~/.gitconfig), then what
  // ./run.sh adds: an empty entry for the forge (no other helper answers for
  // it), then this helper.
  writeFileSync(config, [
    '[credential]',
    '\thelper = "!f() { echo username=someone-else; echo password=their-password; }; f"',
    `[credential "${forge}"]`,
    '\thelper = ""',
    `\thelper = "!\\"${HELPER}\\" \\"${i.home}\\""`,
    '',
  ].join('\n'));
  const fill = (url) => spawnSync('git', ['credential', 'fill'], {
    input: `url=${url}\n\n`,
    encoding: 'utf8',
    env: { PATH: process.env.PATH, HOME: dir, GIT_CONFIG_GLOBAL: config, GIT_CONFIG_NOSYSTEM: '1', GIT_TERMINAL_PROMPT: '0' },
  });
  const ours = fill(`${forge}/forge-admin/demo.git`);
  assert.equal(ours.status, 0, ours.stderr);
  assert.match(ours.stdout, /^username=forge-admin$/m);
  assert.ok(ours.stdout.includes(`password=${i.token}\n`));
  // Another address gets the user's helper, never the forge's token.
  const other = fill('http://127.0.0.1:9999/x/y.git');
  assert.equal(other.status, 0, other.stderr);
  assert.match(other.stdout, /^username=someone-else$/m);
  assert.ok(!other.stdout.includes(i.token));
});
