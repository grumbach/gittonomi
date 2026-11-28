#!/usr/bin/env node
// End-to-end acceptance of the local forge: the pinned real Gitea, the archiver
// sidecar and a local Autonomi devnet, driven through Gitea's REST API, its web
// login form, the git CLI over HTTP and SSH, and the archiver's HTTP API.
//
//   node tests/e2e/gitea/forge-e2e.mjs
//
// It creates a fresh instance in .local/test-runs/gitea-e2e-<timestamp>-<pid>/
// (random free ports), runs scripts/forge.sh setup + start, runs the checks
// (G1 identity, G2 repository lifecycle, G3 Git, G4 collaboration, G5 releases
// and search, G6 restore from Autonomi: the destructive prove-restore over every
// repository with history, private ones included, then the operator's restore
// of a missing renamed repository and a missing release attachment), stops
// everything (stop --all) and,
// only if every check passed, removes the instance (FORGE_POC_KEEP_TEST_DIRS
// keeps it). On a failure the instance is kept and its path printed.
//
// One line per check: PASS / FAIL (counted), INFO (not counted: observations).
// Exit status 1 on any FAIL.
//
// What prove-restore destroys (scripts/restore-proof.mjs): each archived
// repository's Git directory and its release attachments, plus disposable
// copies and caches (archive downloads, the code index, temporary files, the
// archiver's mirrors and caches). Repositories without history and issue or
// comment attachments are not archived and stay in place; G6 checks both.
import { randomBytes } from 'node:crypto';
import { cpSync, existsSync, mkdirSync, readFileSync, readdirSync, renameSync, rmSync, statSync, writeFileSync } from 'node:fs';
import os from 'node:os';
import { basename, dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { Archiver, Gitea, GitEnv, Jar, Ledger, freePorts, hex, isSettled, manifestRefs, refDiff, run, runSync, segmentTips, sha256, sleep } from './lib.mjs';

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), '..', '..', '..');
const FORGE_SH = join(ROOT, 'scripts', 'forge.sh');
const L = new Ledger();
const say = (m) => L.say(m);

const stamp = (() => {
  const d = new Date();
  const p = (n) => String(n).padStart(2, '0');
  return `${d.getFullYear()}${p(d.getMonth() + 1)}${p(d.getDate())}-${p(d.getHours())}${p(d.getMinutes())}${p(d.getSeconds())}`;
})();
const RUN = join(ROOT, '.local', 'test-runs', `gitea-e2e-${stamp}-${process.pid}`);
const HOME = join(RUN, 'forge');
const WORK = join(RUN, 'work');
const REPOS = join(HOME, 'gitea', 'data', 'repos');

// Unique words for the search checks (alphanumeric: one token for the indexers).
const WORDS = {
  pubCode: `e2eneedle${hex(5)}`,
  privCode: `e2esecret${hex(5)}`,
  pubIssue: `e2ewombat${hex(5)}`,
  privIssue: `e2equokka${hex(5)}`,
};
const pw = (name) => `${name[0].toUpperCase()}${name.slice(1)}Pw${hex(5)}9`;
const U = { alice: { user: 'alice', pass: pw('alice') }, bob: { user: 'bob', pass: pw('bob') }, carol: { user: 'carol', pass: pw('carol') } };

let PORTS = null;
let FENV = null;
let ADMIN = null;
let G = null;
let A = null;
let GE = null;
let archAuth = null; // alice's forge token, used for archiver reads
let startAttempted = false;
let stopped = false;
const S = {}; // state shared between sections

const tailOf = (s, n = 2) => String(s || '').trim().split('\n').filter(Boolean).slice(-n).join(' | ');
const remoteSaid = (s) => String(s || '').split('\n').filter((l) => l.startsWith('remote:')).map((l) => l.replace(/^remote:\s*/, '').trim()).filter(Boolean).join(' | ');

// ------------------------------------------------------------- instance

/** scripts/forge.sh with this instance's environment. */
const forge = (args, opts = {}) => run('bash', [FORGE_SH, ...args], { env: FENV, cwd: ROOT, ...opts });

function instanceEnv() {
  const env = { ...process.env };
  for (const k of Object.keys(env)) if (k.startsWith('AF_') || k.startsWith('POC_')) delete env[k];
  return {
    ...env,
    AF_HOME: HOME,
    AF_ASIDE_DIR: join(RUN, 'aside'),
    AF_GITEA_PORT: String(PORTS.gitea),
    AF_SSH_PORT: String(PORTS.ssh),
    AF_ARCHIVER_PORT: String(PORTS.archiver),
    AF_DEVNET_NODES: '25',
    // Pull-request heads alone wait 20 s for a batch (an hour by default).
    AF_PULL_BATCH_SECS: '20',
  };
}

const forgeEnvFile = () => Object.fromEntries(readFileSync(join(HOME, 'forge.env'), 'utf8').split('\n').filter((l) => /^[A-Z_]+=/.test(l)).map((l) => [l.slice(0, l.indexOf('=')), l.slice(l.indexOf('=') + 1)]));

function devnetPgid() {
  try {
    return readFileSync(join(HOME, 'autonomi', 'devnet', 'pgid'), 'utf8').trim();
  } catch {
    return '';
  }
}

/** Processes of this instance: command line naming AF_HOME, or in the devnet's process group. */
function ourProcesses(pgid) {
  const r = runSync('ps', ['-axo', 'pid=,pgid=,command=']);
  return r.out.split('\n').map((l) => l.trim()).filter(Boolean).filter((l) => {
    const [pid, g, ...cmd] = l.split(/\s+/);
    if (Number(pid) === process.pid) return false;
    return cmd.join(' ').includes(HOME) || (pgid && g === pgid);
  });
}

async function stopInstance() {
  if (stopped || !startAttempted) return;
  stopped = true;
  const pgid = devnetPgid();
  say('stopping the instance (scripts/forge.sh stop --all)');
  const r = await forge(['stop', '--all'], { timeoutMs: 180000 });
  if (r.code !== 0) say(`stop --all exited ${r.code}: ${tailOf(r.all, 4)}`);
  let left = ourProcesses(pgid);
  for (let i = 0; i < 10 && left.length; i++) {
    await sleep(1000);
    left = ourProcesses(pgid);
  }
  L.check('S9.1', 'no process of this instance is left running after stop --all', left.length === 0, left.join(' || '));
}

function stopInstanceSync() {
  if (stopped || !startAttempted) return;
  stopped = true;
  console.error(`stopping the instance after an interruption: ${HOME}`);
  runSync('bash', [FORGE_SH, 'stop', '--all'], { env: FENV, cwd: ROOT });
}

// ---------------------------------------------------------------- helpers

const httpUrl = (u, full) => (u ? `http://${encodeURIComponent(u.user)}:${encodeURIComponent(u.pass)}@127.0.0.1:${PORTS.gitea}/${full}.git` : `http://127.0.0.1:${PORTS.gitea}/${full}.git`);
const adminUrl = (full) => httpUrl(ADMIN, full);

function sh(dir, args, env) {
  return GE.git(args, { cwd: dir, env });
}

function rev(dir, r) {
  return sh(dir, ['rev-parse', r]).out.trim();
}

function initDir(name) {
  const dir = join(WORK, name);
  mkdirSync(dir, { recursive: true });
  sh(dir, ['init', '-q', '-b', 'main']);
  return dir;
}

function commitFile(dir, file, content, msg) {
  mkdirSync(dirname(join(dir, file)), { recursive: true });
  writeFileSync(join(dir, file), content);
  sh(dir, ['add', file]);
  const r = sh(dir, ['commit', '-qm', msg]);
  if (r.code !== 0) throw new Error(`commit in ${dir} failed: ${r.err}`);
  return rev(dir, 'HEAD');
}

function push(dir, url, specs, extra = [], env) {
  return sh(dir, ['push', ...extra, url, ...specs], env);
}

async function createRepo(owner, name, priv, auth) {
  const path = owner === auth.user ? '/user/repos' : `/orgs/${owner}/repos`;
  const r = await G.api('POST', path, { auth, json: { name, private: priv, auto_init: false } });
  if (r.status !== 201) throw new Error(`creating ${owner}/${name}: ${r.status} ${r.text.slice(0, 200)}`);
  return r.data;
}

const remoteRef = (full, name) => GE.lsRemote(adminUrl(full)).refs.get(name);

async function waitSettled(full, { timeoutMs = 180000, minVersion = 0, auth = archAuth } = {}) {
  const t0 = Date.now();
  let st = null;
  while (Date.now() - t0 < timeoutMs) {
    const r = await A.status(full, auth);
    st = r.data;
    if (r.status === 200 && isSettled(st) && st.head_version >= minVersion) return { ok: true, st, waited: Date.now() - t0 };
    await sleep(1000);
  }
  return { ok: false, st, waited: Date.now() - t0 };
}

/** Wait until the archive is clean and its manifest refs equal `git ls-remote` (and `extra(manifest)`). */
async function waitArchivedRefs(full, { timeoutMs = 120000, auth = archAuth, extra = () => true } = {}) {
  const t0 = Date.now();
  let last = { diff: ['never read'] };
  while (Date.now() - t0 < timeoutMs) {
    const sr = await A.status(full, auth);
    const st = sr.data;
    const ls = GE.lsRemote(adminUrl(full), { keepRetained: false });
    const m = isSettled(st) ? await A.manifest(full, auth) : null;
    const diff = m ? refDiff(ls.refs, manifestRefs(m), 'gitea', 'archive') : [`not settled (status ${sr.status}: change_gen=${st?.change_gen} clean_gen=${st?.clean_gen} last_error=${st?.last_error})`];
    last = { st, m, ls: ls.refs, diff };
    if (m && ls.ok && diff.length === 0 && extra(m)) return { ok: true, ...last, waited: Date.now() - t0 };
    await sleep(2000);
  }
  return { ok: false, ...last, waited: Date.now() - t0 };
}

async function waitFor(fn, timeoutMs, stepMs = 1000) {
  const t0 = Date.now();
  let v;
  while (Date.now() - t0 < timeoutMs) {
    v = await fn();
    if (v) return v;
    await sleep(stepMs);
  }
  return v;
}

function cards() {
  const dir = join(HOME, 'archiver', 'recovery');
  const out = new Map();
  if (!existsSync(dir)) return out;
  for (const f of readdirSync(dir).filter((n) => n.endsWith('.json'))) {
    try {
      const c = JSON.parse(readFileSync(join(dir, f), 'utf8'));
      out.set(c.forge_repo_id, { ...c, file: join(dir, f) });
    } catch {
      // a card being written
    }
  }
  return out;
}

/** How many reservations the archiver ever made (its AUTOINCREMENT
 * counter: settled reservations are deleted, the counter never goes back). */
async function reservationsMade() {
  try {
    const { DatabaseSync } = await import('node:sqlite');
    const db = new DatabaseSync(join(HOME, 'archiver', 'archive.db'), { readOnly: true });
    try {
      return db.prepare("SELECT seq FROM sqlite_sequence WHERE name = 'reservations'").get()?.seq ?? 0;
    } finally {
      db.close();
    }
  } catch {
    return -1;
  }
}

async function archiveRow(aid) {
  try {
    const { DatabaseSync } = await import('node:sqlite');
    const db = new DatabaseSync(join(HOME, 'archiver', 'archive.db'), { readOnly: true });
    try {
      return db.prepare('SELECT state, last_error, head_version, visibility, full_name FROM archives WHERE archive_id = ?').get(aid) || null;
    } finally {
      db.close();
    }
  } catch (e) {
    return { error: e.message };
  }
}

function inventory(dir) {
  const r = runSync(join(HOME, 'bin', 'forge-cli'), ['inventory', '--repo', dir]);
  if (r.code !== 0) return { error: tailOf(r.err, 3) };
  try {
    const j = JSON.parse(r.out.trim().split('\n').pop());
    return { refs: j.refs, head: j.head, retained: j.retained, history_count: j.history_count, history_sha256: j.history_sha256 };
  } catch (e) {
    return { error: e.message };
  }
}

async function download(url, auth) {
  const headers = auth ? { authorization: `Basic ${Buffer.from(`${auth.user}:${auth.pass}`).toString('base64')}` } : {};
  try {
    const res = await fetch(url, { headers, redirect: 'follow', signal: AbortSignal.timeout(60000) });
    return { status: res.status, bytes: Buffer.from(await res.arrayBuffer()) };
  } catch (e) {
    return { status: 0, bytes: Buffer.alloc(0), error: e.message };
  }
}

