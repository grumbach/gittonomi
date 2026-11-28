// ./run.sh's refusals and its handling of the mainnet wallet key, with no
// network and nothing built: run.sh runs from a copy of the scripts outside
// this checkout (no Cargo.toml above it), with HOME in a scratch folder and
// a `cargo` on PATH that only records how it was called, then fails. So a run
// that gets as far as the build stops there.
// Run: node --test tests/scripts/*.test.mjs
import { test, after } from 'node:test';
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { randomBytes } from 'node:crypto';
import { chmodSync, cpSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, statSync, writeFileSync } from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', '..');
const BASE = mkdtempSync(path.join(os.tmpdir(), 'gittonomi-run-sh-'));
const COPY = path.join(BASE, 'checkout');
const HOME = path.join(BASE, 'home');
const BIN = path.join(BASE, 'bin');
const CALLED = path.join(BASE, 'cargo-called');
let failed = false;

mkdirSync(COPY, { recursive: true });
cpSync(path.join(ROOT, 'run.sh'), path.join(COPY, 'run.sh'));
cpSync(path.join(ROOT, 'scripts'), path.join(COPY, 'scripts'), { recursive: true });
mkdirSync(HOME, { recursive: true });
mkdirSync(BIN, { recursive: true });
// The fake cargo: what it was given (arguments and environment), then a failure.
writeFileSync(path.join(BIN, 'cargo'), `#!/bin/sh\n{ echo "ARGS $*"; env; } > '${CALLED}'\necho 'fake cargo: no build in this test' >&2\nexit 1\n`);
chmodSync(path.join(BIN, 'cargo'), 0o755);

after(() => {
  if (failed || process.env.FORGE_POC_KEEP_TEST_DIRS) console.log(`test directory kept: ${BASE}`);
  else rmSync(BASE, { recursive: true, force: true });
});

const KEY_DIR = path.join(HOME, '.gittonomi');
const KEY_FILE = path.join(KEY_DIR, 'mainnet-wallet.key');
const hexKey = () => randomBytes(32).toString('hex');

/** ./run.sh (the copy) with `args`, stdin not a terminal. */
function runSh(args, env = {}) {
  rmSync(CALLED, { force: true });
  const r = spawnSync('bash', [path.join(COPY, 'run.sh'), ...args], {
    cwd: BASE,
    input: '',
    encoding: 'utf8',
    timeout: 60_000,
    env: {
      PATH: `${BIN}:${process.env.PATH}`,
      HOME,
      GIT_CONFIG_GLOBAL: path.join(HOME, '.gitconfig'),
      GIT_CONFIG_NOSYSTEM: '1',
      LANG: 'C',
      ...env,
    },
  });
  return { code: r.status, all: `${r.stdout}${r.stderr}`, cargo: existsSync(CALLED) ? readFileSync(CALLED, 'utf8') : null };
}

function check(name, fn) {
  test(name, (t) => {
    try {
      fn(t);
    } catch (e) {
      failed = true;
      throw e;
    }
  });
}

check('a key-like argument is refused, and not printed', () => {
  const key = hexKey();
  for (const args of [[key], ['--mainnet', key], ['--mainnet', `--key=0x${key}`]]) {
    const r = runSh(args);
    assert.equal(r.code, 1, r.all);
    assert.match(r.all, /looks like a private key \(not printed\)/);
    assert.ok(!r.all.includes(key), 'the key is not printed');
    assert.equal(r.cargo, null, 'nothing is built');
  }
  assert.ok(!existsSync(KEY_FILE));
});

