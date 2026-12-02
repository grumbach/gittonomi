// A fresh instance of the product stack (Gitea + archiver + local Autonomi
// devnet, scripts/forge.sh) for one test run, with helpers for its APIs.
// Used by the Gitea suites in this folder.

import { execFileSync, spawnSync } from 'node:child_process';
import { existsSync, mkdirSync, readFileSync, renameSync, rmSync } from 'node:fs';
import { createServer } from 'node:net';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

export const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', '..', '..');

/** The caller's environment without its AF_* and POC_* settings (an
 * instance's own come from it; FORGE_POC_KEEP_TEST_DIRS stays). */
function callerEnv() {
  const env = { ...process.env };
  for (const k of Object.keys(env)) if (k.startsWith('AF_') || k.startsWith('POC_')) delete env[k];
  return env;
}
export const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
export const basic = (u, p) => `Basic ${Buffer.from(`${u}:${p}`).toString('base64')}`;
/** Test accounts (passwords meet the instance's policy: 12+, lower, upper, digit). */
export const USERS = { alice: 'Alice-pass-12345', bob: 'Bob-pass-123456', carol: 'Carol-pass-12345' };

/**
 * `fetch` that retries once when the connection fails: after a service
 * restart, a kept-alive connection to the old process fails on first use. A
 * read is retried on any failure; a write (anything but GET) only when the
 * request never reached a server (the socket was already closed, or nothing
 * listened), so it is never applied twice.
 */
export async function fetchRetry(url, opts) {
  try {
    return await fetch(url, opts);
  } catch (e) {
    const read = (opts?.method || 'GET').toUpperCase() === 'GET';
    const undelivered = ['UND_ERR_SOCKET', 'ECONNREFUSED'].includes(e?.cause?.code);
    if (!read && !undelivered) throw e;
    await sleep(500);
    return fetch(url, opts);
  }
}

export function freePort() {
  return new Promise((resolve, reject) => {
    const srv = createServer();
    srv.unref();
    srv.on('error', reject);
    srv.listen(0, '127.0.0.1', () => {
      const { port } = srv.address();
      srv.close(() => resolve(port));
    });
  });
}

/** PASS/FAIL lines and a summary; `done()` exits with the right code. */
export function checks() {
  const results = [];
  return {
    results,
    check(name, ok, detail = '') {
      results.push({ name, ok: !!ok });
      console.log(`${ok ? 'PASS' : 'FAIL'} ${name}${detail ? ` (${detail})` : ''}`);
      return !!ok;
    },
    failed: () => results.filter((r) => !r.ok).length,
  };
}

export class Instance {
  constructor(label) {
    this.home = path.join(ROOT, '.local', 'test-runs', `${label}-${Date.now()}-${process.pid}`);
    this.env = {};
  }

  /** `scripts/forge.sh` for this instance: its exit status and output. */
  forgeRun(...args) {
    return spawnSync('bash', [path.join(ROOT, 'scripts', 'forge.sh'), ...args], { encoding: 'utf8', env: { ...callerEnv(), ...this.env }, maxBuffer: 64 << 20 });
  }

  forge(...args) {
    const r = this.forgeRun(...args);
    if (r.status !== 0) throw new Error(`forge.sh ${args.join(' ')} failed:\n${(r.stderr || '').slice(-3000)}`);
    return r.stdout + r.stderr;
  }

  async start({ testHooks = true } = {}) {
    mkdirSync(this.home, { recursive: true });
    // Moved-aside copies (the restore proof's) go beside the instance, and
    // are removed with it after a passing run.
    this.aside = `${this.home}-aside`;
    Object.assign(this.env, {
      AF_HOME: this.home,
      AF_ASIDE_DIR: this.aside,
      AF_GITEA_PORT: String(await freePort()),
      AF_SSH_PORT: String(await freePort()),
      AF_ARCHIVER_PORT: String(await freePort()),
    });
    if (testHooks) this.env.AF_TEST_HOOKS = '1';
    this.gitea = `http://127.0.0.1:${this.env.AF_GITEA_PORT}`;
    this.archiver = `http://127.0.0.1:${this.env.AF_ARCHIVER_PORT}`;
    console.log(`instance ${this.home}`);
    this.forge('setup');
    this.forge('start');
    this.adminAuth = basic('forge-admin', readFileSync(path.join(this.home, 'secrets', 'admin-password'), 'utf8').trim());
  }

  /**
   * Stop everything; on success remove the instance (a test instance: its
   * devnet, Gitea and archiver state). Kept when the run failed, to be looked
   * at, when the stop failed (something of it may still run), and always with
   * FORGE_POC_KEEP_TEST_DIRS set. Returns whether the stop succeeded (a
   * failed stop fails the run).
   */
  finish(ok, keep = false) {
    let stopped = true;
    try {
      if (existsSync(path.join(this.home, 'forge.env'))) this.forge('stop', '--all');
    } catch (e) {
      stopped = false;
      console.log(`FAIL the instance's stop: ${e.message.slice(0, 300)}`);
    }
    if (ok && stopped && !keep && !process.env.FORGE_POC_KEEP_TEST_DIRS) {
      rmSync(this.home, { recursive: true, force: true });
      rmSync(this.aside, { recursive: true, force: true });
    } else {
      console.log(`instance kept at ${this.home} (moved-aside copies: ${this.aside})`);
    }
    return stopped;
  }