const unescapeHtml = (s) => s.replace(/&quot;/g, '"').replace(/&#39;/g, "'").replace(/&lt;/g, '<').replace(/&gt;/g, '>').replace(/&amp;/g, '&');

/** The form posting to `actionPart` in `html`: its action and its named inputs. */
function formFields(html, actionPart) {
  const forms = html.match(/<form\b[\s\S]*?<\/form>/gi) || [];
  const f = forms.find((x) => (x.match(/action="([^"]*)"/i)?.[1] || '').includes(actionPart));
  if (!f) return null;
  const fields = {};
  for (const tag of f.match(/<input\b[^>]*>/gi) || []) {
    const name = tag.match(/\bname="([^"]*)"/i)?.[1];
    if (name) fields[name] = unescapeHtml(tag.match(/\bvalue="([^"]*)"/i)?.[1] || '');
  }
  return { action: unescapeHtml(f.match(/action="([^"]*)"/i)[1]), fields };
}

/**
 * Sign in to the archiver the way its web page does: Gitea web login, the
 * archiver's /auth/login (binds the sign-in to this "browser" with its
 * af_signin cookie), Gitea's OAuth2 consent (granted), the archiver's
 * callback, then POST /auth/claim with the one-use handoff code from the
 * redirect's fragment. `foreign: true` plays another browser at the callback
 * (no archiver cookie) and returns its answer instead.
 */
async function archiverSignIn(u, { foreign = false } = {}) {
  const steps = [];
  const s = await G.login(u.user, u.pass);
  if (!s.ok) return { error: `Gitea login ${s.status}` };
  const ajar = new Jar();
  const start = await G.web('GET', `${A.origin}/auth/login`, { jar: ajar });
  const authorize = start.location || '';
  steps.push(`/auth/login ${start.status}`);
  if (!authorize.startsWith(`${G.origin}/login/oauth/authorize`)) return { error: `archiver /auth/login ${start.status} -> ${authorize}`, steps: steps.join(' > ') };
  let r = await G.web('GET', authorize, { jar: s.jar });
  steps.push(`authorize ${r.status}`);
  if (r.status === 200) {
    const f = formFields(r.text, '/login/oauth/grant');
    if (!f) return { error: 'no consent form on the authorize page', steps: steps.join(' > ') };
    r = await G.web('POST', f.action, { jar: s.jar, form: { ...f.fields, granted: 'true' } });
    steps.push(`grant ${r.status}`);
  }
  const cb = r.location || '';
  if (!cb.startsWith(`${A.origin}/auth/callback`)) return { error: `no callback redirect (${r.status} -> ${cb})`, steps: steps.join(' > ') };
  const back = await G.web('GET', cb, { jar: foreign ? new Jar() : ajar });
  steps.push(`callback ${back.status}`);
  if (foreign) return { status: back.status, text: back.text, steps: steps.join(' > ') };
  const frag = new URLSearchParams((back.location || '').split('#')[1] || '');
  // The session never travels in a URL: the callback gives a one-time code
  // that the page exchanges (POST /auth/claim).
  if (frag.has('session')) return { error: 'the callback put a session in the URL fragment', steps: steps.join(' > ') };
  const code = frag.get('signin');
  if (!code) return { error: `callback ${back.status} -> ${back.location} ${back.text.slice(0, 120)}`, steps: steps.join(' > ') };
  const cl = await fetch(`${A.origin}/auth/claim`, { method: 'POST', headers: { 'content-type': 'application/json', cookie: ajar.header() }, body: JSON.stringify({ code }) });
  const cj = await cl.json().catch(() => ({}));
  steps.push(`claim ${cl.status}`);
  return { session: cj.session, login: cj.login, steps: steps.join(' > '), error: cj.session ? undefined : `claim ${cl.status} ${JSON.stringify(cj).slice(0, 120)}` };
}

const giteaDir = (full) => {
  const [o, n] = full.split('/');
  return join(REPOS, o.toLowerCase(), `${n.toLowerCase()}.git`);
};

/** Run a section; an exception is a FAIL of that section, the suite goes on. */
async function section(id, title, fn) {
  say(`---- ${id} ${title}`);
  try {
    await fn();
  } catch (e) {
    L.check(`${id}.x`, `${title}: the section ran to its end`, false, e.stack || e.message);
  }
}

// ---------------------------------------------------------------- S0

async function s0() {
  mkdirSync(WORK, { recursive: true });
  const [gitea, ssh, archiver] = await freePorts(3);
  PORTS = { gitea, ssh, archiver };
  FENV = instanceEnv();
  say(`instance ${HOME} (gitea ${gitea}, ssh ${ssh}, archiver ${archiver})`);
  const setup = await forge(['setup'], { timeoutMs: 15 * 60000 });
  if (!L.check('S0.1', 'scripts/forge.sh setup creates the instance', setup.code === 0 && existsSync(join(HOME, 'secrets', 'service-token')), tailOf(setup.all, 3))) throw new Error('setup failed');
  startAttempted = true;
  const start = await forge(['start'], { timeoutMs: 15 * 60000 });
  const health = await fetch(`http://127.0.0.1:${gitea}/api/healthz`).then((r) => r.status).catch(() => 0);
  const info = await fetch(`http://127.0.0.1:${archiver}/api/info`).then((r) => r.json()).catch(() => null);
  if (!L.check('S0.2', 'scripts/forge.sh start brings up the devnet, Gitea and the archiver', start.code === 0 && health === 200 && info?.forge_origin === `http://127.0.0.1:${gitea}`, `${tailOf(start.all, 2)}; healthz=${health}; archiver forge_origin=${info?.forge_origin}`)) throw new Error('start failed');
  ADMIN = { user: forgeEnvFile().AF_ADMIN_USER || 'forge-admin', pass: readFileSync(join(HOME, 'secrets', 'admin-password'), 'utf8').trim() };
  G = new Gitea(`http://127.0.0.1:${gitea}`);
  A = new Archiver(`http://127.0.0.1:${archiver}`);
  GE = new GitEnv(join(WORK, 'home'));
  const ver = await G.api('GET', '/version');
  L.info('S0.3', 'versions', `Gitea ${ver.data?.version}; git ${runSync('git', ['--version']).out.trim()}; node ${process.version}`);
}

// ---------------------------------------------------------------- G1

async function g1() {
  const made = [];
  for (const n of ['alice', 'bob', 'carol']) {
    const r = await G.api('POST', '/admin/users', { auth: ADMIN, json: { username: n, email: `${n}@example.invalid`, password: U[n].pass, must_change_password: false } });
    made.push(`${n}=${r.status}`);
  }
  if (!L.check('G1.1', 'the admin creates the users alice, bob and carol', made.every((s) => s.endsWith('=201')), made.join(' '))) throw new Error('users not created');
  const noUpper = await G.api('POST', '/admin/users', { auth: ADMIN, json: { username: 'weakling', email: 'weakling@example.invalid', password: 'alllowercase1234', must_change_password: false } });
  const short = await G.api('POST', '/admin/users', { auth: ADMIN, json: { username: 'weakling', email: 'weakling@example.invalid', password: 'Sh0rtPw1', must_change_password: false } });
  const weakGone = (await G.api('GET', '/users/weakling', { auth: ADMIN })).status === 404;
  L.check('G1.2', 'passwords below the policy (12 characters, lower+upper+digit) are refused', noUpper.status === 400 && short.status === 400 && weakGone, `no upper case: ${noUpper.status} ${noUpper.data?.message}; 8 characters: ${short.status} ${short.data?.message}`);
  const mallory = await G.api('POST', '/admin/users', { auth: U.alice, json: { username: 'mallory', email: 'mallory@example.invalid', password: pw('mallory'), must_change_password: false } });
  L.check('G1.3', 'a non-admin cannot create accounts', mallory.status === 403, `${mallory.status} ${mallory.data?.message || ''}`);
  const wrong = await G.api('GET', '/user', { auth: { user: 'alice', pass: `x${U.alice.pass}` } });
  L.check('G1.4', 'a wrong password is refused (API, basic auth)', wrong.status === 401, `${wrong.status} ${wrong.data?.message || ''}`);
  const right = await G.api('GET', '/user', { auth: U.alice });
  L.check('G1.5', 'the right password authenticates alice (API)', right.status === 200 && right.data?.login === 'alice', `${right.status} ${right.data?.login}`);
  // G1.5b Account recovery with Gitea's own commands (OPERATIONS, Accounts): a
  // new admin with a random password, then a password reset; the account is
  // removed afterwards.
  {
    const lock = readFileSync(join(ROOT, 'scripts', 'gitea.lock'), 'utf8');
    const ver = lock.split('\n').find((l) => l.startsWith('version '))?.split(' ')[1]?.trim();
    const gbin = join(ROOT, '.local', 'tools', `gitea-${ver}`, 'gitea');
    const gcli = (args) => run(gbin, ['--config', join(HOME, 'gitea', 'custom', 'conf', 'app.ini'), '--work-path', join(HOME, 'gitea'), ...args], { env: FENV, cwd: join(HOME, 'gitea'), timeoutMs: 60000 });
    const made = await gcli(['admin', 'user', 'create', '--admin', '--username', 'rescue-admin', '--email', 'rescue-admin@example.invalid', '--random-password', '--must-change-password=false']);
    const random = /random password is '([^']+)'/.exec(`${made.out}\n${made.err}`)?.[1] || '';
    const asNew = await G.api('GET', '/user', { auth: { user: 'rescue-admin', pass: random } });
    const fresh = `Rescue${randomBytes(6).toString('hex')}9`;
    const reset = await gcli(['admin', 'user', 'change-password', '--username', 'rescue-admin', '--password', fresh, '--must-change-password=false']);
    const oldGone = (await G.api('GET', '/user', { auth: { user: 'rescue-admin', pass: random } })).status === 401;
    const asReset = await G.api('GET', '/user', { auth: { user: 'rescue-admin', pass: fresh } });
    const removed = await G.api('DELETE', '/admin/users/rescue-admin', { auth: ADMIN });
    L.check('G1.5b', "account recovery with Gitea's commands: a new admin with a random password, then a password reset (old one refused)", made.code === 0 && random !== '' && asNew.status === 200 && asNew.data?.is_admin === true && reset.code === 0 && oldGone && asReset.status === 200 && removed.status === 204, `create ${made.code} (password ${random ? 'printed' : 'NOT printed'}) -> ${asNew.status} admin=${asNew.data?.is_admin}; reset ${reset.code} -> old refused ${oldGone}, new ${asReset.status}; removed ${removed.status}; ${tailOf(`${made.err}${reset.err}`, 2)}`);
  }

  // Tokens.
  const t1 = await G.api('POST', '/users/alice/tokens', { auth: U.alice, json: { name: 'e2e-read', scopes: ['read:user', 'read:repository'] } });
  const tok = t1.data?.sha1;
  const who = tok ? await G.api('GET', '/user', { auth: { token: tok } }) : { status: 0 };
  L.check('G1.6', 'a scoped token (read:user, read:repository) authenticates alice', t1.status === 201 && who.status === 200 && who.data?.login === 'alice', `create ${t1.status}, GET /user ${who.status}`);
  const beyond = tok ? await G.api('POST', '/user/repos', { auth: { token: tok }, json: { name: 'token-scope-probe' } }) : { status: 0 };
  const probe = await G.api('GET', '/repos/alice/token-scope-probe', { auth: U.alice });
  L.check('G1.7', 'the scoped token cannot act beyond its scopes (create a repository: 403)', beyond.status === 403 && probe.status === 404, `${beyond.status} ${beyond.data?.message || ''}`);
  const t0 = await G.api('POST', '/users/alice/tokens', { auth: U.alice, json: { name: 'e2e-unscoped', scopes: [] } });
  let unscoped = t0.status >= 400 && t0.status < 500;
  let unscopedDetail = `create ${t0.status} ${t0.data?.message || ''}`;
  if (t0.status === 201) {
    const w = await G.api('GET', '/user', { auth: { token: t0.data.sha1 } });
    unscoped = w.status !== 200;
    unscopedDetail += `; GET /user with it: ${w.status}`;
  }
  L.check('G1.8', 'an unscoped token is refused', unscoped, unscopedDetail);
  const del = await G.api('DELETE', `/users/alice/tokens/${t1.data?.id}`, { auth: U.alice });
  const afterDel = tok ? await G.api('GET', '/user', { auth: { token: tok } }) : { status: 0 };
  L.check('G1.9', 'a revoked token stops working', del.status === 204 && afterDel.status === 401, `delete ${del.status}, then GET /user ${afterDel.status}`);

  // Web sign-in through the login form, cookie session, logout.
  const bad = await G.login('alice', `x${U.alice.pass}`);
  const badSettings = await G.web('GET', '/user/settings', { jar: bad.jar });
  L.check('G1.10', 'web login with a wrong password is refused (no session)', bad.status === 200 && badSettings.status === 303, `login POST ${bad.status}; /user/settings ${badSettings.status} -> ${badSettings.location}`);
  const s = await G.login('alice', U.alice.pass);
  const settings = await G.web('GET', '/user/settings', { jar: s.jar });
  const after = s.jar.get('af_gitea_session');
  L.check('G1.11', 'web login through the form: the session cookie (new at login) opens /user/settings', s.ok && settings.status === 200 && !!after && after !== s.before && /alice/.test(settings.text), `login POST ${s.status} -> /; settings ${settings.status}; cookie rotated: ${after !== s.before}`);
  const cs = await G.web('POST', '/user/settings', { jar: s.jar, form: { name: 'alice', full_name: 'Evil Cross Site' }, headers: { 'sec-fetch-site': 'cross-site', origin: 'https://evil.example' } });
  const fullName = (await G.api('GET', '/user', { auth: U.alice })).data?.full_name;
  L.check('G1.12', 'a cross-site form POST carrying the session cookie is refused', cs.status === 403 && fullName !== 'Evil Cross Site', `${cs.status}; full_name now "${fullName}"`);
  const old = s.jar.clone();
  const lo = await G.web('GET', '/user/logout', { jar: s.jar });
  const replay = await G.web('GET', '/user/settings', { jar: old });
  L.check('G1.13', 'logout ends the session: the old cookie no longer opens /user/settings', lo.status === 303 && replay.status === 303 && /\/user\/login/.test(replay.location || ''), `logout ${lo.status}; replay ${replay.status} -> ${replay.location}`);

  // ./run.sh's one-time sign-in link (scripts/signin.mjs): its first visit
  // signs a browser in as the admin and lands on "New repository"; then the
  // link is dead. The page leading to it is the user's alone (mode 600).
  const signinDir = join(RUN, 'signin');
  mkdirSync(signinDir, { recursive: true });
  const sl = await run('node', [join(ROOT, 'scripts', 'signin.mjs'), '--gitea', G.origin, '--user', ADMIN.user, '--password-file', join(HOME, 'secrets', 'admin-password'), '--then', '/repo/create', '--state-dir', signinDir], { timeoutMs: 90000 });
  const link = sl.out.trim().split('\n').pop() || '';
  const linkJar = new Jar();
  const firstVisit = /^http:\/\/127\.0\.0\.1:\d+\/[0-9a-f]{48}$/.test(link) ? await G.web('GET', link, { jar: linkJar }) : { status: 0 };
  const landed = firstVisit.location ? await G.web('GET', firstVisit.location, { jar: linkJar }) : { status: 0, text: '' };
  const secondVisit = link ? await fetch(link, { redirect: 'manual' }).then((r) => r.status).catch(() => 'refused') : '-';
  const signinHtml = join(signinDir, 'signin.html');
  const htmlMode = existsSync(signinHtml) ? (statSync(signinHtml).mode & 0o777).toString(8) : '-';
  L.check('G1.13b', "run.sh's sign-in link works once: the first visit lands on New repository signed in as the admin, a second is refused", sl.code === 0 && firstVisit.status === 303 && firstVisit.location === `${G.origin}/repo/create` && landed.status === 200 && /name="repo_name"/.test(landed.text) && landed.text.includes(ADMIN.user) && (secondVisit === 404 || secondVisit === 'refused') && htmlMode === '600', `signin exit ${sl.code}; first ${firstVisit.status} -> ${firstVisit.location}; landed ${landed.status} (form ${/name="repo_name"/.test(landed.text || '')}); second ${secondVisit}; signin.html mode ${htmlMode}`);

  // alice reads the archive with a forge token (it survives archiver restarts).
  const at = await G.api('POST', '/users/alice/tokens', { auth: U.alice, json: { name: 'e2e-archive-reader', scopes: ['read:repository', 'read:user', 'read:organization'] } });
  archAuth = at.data?.sha1 ? { token: at.data.sha1 } : undefined;
  if (!archAuth) throw new Error(`alice's archive token: ${at.status} ${at.text}`);

  // A private repository with history.
  await createRepo('alice', 'priv', true, U.alice);
  const priv = initDir('priv');
  commitFile(priv, 'README.md', '# priv\n\nPrivate notes.\n', 'private: first');
  S.privHead = commitFile(priv, 'secret.txt', `the private word is ${WORDS.privCode}\n`, 'private: secret');
  const pp = push(priv, httpUrl(U.alice, 'alice/priv'), ['HEAD:refs/heads/main']);
  if (pp.code !== 0) throw new Error(`push to alice/priv failed: ${pp.err}`);
  const anon = await G.api('GET', '/repos/alice/priv');
  const carolSees = await G.api('GET', '/repos/alice/priv', { auth: U.carol });
  const bobSees = await G.api('GET', '/repos/alice/priv', { auth: U.bob });
  L.check('G1.14', 'a private repository is invisible (404) to anonymous, carol and bob (not yet a collaborator)', anon.status === 404 && carolSees.status === 404 && bobSees.status === 404, `anonymous ${anon.status}, carol ${carolSees.status}, bob ${bobSees.status}`);
  const ac = GE.git(['clone', httpUrl(null, 'alice/priv'), join(WORK, 'anon-priv')]);
  L.check('G1.15', 'anonymous git clone of the private repository fails', ac.code !== 0 && !existsSync(join(WORK, 'anon-priv', 'secret.txt')), tailOf(ac.err));
  const aa = await A.status('alice/priv');
  const am = await A.get('/api/repos/alice/priv/manifest');
  L.check('G1.16', 'the archiver refuses anonymous reads of the private repository (status and manifest: 404)', aa.status === 404 && am.status === 404, `status ${aa.status}, manifest ${am.status}`);

  // bob: read collaborator, then write.
  const cr = await G.api('PUT', '/repos/alice/priv/collaborators/bob', { auth: U.alice, json: { permission: 'read' } });
  const bobDir = join(WORK, 'bob-priv');
  const bc = GE.git(['clone', httpUrl(U.bob, 'alice/priv'), bobDir]);
  L.check('G1.17', 'bob (read collaborator) can clone the private repository', cr.status === 204 && bc.code === 0 && existsSync(join(bobDir, 'secret.txt')), `collaborator ${cr.status}; ${tailOf(bc.err)}`);
  const bobSha = existsSync(bobDir) ? commitFile(bobDir, 'bob.txt', 'from bob\n', 'bob: change') : '';
  const bp = push(bobDir, httpUrl(U.bob, 'alice/priv'), ['HEAD:refs/heads/main']);
  L.check('G1.18', 'bob (read collaborator) cannot push: refused, main unchanged', bp.code !== 0 && remoteRef('alice/priv', 'refs/heads/main') === S.privHead, remoteSaid(bp.err) || tailOf(bp.err));
  const cw = await G.api('PUT', '/repos/alice/priv/collaborators/bob', { auth: U.alice, json: { permission: 'write' } });
  const bp2 = push(bobDir, httpUrl(U.bob, 'alice/priv'), ['HEAD:refs/heads/main']);
  S.privHead = remoteRef('alice/priv', 'refs/heads/main');
  L.check('G1.19', 'bob (write collaborator) can push', cw.status === 204 && bp2.code === 0 && S.privHead === bobSha, `${tailOf(bp2.err)}`);

  // The archiver's own sign-in (with Gitea: OAuth2 + PKCE) follows Gitea's
  // permissions.
  const bobA = await archiverSignIn(U.bob);
  const carolA = await archiverSignIn(U.carol);
  S.bobSession = bobA.session ? { bearer: bobA.session } : undefined;
  S.carolSession = carolA.session ? { bearer: carolA.session } : undefined;
  const viaBob = await A.status('alice/priv', S.bobSession);
  const viaCarol = await A.status('alice/priv', S.carolSession);
  const mode = `signed in through Gitea OAuth2: ${bobA.steps || ''}${bobA.error ? ` (${bobA.error})` : ''}`;
  L.check('G1.20', "archiver sign-in: bob's session reads the private archive, carol's gets 404", !!S.bobSession && !!S.carolSession && bobA.login === 'bob' && viaBob.status === 200 && viaCarol.status === 404, `${mode}; bob ${viaBob.status}; carol ${viaCarol.status}`);
  const bob2 = await archiverSignIn(U.bob);
  const beforeOut = await A.status('alice/priv', { bearer: bob2.session });
  const out = await fetch(`${A.origin}/api/logout`, { method: 'POST', headers: { authorization: `Bearer ${bob2.session}` } }).then((r) => r.status).catch(() => 0);
  const replayed = await A.status('alice/priv', { bearer: bob2.session });
  const stolen = await archiverSignIn(U.bob, { foreign: true });
  L.check('G1.20b', "the archiver's OAuth callback is refused in a browser that did not start the sign-in (no af_signin cookie)", stolen.status === 400, `${stolen.steps}: ${stolen.status} ${(stolen.text || '').slice(0, 120)}`);
  L.check('G1.20a', 'archiver logout ends the session: it no longer reads the private archive', beforeOut.status === 200 && out === 200 && replayed.status !== 200, `before ${beforeOut.status}; logout ${out}; after ${replayed.status}`);

  // Organization + team. Every account gets a sponsored budget, so users
  // cannot create organizations; the admin creates one for alice.
  const selfOrg = await G.api('POST', '/orgs', { auth: U.alice, json: { username: 'alice-own-org', visibility: 'public' } });
  L.check('G1.21', 'a user cannot create an organization (each would be a new sponsored budget); the admin can, for them', selfOrg.status === 403, `alice: ${selfOrg.status}`);
  // Gitea creates an organization for a user only if that user may create
  // one: the admin creates it, then makes alice an owner.
  const org = await G.api('POST', '/orgs', { auth: ADMIN, json: { username: 'acme', visibility: 'public' } });
  if (org.status !== 201) throw new Error(`org: ${org.status} ${org.text}`);
  const teams = await G.api('GET', '/orgs/acme/teams', { auth: ADMIN });
  const owners = (teams.data || []).find((x) => x.name === 'Owners');
  const owner = await G.api('PUT', `/teams/${owners?.id}/members/alice`, { auth: ADMIN });
  if (owner.status !== 204) throw new Error(`alice as an owner of acme: ${owner.status} ${owner.text}`);
  await createRepo('acme', 'tool', false, U.alice);
  const tool = initDir('acme-tool');
  S.toolHead = commitFile(tool, 'README.md', '# tool\n', 'tool: first');
  const tp = push(tool, httpUrl(U.alice, 'acme/tool'), ['HEAD:refs/heads/main']);
  if (tp.code !== 0) throw new Error(`push to acme/tool failed: ${tp.err}`);
  const carolDir = join(WORK, 'carol-tool');
  GE.git(['clone', httpUrl(U.carol, 'acme/tool'), carolDir]);
  commitFile(carolDir, 'carol.txt', 'carol 1\n', 'carol: before joining');
  const before = push(carolDir, httpUrl(U.carol, 'acme/tool'), ['HEAD:refs/heads/main']);
  const team = await G.api('POST', '/orgs/acme/teams', { auth: U.alice, json: { name: 'devs', permission: 'write', units: ['repo.code', 'repo.issues', 'repo.pulls', 'repo.releases'], includes_all_repositories: true } });
  const add = await G.api('PUT', `/teams/${team.data?.id}/members/carol`, { auth: U.alice });
  const joined = push(carolDir, httpUrl(U.carol, 'acme/tool'), ['HEAD:refs/heads/main']);
  const carolSha = rev(carolDir, 'HEAD');
  L.check('G1.21b', 'an organization team with write access gives carol push access to acme/tool', before.code !== 0 && team.status === 201 && add.status === 204 && joined.code === 0 && remoteRef('acme/tool', 'refs/heads/main') === carolSha, `push before joining: ${before.code === 0 ? 'ACCEPTED' : 'refused'}; team ${team.status}; member ${add.status}; push as member: ${joined.code === 0 ? 'ok' : tailOf(joined.err)}`);
  const rm = await G.api('DELETE', `/teams/${team.data?.id}/members/carol`, { auth: U.alice });
  commitFile(carolDir, 'carol.txt', 'carol 2\n', 'carol: after leaving');
  const left = push(carolDir, httpUrl(U.carol, 'acme/tool'), ['HEAD:refs/heads/main']);
  L.check('G1.22', "removing carol from the team revokes her push access", rm.status === 204 && left.code !== 0 && remoteRef('acme/tool', 'refs/heads/main') === carolSha, `remove ${rm.status}; push: ${left.code === 0 ? 'ACCEPTED' : tailOf(left.err)}`);
  // An organization's budget: nobody signs in as the organization, so its
  // repositories' admins see it on the archive's settings (a reader does
  // not), and the operator reads it with the operator token.
  await G.api('PUT', '/repos/acme/tool/collaborators/carol', { auth: U.alice, json: { permission: 'read' } });
  const aliceSi = await archiverSignIn(U.alice);
  S.aliceSession = aliceSi.session ? { bearer: aliceSi.session } : undefined;
  const carolSi = await archiverSignIn(U.carol);
  const orgAdmin = aliceSi.session ? await A.get('/api/repos/acme/tool/settings', { bearer: aliceSi.session }) : { status: 0 };
  const orgReader = carolSi.session ? await A.get('/api/repos/acme/tool/settings', { bearer: carolSi.session }) : { status: 0 };
  const opToken = readFileSync(join(HOME, 'secrets', 'operator-token'), 'utf8').trim();
  const opRead = await fetch(`${A.origin}/api/admin/budget?login=acme`, { headers: { 'x-operator-token': opToken } });
  const opJson = await opRead.json().catch(() => ({}));
  const noToken = await fetch(`${A.origin}/api/admin/budget?login=acme`);
  L.check('G1.23', "an organization's budget is shown to its repository's admins (not to a reader) and read by the operator with the operator token", orgAdmin.status === 200 && orgAdmin.data?.payment?.budget_atto !== null && orgAdmin.data?.payment?.remaining_atto !== null && orgReader.status === 200 && orgReader.data?.payment?.budget_atto === null && opRead.status === 200 && opJson.login === 'acme' && /^\d+$/.test(opJson.remaining_atto || '') && noToken.status >= 400, `admin ${orgAdmin.status} budget ${orgAdmin.data?.payment?.budget_atto}; reader ${orgReader.status} budget ${orgReader.data?.payment?.budget_atto}; operator ${opRead.status} remaining ${opJson.remaining_atto}; without token ${noToken.status}`);
}