check('a malformed SECRET_KEY is refused, not printed, and not kept', () => {
  const key = hexKey();
  for (const bad of ['abc', key.slice(0, 63), `${key}0`, 'z'.repeat(64), `0x${key.slice(0, 62)}zz`]) {
    const r = runSh(['--mainnet'], { SECRET_KEY: bad });
    assert.equal(r.code, 1, r.all);
    assert.match(r.all, /not a wallet's secret key/);
    assert.ok(!r.all.includes(bad), `${bad.length} characters: not printed`);
    assert.ok(!existsSync(KEY_FILE), 'not kept');
  }
});

check('SECRET_KEY is refused with --local, and with stop or status', () => {
  const key = hexKey();
  for (const [args, said] of [[['--local'], /SECRET_KEY is for --mainnet/], [['stop'], /only needed to start the mainnet forge/], [['status'], /only needed to start the mainnet forge/]]) {
    const r = runSh(args, { SECRET_KEY: key });
    assert.equal(r.code, 1, r.all);
    assert.match(r.all, said);
    assert.ok(!r.all.includes(key));
  }
  assert.ok(!existsSync(KEY_FILE));
});

check('with no --local or --mainnet and no terminal, it says how to choose', () => {
  const r = runSh([]);
  assert.equal(r.code, 1, r.all);
  assert.match(r.all, /say where to store: \.\/run\.sh --local or \.\/run\.sh --mainnet/);
});

check('--mainnet with no key kept and no terminal asks to run it in a terminal', () => {
  const r = runSh(['--mainnet']);
  assert.equal(r.code, 1, r.all);
  assert.match(r.all, /needs your wallet's secret key once/);
  assert.equal(r.cargo, null);
});

check('an unknown argument is refused with the usage', () => {
  const r = runSh(['--mainet']);
  assert.equal(r.code, 1, r.all);
  assert.match(r.all, /unknown argument: --mainet/);
  assert.match(r.all, /\.\/run\.sh --local/);
});

check('status and stop with nothing set up say so', () => {
  const s = runSh(['status']);
  assert.equal(s.code, 1, s.all);
  assert.match(s.all, /Nothing is set up yet/);
  const p = runSh(['stop']);
  assert.equal(p.code, 0, p.all);
  assert.match(p.all, /Nothing is set up yet/);
});

check('SECRET_KEY is kept in ~/.gittonomi (700/600), never printed or passed on; another wallet is then refused', () => {
  const key = hexKey();
  // As pasted: spaces, 0x and a trailing newline are accepted.
  const r = runSh(['--mainnet', '--no-browser'], { SECRET_KEY: ` 0x${key}\n` });
  assert.notEqual(r.code, 0, 'stops at the (fake) build');
  assert.match(r.all, /Your wallet's key is kept in .*mainnet-wallet\.key/);
  assert.ok(!r.all.includes(key), 'not printed');
  assert.equal(readFileSync(KEY_FILE, 'utf8'), `${key}\n`);
  assert.equal(statSync(KEY_DIR).mode & 0o777, 0o700);
  assert.equal(statSync(KEY_FILE).mode & 0o777, 0o600);
  // It went on to the build, started again without SECRET_KEY: the build's
  // process has neither the variable nor the key.
  assert.ok(r.cargo, 'reached the build');
  assert.ok(!/SECRET_KEY/.test(r.cargo), 'no SECRET_KEY in the environment of what run.sh starts');
  assert.ok(!r.cargo.includes(key), 'nor the key itself');
  // The same key again: accepted (it goes on to the build).
  const again = runSh(['--mainnet', '--no-browser'], { SECRET_KEY: key });
  assert.ok(again.cargo, again.all);
  assert.ok(!again.all.includes(key));
  // The same key pasted in upper case: the same wallet, accepted.
  const upper = runSh(['--mainnet', '--no-browser'], { SECRET_KEY: key.toUpperCase() });
  assert.ok(upper.cargo, upper.all);
  assert.ok(!upper.all.includes(key) && !upper.all.includes(key.toUpperCase()));
  assert.equal(readFileSync(KEY_FILE, 'utf8'), `${key}\n`);
  // Another wallet's key: refused, not printed, the kept one unchanged.
  const other = hexKey();
  const o = runSh(['--mainnet'], { SECRET_KEY: other });
  assert.equal(o.code, 1, o.all);
  assert.match(o.all, /already pays from another wallet/);
  assert.ok(!o.all.includes(other) && !o.all.includes(key));
  assert.equal(o.cargo, null, 'nothing is built');
  assert.equal(readFileSync(KEY_FILE, 'utf8'), `${key}\n`);
  // Kept, the key is not asked for again: --mainnet goes on with no SECRET_KEY.
  const kept = runSh(['--mainnet', '--no-browser']);
  assert.ok(kept.cargo, kept.all);
});