  /** Move the stopped instance's directory, as when its checkout is renamed. */
  relocate(to) {
    renameSync(this.home, to);
    this.home = to;
    this.env.AF_HOME = to;
  }

  cli(args) {
    return JSON.parse(execFileSync(path.join(this.home, 'bin', 'forge-cli'), args, { encoding: 'utf8', maxBuffer: 64 << 20 }).trim().split('\n').pop());
  }

  repoDir(full) {
    const [o, n] = full.toLowerCase().split('/');
    return path.join(this.home, 'gitea', 'data', 'repos', o, `${n}.git`);
  }

  async api(method, p, { auth = this.adminAuth, body } = {}) {
    const res = await fetchRetry(`${this.gitea}${p}`, { method, headers: { authorization: auth, 'content-type': 'application/json' }, body: body ? JSON.stringify(body) : undefined });
    const text = await res.text();
    let json = null;
    try {
      json = text ? JSON.parse(text) : null;
    } catch {
      json = text;
    }
    return { status: res.status, json };
  }

  async users(names = Object.keys(USERS)) {
    for (const u of names) {
      const r = await this.api('POST', '/api/v1/admin/users', { body: { username: u, email: `${u}@example.invalid`, password: USERS[u], must_change_password: false } });
      if (r.status !== 201) throw new Error(`user ${u}: ${r.status}`);
    }
  }

  async repo(owner, name, priv = false) {
    const r = await this.api('POST', '/api/v1/user/repos', { auth: basic(owner, USERS[owner]), body: { name, private: priv, default_branch: 'main' } });
    if (r.status !== 201) throw new Error(`repo ${owner}/${name}: ${r.status}`);
    return r.json;
  }

  async token(user, scopes = ['read:repository']) {
    const r = await this.api('POST', `/api/v1/users/${user}/tokens`, { auth: basic(user, USERS[user]), body: { name: `t-${Date.now()}-${Math.random()}`, scopes } });
    return r.json.sha1;
  }

  pushUrl(full, user) {
    return `${this.gitea.replace('http://', `http://${user}:${USERS[user]}@`)}/${full}.git`;
  }

  /** Archive status as `auth` sees it (anonymous by default). */
  async status(full, auth) {
    const r = await fetchRetry(`${this.archiver}/api/repos/${full}`, { headers: auth ? { authorization: auth } : {}, signal: AbortSignal.timeout(10_000) }).catch(() => null);
    return r?.ok ? r.json() : null;
  }

  async waitArchived(full, minVersion, auth, secs = 120) {
    // Wall-clock: each read is bounded too (status()).
    const end = Date.now() + secs * 1000;
    while (Date.now() < end) {
      const st = await this.status(full, auth);
      if (st && st.head_version >= minVersion && st.change_gen <= st.clean_gen && !st.last_error) return st;
      await sleep(1000);
    }
    throw new Error(`${full} not archived at v${minVersion} in ${secs} s`);
  }

  async manifest(full, auth) {
    const env = await (await fetchRetry(`${this.archiver}/api/repos/${full}/manifest`, { headers: auth ? { authorization: auth } : {} })).json();
    return JSON.parse(Buffer.from(env.payload_b64, 'base64'));
  }
}

export function git(cwd, args, env = {}) {
  return execFileSync('git', ['-c', 'credential.helper=', '-c', 'user.name=T', '-c', 'user.email=t@example.invalid', ...args], { cwd, encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'], env: { ...process.env, ...env } });
}

/**
 * A browser context signed in to the archive through Gitea (OAuth2 consent).
 * Uncaught errors of its page are added to `errors`, when given.
 */
export async function signedIn(inst, browser, user, query = '', errors = null) {
  const ctx = await browser.newContext();
  const page = await ctx.newPage();
  if (errors) page.on('pageerror', (e) => errors.push(`${user}: ${e.message}`));
  await page.goto(`${inst.archiver}/auth/login?return=/`);
  await page.fill('input[name="user_name"]', user);
  await page.fill('input[name="password"]', USERS[user]);
  await Promise.all([page.waitForNavigation(), page.click('form:has(input[name=user_name]) button[type=submit]')]);
  if (page.url().includes('/login/oauth/authorize')) {
    await Promise.all([page.waitForNavigation(), page.locator('#authorize-app, button[name=granted][value=true]').first().click()]);
  }
  await page.waitForURL(`${inst.archiver}/**`);
  await page.waitForFunction(() => window.__forgeReady === true);
  if (query) {
    await page.goto(`${inst.archiver}/${query}`);
    await page.waitForFunction(() => window.__forgeReady === true);
  }
  const session = await page.evaluate(() => window.__forge.state.session);
  if (!session) throw new Error(`${user}: no session after the forge sign-in`);
  return { ctx, page, session };
}