// ---------------------------------------------------------------- G2

async function g2() {
  await createRepo('alice', 'pub', false, U.alice);
  await createRepo('alice', 'empty', false, U.alice); // never pushed: no history (G6.8b)
  const pubInfo = await G.api('GET', '/repos/alice/pub', { auth: U.alice });
  const privInfo = await G.api('GET', '/repos/alice/priv', { auth: U.alice });
  L.check('G2.1', 'public and private repositories are created with the requested visibility', pubInfo.data?.private === false && privInfo.data?.private === true, `alice/pub private=${pubInfo.data?.private}, alice/priv private=${privInfo.data?.private}`);

  // Imports are pushes (measured and admitted); migrations are disabled,
  // which also closes their SSRF surface.
  const p = PORTS.gitea;
  const loop = [`http://127.0.0.1:${p}/alice/priv.git`, `http://localhost:${p}/alice/priv.git`, `http://[::1]:${p}/alice/priv.git`, `http://2130706433:${p}/alice/priv.git`, `http://127.1:${p}/alice/priv.git`, `http://0.0.0.0:${p}/alice/priv.git`, `http://[::ffff:127.0.0.1]:${p}/alice/priv.git`];
  const seen = [];
  for (const u of loop) {
    const r = await G.api('POST', '/repos/migrate', { auth: U.alice, json: { clone_addr: u, repo_name: 'imported-loop', repo_owner: 'alice', service: 'git', auth_username: 'alice', auth_password: U.alice.pass } });
    seen.push(`${r.status}`);
  }
  const loopRepo = await G.api('GET', '/repos/alice/imported-loop', { auth: U.alice });
  L.check('G2.2', 'migrations are refused, from loopback addresses too (7 address forms): imports are pushes', seen.every((s) => s === '403' || s === '422') && loopRepo.status === 404, `answers ${seen.join(',')}; repository ${loopRepo.status}`);
  const src = initDir('import-src');
  commitFile(src, 'README.md', '# imported\n', 'import: first');
  const li = await G.api('POST', '/repos/migrate', { auth: ADMIN, json: { clone_addr: src, repo_name: 'imported-local', repo_owner: 'alice', service: 'git' } });
  const absent = (await G.api('GET', '/repos/alice/imported-local', { auth: ADMIN })).status === 404;
  L.check('G2.3', "an admin's migration is refused too (no import skips admission)", (li.status === 403 || li.status === 422) && absent, `${li.status} "${li.data?.message}"`);
  // The import path: push an existing repository (branches, tags) into a new
  // empty one.
  GE.git(['-C', src, 'branch', 'feature']);
  GE.git(['-C', src, 'tag', '-a', 'v0.1', '-m', 'imported tag']);
  await createRepo('alice', 'imported', false, U.alice);
  const ip = push(src, httpUrl(U.alice, 'alice/imported'), [], ['--all']);
  const it = push(src, httpUrl(U.alice, 'alice/imported'), [], ['--tags']);
  const iw = await waitArchivedRefs('alice/imported', { timeoutMs: 90000 });
  L.check('G2.3b', 'an existing repository is imported by pushing its branches and tags, and archived', ip.code === 0 && it.code === 0 && iw.ok, `push ${ip.code}/${it.code}; ${iw.diff.join('; ')}`);
  // A name starting with a dot (Gitea's profile repository) is a name like
  // any other: archived, and readable in the archive.
  await createRepo('alice', '.profile', false, U.alice);
  const pp = push(src, httpUrl(U.alice, 'alice/.profile'), ['HEAD:refs/heads/main']);
  const pw = await waitArchivedRefs('alice/.profile', { timeoutMs: 90000 });
  L.check('G2.3c', 'a repository named with a leading dot (.profile) is archived like any other', pp.code === 0 && pw.ok, `push ${pp.code} ${pp.code ? remoteSaid(pp.err) : ''}; ${pw.diff.join('; ')}`);
  // An old history with a finding Gitea's own receive check ignores (no
  // space before the date, as some old tools wrote): accepted, archived, and
  // restored by the proof in G6 (which checks what the forge checks).
  await createRepo('alice', 'legacy', false, U.alice);
  const tree = runSync('git', ['-C', src, 'rev-parse', 'HEAD^{tree}']).out.trim();
  const raw = `tree ${tree}\nauthor Old Tool <old@example.invalid>1100000000 +0000\ncommitter Old Tool <old@example.invalid>1100000000 +0000\n\nwritten by an old tool\n`;
  const legacySha = runSync('git', ['-C', src, 'hash-object', '-t', 'commit', '-w', '--literally', '--stdin'], { input: raw }).out.trim();
  const lp = push(src, httpUrl(U.alice, 'alice/legacy'), [`${legacySha}:refs/heads/main`]);
  const lw = await waitArchivedRefs('alice/legacy', { timeoutMs: 90000 });
  L.check('G2.3d', "an old commit with a finding Gitea's receive check ignores (no space before the date) is accepted and archived", /^[0-9a-f]{40}$/.test(legacySha) && lp.code === 0 && lw.ok, `push ${lp.code} ${lp.code ? remoteSaid(lp.err) : ''}; ${lw.diff.join('; ')}`);

  // A webhook aimed at the archiver on loopback.
  const hook = await G.api('POST', '/repos/alice/priv/hooks', { auth: U.alice, json: { type: 'gitea', config: { url: `http://127.0.0.1:${PORTS.archiver}/`, content_type: 'json' }, events: ['push'], active: true } });
  const test = hook.data?.id ? await G.api('POST', `/repos/alice/priv/hooks/${hook.data.id}/tests`, { auth: U.alice }) : { status: 0 };
  const logFile = join(HOME, 'gitea', 'log', 'gitea.log');
  const denied = await waitFor(() => {
    const log = existsSync(logFile) ? readFileSync(logFile, 'utf8') : '';
    return log.split('\n').find((l) => l.includes(`127.0.0.1:${PORTS.archiver}/`) && /denied|not allowed|blocked/i.test(l));
  }, 15000);
  L.check('G2.4', "a webhook aimed at the archiver on loopback is not delivered (Gitea's egress policy)", hook.status === 201 && test.status === 204 && !!denied, denied ? denied.replace(/^.*\[E\]\s*/, '').slice(0, 300) : `hook ${hook.status}, test ${test.status}, no refusal in gitea.log`);
  if (hook.data?.id) await G.api('DELETE', `/repos/alice/priv/hooks/${hook.data.id}`, { auth: U.alice });
  const cfgErrors = readFileSync(logFile, 'utf8').split('\n').filter((l) => /setting\/.*\[E\]/.test(l)).map((l) => l.replace(/^.*\[E\]\s*/, ''));
  L.info('G2.5', "Gitea's own complaints about the shipped app.ini (startup log)", cfgErrors.length ? [...new Set(cfgErrors)].join(' || ') : 'none');

  // Archive (read-only) and unarchive.
  await createRepo('alice', 'lifecycle', false, U.alice);
  const lc = initDir('lifecycle');
  commitFile(lc, 'README.md', '# lifecycle\n', 'lifecycle: first');
  push(lc, httpUrl(U.alice, 'alice/lifecycle'), ['HEAD:refs/heads/main']);
  const ar = await G.api('PATCH', '/repos/alice/lifecycle', { auth: U.alice, json: { archived: true } });
  const lcSha = commitFile(lc, 'two.txt', '2\n', 'lifecycle: while archived');
  const ap = push(lc, httpUrl(U.alice, 'alice/lifecycle'), ['HEAD:refs/heads/main']);
  L.check('G2.6', 'an archived repository is read-only: a push is refused', ar.status === 200 && ar.data?.archived === true && ap.code !== 0 && remoteRef('alice/lifecycle', 'refs/heads/main') !== lcSha, `${remoteSaid(ap.err) || tailOf(ap.err)}`);
  const un = await G.api('PATCH', '/repos/alice/lifecycle', { auth: U.alice, json: { archived: false } });
  const up = push(lc, httpUrl(U.alice, 'alice/lifecycle'), ['HEAD:refs/heads/main']);
  L.check('G2.7', 'after unarchiving, pushes work again', un.status === 200 && un.data?.archived === false && up.code === 0 && remoteRef('alice/lifecycle', 'refs/heads/main') === lcSha, tailOf(up.err));

  // Rename, then transfer: the archive follows the repository id.
  const w0 = await waitSettled('alice/lifecycle');
  const aid0 = w0.st?.archive_id;
  const v0 = w0.st?.head_version || 0;
  const ren = await G.api('PATCH', '/repos/alice/lifecycle', { auth: U.alice, json: { name: 'lifecycle-renamed' } });
  const st1 = await A.status('alice/lifecycle-renamed', archAuth);
  commitFile(lc, 'three.txt', '3\n', 'lifecycle: after rename');
  const rp = push(lc, httpUrl(U.alice, 'alice/lifecycle-renamed'), ['HEAD:refs/heads/main']);
  const w1 = await waitSettled('alice/lifecycle-renamed', { minVersion: v0 + 1 });
  L.check('G2.8', 'renaming keeps the archive: same archive id, the next push archived as a new version', w0.ok && ren.status === 200 && st1.data?.archive_id === aid0 && rp.code === 0 && w1.ok, `archive id ${aid0?.slice(0, 12)} -> ${st1.data?.archive_id?.slice(0, 12)}; v${v0} -> v${w1.st?.head_version}`);
  const tr = await G.api('POST', '/repos/alice/lifecycle-renamed/transfer', { auth: U.alice, json: { new_owner: 'acme' } });
  const moved = await G.api('GET', '/repos/acme/lifecycle-renamed', { auth: U.alice });
  const st2 = await A.status('acme/lifecycle-renamed', archAuth);
  commitFile(lc, 'four.txt', '4\n', 'lifecycle: after transfer');
  const tp = push(lc, httpUrl(U.alice, 'acme/lifecycle-renamed'), ['HEAD:refs/heads/main']);
  const w2 = await waitSettled('acme/lifecycle-renamed', { minVersion: (w1.st?.head_version || v0 + 1) + 1 });
  const m2 = await A.manifest('acme/lifecycle-renamed', archAuth);
  L.check('G2.9', 'transferring to the organization keeps the archive: same archive id, new version archived', [200, 201, 202].includes(tr.status) && moved.status === 200 && st2.data?.archive_id === aid0 && tp.code === 0 && w2.ok, `transfer ${tr.status}; archive id ${st2.data?.archive_id?.slice(0, 12)}; v${w2.st?.head_version}; push: ${remoteSaid(tp.err)}`);
  if (moved.status === 200) S.lifecycle = { full: 'acme/lifecycle-renamed', id: moved.data?.id, aid: aid0 };
  const card = cards().get(moved.data?.id);
  L.info('G2.10', 'names recorded after rename + transfer', `status full_name=${w2.st?.full_name}; manifest forge.full_name=${m2?.forge?.full_name}; recovery card full_name=${card?.full_name} (card written ${card ? new Date(statSync(card.file).mtimeMs).toISOString() : '-'})`);

  // Delete.
  const doomed = await createRepo('alice', 'doomed', false, U.alice);
  const dd = initDir('doomed');
  commitFile(dd, 'README.md', '# doomed\n', 'doomed: first');
  push(dd, httpUrl(U.alice, 'alice/doomed'), ['HEAD:refs/heads/main']);
  const wd = await waitSettled('alice/doomed');
  const dr = await G.api('DELETE', '/repos/alice/doomed', { auth: U.alice });
  const gone = await G.api('GET', '/repos/alice/doomed', { auth: U.alice });
  const agone = await A.status('alice/doomed', archAuth);
  const clone = GE.git(['clone', httpUrl(U.alice, 'alice/doomed'), join(WORK, 'doomed-clone')]);
  L.check('G2.11', 'deleting a repository removes it from Gitea, from git and from the archiver API', wd.ok && dr.status === 204 && gone.status === 404 && agone.status === 404 && clone.code !== 0, `delete ${dr.status}; Gitea ${gone.status}; archiver ${agone.status}; clone ${clone.code === 0 ? 'WORKED' : 'refused'}`);
  S.doomed = { id: doomed.id, aid: wd.st?.archive_id };

  // Visibility public -> private.
  await createRepo('alice', 'vis', false, U.alice);
  const vd = initDir('vis');
  commitFile(vd, 'README.md', '# vis\n', 'vis: first');
  push(vd, httpUrl(U.alice, 'alice/vis'), ['HEAD:refs/heads/main']);
  const wv = await waitSettled('alice/vis');
  const vp = await G.api('PATCH', '/repos/alice/vis', { auth: U.alice, json: { private: true } });
  const vSha = commitFile(vd, 'two.txt', '2\n', 'vis: after turning private');
  const vpush = push(vd, httpUrl(U.alice, 'alice/vis'), ['HEAD:refs/heads/main']);
  const wv2 = await waitSettled('alice/vis', { minVersion: (wv.st?.head_version || 0) + 1, timeoutMs: 60000 });
  const stv = wv2.st || (await A.status('alice/vis', archAuth)).data;
  L.check('G2.12', 'turning a repository private: the archive (sealed from the start) follows, and the next push is accepted and archived', vp.status === 200 && vp.data?.private === true && wv.st?.visibility === 'private' && vpush.code === 0 && wv2.ok && stv?.state === 'active' && !stv?.last_error, `before: v${wv.st?.head_version} visibility=${wv.st?.visibility}; PATCH ${vp.status} private=${vp.data?.private}; next push ${vpush.code === 0 ? 'accepted' : 'REFUSED'} (${remoteSaid(vpush.err)}); after: state=${stv?.state} visibility=${stv?.visibility} v${stv?.head_version} change_gen=${stv?.change_gen} clean_gen=${stv?.clean_gen} last_error=${stv?.last_error}; archived the new commit: ${wv2.ok && remoteRef('alice/vis', 'refs/heads/main') === vSha}`);
  const vAnon = await G.api('GET', '/repos/alice/vis');
  const vaAnon = await A.status('alice/vis');
  const vaMan = await A.get('/api/repos/alice/vis/manifest');
  const vaCarol = await A.status('alice/vis', S.carolSession);
  L.check('G2.13', 'once private, anonymous and non-member reads are refused by Gitea and the archiver', vAnon.status === 404 && vaAnon.status === 404 && vaMan.status === 404 && vaCarol.status === 404, `Gitea ${vAnon.status}; archiver status ${vaAnon.status}, manifest ${vaMan.status}, carol ${vaCarol.status}`);
}

// ---------------------------------------------------------------- G3

async function g3() {
  const url = httpUrl(U.alice, 'alice/pub');
  const dir = initDir('pub');
  S.readme = `# pub\n\nThe public test repository. Code word: ${WORDS.pubCode}\n`;
  commitFile(dir, 'README.md', S.readme, 'pub: first');
  S.pubFirst = commitFile(dir, 'src/code.txt', `fn main() { println!("${WORDS.pubCode}"); }\n`, 'pub: code');
  const p1 = push(dir, url, ['HEAD:refs/heads/main']);
  L.check('G3.1', "HTTP push to a new repository is admitted by the archive (paid from alice's sponsored budget)", p1.code === 0 && /autonomi-forge: archive: paid from alice's sponsored budget/.test(p1.err) && remoteRef('alice/pub', 'refs/heads/main') === S.pubFirst, remoteSaid(p1.err));
  const anonClone = join(WORK, 'pub-anon');
  const c2 = GE.git(['clone', httpUrl(null, 'alice/pub'), anonClone]);
  L.check('G3.2', 'anonymous HTTP clone of the public repository', c2.code === 0 && rev(anonClone, 'HEAD') === S.pubFirst, tailOf(c2.err));

  // SSH.
  const key = join(WORK, 'alice_ed25519');
  const kg = runSync('ssh-keygen', ['-q', '-t', 'ed25519', '-N', '', '-C', 'alice-e2e', '-f', key]);
  const ka = await G.api('POST', '/user/keys', { auth: U.alice, json: { title: 'e2e', key: readFileSync(`${key}.pub`, 'utf8').trim() } });
  if (kg.code !== 0 || ka.status !== 201) throw new Error(`ssh key: keygen ${kg.code} ${kg.err}; API ${ka.status} ${ka.text}`);
  const sshEnv = { GIT_SSH_COMMAND: `ssh -F /dev/null -i ${key} -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o IdentitiesOnly=yes -o BatchMode=yes -o LogLevel=ERROR -p ${PORTS.ssh}` };
  const sshUrl = (await G.api('GET', '/repos/alice/pub', { auth: U.alice })).data?.ssh_url;
  const asGit = GE.git(['clone', `ssh://git@127.0.0.1:${PORTS.ssh}/alice/pub.git`, join(WORK, 'pub-ssh-git')], { env: sshEnv });
  L.check('G3.3', 'SSH clone with the address scripts/forge.sh env advertises (ssh://git@127.0.0.1:PORT/...)', asGit.code === 0, `${tailOf(asGit.err)}; Gitea itself advertises ${sshUrl}`);
  const sshDir = join(WORK, 'pub-ssh');
  const sc = GE.git(['clone', sshUrl, sshDir], { env: sshEnv });
  L.check('G3.4', "SSH clone with the clone address Gitea advertises", sc.code === 0 && rev(sshDir, 'HEAD') === S.pubFirst, `${sshUrl}: ${tailOf(sc.err)}`);
  const sshSha = existsSync(sshDir) ? commitFile(sshDir, 'ssh.txt', 'pushed over SSH\n', 'pub: over ssh') : '';
  const sp = sh(sshDir, ['push', 'origin', 'HEAD:refs/heads/main'], sshEnv);
  S.pubMain = remoteRef('alice/pub', 'refs/heads/main');
  L.check('G3.5', 'SSH push (admitted by the archive)', sp.code === 0 && S.pubMain === sshSha && /autonomi-forge: archive:/.test(sp.err), remoteSaid(sp.err) || tailOf(sp.err));

  // Branch, tags, notes.
  sh(dir, ['fetch', '-q', url, 'main']);
  sh(dir, ['merge', '-q', '--ff-only', 'FETCH_HEAD']);
  sh(dir, ['tag', 'v0.1']);
  sh(dir, ['tag', '-a', '-m', 'Release 1.0', 'v1.0']);
  sh(dir, ['notes', 'add', '-m', 'reviewed by e2e', 'HEAD']);
  sh(dir, ['checkout', '-q', '-b', 'feature']);
  S.feature = commitFile(dir, 'feature.txt', 'a feature\n', 'pub: feature');
  const tagObj = rev(dir, 'v1.0');
  const notes = rev(dir, 'refs/notes/commits');
  const pb = push(dir, url, ['refs/heads/feature:refs/heads/feature', 'refs/tags/v0.1:refs/tags/v0.1', 'refs/tags/v1.0:refs/tags/v1.0', 'refs/notes/commits:refs/notes/commits']);
  const ls = GE.lsRemote(url).refs;
  const tagType = sh(dir, ['cat-file', '-t', tagObj]).out.trim();
  L.check('G3.6', 'a branch, a lightweight tag, an annotated tag and notes are pushed', pb.code === 0 && ls.get('refs/heads/feature') === S.feature && ls.get('refs/tags/v0.1') === S.pubMain && ls.get('refs/tags/v1.0') === tagObj && tagType === 'tag' && ls.get('refs/notes/commits') === notes, `${tailOf(pb.err)}; v1.0 is a ${tagType} object`);
  const f = sh(anonClone, ['fetch', '--tags', 'origin', '+refs/heads/*:refs/remotes/origin/*', '+refs/notes/*:refs/notes/*']);
  const noteText = sh(anonClone, ['notes', 'show', S.pubMain]).out.trim();
  L.check('G3.7', 'HTTP fetch brings the SSH push, the branch, both tags and the notes', f.code === 0 && rev(anonClone, 'refs/remotes/origin/main') === S.pubMain && rev(anonClone, 'refs/remotes/origin/feature') === S.feature && rev(anonClone, 'refs/tags/v1.0') === tagObj && noteText === 'reviewed by e2e', tailOf(f.err));

  // Ref policy.
  const ag = push(dir, url, ['HEAD:refs/for/main']);
  L.check('G3.8', 'an AGit push to refs/for/main is refused with a clear message', ag.code !== 0 && /AGit pushes are disabled here/.test(ag.err), remoteSaid(ag.err));
  const rt = push(dir, url, ['HEAD:refs/retained/x']);
  L.check('G3.9', 'a push to refs/retained/x is refused', rt.code !== 0 && /archive's own ref/.test(rt.err) && !GE.lsRemote(url).refs.has('refs/retained/x'), remoteSaid(rt.err));
  const mc = push(dir, url, ['HEAD:refs/meta/config']);
  L.check('G3.10', 'a push outside refs/heads, refs/tags and refs/notes is refused (refs/meta/config)', mc.code !== 0 && !GE.lsRemote(url).refs.has('refs/meta/config'), remoteSaid(mc.err));

  // Upload limits: alice sets hers on the archive's account page; a push
  // estimated over one is refused, naming that page, and goes once it is
  // reset to the default.
  const tiny = await A.post('/api/account/limits', { max_push_atto: '1', max_push_gas_wei: null }, S.aliceSession);
  const shown = await A.get('/api/account', S.aliceSession);
  const limSha = commitFile(dir, 'limits.txt', 'over the limit\n', 'pub: over the limit');
  const over = push(dir, url, ['HEAD:refs/heads/limits']);
  const reset = await A.post('/api/account/limits', { max_push_atto: null, max_push_gas_wei: null }, S.aliceSession);
  const limAgain = push(dir, url, ['HEAD:refs/heads/limits']);
  const anon = await A.post('/api/account/limits', { max_push_atto: '1', max_push_gas_wei: null });
  const bad = await A.post('/api/account/limits', { max_push_atto: '0', max_push_gas_wei: null }, S.aliceSession);
  L.check('G3.21', "a push estimated over its owner's upload limit is refused, naming the account page where it is raised; reset to the default, it is accepted; only a signed-in account sets its own, as amounts above 0", tiny.status === 200 && tiny.data?.atto_is_default === false && shown.data?.limits?.max_push_atto === '1' && over.code !== 0 && /over your upload limit of/.test(over.err) && over.err.includes(`${A.origin}/#/account`) && reset.status === 200 && reset.data?.atto_is_default === true && limAgain.code === 0 && remoteRef('alice/pub', 'refs/heads/limits') === limSha && anon.status === 401 && bad.status === 400, `set ${tiny.status}; account limits ${JSON.stringify(shown.data?.limits)}; push over: ${over.code === 0 ? 'ACCEPTED' : remoteSaid(over.err)}; reset ${reset.status}; push again: ${limAgain.code === 0 ? 'accepted' : remoteSaid(limAgain.err)}; signed out ${anon.status}; 0 ${bad.status}`);

  // Force-push and API branch deletion keep the dropped tips.
  const before = await waitSettled('alice/pub');
  const v0 = before.st?.head_version || 0;
  sh(dir, ['checkout', '-q', '-b', 'rewrite', 'main']);
  S.rewound = commitFile(dir, 'r.txt', 'first take\n', 'pub: first take');
  push(dir, url, ['HEAD:refs/heads/rewrite']);
  sh(dir, ['reset', '-q', '--hard', 'HEAD~1']);
  const second = commitFile(dir, 'r.txt', 'second take\n', 'pub: second take');
  const fp = push(dir, url, ['HEAD:refs/heads/rewrite'], ['--force']);
  const ls2 = GE.lsRemote(url).refs;
  L.check('G3.11', 'force-push: the rewound commit is kept under refs/retained/<oid> in Gitea', fp.code === 0 && ls2.get('refs/heads/rewrite') === second && ls2.get(`refs/retained/${S.rewound}`) === S.rewound, `rewound ${S.rewound.slice(0, 10)}; ${tailOf(fp.err)}`);
  sh(dir, ['checkout', '-q', '-b', 'todelete', 'main']);
  S.deletedTip = commitFile(dir, 'd.txt', 'on a branch about to be deleted\n', 'pub: doomed branch');
  push(dir, url, ['HEAD:refs/heads/todelete']);
  const bd = await G.api('DELETE', '/repos/alice/pub/branches/todelete', { auth: U.alice });
  const ls3 = GE.lsRemote(url).refs;
  L.check('G3.12', 'branch deletion through the API keeps the deleted tip under refs/retained/<oid>', bd.status === 204 && !ls3.has('refs/heads/todelete') && ls3.get(`refs/retained/${S.deletedTip}`) === S.deletedTip, `delete ${bd.status}; tip ${S.deletedTip.slice(0, 10)}`);
  // A branch pushed twice (each tip archived), then deleted unmerged: the
  // hook keeps the last tip, the archive both; the proof in G6 restores it.
  sh(dir, ['checkout', '-q', '-b', 'twice', 'main']);
  const twice1 = commitFile(dir, 't.txt', 'one\n', 'pub: twice, first');
  push(dir, url, ['HEAD:refs/heads/twice']);
  await waitArchivedRefs('alice/pub', { timeoutMs: 90000, extra: (m) => manifestRefs(m).get('refs/heads/twice') === twice1 });
  // Gitea shows the archive's commit status, and its Details link opens the
  // repository in the archive UI.
  let st = null;
  for (let i = 0; i < 30 && !st; i++) {
    const r = await G.api('GET', `/repos/alice/pub/commits/${twice1}/statuses`, { auth: U.alice });
    // Gitea's API names a status's state `status`.
    st = (r.data || []).find((x) => x.context === 'autonomi-archive' && x.status === 'success') || null;
    if (!st) await new Promise((res) => setTimeout(res, 1000));
  }
  L.check('G3.1b', "the archive's commit status says the version and links to the repository in the archive UI", !!st && /archived on Autonomi in manifest v\d+/.test(st.description) && st.target_url === `${A.origin}/#/alice/pub`, st ? `${st.description} -> ${st.target_url}` : 'no autonomi-archive status');
  const twice2 = commitFile(dir, 't.txt', 'two\n', 'pub: twice, second');
  push(dir, url, ['HEAD:refs/heads/twice']);
  await waitArchivedRefs('alice/pub', { timeoutMs: 90000, extra: (m) => manifestRefs(m).get('refs/heads/twice') === twice2 });
  const bd2 = await G.api('DELETE', '/repos/alice/pub/branches/twice', { auth: U.alice });
  L.check('G3.12a', 'a branch pushed twice (both tips archived), then deleted unmerged, keeps its last tip under refs/retained', bd2.status === 204 && GE.lsRemote(url).refs.get(`refs/retained/${twice2}`) === twice2, `delete ${bd2.status}`);
  sh(dir, ['checkout', '-q', 'main']);
  // Two more shapes the proof in G6 restores. A branch pushed with two new
  // commits, rewound to the first, then deleted.
  const archivedAs = (ref, oid) => waitArchivedRefs('alice/pub', { timeoutMs: 90000, extra: (m) => (oid ? manifestRefs(m).get(ref) === oid : !manifestRefs(m).has(ref)) });
  sh(dir, ['checkout', '-q', '-b', 'rew', 'main']);
  const rewB = commitFile(dir, 'r.txt', 'b\n', 'pub: rew B');
  const rewC = commitFile(dir, 'r.txt', 'c\n', 'pub: rew C');
  push(dir, url, ['HEAD:refs/heads/rew']);
  await archivedAs('refs/heads/rew', rewC);
  push(dir, url, [`+${rewB}:refs/heads/rew`]);
  await archivedAs('refs/heads/rew', rewB);
  const rewDel = push(dir, url, [':refs/heads/rew']);
  await archivedAs('refs/heads/rew', null);
  // A branch at X, an annotated tag on Y (a child of X) pushed alone, the
  // branch moved on to Y, then the branch and the tag deleted.
  sh(dir, ['checkout', '-q', '-b', 'tagged', 'main']);
  const tagX = commitFile(dir, 'g.txt', 'x\n', 'pub: tagged X');
  push(dir, url, ['HEAD:refs/heads/tagged']);
  await archivedAs('refs/heads/tagged', tagX);
  const tagY = commitFile(dir, 'g.txt', 'y\n', 'pub: tagged Y');
  sh(dir, ['tag', '-a', 'shape-tag', '-m', 'on Y', tagY]);
  push(dir, url, ['refs/tags/shape-tag:refs/tags/shape-tag']);
  push(dir, url, ['HEAD:refs/heads/tagged']);
  await archivedAs('refs/heads/tagged', tagY);
  const tagDel = push(dir, url, [':refs/heads/tagged', ':refs/tags/shape-tag']);
  await archivedAs('refs/tags/shape-tag', null);
  const shapeTag = runSync('git', ['-C', dir, 'rev-parse', 'refs/tags/shape-tag']).out.trim();
  const lsShapes = GE.lsRemote(url).refs;
  L.check('G3.12b', 'a rewound-then-deleted branch and a branch and tag deleted after the tag was pushed alone: each kept under refs/retained', rewDel.code === 0 && tagDel.code === 0 && lsShapes.get(`refs/retained/${rewC}`) === rewC && lsShapes.get(`refs/retained/${shapeTag}`) === shapeTag, `rew ${rewDel.code}; tagged ${tagDel.code}; tag object ${shapeTag.slice(0, 10)}`);
  sh(dir, ['checkout', '-q', 'main']);
  const w = await waitArchivedRefs('alice/pub', { timeoutMs: 120000 });
  L.check('G3.13', 'once clean, the archived manifest refs equal git ls-remote (refs/retained and HEAD excluded)', w.ok, `v${w.m?.version} after ${Math.round(w.waited / 1000)} s; ${w.diff.join('; ')}`);
  const tipsOk = (m) => m && m.version > v0 && segmentTips(m).has(S.rewound) && segmentTips(m).has(S.deletedTip) && !manifestRefs(m).has('refs/heads/todelete');
  const w2 = tipsOk(w.m) ? w : await waitArchivedRefs('alice/pub', { timeoutMs: 60000, extra: tipsOk });
  L.check('G3.14', 'the archive keeps the rewound and the deleted tips (segment tips), its version increased, status clean', w2.ok && tipsOk(w2.m) && isSettled(w2.st), `v${v0} -> v${w2.m?.version}; rewound archived: ${segmentTips(w2.m).has(S.rewound)}; deleted tip archived: ${segmentTips(w2.m).has(S.deletedTip)}; last_error=${w2.st?.last_error}`);
  S.pubVersion = w2.m?.version;
  L.check('G3.14a', 'the archive of a public repository is stored sealed (never in clear)', w2.st?.visibility === 'private' && w2.m?.forge?.visibility === 'private', `archive visibility=${w2.st?.visibility} (manifest forge.visibility=${w2.m?.forge?.visibility})`);

  // A branch renamed in Gitea's pages or API: Git renames outside a ref
  // transaction, so the hooks never see the new name. A name the archive
  // cannot store stops archiving that repository, in words that say how to
  // undo it; renamed again to an ordinary name, archiving resumes.
  await createRepo('alice', 'renames', false, U.alice);
  const rdir = initDir('renames');
  commitFile(rdir, 'README.md', '# renames\n', 'renames: first');
  push(rdir, httpUrl(U.alice, 'alice/renames'), ['HEAD:refs/heads/main', 'HEAD:refs/heads/topic']);
  await waitArchivedRefs('alice/renames', { timeoutMs: 90000 });
  const odd = await G.api('PATCH', '/repos/alice/renames/branches/topic', { auth: U.alice, json: { name: 't\u00f3pico' } });
  const stuck = await waitFor(async () => {
    const st = (await A.status('alice/renames', archAuth)).data;
    return st?.last_error?.includes('rename it in Gitea') ? st : null;
  }, 90000, 2000);
  commitFile(rdir, 'two.txt', '2\n', 'renames: while stuck');
  const refusedPush = push(rdir, httpUrl(U.alice, 'alice/renames'), ['HEAD:refs/heads/main']);
  L.check('G3.14b', "a branch renamed in Gitea to a name the archive cannot store stops that repository's archiving, saying how to undo it", [200, 201, 204].includes(odd.status) && !!stuck && refusedPush.code !== 0 && /rename it in Gitea/.test(refusedPush.err), `rename ${odd.status}; status ${stuck ? 'stopped in words' : 'not stopped in 90 s'}; push ${refusedPush.code === 0 ? 'ACCEPTED' : remoteSaid(refusedPush.err)}`);
  // Back to its original name: the forge then holds exactly what the
  // archive's head does (nothing new to store), and that is enough.
  const back = await G.api('PATCH', '/repos/alice/renames/branches/t%C3%B3pico', { auth: U.alice, json: { name: 'topic' } });
  const resumed = await waitArchivedRefs('alice/renames', { timeoutMs: 120000 });
  const again = push(rdir, httpUrl(U.alice, 'alice/renames'), ['HEAD:refs/heads/main']);
  const archivedAgain = await waitArchivedRefs('alice/renames', { timeoutMs: 90000 });
  L.check('G3.14c', 'renamed back to its original name, the repository is archived again and pushes are accepted', [200, 201, 204].includes(back.status) && resumed.ok && again.code === 0 && archivedAgain.ok, `rename ${back.status}; ${resumed.diff.join('; ')}; push ${again.code === 0 ? 'ok' : remoteSaid(again.err)}`);

  // A tag of a blob, in its own repository (it can wedge the archive).
  await createRepo('alice', 'blobtag', false, U.alice);
  const bdir = initDir('blobtag');
  commitFile(bdir, 'README.md', '# blobtag\n', 'blobtag: first');
  push(bdir, httpUrl(U.alice, 'alice/blobtag'), ['HEAD:refs/heads/main']);
  await waitSettled('alice/blobtag', { timeoutMs: 90000 });
  const blobOid = GE.git(['hash-object', '-w', '--stdin'], { cwd: bdir, input: 'just a blob\n' }).out.trim();
  sh(bdir, ['tag', 'blobtag', blobOid]);
  const bt = push(bdir, httpUrl(U.alice, 'alice/blobtag'), ['refs/tags/blobtag:refs/tags/blobtag']);
  const accepted = GE.lsRemote(httpUrl(U.alice, 'alice/blobtag')).refs.get('refs/tags/blobtag') === blobOid;
  L.check('G3.15', 'a tag of a blob (not a commit) is refused at push time', bt.code !== 0 && !accepted, accepted ? `ACCEPTED by pre-receive (${remoteSaid(bt.err)})` : remoteSaid(bt.err));
  if (accepted) {
    const stb = await waitFor(async () => {
      const r = await A.status('alice/blobtag', archAuth);
      return r.data?.change_gen <= r.data?.clean_gen ? r.data : null;
    }, 60000);
    commitFile(bdir, 'next.txt', 'next\n', 'blobtag: next');
    const nx = push(bdir, httpUrl(U.alice, 'alice/blobtag'), ['HEAD:refs/heads/main']);
    const rm = push(bdir, httpUrl(U.alice, 'alice/blobtag'), [':refs/tags/blobtag']);
    L.info('G3.15a', 'after the blob tag was accepted', `archive last_error="${stb?.last_error}"; next push to main: ${nx.code === 0 ? 'accepted' : `REFUSED (${remoteSaid(nx.err)})`}; deleting the tag by push: ${rm.code === 0 ? 'accepted' : `REFUSED (${remoteSaid(rm.err)})`}`);
    S.wedged = true;
  }

  // Gitea's read API.
  const cmp = await G.api('GET', '/repos/alice/pub/compare/main...feature', { auth: U.alice });
  const dff = await G.api('GET', `/repos/alice/pub/git/commits/${S.feature}.diff`, { auth: U.alice });
  const cmpShas = (cmp.data?.commits || []).map((c) => c.sha);
  L.check('G3.16', 'compare main...feature and the commit diff through the API', cmp.status === 200 && cmp.data?.total_commits === 1 && cmpShas.includes(S.feature) && dff.status === 200 && dff.text.includes('+++ b/feature.txt') && dff.text.includes('+a feature'), `compare ${cmp.status} total_commits=${cmp.data?.total_commits}; diff ${dff.status}`);
  const hist = await G.api('GET', '/repos/alice/pub/commits?sha=main&limit=10', { auth: U.alice });
  const histShas = (hist.data || []).map((c) => c.sha);
  L.check('G3.17', 'commit history through the API', hist.status === 200 && histShas[0] === S.pubMain && histShas.includes(S.pubFirst), `${hist.status}: ${histShas.map((s) => s.slice(0, 8)).join(',')}`);
  const raw = await G.api('GET', '/repos/alice/pub/raw/README.md?ref=main', { auth: U.alice });
  L.check('G3.18', 'raw file through the API', raw.status === 200 && raw.text === S.readme, `${raw.status}`);
  const tree = await G.api('GET', '/repos/alice/pub/git/trees/main', { auth: U.alice });
  const treeNames = (tree.data?.tree || []).map((e) => e.path).sort();
  const localTree = GE.git(['rev-parse', `${S.pubMain}^{tree}`], { cwd: anonClone }).out.trim();
  L.check('G3.19', 'tree through the API', tree.status === 200 && tree.data?.sha === localTree && treeNames.includes('README.md') && treeNames.includes('src'), `${tree.status}: ${treeNames.join(',')}`);
  const at = await A.get('/api/repos/alice/pub/tree?ref=main', archAuth);
  const ab = await A.get('/api/repos/alice/pub/blob?ref=main&path=README.md', archAuth);
  const acm = await A.get('/api/repos/alice/pub/commits?ref=main&limit=5', archAuth);
  const aNames = (at.data?.entries || []).map((e) => e.name).sort();
  L.check('G3.20', "the archiver's archived views (tree, blob, commits) match Gitea", at.status === 200 && JSON.stringify(aNames) === JSON.stringify(treeNames) && ab.status === 200 && ab.text === S.readme && acm.status === 200 && acm.data?.commits?.[0]?.oid === S.pubMain, `tree ${at.status} [${aNames.join(',')}]; blob ${ab.status}; commits ${acm.status} ${acm.data?.commits?.[0]?.oid?.slice(0, 8)}`);
}

// ---------------------------------------------------------------- G4

async function g4() {
  await createRepo('alice', 'collab', false, U.alice);
  await G.api('PUT', '/repos/alice/collab/collaborators/bob', { auth: U.alice, json: { permission: 'write' } });
  const url = httpUrl(U.alice, 'alice/collab');
  const dir = initDir('collab');
  commitFile(dir, 'README.md', '# collab\n', 'collab: readme');
  S.collabBase = commitFile(dir, 'shared.txt', 'line1\nline2\nline3\n', 'collab: shared');
  push(dir, url, ['HEAD:refs/heads/main']);
  sh(dir, ['checkout', '-q', '-b', 'feature']);
  writeFileSync(join(dir, 'shared.txt'), 'line1 A\nline2\nline3\n');
  writeFileSync(join(dir, 'feat.txt'), 'new feature\n');
  sh(dir, ['add', '.']);
  sh(dir, ['commit', '-qm', 'collab: feature A']);
  push(dir, url, ['HEAD:refs/heads/feature']);
  sh(dir, ['checkout', '-q', '-b', 'conflict', 'main']);
  commitFile(dir, 'shared.txt', 'line1 B\nline2\nline3\n', 'collab: feature B');
  push(dir, url, ['HEAD:refs/heads/conflict']);

  // A push Gitea itself refuses (a protected branch) reserves nothing.
  const wc = await waitArchivedRefs('alice/collab', { timeoutMs: 90000 });
  const prot = await G.api('POST', '/repos/alice/collab/branch_protections', { auth: U.alice, json: { rule_name: 'release*', enable_push: false } });
  const made0 = await reservationsMade();
  sh(dir, ['checkout', '-q', '-b', 'release-1', 'main']);
  commitFile(dir, 'release.txt', 'release\n', 'collab: release');
  const refused = push(dir, httpUrl(U.bob, 'alice/collab'), ['HEAD:refs/heads/release-1']);
  const made1 = await reservationsMade();
  // The same commit on a branch Gitea allows is admitted: a reservation.
  const allowed = push(dir, httpUrl(U.bob, 'alice/collab'), ['HEAD:refs/heads/g40-allowed']);
  const made2 = await reservationsMade();
  L.check('G4.0', "a push Gitea refuses (protected branch) is refused and reserves nothing on the owner's archive account (the same push to an allowed branch reserves)", wc.ok && prot.status === 201 && refused.code !== 0 && made0 >= 0 && made1 === made0 && allowed.code === 0 && made2 > made1, `protection ${prot.status}; push ${refused.code} (${remoteSaid(refused.err)}); reservations made ${made0} -> ${made1}, allowed push ${allowed.code} -> ${made2}`);
  sh(dir, ['checkout', '-q', 'conflict']);

  // Issues.
  const is = await G.api('POST', '/repos/alice/collab/issues', { auth: U.alice, json: { title: 'Crash on start', body: `It crashes. Search word: ${WORDS.pubIssue}` } });
  const n = is.data?.number;
  S.issue = { number: n, title: 'Crash on start' };
  const c1 = await G.api('POST', `/repos/alice/collab/issues/${n}/comments`, { auth: U.bob, json: { body: 'I can reproduce it.' } });
  const c2 = await G.api('POST', `/repos/alice/collab/issues/${n}/comments`, { auth: U.alice, json: { body: 'Thanks, looking into it.' } });
  const cl = await G.api('GET', `/repos/alice/collab/issues/${n}/comments`, { auth: U.alice });
  const who = (cl.data || []).map((c) => c.user?.login);
  L.check('G4.1', 'an issue with comments from bob and alice', is.status === 201 && c1.status === 201 && c2.status === 201 && who.join(',') === 'bob,alice', `issue ${is.status} #${n}; comments by ${who.join(',')}`);
  // Issue and comment attachments are not archived on Autonomi, so the
  // instance accepts none ([attachment] ALLOWED_TYPES); release ones are.
  S.issueAsset = Buffer.from(`crash log ${randomBytes(1536).toString('hex')}\n`);
  const ifd = new FormData();
  ifd.append('attachment', new Blob([S.issueAsset]), 'crash.log');
  const ia = await G.api('POST', `/repos/alice/collab/issues/${n}/assets?name=crash.log`, { auth: U.alice, form: ifd });
  S.issueAssetUrl = ia.data?.browser_download_url;
  const idl = S.issueAssetUrl ? await download(S.issueAssetUrl) : { status: 0, bytes: Buffer.alloc(0) };
  L.check('G4.1a', 'an issue attachment is refused (issue and comment attachments are not archived, so they are disabled)', ia.status === 422 && !S.issueAssetUrl && idl.status === 0, `upload ${ia.status} ${ia.data?.message || ia.text.slice(0, 120)}`);
  const lab = await G.api('POST', '/repos/alice/collab/labels', { auth: U.alice, json: { name: 'bug', color: '#ee0701' } });
  const al = await G.api('POST', `/repos/alice/collab/issues/${n}/labels`, { auth: U.alice, json: { labels: [lab.data?.id] } });
  const i1 = await G.api('GET', `/repos/alice/collab/issues/${n}`, { auth: U.alice });
  L.check('G4.2', 'a label is added to the issue', lab.status === 201 && al.status === 200 && (i1.data?.labels || []).some((x) => x.name === 'bug'), `label ${lab.status}, add ${al.status}`);
  const ms = await G.api('POST', '/repos/alice/collab/milestones', { auth: U.alice, json: { title: 'v1.0' } });
  const ed = await G.api('PATCH', `/repos/alice/collab/issues/${n}`, { auth: U.alice, json: { milestone: ms.data?.id, assignees: ['bob'] } });
  const i2 = await G.api('GET', `/repos/alice/collab/issues/${n}`, { auth: U.alice });
  L.check('G4.3', 'a milestone and an assignee (bob) are set', ms.status === 201 && ed.status === 201 && i2.data?.milestone?.title === 'v1.0' && (i2.data?.assignees || []).map((a) => a.login).join(',') === 'bob', `milestone ${ms.status}, edit ${ed.status}`);
  const close = await G.api('PATCH', `/repos/alice/collab/issues/${n}`, { auth: U.alice, json: { state: 'closed' } });
  const reopen = await G.api('PATCH', `/repos/alice/collab/issues/${n}`, { auth: U.alice, json: { state: 'open' } });
  L.check('G4.4', 'the issue is closed and reopened', close.data?.state === 'closed' && reopen.data?.state === 'open', `${close.status} ${close.data?.state} -> ${reopen.status} ${reopen.data?.state}`);

  // Pull request 1 with a review thread and an approval.
  const pr = await G.api('POST', '/repos/alice/collab/pulls', { auth: U.alice, json: { head: 'feature', base: 'main', title: 'Feature A', body: 'Adds feature A.' } });
  const p1 = pr.data?.number;
  S.pr1 = p1;
  const diff = await G.web('GET', `/alice/collab/pulls/${p1}.diff`);
  const files = await G.api('GET', `/repos/alice/collab/pulls/${p1}/files`, { auth: U.alice });
  const fileNames = (files.data || []).map((x) => x.filename).sort();
  L.check('G4.5', 'a pull request from a branch, with its diff (.diff and the files API)', pr.status === 201 && diff.status === 200 && diff.text.includes('+line1 A') && diff.text.includes('b/feat.txt') && fileNames.join(',') === 'feat.txt,shared.txt', `PR ${pr.status} #${p1}; .diff ${diff.status}; files ${fileNames.join(',')}`);
  const rv = await G.api('POST', `/repos/alice/collab/pulls/${p1}/reviews`, { auth: U.bob, json: { event: 'COMMENT', body: 'A few thoughts.', comments: [{ path: 'shared.txt', body: 'Why A here?', new_position: 1 }] } });
  const rid = rv.data?.id;
  const rc1 = await G.api('GET', `/repos/alice/collab/pulls/${p1}/reviews/${rid}/comments`, { auth: U.alice });
  L.check('G4.6', 'bob reviews the pull request with a line comment', rv.status === 200 && (rc1.data || []).length === 1 && rc1.data[0].path === 'shared.txt', `review ${rv.status} id ${rid}; comments ${(rc1.data || []).length}`);
  const web = await G.login('alice', U.alice.pass);
  const head = (await G.api('GET', `/repos/alice/collab/pulls/${p1}`, { auth: U.alice })).data?.head?.sha;
  const reply = await G.web('POST', `/alice/collab/pulls/${p1}/files/reviews/comments`, { jar: web.jar, form: { origin: 'diff', content: 'Because the spec says so.', side: 'proposed', line: '1', path: 'shared.txt', single_review: 'true', reply: String(rid), latest_commit_id: head } });
  const rc2 = await G.api('GET', `/repos/alice/collab/pulls/${p1}/reviews/${rid}/comments`, { auth: U.alice });
  const thread = (rc2.data || []).map((c) => `${c.user?.login}@${c.path}:${c.position}`);
  L.check('G4.7', 'alice replies in the line-comment thread (web form, cookie session)', web.ok && reply.status === 200 && thread.length === 2 && thread[1] === 'alice@shared.txt:1' && thread[0] === 'bob@shared.txt:1', `reply ${reply.status}; thread ${thread.join(' / ')}`);
  const ap = await G.api('POST', `/repos/alice/collab/pulls/${p1}/reviews`, { auth: U.bob, json: { event: 'APPROVED', body: 'LGTM' } });
  const rvs = await G.api('GET', `/repos/alice/collab/pulls/${p1}/reviews`, { auth: U.alice });
  L.check('G4.8', 'bob approves the pull request', ap.status === 200 && ap.data?.state === 'APPROVED' && (rvs.data || []).some((r) => r.state === 'APPROVED' && r.user?.login === 'bob'), `${ap.status} ${ap.data?.state}`);

  // Pull request 2 conflicts once 1 merges.
  const pr2 = await G.api('POST', '/repos/alice/collab/pulls', { auth: U.alice, json: { head: 'conflict', base: 'main', title: 'Feature B', body: 'Adds feature B.' } });
  const p2 = pr2.data?.number;
  S.pr2 = p2;
  const m0 = await waitFor(async () => {
    const r = await G.api('GET', `/repos/alice/collab/pulls/${p2}`, { auth: U.alice });
    return r.data?.mergeable === true ? r.data : null;
  }, 30000);
  L.check('G4.9', 'the second pull request is mergeable before the first one merges', pr2.status === 201 && !!m0, `PR ${pr2.status} #${p2}`);
  const mg = await G.api('POST', `/repos/alice/collab/pulls/${p1}/merge`, { auth: U.alice, json: { Do: 'merge', merge_title_field: 'Merge feature A' } });
  const merged = await G.api('GET', `/repos/alice/collab/pulls/${p1}`, { auth: U.alice });
  S.mergeSha = merged.data?.merge_commit_sha;
  const mc = S.mergeSha ? await G.api('GET', `/repos/alice/collab/git/commits/${S.mergeSha}`, { auth: U.alice }) : { data: null };
  L.check('G4.10', 'pull request 1 is merged with a merge commit (two parents) on main', mg.status === 200 && merged.data?.merged === true && (mc.data?.parents || []).length === 2 && remoteRef('alice/collab', 'refs/heads/main') === S.mergeSha, `merge ${mg.status}; merge commit ${S.mergeSha?.slice(0, 10)} parents ${(mc.data?.parents || []).length}`);
  const conflicted = await waitFor(async () => {
    const r = await G.api('GET', `/repos/alice/collab/pulls/${p2}`, { auth: U.alice });
    return r.data?.mergeable === false ? r.data : null;
  }, 45000);
  const m2 = await G.api('POST', `/repos/alice/collab/pulls/${p2}/merge`, { auth: U.alice, json: { Do: 'merge' } });
  L.check('G4.11', 'pull request 2 now conflicts: mergeable=false and its merge is refused', !!conflicted && [405, 409].includes(m2.status) && remoteRef('alice/collab', 'refs/heads/main') === S.mergeSha, `mergeable=${conflicted?.mergeable}; merge ${m2.status} "${m2.data?.message}"`);
  const cl2 = await G.api('PATCH', `/repos/alice/collab/pulls/${p2}`, { auth: U.alice, json: { state: 'closed' } });
  const ro2 = await G.api('PATCH', `/repos/alice/collab/pulls/${p2}`, { auth: U.alice, json: { state: 'open' } });
  L.check('G4.12', 'pull request 2 is closed and reopened', cl2.data?.state === 'closed' && ro2.data?.state === 'open', `${cl2.status} ${cl2.data?.state} -> ${ro2.status} ${ro2.data?.state}`);

  // The archive follows.
  const wm = await waitFor(async () => {
    const st = (await A.status('alice/collab', archAuth)).data;
    if (!isSettled(st)) return null;
    const m = await A.manifest('alice/collab', archAuth);
    return manifestRefs(m).get('refs/heads/main') === S.mergeSha ? m : null;
  }, 120000, 2000);
  L.check('G4.13', 'the merge commit is archived (manifest refs/heads/main = merge commit, status clean)', !!wm, wm ? `v${wm.version}` : 'not archived in 120 s');
  // The merged branch deleted (as after most pull requests): its tip, which
  // main reaches, is kept by the hook all the same; the proof in G6 restores
  // the repository with it.
  const delFeature = await G.api('DELETE', '/repos/alice/collab/branches/feature', { auth: U.alice });
  L.check('G4.13a', 'a merged branch is deleted after its pull request', delFeature.status === 204 && !remoteRef('alice/collab', 'refs/heads/feature'), `delete ${delFeature.status}`);
  const w = await waitArchivedRefs('alice/collab', { timeoutMs: 100000, extra: (m) => manifestRefs(m).has(`refs/pull/${p1}/head`) && manifestRefs(m).has(`refs/pull/${p2}/head`) });
  L.check('G4.14', 'pull-request heads are archived (with the next push or after the batch time): manifest refs equal git ls-remote, refs/pull/* included', w.ok, `after ${Math.round(w.waited / 1000)} s; ${w.diff.join('; ') || [...manifestRefs(w.m).keys()].filter((k) => k.startsWith('refs/pull/')).join(',')}`);

  // Forks: Gitea copies the repository without a push; the archiver archives
  // the copy as the fork owner's (paid from their budget).
  const fk = await G.api('POST', '/repos/alice/collab/forks', { auth: U.bob, json: { name: 'collab-fork' } });
  const wf = await waitArchivedRefs('bob/collab-fork', { timeoutMs: 120000 });
  L.check('G4.15', "a fork is archived as its owner's repository, with every ref Gitea gave it", [201, 202].includes(fk.status) && wf.ok, `fork ${fk.status}; ${wf.diff?.join('; ') || 'archived'}`);
  // A pull request from the fork would bring the fork's commits into
  // alice/collab without a push (unmeasured, unpaid): refused.
  sh(dir, ['checkout', '-q', '-b', 'from-fork', 'main']);
  commitFile(dir, 'fork.txt', 'from the fork\n', 'fork: change');
  const fp = push(dir, httpUrl(U.bob, 'bob/collab-fork'), ['HEAD:refs/heads/from-fork']);
  const pulls0 = [...GE.lsRemote(adminUrl('alice/collab')).refs.keys()].filter((k) => k.startsWith('refs/pull/')).length;
  const xpr = await G.api('POST', '/repos/alice/collab/pulls', { auth: U.bob, json: { head: 'bob:from-fork', base: 'main', title: 'From a fork' } });
  const pulls1 = [...GE.lsRemote(adminUrl('alice/collab')).refs.keys()].filter((k) => k.startsWith('refs/pull/')).length;
  const open = await G.api('GET', '/repos/alice/collab/pulls?state=all&limit=50', { auth: U.alice });
  const fromFork = (open.data || []).filter((x) => x.head?.repo?.full_name === 'bob/collab-fork');
  L.check('G4.16', "a pull request from a fork is refused (its commits come from another repository, with no push the archive measured): no pull-request ref, no pull request", fp.code === 0 && xpr.status >= 400 && pulls1 === pulls0 && fromFork.length === 0, `fork push ${fp.code}; PR ${xpr.status} "${String(xpr.data?.message || '').slice(0, 160)}"; refs/pull ${pulls0} -> ${pulls1}; listed from the fork ${fromFork.length}`);
  // Gitea's own pages warn where the action is taken (the forge's custom
  // templates): the comparison from a fork says its pull request is refused,
  // and a private repository's settings say its forks would turn public
  // with it (Gitea gives forks their parent's visibility).
  const bobWeb = await G.login(U.bob.user, U.bob.pass);
  const cmp = bobWeb.ok ? await G.web('GET', '/alice/collab/compare/main...bob/collab-fork:from-fork', { jar: bobWeb.jar }) : { status: 0, text: '' };
  const cmpSame = bobWeb.ok ? await G.web('GET', '/alice/collab/compare/main...conflict', { jar: bobWeb.jar }) : { status: 0, text: '' };
  // Gitea's own control (an element whose class names it), which the forge's
  // style hides from a fork's comparison: if a Gitea upgrade renames it, the
  // style no longer hides it and this fails.
  const gitPrToggle = /<[a-z]+\b[^>]*\bclass="[^"]*\bpullrequest-form-toggle\b[^"]*"/;
  L.check('G4.16b', 'the comparison from a fork says a pull request from it is refused, what to do instead, and hides Gitea\'s "New Pull Request" there (a comparison within the repository has neither)', cmp.status === 200 && cmp.text.includes('id="af-fork-pull-warning"') && cmp.text.includes('id="af-fork-pull-hide"') && gitPrToggle.test(cmp.text) && cmpSame.status === 200 && !cmpSame.text.includes('id="af-fork-pull-warning"') && !cmpSame.text.includes('id="af-fork-pull-hide"'), `fork compare ${cmp.status}; same-repository compare ${cmpSame.status}`);
  const toPrivate = await G.api('PATCH', '/repos/alice/collab', { auth: U.alice, json: { private: true } });
  const aliceWeb = await G.login(U.alice.user, U.alice.pass);
  const settingsPage = aliceWeb.ok ? await G.web('GET', '/alice/collab/settings', { jar: aliceWeb.jar }) : { status: 0, text: '' };
  const toPublic = await G.api('PATCH', '/repos/alice/collab', { auth: U.alice, json: { private: false } });
  const publicPage = aliceWeb.ok ? await G.web('GET', '/alice/collab/settings', { jar: aliceWeb.jar }) : { status: 0, text: '' };
  L.check('G4.16c', "a private repository's settings warn that its forks turn public with it (a public one's do not)", toPrivate.status === 200 && settingsPage.status === 200 && settingsPage.text.includes('id="af-forks-warning"') && toPublic.status === 200 && !publicPage.text.includes('id="af-forks-warning"'), `private ${toPrivate.status}; settings ${settingsPage.status}; public ${toPublic.status}`);
  sh(dir, ['checkout', '-q', 'conflict']);
}

// ---------------------------------------------------------------- G5

async function g5() {
  const rel = await G.api('POST', '/repos/alice/collab/releases', { auth: U.alice, json: { tag_name: 'v1.0', target_commitish: 'main', name: 'Version 1.0', body: 'First release.' } });
  S.release = rel.data;
  S.attachment = randomBytes(6 * 1024 + 123);
  const fd = new FormData();
  fd.append('attachment', new Blob([S.attachment]), 'payload.bin');
  const as = rel.data?.id ? await G.api('POST', `/repos/alice/collab/releases/${rel.data.id}/assets?name=payload.bin`, { auth: U.alice, form: fd }) : { status: 0 };
  S.assetUrl = as.data?.browser_download_url;
  S.assetUuid = as.data?.uuid;
  const dl = S.assetUrl ? await download(S.assetUrl) : { status: 0, bytes: Buffer.alloc(0) };
  L.check('G5.1', 'a release with an attachment; the downloaded attachment has the same SHA-256 (anonymous)', rel.status === 201 && as.status === 201 && dl.status === 200 && sha256(dl.bytes) === sha256(S.attachment), `release ${rel.status}; asset ${as.status}; download ${dl.status} ${dl.bytes.length} B`);
  // A tag Gitea would make with a name the archive cannot store is refused
  // when Gitea writes it; the archive stays usable.
  const odd = await G.api('POST', '/repos/alice/collab/releases', { auth: U.alice, json: { tag_name: 'v1.0-\u03b2', target_commitish: 'main', name: 'Beta' } });
  const oddTag = remoteRef('alice/collab', 'refs/tags/v1.0-\u03b2');
  const after = await waitArchivedRefs('alice/collab', { timeoutMs: 90000 });
  L.check('G5.1b', 'a release whose tag name the archive cannot store is refused, and the archive stays clean', odd.status >= 400 && !oddTag && after.ok, `release ${odd.status} "${String(odd.data?.message || '').slice(0, 120)}"; tag ${oddTag ? 'CREATED' : 'absent'}; ${after.diff?.join('; ') || 'archive clean'}`);
  // A draft release's attachment is archived like any other, but the
  // archive lists it only to those Gitea shows drafts to (writers): an
  // anonymous reader of this public repository neither sees nor counts it.
  const draft = await G.api('POST', '/repos/alice/collab/releases', { auth: U.alice, json: { tag_name: 'v2.0-embargo', target_commitish: 'main', name: 'Embargoed fix', draft: true } });
  const dfd = new FormData();
  dfd.append('attachment', new Blob([randomBytes(2048)]), 'embargoed-fix.patch');
  const das = draft.data?.id ? await G.api('POST', `/repos/alice/collab/releases/${draft.data.id}/assets?name=embargoed-fix.patch`, { auth: U.alice, form: dfd }) : { status: 0 };
  const files = (r) => r?.data?.release_attachments?.files || [];
  const ownerView = await waitFor(async () => {
    const r = await A.get('/api/repos/alice/collab/storage', archAuth);
    return files(r).some((f) => f.name === 'embargoed-fix.patch') ? r : null;
  }, 150000);
  const anonView = await A.get('/api/repos/alice/collab/storage');
  const ownerDraft = files(ownerView).find((f) => f.name === 'embargoed-fix.patch');
  const anonNames = files(anonView).map((f) => f.name);
  L.check('G5.1c', "a draft release's attachment is archived and listed to the owner (marked draft), but neither listed nor counted for an anonymous reader", draft.status === 201 && das.status === 201 && ownerDraft?.draft === true && anonView.status === 200 && !anonNames.includes('embargoed-fix.patch') && !anonView.text.includes('embargoed') && anonView.data?.release_attachments?.stored === (ownerView?.data?.release_attachments?.stored ?? 0) - 1, `draft ${draft.status}; asset ${das.status}; owner sees ${files(ownerView).map((f) => `${f.name}${f.draft ? ' (draft)' : ''}`).join(', ') || 'nothing'} (${ownerView?.data?.release_attachments?.stored}); anonymous ${anonView.status} sees ${anonNames.join(', ') || 'nothing'} (${anonView.data?.release_attachments?.stored})`);

  const names = async (auth) => ((await G.api('GET', '/repos/search?limit=50', { auth })).data?.data || []).map((r) => r.full_name);
  const anonR = await names();
  const bobR = await names(U.bob);
  const carolR = await names(U.carol);
  L.check('G5.2', 'repository search: anonymous sees the public repositories, not the private ones', anonR.includes('alice/pub') && anonR.includes('alice/collab') && !anonR.includes('alice/priv') && !anonR.includes('alice/vis'), anonR.join(','));
  L.check('G5.3', 'repository search: bob (collaborator) finds alice/priv, carol does not', bobR.includes('alice/priv') && !carolR.includes('alice/priv') && !carolR.includes('alice/vis'), `bob: ${bobR.length} repos, priv=${bobR.includes('alice/priv')}; carol: priv=${carolR.includes('alice/priv')}`);
  const us = await G.api('GET', '/users/search?q=ali', { auth: U.carol });
  L.check('G5.4', 'user search finds alice', us.status === 200 && (us.data?.data || []).some((u) => u.login === 'alice'), `${us.status}`);

  // Issue search.
  const pi = await G.api('POST', '/repos/alice/priv/issues', { auth: U.alice, json: { title: 'Private plans', body: `Do not tell. ${WORDS.privIssue}` } });
  const found = async (q, auth) => {
    const r = await G.api('GET', `/repos/issues/search?q=${q}&type=issues&state=all`, { auth });
    return { status: r.status, hits: Array.isArray(r.data) ? r.data.map((i) => `${i.repository?.full_name}#${i.number}`) : [] };
  };
  const pub = await waitFor(async () => {
    const r = await found(WORDS.pubIssue, U.carol);
    return r.hits.includes(`alice/collab#${S.issue?.number}`) ? r : null;
  }, 30000);
  const pubAnon = await found(WORDS.pubIssue);
  L.check('G5.5', 'issue search finds the public issue (carol)', !!pub, `carol: ${pub?.hits?.join(',')}; anonymous: ${pubAnon.status} ${pubAnon.hits.join(',')}`);
  const bobHit = await waitFor(async () => {
    const r = await found(WORDS.privIssue, U.bob);
    return r.hits.includes(`alice/priv#${pi.data?.number}`) ? r : null;
  }, 30000);
  const anonP = await found(WORDS.privIssue);
  const carolP = await found(WORDS.privIssue, U.carol);
  L.check('G5.6', 'issue search: the private issue is found by bob only (not anonymous, not carol)', pi.status === 201 && !!bobHit && anonP.hits.length === 0 && carolP.hits.length === 0, `bob: ${bobHit?.hits?.join(',')}; anonymous ${anonP.status} [${anonP.hits.join(',')}]; carol ${carolP.status} [${carolP.hits.join(',')}]`);

  // Code search (repository indexer).
  const codeHit = async (q, jar, repo) => {
    const r = await G.web('GET', `/explore/code?q=${q}`, { jar });
    return r.status === 200 && r.text.includes(`href="/${repo}/src/`);
  };
  const pubFound = await waitFor(() => codeHit(WORDS.pubCode, undefined, 'alice/pub'), 60000, 2000);
  L.check('G5.7', 'code search finds the public file (anonymous)', !!pubFound, pubFound ? '' : 'not found in 60 s');
  const bobWeb = await G.login('bob', U.bob.pass);
  const carolWeb = await G.login('carol', U.carol.pass);
  const bobFound = await waitFor(() => codeHit(WORDS.privCode, bobWeb.jar, 'alice/priv'), 60000, 2000);
  const anonFound = await codeHit(WORDS.privCode, undefined, 'alice/priv');
  const anonAny = (await G.web('GET', `/explore/code?q=${WORDS.privCode}`)).text.includes('/alice/priv/');
  const carolFound = await codeHit(WORDS.privCode, carolWeb.jar, 'alice/priv');
  L.check('G5.8', 'code search: the private file is found by bob, never shown to anonymous or carol', !!bobFound && !anonFound && !anonAny && !carolFound, `bob ${!!bobFound}; anonymous ${anonFound || anonAny}; carol ${carolFound}`);

  // The archiver's listing.
  const list = async (auth) => ((await A.get('/api/archives', auth)).data || []).map((a) => a.full_name);
  const la = await list();
  const lb = await list(S.bobSession);
  L.check('G5.9', "the archiver's archive list: anonymous sees public archives only, bob also alice/priv", la.includes('alice/pub') && !la.includes('alice/priv') && !la.includes('alice/vis') && !la.includes('alice/doomed') && lb.includes('alice/priv'), `anonymous: ${la.join(',')}; bob has priv: ${lb.includes('alice/priv')}`);
}

// ---------------------------------------------------------------- G6

async function g6() {
  // G6.0 The private case on its own first, without destroying anything.
  const privInfo = await G.api('GET', '/repos/alice/priv', { auth: U.alice });
  const ws = await waitSettled('alice/priv', { timeoutMs: 120000 });
  const card = cards().get(privInfo.data?.id);
  const dest = join(WORK, 'recovered-priv.git');
  const key = join(HOME, 'archiver', 'recovery-root.key');
  let rec = { code: 1, all: 'no recovery card' };
  if (card) {
    const argv = ['recover', '--card', card.file, '--dest', dest, '--devnet-state-dir', join(HOME, 'autonomi'), '--timeout-secs', '120', '--min-version', String(ws.st?.head_version || 1)];
    if (existsSync(key)) argv.push('--recovery-key', key);
    rec = await run(join(HOME, 'bin', 'forge-cli'), argv, { timeoutMs: 300000 });
  }
  const fpA = rec.code === 0 ? inventory(dest) : { error: 'not recovered' };
  const fpB = inventory(giteaDir('alice/priv'));
  const same = !fpA.error && !fpB.error && JSON.stringify(fpA) === JSON.stringify(fpB);
  L.check('G6.0', 'a private (sealed) repository is rebuilt from Autonomi alone, identical (non-destructive: recovery card + recovery root, fingerprint compared)', same && card?.sealed === true, `card sealed=${card?.sealed}; recover exit ${rec.code}: ${tailOf(rec.all, 1).slice(0, 300)}; fingerprint ${same ? 'identical' : `differs (${fpA.error || ''} ${fpB.error || ''})`}`);

  const row = S.doomed?.aid ? await archiveRow(S.doomed.aid) : null;
  L.info('G6.0a', 'the archive of the repository deleted in G2.11, minutes later (archiver database)', row ? `state=${row.state} last_error=${row.last_error} head_version=${row.head_version}` : 'no row');
  // G6.0b A deleted repository's archive takes nothing more: health does not
  // count it as waiting to be archived (it would stay degraded for good).
  let health = null;
  for (let i = 0; i < 60; i++) {
    health = await fetch(`${A.origin}/api/health`).then((r) => r.json()).catch(() => null);
    if (health?.archives?.archiving === 0) break;
    await sleep(2000);
  }
  L.check('G6.0b', "health does not count a deleted repository's archive as a backlog", row?.state === 'tombstoned' && health?.archives?.tombstoned >= 1 && health?.archives?.archiving === 0, `archive ${row?.state}; health ${JSON.stringify(health?.archives)}`);

  // G6.1 The proof covers every repository with history, private ones included;
  // nothing is deleted first. An archive with an error can never settle.
  const all = (await G.api('GET', '/repos/search?limit=50', { auth: ADMIN })).data?.data || [];
  const stuck = [];
  for (const r of all.filter((x) => !x.empty)) {
    const st = (await A.status(r.full_name, archAuth)).data;
    if (st?.last_error || (st && st.state !== 'active')) stuck.push(`${r.full_name}: state=${st.state} last_error=${st.last_error}`);
  }
  L.check('G6.1', `no archive is stuck before the destructive proof (${all.length} repositories, ${all.filter((x) => x.private).length} private, ${all.filter((x) => x.empty).length} without history)`, stuck.length === 0, stuck.join(' || '));
  if (stuck.length) {
    L.check('G6.3', 'prove-restore passes', false, 'not run: a stuck archive can never settle, so the proof cannot pass');
    return;
  }
  const emptyBefore = await G.api('GET', '/repos/alice/empty', { auth: U.alice });
  const emptyDir = existsSync(giteaDir('alice/empty'));
  const listed = all.filter((r) => !r.empty);
  const privateRepo = new Set(listed.filter((r) => r.private).map((r) => r.full_name));
  const repos = listed.map((r) => r.full_name).sort();
  const pre = new Map();
  const notReady = [];
  for (const full of repos) {
    const w = await waitArchivedRefs(full, { timeoutMs: 120000 });
    if (!w.ok) notReady.push(`${full}: ${w.diff.join('; ')}`);
    pre.set(full, GE.lsRemote(adminUrl(full)).refs);
  }
  L.check('G6.2', `every repository in the proof is archived and clean, archive refs = Gitea refs (${repos.join(', ')})`, notReady.length === 0 && repos.length > 0, notReady.join(' || '));

  // G6.2b scripts/mainnet-recover.sh, here on the devnet: from the backup
  // ./run.sh --mainnet asks for (recovery-root.key and recovery/, as in the
  // archiver's folder), every repository comes back as Gitea has it: the
  // same refs and HEAD, and the same complete object history (retained
  // history included: its refs may be cut differently, as G6.4 explains);
  // the same with the cards in cards/; a folder holding both is refused.
  const sameHistory = (x) => (x.error ? x : { refs: x.refs, head: x.head, history_count: x.history_count, history_sha256: x.history_sha256 });
  const recoverScript = join(ROOT, 'scripts', 'mainnet-recover.sh');
  const recoverFrom = async (kit, dest) => {
    const r = await run('bash', [recoverScript, '--kit', kit, '--network', 'devnet', '--devnet-state-dir', join(HOME, 'autonomi'), '--dest', dest], { env: FENV, cwd: ROOT, timeoutMs: 20 * 60000 });
    const got = new Map();
    if (existsSync(dest)) {
      for (const d of readdirSync(dest).filter((n) => n.endsWith('.git'))) got.set(d.replace(/\.[0-9a-f]{16}\.git$/, '').replace('__', '/').toLowerCase(), join(dest, d));
    }
    const differs = [];
    for (const full of repos) {
      const dir = got.get(full.toLowerCase());
      const a = sameHistory(dir ? inventory(dir) : { error: 'not recovered' });
      const b = sameHistory(inventory(giteaDir(full)));
      if (a.error || b.error || JSON.stringify(a) !== JSON.stringify(b)) {
        const what = a.error || b.error || ['refs', 'head', 'history_count', 'history_sha256'].filter((k) => JSON.stringify(a[k]) !== JSON.stringify(b[k])).join(', ');
        differs.push(`${full}: ${what}`);
      }
    }
    return { r, got, differs };
  };
  const kitDest = join(WORK, 'recovered-kit');
  const viaRecovery = await recoverFrom(join(HOME, 'archiver'), kitDest);
  L.check('G6.2b', `mainnet-recover.sh rebuilds every repository from the recovery root and recovery/ alone, identical to Gitea's (${repos.length})`, viaRecovery.r.code === 0 && /RECOVERY DONE/.test(viaRecovery.r.all) && viaRecovery.differs.length === 0, `exit ${viaRecovery.r.code}: ${tailOf(viaRecovery.r.all, 1).slice(0, 200)}; ${viaRecovery.got.size} recovered; ${viaRecovery.differs.join(' || ')}`);
  const cardsKit = join(WORK, 'kit-cards');
  mkdirSync(cardsKit, { recursive: true, mode: 0o700 });
  cpSync(join(HOME, 'archiver', 'recovery-root.key'), join(cardsKit, 'recovery-root.key'));
  cpSync(join(HOME, 'archiver', 'recovery'), join(cardsKit, 'cards'), { recursive: true });
  const viaCards = await recoverFrom(cardsKit, join(WORK, 'recovered-cards'));
  L.check('G6.2c', 'the same with the cards in cards/', viaCards.r.code === 0 && viaCards.differs.length === 0 && viaCards.got.size === viaRecovery.got.size, `exit ${viaCards.r.code}: ${tailOf(viaCards.r.all, 1).slice(0, 200)}; ${viaCards.got.size} recovered; ${viaCards.differs.join(' || ')}`);
  cpSync(join(HOME, 'archiver', 'recovery'), join(cardsKit, 'recovery'), { recursive: true });
  const both = await run('bash', [recoverScript, '--kit', cardsKit, '--network', 'devnet', '--devnet-state-dir', join(HOME, 'autonomi'), '--dest', join(WORK, 'recovered-both')], { env: FENV, cwd: ROOT, timeoutMs: 60000 });
  L.check('G6.2d', 'a folder holding cards in both recovery/ and cards/ is refused, and nothing is written', both.code !== 0 && /both recovery\/ and cards\//.test(both.all) && !existsSync(join(WORK, 'recovered-both')), `exit ${both.code}: ${tailOf(both.all, 1).slice(0, 200)}`);

  // G6.3 The destructive proof.
  say('running scripts/forge.sh prove-restore --yes');
  const pr = await forge(['prove-restore', '--yes'], { timeoutMs: 20 * 60000, echo: true });
  const proofs = join(HOME, 'proofs');
  const files = existsSync(proofs) ? readdirSync(proofs).filter((f) => f.startsWith('prove-') && f.endsWith('.json')).sort() : [];
  let report = null;
  try {
    report = files.length ? JSON.parse(readFileSync(join(proofs, files[files.length - 1]), 'utf8')) : null;
  } catch {
    report = null;
  }
  const proved = (report?.repositories || []).map((r) => r.repo).sort();
  const exitOk = pr.code === 0;
  L.check('G6.3', 'prove-restore passes: RESTORE PROOF PASSED, JSON report ok for every repository', exitOk && /RESTORE PROOF PASSED/.test(pr.all) && report?.ok === true && JSON.stringify(proved) === JSON.stringify(repos), `exit ${pr.code}; report ${files[files.length - 1] || '-'}; proved [${proved.join(', ')}] (private: ${(report?.repositories || []).filter((r) => r.private).map((r) => r.repo).join(', ') || 'none'}; release attachments: ${(report?.repositories || []).reduce((n, r) => n + (r.attachments || 0), 0)}); moved aside: ${(report?.moved_aside?.moved || []).length} paths`);
  S.proofOk = exitOk && report?.ok === true;

  // G6.4.. After the proof. Retained refs are compared by their outermost
  // tips (those nothing else reaches, other retained refs included): the
  // hook keeps the tips a change dropped, a restore every archived tip no
  // branch reaches; the same history (G6.3 compares it object by object).
  const holding = (full, refs) => {
    const [o, n] = full.toLowerCase().split('/');
    const dir = join(HOME, 'gitea', 'data', 'repos', o, `${n}.git`);
    const r = runSync('git', ['-C', dir, 'rev-list', '--objects', '--exclude=refs/retained/*', '--all']);
    const reached = new Set(r.out.split('\n').map((l) => l.split(' ')[0]).filter(Boolean));
    const left = [...new Set([...refs].filter(([name]) => name.startsWith('refs/retained/')).map(([, oid]) => oid))].filter((oid) => !reached.has(oid));
    const kinds = left.length ? runSync('git', ['-C', dir, 'cat-file', '--batch-check=%(objectname) %(objecttype)'], { input: `${left.join('\n')}\n` }).out.split('\n').filter(Boolean).map((l) => l.split(' ')) : [];
    const commits = new Set(kinds.filter(([, k]) => k === 'commit').map(([oid]) => oid));
    const tags = kinds.filter(([, k]) => k !== 'commit').map(([oid]) => oid);
    if (tags.length) {
      for (const l of runSync('git', ['-C', dir, 'cat-file', '--batch-check=%(objectname) %(objecttype)'], { input: `${tags.map((x) => `${x}^{commit}`).join('\n')}\n` }).out.split('\n').filter(Boolean)) {
        const [oid, k] = l.split(' ');
        if (k === 'commit') commits.add(oid);
      }
    }
    const outer = commits.size > 1 ? runSync('git', ['-C', dir, 'merge-base', '--independent', ...commits]).out.split('\n').filter(Boolean) : [...commits];
    const out = new Map([...refs].filter(([name]) => !name.startsWith('refs/retained/')));
    for (const oid of new Set([...outer, ...tags])) out.set(`retained tip ${oid}`, oid);
    return out;
  };
  const diffs = [];
  for (const full of repos) {
    const now = GE.lsRemote(adminUrl(full));
    const d = refDiff(holding(full, pre.get(full)), holding(full, now.refs), 'before', 'after');
    if (!now.ok || d.length) diffs.push(`${full}: ${now.ok ? d.join(', ') : now.err}`);
  }
  L.check('G6.4', 'after the restore Gitea serves the same refs (refs/retained by their outermost tips) for every repository', diffs.length === 0, diffs.join(' || '));
  const cloneErr = [];
  for (const full of repos) {
    const d = join(WORK, `after-${full.replace('/', '-')}`);
    const c = GE.git(['clone', '-q', privateRepo.has(full) ? httpUrl(U.alice, full) : httpUrl(null, full), d]);
    // The forge's own rules (Gitea's receive check ignores three findings of
    // old histories; alice/legacy holds one on purpose).
    const fsck = c.code === 0 ? GE.git(['-c', 'fsck.badTimezone=ignore', '-c', 'fsck.missingSpaceBeforeDate=ignore', '-c', 'fsck.zeroPaddedFilemode=ignore', 'fsck', '--full', '--no-dangling'], { cwd: d }) : { code: 1, err: '' };
    if (c.code !== 0 || fsck.code !== 0) cloneErr.push(`${full}: ${tailOf(c.err)} ${tailOf(fsck.err)}`);
  }
  const readme = existsSync(join(WORK, 'after-alice-pub', 'README.md')) ? readFileSync(join(WORK, 'after-alice-pub', 'README.md'), 'utf8') : '';
  L.check('G6.5', "a fresh clone of every restored repository (anonymous for public ones) works and passes git fsck (the forge's rules)", cloneErr.length === 0 && readme === S.readme, cloneErr.join(' || '));
  const lsPub = GE.lsRemote(adminUrl('alice/pub')).refs;
  L.check('G6.6', 'the rewound (force-push) and deleted-branch tips survived the restore (refs/retained)', lsPub.get(`refs/retained/${S.rewound}`) === S.rewound && lsPub.get(`refs/retained/${S.deletedTip}`) === S.deletedTip, '');
  const issue = await G.api('GET', `/repos/alice/collab/issues/${S.issue?.number}`, { auth: U.alice });
  const comments = await G.api('GET', `/repos/alice/collab/issues/${S.issue?.number}/comments`, { auth: U.alice });
  const pr1 = await G.api('GET', `/repos/alice/collab/pulls/${S.pr1}`, { auth: U.alice });
  const reviews = await G.api('GET', `/repos/alice/collab/pulls/${S.pr1}/reviews`, { auth: U.alice });
  const relNow = await G.api('GET', '/repos/alice/collab/releases/tags/v1.0', { auth: U.alice });
  L.check('G6.7', 'issues, pull requests with reviews and releases are still there (Gitea database kept)', issue.data?.title === S.issue?.title && (comments.data || []).length === 2 && pr1.data?.merged === true && (reviews.data || []).some((r) => r.state === 'APPROVED') && relNow.status === 200 && (relNow.data?.assets || []).length === 1, `issue ${issue.status}; comments ${(comments.data || []).length}; PR merged ${pr1.data?.merged}; reviews ${(reviews.data || []).length}; release ${relNow.status} assets ${(relNow.data?.assets || []).length}`);
  const dl = S.assetUrl ? await download(S.assetUrl) : { status: 0, bytes: Buffer.alloc(0) };
  L.check('G6.8', 'the release attachment (moved away by the proof) downloads after the restore with the same SHA-256', dl.status === 200 && sha256(dl.bytes) === sha256(S.attachment), `download ${dl.status} ${dl.bytes.length} B`);
  const emptyAfter = await G.api('GET', '/repos/alice/empty', { auth: U.alice });
  const emptyLs = GE.lsRemote(httpUrl(null, 'alice/empty'));
  L.check('G6.8b', 'a repository without history (not archived) is left in place by the proof: still listed, empty, its directory there, git ls-remote works', emptyBefore.data?.empty === true && emptyDir && emptyAfter.status === 200 && emptyAfter.data?.empty === true && existsSync(giteaDir('alice/empty')) && emptyLs.ok && emptyLs.refs.size === 0, `before: ${emptyBefore.status} empty=${emptyBefore.data?.empty} dir=${emptyDir}; after: ${emptyAfter.status} empty=${emptyAfter.data?.empty} dir=${existsSync(giteaDir('alice/empty'))}; ls-remote ${emptyLs.ok ? `${emptyLs.refs.size} refs` : emptyLs.err}`);
  const unsettled = [];
  for (const full of repos) {
    const w = await waitSettled(full, { timeoutMs: 60000 });
    if (!w.ok) unsettled.push(`${full}: ${JSON.stringify(w.st)?.slice(0, 200)}`);
  }
  L.check('G6.9', 'the archiver is clean on every restored repository after the restart', unsettled.length === 0, unsettled.join(' || '));
  const pd = join(WORK, 'after-alice-pub');
  const sha = existsSync(pd) ? commitFile(pd, 'after.txt', 'after the restore\n', 'pub: after restore') : '';
  const pp = existsSync(pd) ? push(pd, httpUrl(U.alice, 'alice/pub'), ['HEAD:refs/heads/main']) : { code: 1, err: 'no clone' };
  const wa = await waitArchivedRefs('alice/pub', { timeoutMs: 120000, extra: (m) => manifestRefs(m).get('refs/heads/main') === sha && m.version > (S.pubVersion || 0) });
  L.check('G6.10', 'a push after the restore is admitted and archived as a newer version', pp.code === 0 && wa.ok, `${remoteSaid(pp.err)}; v${wa.m?.version}; ${wa.diff.join('; ')}`);
}

// ------------------------------------------- G6b: operator restore (forge.sh restore)

async function g6b() {
  const full = S.lifecycle?.full;
  if (!full) throw new Error('no renamed repository from G2');
  const dir = giteaDir(full);
  if (!existsSync(dir)) throw new Error(`${dir} does not exist`);
  const before = GE.lsRemote(adminUrl(full)).refs;
  const mainOf = (d) => runSync('git', ['--git-dir', d, 'rev-parse', '--verify', '-q', 'refs/heads/main']).out.trim();
  const listDirs = () => (existsSync(REPOS) ? readdirSync(REPOS).flatMap((o) => readdirSync(join(REPOS, o)).filter((n) => n.endsWith('.git')).map((n) => `${o}/${n}`)) : []);
  const describe = (d) => {
    const m = mainOf(join(REPOS, d));
    return m ? `${d} (repository, main ${m.slice(0, 10)})` : `${d} (not a repository: ${readdirSync(join(REPOS, d)).join('+') || 'empty'})`;
  };
  const st = await forge(['stop'], { timeoutMs: 120000 });
  const aside = join(WORK, 'operator-restore-aside');
  mkdirSync(aside, { recursive: true });
  renameSync(dir, join(aside, basename(dir)));
  // A release attachment lost too (the archive keeps release attachments).
  const att = S.assetUuid ? join(HOME, 'gitea', 'data', 'attachments', S.assetUuid[0], S.assetUuid[1], S.assetUuid) : '';
  const attMoved = !!att && existsSync(att);
  if (attMoved) renameSync(att, join(aside, `attachment-${S.assetUuid}`));
  const dirsBefore = new Set(listDirs());
  say(`running scripts/forge.sh restore with ${full} (renamed from alice/lifecycle, then transferred) and the alice/collab release attachment missing`);
  const rs = await forge(['restore'], { timeoutMs: 10 * 60000, echo: true });
  const created = listDirs().filter((d) => !dirsBefore.has(d));
  const rebuiltMain = existsSync(dir) ? mainOf(dir) : '';
  const atRightPlace = !!rebuiltMain && rebuiltMain === before.get('refs/heads/main');
  const want = `${basename(dirname(dir))}/${basename(dir)}`;
  L.check('G6.11', `scripts/forge.sh restore rebuilds a missing renamed + transferred repository at its current path (${full})`, st.code === 0 && rs.code === 0 && atRightPlace, `restore exit ${rs.code} (${tailOf(rs.all, 1).replace(/\(report:.*$/, '').trim()}); at ${want}: ${existsSync(dir) ? describe(want) : 'nothing'}; it created: ${created.map(describe).join(', ') || 'nothing'}`);
  const orphans = created.filter((d) => d !== want);
  L.info('G6.12', 'directories restore created that Gitea does not list (deleted repositories resurrected, renamed ones under their old name)', orphans.map(describe).join(', ') || 'none');
  if (!atRightPlace) {
    if (existsSync(dir)) renameSync(dir, join(aside, `made-by-restore-${basename(dir)}`));
    renameSync(join(aside, basename(dir)), dir);
    say(`put the original ${full} back so the instance stays consistent`);
  }
  const attBack = attMoved && existsSync(att) && sha256(readFileSync(att)) === sha256(S.attachment);
  if (attMoved && !existsSync(att)) renameSync(join(aside, `attachment-${S.assetUuid}`), att);
  const started = await forge(['start'], { timeoutMs: 15 * 60000 });
  const after = GE.lsRemote(adminUrl(full));
  const d = refDiff(before, after.refs, 'before', 'after');
  const ok = started.code === 0 && after.ok && d.length === 0;
  if (atRightPlace) L.check('G6.13', `after restore + start Gitea serves the rebuilt ${full} with the same refs`, ok, d.join(', ') || after.err || '');
  else L.info('G6.13', `original ${full} put back; after start Gitea serves it with the same refs: ${ok}`, d.join(', ') || after.err || '');
  const dl = S.assetUrl ? await download(S.assetUrl) : { status: 0, bytes: Buffer.alloc(0) };
  L.check('G6.14', 'scripts/forge.sh restore brings back a missing release attachment byte for byte (served by Gitea after start)', attMoved && attBack && dl.status === 200 && sha256(dl.bytes) === sha256(S.attachment), `file moved aside: ${attMoved}; restored identical: ${attBack}; download ${dl.status} ${dl.bytes.length} B`);
}

// ---------------------------------------------------------------- main

process.on('SIGINT', () => {
  stopInstanceSync();
  console.error(`interrupted; instance kept at ${RUN}`);
  process.exit(130);
});
process.on('SIGTERM', () => {
  stopInstanceSync();
  console.error(`terminated; instance kept at ${RUN}`);
  process.exit(143);
});

let crashed = null;
try {
  await s0();
  await section('G1', 'identity and access', g1);
  await section('G2', 'repository lifecycle', g2);
  await section('G3', 'Git over HTTP and SSH', g3);
  await section('G4', 'collaboration', g4);
  await section('G5', 'releases and search', g5);
  await section('G6', 'restore from Autonomi', g6);
  if (S.proofOk) await section('G6b', 'operator restore of a renamed repository', g6b);
  else L.info('G6b', 'operator restore check skipped', 'the destructive proof did not pass');
} catch (e) {
  crashed = e;
  L.check('S0.x', 'the suite ran to its end', false, e.stack || e.message);
} finally {
  try {
    await stopInstance();
  } catch (e) {
    L.check('S9.x', 'stop --all', false, e.message);
    stopInstanceSync();
  }
}

const sum = L.summary();
console.log(sum.text);
writeFileSync(join(RUN, 'e2e-summary.txt'), `${sum.text}\n`);
if (L.failed.length === 0 && !crashed) {
  if (process.env.FORGE_POC_KEEP_TEST_DIRS || process.argv.includes('--keep')) {
    console.log(`\nall checks passed; the instance is kept: ${RUN}`);
  } else {
    rmSync(RUN, { recursive: true, force: true });
    console.log('\nall checks passed; the instance was removed');
  }
  process.exit(0);
}
console.log(`\ninstance kept for inspection: ${RUN}`);
process.exit(1);
