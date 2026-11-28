#!/usr/bin/env node
// Rebuild Gitea's repositories from the local Autonomi network alone.
//
//   node scripts/restore-proof.mjs prove   --home AF_HOME
//   node scripts/restore-proof.mjs restore --home AF_HOME
//
// prove: the destructive proof. With the instance running: wait until every
// repository is archived and its recovery Pointer is at the head, record each
// repository's fingerprint (every ref, HEAD, the retained history, the complete
// object history), fence Gitea and the archiver, move every local copy of the
// history out of their reach (Gitea's repositories, attachments, archive
// downloads, code index and temporary files; the archiver's mirrors, views,
// caches and pending work) into a dated folder in the Trash, rebuild every
// repository from Autonomi (recovery card -> Pointer -> signed manifest ->
// segments), check it against the fingerprint before Gitea sees it, install it,
// restart, and check what Gitea serves and that the archiver finds nothing new.
//
// restore: the operator's recovery after a real loss (no fingerprint): every
// repository Gitea knows whose directory is missing is rebuilt from Autonomi
// and installed. Gitea and the archiver must be stopped (scripts/forge.sh stop).
//
// Usually run through scripts/forge.sh prove-restore / restore. Nothing is
// deleted: what is moved aside stays in the Trash until it is emptied
// (AF_ASIDE_DIR names another folder: the test suites use one of their own).

import { spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { chmodSync, cpSync, existsSync, mkdirSync, readFileSync, readdirSync, renameSync, rmSync, writeFileSync } from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
// Decrypted history and attachments pass through here: everything this tool
// (and forge-cli, which inherits it) creates is private to this user.
process.umask(0o077);
const args = process.argv.slice(2);
const mode = args[0];
const opt = (name) => {
  const i = args.indexOf(`--${name}`);
  return i >= 0 ? args[i + 1] : undefined;
};
const home = path.resolve(opt('home') || path.join(ROOT, '.local', 'forge'));
if (mode !== 'prove' && mode !== 'restore') {
  console.error('usage: restore-proof.mjs prove|restore --home AF_HOME');
  process.exit(2);
}

const say = (msg) => {
  // Local time, as scripts/forge.sh prints it.
  console.error(`[${new Date().toTimeString().slice(0, 8)}] ${msg}`);
};
const fail = (msg) => {
  const e = new Error(msg);
  e.proof = true;
  throw e;
};
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

// ------------------------------------------------------------------ instance

const envText = readFileSync(path.join(home, 'forge.env'), 'utf8');
const env = Object.fromEntries(envText.split('\n').filter((l) => /^[A-Z_]+=/.test(l)).map((l) => {
  const i = l.indexOf('=');
  return [l.slice(0, i), l.slice(i + 1)];
}));
// The proof and restore read the local devnet: a mainnet instance is never
// touched here (its local history would be moved aside for nothing).
if ((env.AF_NETWORK || 'devnet') !== 'devnet') {
  console.error(`${home} archives on Autonomi ${env.AF_NETWORK}: recover it with scripts/mainnet-recover.sh (docs/MAINNET.md); nothing was moved`);
  process.exit(2);
}
const G = path.join(home, 'gitea');
const REPOS = path.join(G, 'data', 'repos');
const ARCH = path.join(home, 'archiver');
const DEVNET_STATE = path.join(home, 'autonomi');
const giteaOrigin = `http://127.0.0.1:${env.AF_GITEA_PORT}`;
const archiverOrigin = `http://127.0.0.1:${env.AF_ARCHIVER_PORT}`;
const serviceToken = readFileSync(path.join(home, 'secrets', 'service-token'), 'utf8').trim();
const recoveryKey = path.join(ARCH, 'recovery-root.key');
const forgeSh = path.join(ROOT, 'scripts', 'forge.sh');
const cliBin = path.join(home, 'bin', 'forge-cli');

function run(cmd, argv, { input, allowFail = false, envExtra = {} } = {}) {
  const r = spawnSync(cmd, argv, { encoding: 'utf8', input, maxBuffer: 256 << 20, env: { ...process.env, ...envExtra } });
  if (r.status !== 0 && !allowFail) fail(`${path.basename(cmd)} ${argv.slice(0, 3).join(' ')} failed: ${(r.stderr || r.stdout || '').trim().slice(-800)}`);
  return r;
}
const cliJson = (argv) => {
  const out = run(cliBin, argv).stdout.trim().split('\n').pop();
  return JSON.parse(out);
};
const forge = (sub, ...rest) => run('bash', [forgeSh, sub, ...rest], { envExtra: { AF_HOME: home } });

async function gitea(p) {
  const res = await fetch(`${giteaOrigin}${p}`, { headers: { authorization: `token ${serviceToken}` } });
  if (!res.ok) fail(`Gitea ${p}: ${res.status}`);
  return res.json();
}

async function healthy(origin, p) {
  try {
    const r = await fetch(`${origin}${p}`, { signal: AbortSignal.timeout(3000) });
    return r.ok;
  } catch {
    return false;
  }
}

/** Every repository Gitea hosts: id, full name, visibility, on-disk path. */
async function giteaRepos() {
  const out = [];
  for (let page = 1; page <= 200; page++) {
    const r = await gitea(`/api/v1/repos/search?limit=50&page=${page}`);
    for (const x of r.data || []) {
      const [owner, name] = x.full_name.split('/');
      out.push({ id: x.id, full_name: x.full_name, private: x.private, empty: x.empty, dir: path.join(REPOS, owner.toLowerCase(), `${name.toLowerCase()}.git`) });
    }
    if (!r.data || r.data.length < 50) break;
  }
  return out;
}

/** Recovery cards by forge repository id (they hold no key; written by the archiver). */
function cards() {
  const dir = path.join(ARCH, 'recovery');
  const out = new Map();
  if (!existsSync(dir)) return out;
  for (const f of readdirSync(dir).filter((n) => n.endsWith('.json'))) {
    const c = JSON.parse(readFileSync(path.join(dir, f), 'utf8'));
    if (c.forge_instance === env.AF_INSTANCE) out.set(c.forge_repo_id, { ...c, file: path.join(dir, f) });
  }
  return out;
}

async function archiveRow(aid) {
  const { DatabaseSync } = await import('node:sqlite');
  const db = new DatabaseSync(path.join(ARCH, 'archive.db'), { readOnly: true });
  try {
    const row = db.prepare('SELECT head_version, change_gen, clean_gen, pointer_version, last_error, state, visibility, record_artifacts FROM archives WHERE archive_id = ?').get(aid) || null;
    const jobs = db.prepare('SELECT COUNT(*) AS n FROM jobs WHERE archive_id = ?').get(aid)?.n ?? 0;
    const artifacts = db.prepare('SELECT uuid FROM artifacts WHERE archive_id = ?').all(aid).map((r) => r.uuid);
    return row ? { ...row, jobs, artifacts } : null;
  } finally {
    db.close();
  }
}

const settled = (row) => row && row.change_gen <= row.clean_gen && row.jobs === 0 && !row.last_error && row.head_version > 0 && row.pointer_version === row.head_version;
/** Every attachment of `atts` is stored and listed in the published recovery record. */
const attachmentsArchived = (row, atts) => atts.every((a) => row.artifacts.includes(a.uuid)) && row.record_artifacts >= row.artifacts.length;

const sha256 = (buf) => createHash('sha256').update(buf).digest('hex');
const attachmentPath = (uuid) => path.join(G, 'data', 'attachments', uuid[0], uuid[1], uuid);

/** The repository's release attachments, each downloaded and hashed through Gitea. */
async function attachments(full) {
  const out = [];
  for (let page = 1; page <= 50; page++) {
    const rels = await gitea(`/api/v1/repos/${full}/releases?limit=50&page=${page}`);
    for (const rel of rels) {
      for (const a of rel.assets || []) {
        const res = await fetch(`${giteaOrigin}/attachments/${a.uuid}`, { headers: { authorization: `token ${serviceToken}` } });
        if (!res.ok) fail(`${full}: attachment ${a.name}: download ${res.status}`);
        out.push({ uuid: a.uuid, name: a.name, tag: rel.tag_name, size: a.size, sha256: sha256(Buffer.from(await res.arrayBuffer())) });
      }
    }
    if (rels.length < 50) break;
  }
  return out.sort((x, y) => (x.uuid < y.uuid ? -1 : 1));
}

function fingerprint(dir) {
  const inv = cliJson(['inventory', '--repo', dir]);
  return { refs: inv.refs, head: inv.head, retained: unreachedRetained(dir, inv.retained), retained_refs: [...new Set((inv.retained || []).map(String))].sort(), history_count: inv.history_count, history_sha256: inv.history_sha256, reachable_count: inv.reachable_count, reachable_sha256: inv.reachable_sha256 };
}

/**
 * Of the retained objects, those nothing else reaches, other retained ones
 * included: the tips of the history only retention keeps. The forge's hook
 * keeps the tips a change dropped (also one another ref still reaches: a
 * merged branch deleted); a restore keeps every archived tip no branch
 * reaches (also an earlier tip of a branch later moved on, then deleted).
 * Their outermost tips are the same history, and the object history is
 * compared in full besides.
 */
function unreachedRetained(dir, retained) {
  const r = run('git', ['-C', dir, 'rev-list', '--objects', '--exclude=refs/retained/*', '--all'], { allowFail: true });
  if (r.status !== 0) fail(`cannot list what ${dir} reaches: ${(r.stderr || '').trim()}`);
  const reached = new Set(r.stdout.split('\n').map((l) => l.split(' ')[0]).filter(Boolean));
  const left = [...new Set((retained || []).map(String))].filter((oid) => !reached.has(oid));
  if (!left.length) return [];
  // Commits as they are, tags by the commits they point at: the outermost of
  // them, and every retained tag object (a tag holds history of its own).
  const kinds = run('git', ['-C', dir, 'cat-file', '--batch-check=%(objectname) %(objecttype)'], { input: `${left.join('\n')}\n`, allowFail: true });
  if (kinds.status !== 0) fail(`cannot read the retained objects of ${dir}: ${(kinds.stderr || '').trim()}`);
  const commits = new Set();
  const tags = [];
  for (const line of kinds.stdout.split('\n').filter(Boolean)) {
    const [oid, kind] = line.split(' ');
    if (kind === 'commit') commits.add(oid);
    else tags.push(oid);
  }
  if (tags.length) {
    const peeled = run('git', ['-C', dir, 'cat-file', '--batch-check=%(objectname) %(objecttype)'], { input: `${tags.map((t) => `${t}^{commit}`).join('\n')}\n`, allowFail: true });
    for (const line of peeled.stdout.split('\n').filter(Boolean)) {
      const [oid, kind] = line.split(' ');
      if (kind === 'commit') commits.add(oid);
    }
  }
  let outer = [...commits];
  if (outer.length > 1) {
    // The ones no other one reaches: every commit the others' parents
    // reach, listed through standard input (any number of commits).
    const anc = run('git', ['-C', dir, 'rev-list', '--stdin'], { input: `${outer.map((c) => `${c}^@`).join('\n')}\n`, allowFail: true });
    if (anc.status !== 0) fail(`cannot compare the retained commits of ${dir}: ${(anc.stderr || '').trim()}`);
    const reachedFromOthers = new Set(anc.stdout.split('\n').filter(Boolean));
    outer = outer.filter((c) => !reachedFromOthers.has(c));
  }
  return [...new Set([...outer, ...tags])].sort();
}

/** The refs (but retained ones) of the archive's head manifest, as the
 * archiver serves it to the service account. */
async function archivedRefs(full) {
  const res = await fetch(`${archiverOrigin}/api/repos/${full}/manifest`, { headers: { authorization: `token ${serviceToken}` } }).catch(() => null);
  if (!res?.ok) fail(`${full}: the archive's head manifest cannot be read (${res ? res.status : 'unreachable'}); nothing was moved`);
  const env = await res.json();
  const m = JSON.parse(Buffer.from(env.payload_b64, 'base64').toString('utf8'));
  // HEAD too: a default branch changed since the last version shows here.
  return { version: m.version, refs: [`HEAD ${m.head}`, ...m.refs.map((r) => `${r.name} ${r.oid}`)].sort() };
}

const sameFingerprint = (a, b) => JSON.stringify(a) === JSON.stringify(b);

function moveAside(items, label, progress = null) {
  const trashRoot = process.env.AF_ASIDE_DIR
    ? path.resolve(process.env.AF_ASIDE_DIR)
    : existsSync(path.join(os.homedir(), '.Trash')) ? path.join(os.homedir(), '.Trash') : path.join(ROOT, '.local', 'trash');
  const dest = path.join(trashRoot, `autonomi-forge-${label}-${new Date().toISOString().replace(/[:.]/g, '-')}`);
  mkdirSync(dest, { recursive: true, mode: 0o700 });
  chmodSync(dest, 0o700);
  const moved = [];
  if (progress) progress.dest = dest;
  for (const p of items) {
    if (!existsSync(p)) continue;
    const target = path.join(dest, path.relative(home, p).replace(/[\\/]/g, '__'));
    try {
      renameSync(p, target);
    } catch (e) {
      // The Trash on another volume: a copy, then the original removed
      // (a move across volumes, nothing lost).
      if (e.code !== 'EXDEV') throw e;
      cpSync(p, target, { recursive: true, preserveTimestamps: true });
      rmSync(p, { recursive: true, force: true });
    }
    moved.push(path.relative(home, p));
    if (progress) progress.moved.push(path.relative(home, p));
  }
  return { dest, moved };
}

function recover(card, dest, minVersion, artifactsDir) {
  mkdirSync(path.dirname(dest), { recursive: true });
  const argv = ['recover', '--card', card.file, '--dest', dest, '--devnet-state-dir', DEVNET_STATE, '--timeout-secs', '120'];
  if (minVersion) argv.push('--min-version', String(minVersion));
  if (card.sealed) argv.push('--recovery-key', recoveryKey);
  if (artifactsDir) argv.push('--artifacts-dir', artifactsDir);
  const t0 = Date.now();
  const rec = cliJson(argv);
  return { ...rec, seconds: (Date.now() - t0) / 1000 };
}

/**
 * Whether Autonomi serves archive `o` at the version checked: '' when one
 * recovery from the network alone (into `dir`) gives that version, else why
 * not. Its copy is only a rehearsal: step 4 recovers again, after the move.
 */
function networkServes(o, dir) {
  const dest = path.join(dir, `${o.id}.git`);
  mkdirSync(dir, { recursive: true, mode: 0o700 });
  const argv = ['recover', '--card', o.card.file, '--dest', dest, '--devnet-state-dir', DEVNET_STATE, '--timeout-secs', '120', '--min-version', String(o.version)];
  if (o.card.sealed) argv.push('--recovery-key', recoveryKey);
  const r = run(cliBin, argv, { allowFail: true });
  let rec = null;
  try {
    rec = JSON.parse((r.stdout || '').trim().split('\n').pop());
  } catch {
    rec = null;
  }
  if (r.status !== 0) return `Autonomi did not serve its archive before anything was moved: ${(r.stderr || r.stdout || '').trim().slice(-300)}`;
  if (rec?.report?.version !== o.version) return `Autonomi served v${rec?.report?.version}, not the v${o.version} checked`;
  return '';
}

/** Refuse to go on while any process holds a file (or its working
 * directory) under one of `dirs`; refuse too when that cannot be checked. */
function fenced(dirs) {
  for (const d of dirs.filter((x) => existsSync(x))) {
    const r = spawnSync('lsof', ['-n', '-P', '+D', d], { encoding: 'utf8', maxBuffer: 64 << 20 });
    if (r.error) fail(`cannot check that nothing still uses ${d} (lsof: ${r.error.message}); nothing was moved`);
    // lsof exits 1 when nothing is open; other output lists the holders.
    const holders = (r.stdout || '').trim().split('\n').slice(1).filter(Boolean);
    if (holders.length) fail(`processes still hold files under ${path.relative(home, d) || d} after the stop; nothing was moved:\n${holders.slice(0, 5).join('\n')}`);
  }
}

/** Put an attachment at Gitea's storage path, atomically (a temporary file
 * renamed into place), after checking its SHA-256. */
function installAttachment(from, uuid, want) {
  const bytes = readFileSync(from);
  if (want && sha256(bytes) !== want) fail(`attachment ${uuid}: the recovered bytes do not match their hash`);
  const target = attachmentPath(uuid);
  mkdirSync(path.dirname(target), { recursive: true });
  const tmp = `${target}.restore-${process.pid}`;
  writeFileSync(tmp, bytes);
  renameSync(tmp, target);
}

/** Gitea's database, read-only (the instance is stopped when `restore` runs). */
async function giteaDb() {
  const { DatabaseSync } = await import('node:sqlite');
  return new DatabaseSync(path.join(G, 'data', 'gitea.db'), { readOnly: true });
}

/** Where Gitea keeps repository `id` now (`<root>/<owner>/<name>.git`, lower
 * case), from its own database: never from the name a recovery card was
 * written with (repositories are renamed and transferred, names reused). */
function repoDirById(db, id) {
  const r = db.prepare('SELECT r.lower_name AS name, u.lower_name AS owner FROM repository r JOIN "user" u ON u.id = r.owner_id WHERE r.id = ?').get(id);
  return r ? { dir: path.join(REPOS, r.owner, `${r.name}.git`), full: `${r.owner}/${r.name}` } : null;
}

/** The release attachments Gitea's database lists for repository `id`. */
function releaseAttachments(db, id) {
  return db.prepare('SELECT uuid FROM attachment WHERE repo_id = ? AND release_id > 0').all(id).map((r) => r.uuid);
}

function install(staging, dir) {
  if (existsSync(dir)) fail(`${dir} exists: refusing to replace a repository Gitea still has`);
  mkdirSync(path.dirname(dir), { recursive: true });
  renameSync(staging, dir); // Gitea sees no repository, then the whole one
  const sidecar = staging.replace(/\.git$/, '.segments');
  if (existsSync(sidecar)) moveAside([sidecar], 'restore-working-files');
}

/** Git's environment for reading through Gitea as the service account: the
 * credential travels in Git's environment configuration, never in argv or a URL. */
const gitAuthEnv = () => ({
  GIT_CONFIG_COUNT: '1',
  GIT_CONFIG_KEY_0: 'http.extraHeader',
  GIT_CONFIG_VALUE_0: `Authorization: Basic ${Buffer.from(`archiver:${serviceToken}`).toString('base64')}`,
  GIT_TERMINAL_PROMPT: '0',
});

function lsRemote(full) {
  // Loopback only: no proxy from the environment or Git's configuration
  // (the service token travels in a header).
  const r = run('git', ['-c', 'credential.helper=', '-c', 'http.proxy=', 'ls-remote', `${giteaOrigin}/${full}.git`], { envExtra: { ...gitAuthEnv(), GIT_CONFIG_NOSYSTEM: '1', http_proxy: '', https_proxy: '', HTTP_PROXY: '', HTTPS_PROXY: '', ALL_PROXY: '', all_proxy: '' } });
  return r.stdout.trim().split('\n').filter(Boolean).map((l) => l.split('\t').reverse()).filter(([n]) => n !== 'HEAD' && !n.endsWith('^{}') && !n.startsWith('refs/retained/')).sort((a, b) => (a[0] < b[0] ? -1 : a[0] > b[0] ? 1 : 0));
}

// ------------------------------------------------------------------- prove

/** How far the proof got, and what it could not prove. */
const proofState = { stopped: false, destroyed: false, started: false, notProven: [], progress: { dest: null, moved: [] } };

async function prove() {
  if (!(await healthy(giteaOrigin, '/api/healthz')) || !(await healthy(archiverOrigin, '/api/info'))) fail('the instance is not running (scripts/forge.sh start)');
  const repos = (await giteaRepos()).filter((r) => !r.empty);
  if (!repos.length) fail('Gitea hosts no repository with history: nothing to prove');
  // What the archiver batches (a change of pull-request heads alone waits
  // for the next push or the batch time) is archived now: the proof compares
  // the archive with Gitea exactly.
  const operatorToken = readFileSync(path.join(home, 'secrets', 'operator-token'), 'utf8').trim();
  const flush = await fetch(`${archiverOrigin}/api/admin/archive-now`, { method: 'POST', headers: { 'x-operator-token': operatorToken } }).catch(() => null);
  if (!flush?.ok) fail(`the archiver did not take its batched changes now (${flush ? flush.status : 'unreachable'})`);
  // 1. Everything archived, Pointers at the head.
  say(`waiting until all ${repos.length} repositories are archived and discoverable`);
  const byId = new Map();
  const atts = new Map();
  for (const r of repos) atts.set(r.id, await attachments(r.full_name));
  // A repository its archive does not hold whole (never archived, stopped
  // with an error, still archiving after 4 minutes) cannot be proven: it is
  // left in place, untouched, and named with its reason; the others are.
  // A repository seen settled once during the wait counts as settled (the
  // reconciler bumps every archive every 30 s: a sample can catch a healthy
  // one between its bump and its clean; the checks after the stop catch any
  // real change). Only one never seen settled is named, with its reason.
  const notProven = new Map();
  for (let i = 0; i < 120; i++) {
    const cs = cards();
    const pending = [];
    for (const r of repos) {
      const card = cs.get(r.id);
      const row = card ? await archiveRow(card.archive_id) : null;
      // Sealed archives store release attachments; a legacy plaintext one does not.
      const want = row?.visibility === 'private' ? atts.get(r.id) : [];
      if (settled(row) && attachmentsArchived(row, want)) byId.set(r.id, { card, row });
      else if (!byId.has(r.id) || row?.last_error) {
        byId.delete(r.id);
        const reason = !card ? 'never archived (no recovery card)' : row?.last_error ? `its archive reports: ${row.last_error}` : !settled(row) ? 'still being archived' : 'release attachments not all stored yet';
        pending.push({ r, reason });
      }
    }
    if (!pending.length) break;
    if (i === 119) for (const { r, reason } of pending) notProven.set(r.id, { repo: r.full_name, reason });
    else await sleep(2000);
  }
  // 2. Fingerprints, then the fence: nothing can change a repository after it.
  const oracle = [];
  for (const r of repos.filter((x) => byId.has(x.id) && !notProven.has(x.id))) {
    const o = { ...r, fp: fingerprint(r.dir), version: byId.get(r.id).row.head_version, card: byId.get(r.id).card, attachments: byId.get(r.id).card.sealed ? atts.get(r.id) : [] };
    // The archive must hold exactly Gitea's refs before anything is
    // destroyed (a change the archiver has not taken yet would only show
    // after it).
    const gitea = [`HEAD ${o.fp.head}`, ...o.fp.refs.map(([n, oid]) => `${n} ${oid}`).filter((l) => !l.startsWith('refs/retained/'))].sort();
    const head = await archivedRefs(o.full_name);
    const archived = head.refs;
    // The version compared is the one proven (a push archived meanwhile is
    // a later version than step 1 saw).
    if (JSON.stringify(gitea) === JSON.stringify(archived)) oracle.push({ ...o, version: head.version });
    else notProven.set(r.id, { repo: r.full_name, reason: `its archive's head (v${head.version}) does not hold Gitea's refs yet (${gitea.filter((x) => !archived.includes(x)).concat(archived.filter((x) => !gitea.includes(x))).slice(0, 3).join('; ')})` });
  }
  for (const n of notProven.values()) say(`${n.repo}: NOT PROVEN, left in place untouched: ${n.reason}`);
  if (!oracle.length) fail('no repository can be proven (see above); nothing was moved');
  // Before anything is stopped or moved: Autonomi must serve each archive's
  // head as checked (one recovery from the network alone, a rehearsal of
  // step 4). A network that crashed or degraded is found here, with nothing
  // moved; an archive it does not serve is left in place untouched.
  say('checking that Autonomi serves every archive, before anything is moved');
  const rehearsal = path.join(home, 'restore-rehearsal');
  for (const o of [...oracle]) {
    const why = networkServes(o, rehearsal);
    if (why) {
      say(`${o.full_name}: NOT PROVEN, left in place untouched: ${why}`);
      notProven.set(o.id, { repo: o.full_name, reason: why });
      oracle.splice(oracle.indexOf(o), 1);
    }
  }
  if (existsSync(rehearsal)) moveAside([rehearsal], 'restore-proof-rehearsal');
  if (!oracle.length) fail('Autonomi served none of the archives (see above); nothing was moved');
  proofState.notProven = [...notProven.values()];
  say('stopping Gitea and the archiver');
  forge('stop');
  proofState.stopped = true;
  if (await healthy(giteaOrigin, '/api/healthz')) fail('something still answers on Gitea\'s port after the stop');
  // The fence: no process may still hold a file in what is checked and moved
  // (a Git process or hook that outlived its server could still write).
  fenced([REPOS, path.join(G, 'data', 'attachments'), path.join(ARCH)]);
  // The archive as it was checked: same head, no job, the Pointer at the
  // head (a reconcile pass the stop cut short only bumped generations, which
  // the fingerprint below makes harmless: Gitea's copy did not change).
  // One that moved meanwhile (a push archived, Gitea's copy changed) is set
  // aside as not proven: it is not destroyed.
  for (const o of [...oracle]) {
    const row = await archiveRow(o.card.archive_id);
    let why = '';
    if (!row || row.head_version !== o.version || row.jobs > 0 || row.pointer_version !== row.head_version) why = `its archive moved while the services stopped (v${o.version}, now v${row?.head_version}${row?.jobs ? ', a job pending' : ''})`;
    else if (!sameFingerprint(fingerprint(o.dir), o.fp)) why = "Gitea's copy changed while the services stopped";
    if (why) {
      say(`${o.full_name}: NOT PROVEN, left in place untouched: ${why}`);
      proofState.notProven.push({ repo: o.full_name, reason: why });
      oracle.splice(oracle.indexOf(o), 1);
    }
  }
  if (!oracle.length) fail('no repository can be proven (see above); nothing was moved');
  // And once more right before the destruction: the checks above take time.
  fenced([REPOS, path.join(G, 'data', 'attachments'), path.join(ARCH)]);
  // 3. Destroy every local copy of the history: each repository's Git
  // directory and each release attachment the proof rebuilds and checks, plus
  // the disposable copies and caches (archive downloads, the code index,
  // temporary files, the archiver's mirrors and caches). Nothing else is
  // touched: repositories without history, issue and comment attachments,
  // and a legacy archive's release attachments (not archived) stay in place.
  // From here on the destruction has started (a move across volumes can
  // fail part-way): a failure says what was moved, and where.
  proofState.destroyed = true;
  const aside = moveAside([
    ...oracle.map((o) => o.dir),
    ...oracle.flatMap((o) => o.attachments.map((a) => attachmentPath(a.uuid))),
    path.join(G, 'data', 'repo-archive'), path.join(G, 'data', 'indexers'), path.join(G, 'data', 'tmp'),
    path.join(ARCH, 'mirrors'), path.join(ARCH, 'views'), path.join(ARCH, 'cache'), path.join(ARCH, 'manifest-cache'), path.join(ARCH, 'pending'), path.join(ARCH, 'evicted'), path.join(ARCH, 'quarantine'),
  ], 'restore-proof-destroyed', proofState.progress);
  say(`moved out of reach: ${aside.moved.join(', ')} -> ${aside.dest}`);
  try {
    return await rebuildAll(oracle, aside);
  } catch (e) {
    // After the destruction: say where the originals are and how to go on,
    // as far as the run got.
    e.message = proofState.started
      ? `${e.message}\nThe rebuilt repositories are installed and the instance was started again; the originals are in ${aside.dest} (unchanged), to compare.`
      : `${e.message}\nThe originals are in ${aside.dest} (unchanged). To rebuild from Autonomi: scripts/forge.sh stop, then scripts/forge.sh restore; or move them back from there, then scripts/forge.sh start.`;
    throw e;
  }
}

async function rebuildAll(oracle, aside) {
  // 4. Rebuild from Autonomi alone, check before installing.
  const results = [];
  mkdirSync(path.join(home, 'restore-staging'), { recursive: true });
  for (const o of oracle) {
    const staging = path.join(home, 'restore-staging', `${o.id}-${Date.now()}.git`);
    const artDir = staging.replace(/\.git$/, '.artifacts');
    const rec = recover(o.card, staging, o.version, o.card.sealed ? artDir : null);
    const restoredAtts = o.attachments.map((a) => {
      const f = path.join(artDir, a.uuid);
      return { ...a, ok: existsSync(f) && sha256(readFileSync(f)) === a.sha256 };
    });
    const fp = fingerprint(staging);
    // What the forge checks on receive (Gitea's transfer.fsckObjects and the
    // three findings it ignores in old histories).
    const fsck = run('git', ['-C', staging, '-c', 'fsck.badTimezone=ignore', '-c', 'fsck.missingSpaceBeforeDate=ignore', '-c', 'fsck.zeroPaddedFilemode=ignore', 'fsck', '--full', '--no-dangling'], { allowFail: true });
    const checks = {
      'refs and object ids': JSON.stringify(fp.refs) === JSON.stringify(o.fp.refs),
      HEAD: fp.head === o.fp.head,
      'retained history (force-pushed-away and deleted tips)': JSON.stringify(fp.retained) === JSON.stringify(o.fp.retained),
      'complete object history (count and SHA-256)': fp.history_count === o.fp.history_count && fp.history_sha256 === o.fp.history_sha256,
      'version recovered = version archived before the destruction': rec.report?.version === o.version,
      'read from Autonomi only (reads, no writes)': rec.store.autonomi_gets > 0 && rec.store.autonomi_puts === 0 && rec.store.autonomi_pointer_puts === 0,
      'git fsck (as the forge checks what it receives)': fsck.status === 0,
      'release attachments (SHA-256 of each)': restoredAtts.every((a) => a.ok),
    };
    const failed = Object.entries(checks).filter(([, ok]) => !ok).map(([n]) => n);
    if (failed.length) fail(`${o.full_name}: the rebuilt repository differs (${failed.join(', ')}); staging kept at ${staging}`);
    install(staging, o.dir);
    for (const a of o.attachments) installAttachment(path.join(artDir, a.uuid), a.uuid, a.sha256);
    if (existsSync(artDir)) moveAside([artDir], 'restore-working-files');
    // A retained ref whose commit a ref or another retained commit still
    // reaches (a merged branch, then deleted; an older force-pushed tip
    // under a newer one) holds no history of its own: the rebuild recreates
    // only the tips nothing else reaches. Said, not hidden behind "identical"
    // (compared by commit, not by count).
    const after = new Set(fp.retained_refs);
    const notRecreated = o.fp.retained_refs.filter((oid) => !after.has(oid)).length;
    results.push({ repo: o.full_name, private: o.private, sealed: !!o.card.sealed, version: o.version, refs: o.fp.refs.length, objects: o.fp.history_count, attachments: o.attachments.length, retained_refs_before: o.fp.retained_refs.length, retained_refs_after: fp.retained_refs.length, retained_refs_not_recreated: notRecreated, seconds: rec.seconds, autonomi_gets: rec.store.autonomi_gets, checks });
    const note = notRecreated ? `; ${notRecreated} refs/retained/* not recreated: a ref or another retained commit reaches their commits, so no history is missing` : '';
    say(`${o.full_name}: rebuilt v${o.version} from Autonomi in ${rec.seconds.toFixed(1)} s (${o.fp.refs.length} refs, ${o.fp.history_count} objects, ${o.attachments.length} attachments): objects, refs and HEAD identical${note}`);
  }
  // 5. Gitea's own hooks, ours, then the services.
  regenerateHooks();
  // Each archive's generation now: step 6 waits for the reconciler to have
  // looked at every repository since (a generation past it, cleaned).
  const genBefore = new Map();
  for (const o of oracle) genBefore.set(o.card.archive_id, (await archiveRow(o.card.archive_id))?.change_gen ?? 0);
  say('starting Gitea and the archiver again');
  forge('start');
  proofState.started = true;
  for (const o of oracle) {
    const served = lsRemote(o.full_name);
    const want = o.fp.refs.map(([n, oid]) => [n, oid]);
    if (JSON.stringify(served) !== JSON.stringify(want)) fail(`${o.full_name}: Gitea serves different refs after the restore`);
    const back = o.attachments.length ? await attachments(o.full_name) : [];
    for (const a of o.attachments) {
      if (!back.some((b) => b.uuid === a.uuid && b.sha256 === a.sha256)) fail(`${o.full_name}: Gitea does not serve attachment ${a.name} identically after the restore`);
    }
  }
  // 6. The archiver re-reads every repository (its first pass rebuilds the
  // copies the proof moved away, from Autonomi) and finds nothing new: a generation past the one
  // before the start, cleaned, at the same version. The time allowed grows
  // with the number of repositories.
  const until = Date.now() + (120 + 30 * oracle.length) * 1000;
  for (;;) {
    let ok = 0;
    for (const o of oracle) {
      const row = await archiveRow(o.card.archive_id);
      if (settled(row) && row.head_version === o.version && row.clean_gen > genBefore.get(o.card.archive_id)) ok++;
      else if (row && row.head_version > o.version) fail(`${o.full_name}: the archiver wrote a new version after the restore (v${row.head_version})`);
    }
    if (ok === oracle.length) break;
    if (Date.now() > until) fail(`the archiver did not re-check every restored repository in time (${ok} of ${oracle.length})`);
    await sleep(2000);
  }
  return { ok: proofState.notProven.length === 0, repositories: results, not_proven: proofState.notProven, moved_aside: aside };
}

/** The pinned Gitea version (scripts/gitea.lock), the one forge.sh runs:
 * forge.env may still name an older one after an upgrade. */
function giteaVersion() {
  const lock = readFileSync(path.join(ROOT, 'scripts', 'gitea.lock'), 'utf8');
  const v = lock.split('\n').find((l) => l.startsWith('version '))?.split(' ')[1]?.trim();
  if (!v) fail('scripts/gitea.lock names no Gitea version');
  return v;
}

function regenerateHooks() {
  // forge.sh checks the pinned Gitea against scripts/gitea.lock first.
  forge('install-hooks');
  const bin = path.join(ROOT, '.local', 'tools', `gitea-${giteaVersion()}`, 'gitea');
  run(bin, ['--config', path.join(G, 'custom', 'conf', 'app.ini'), '--work-path', G, 'admin', 'regenerate', 'hooks']);
  forge('install-hooks');
}

// ----------------------------------------------------------------- restore

async function restore() {
  if (await healthy(giteaOrigin, '/api/healthz')) fail('stop the instance first (scripts/forge.sh stop): a repository must not be served while it is rebuilt');
  const results = [];
  mkdirSync(path.join(home, 'restore-staging'), { recursive: true });
  const db = await giteaDb();
  try {
    for (const [repoId, card] of cards()) {
      const where = repoDirById(db, repoId);
      if (!where) {
        say(`archive of repository #${repoId} (${card.full_name} when archived): Gitea no longer has it; recover it by hand with forge-cli recover`);
        continue;
      }
      // One repository that cannot be restored does not stop the others.
      try {
        results.push(await restoreOne(db, repoId, card, where));
      } catch (e) {
        say(`${where.full}: NOT RESTORED: ${e.message}`);
        results.push({ repo: where.full, error: e.message });
      }
    }
    // Gitea's repositories that no archive holds: an empty one (never
    // archived: nothing to lose) gets an empty Git directory again; any other
    // is reported and fails the run.
    const carded = new Set([...cards().keys()].map(Number));
    const listed = db.prepare('SELECT r.id AS id, r.lower_name AS name, u.lower_name AS owner, r.is_empty AS empty, r.default_branch AS branch FROM repository r JOIN "user" u ON u.id = r.owner_id').all();
    for (const r of listed) {
      const full = `${r.owner}/${r.name}`;
      const dir = path.join(REPOS, r.owner, `${r.name}.git`);
      if (carded.has(Number(r.id)) || existsSync(dir)) continue;
      if (r.empty) {
        run('git', ['init', '-q', '--bare', `--initial-branch=${r.branch || 'main'}`, dir]);
        say(`${full}: empty (never archived): an empty repository again`);
        results.push({ repo: full, repository: 'empty' });
      } else {
        say(`${full}: NOT RESTORED: Gitea lists it, its Git directory is missing, and no archive holds it`);
        results.push({ repo: full, error: 'no archive holds it' });
      }
    }
  } finally {
    db.close();
    // Every repository Gitea serves gets its hooks back (Gitea's and the
    // archive's), whatever happened above: without them a push would skip
    // Gitea's checks, admission and retention.
    regenerateHooks();
  }
  const failed = results.filter((r) => r.error);
  if (failed.length) fail(`${failed.length} of ${results.length} repositories could not be restored: ${failed.map((r) => r.repo).join(', ')} (the others were; see above)`);
  return { ok: true, repositories: results };
}

async function restoreOne(db, repoId, card, where) {
  const result = { repo: where.full, repository: 'present', attachments: 0 };
  // A directory with no refs at all (emptied, or reinitialized by Gitea's
  // admin action for missing repositories) under an archive: rebuilt too,
  // the empty one moved aside first.
  if (existsSync(where.dir)) {
    const refs = run('git', ['-C', where.dir, 'for-each-ref', '--count=1'], { allowFail: true });
    if (refs.status === 0 && !refs.stdout.trim()) {
      const aside = moveAside([where.dir], 'restore-emptied-repository');
      say(`${where.full}: its Git directory has no refs: moved aside (${aside.dest}), rebuilt from Autonomi`);
    }
  }
  if (!existsSync(where.dir)) {
    const staging = path.join(home, 'restore-staging', `${repoId}-${Date.now()}.git`);
    // With the archiver's database, nothing older than the version it
    // archived last (a lagging Pointer must not install an older state,
    // which the next archive would record as a rewind); without it, the
    // newest version the network has.
    const known = existsSync(path.join(ARCH, 'archive.db')) ? await archiveRow(card.archive_id).catch(() => null) : null;
    const rec = recover(card, staging, known?.head_version || 0);
    install(staging, where.dir);
    Object.assign(result, { repository: 'rebuilt', version: rec.report?.version, seconds: rec.seconds });
    say(`${where.full}: rebuilt v${rec.report?.version} from Autonomi`);
  }
  // Attachments, independently of the repository: every release attachment
  // Gitea lists whose file is missing or differs from the archived one comes
  // back. The archive's index first (no attachment downloaded), then only
  // the attachments needed.
  const wanted = card.sealed ? releaseAttachments(db, repoId) : [];
  if (!wanted.length) return result;
  const stamp = Date.now();
  const indexDir = path.join(home, 'restore-staging', `${repoId}-${stamp}.index`);
  const artDir = path.join(home, 'restore-staging', `${repoId}-${stamp}.artifacts`);
  try {
    recoverArtifacts(card, indexDir, []);
    const index = new Map(JSON.parse(readFileSync(path.join(indexDir, 'index.json'), 'utf8')).map((a) => [a.uuid, a]));
    const need = [];
    for (const uuid of wanted) {
      const a = index.get(uuid);
      if (!a) {
        say(`${where.full}: attachment ${uuid} is not in the archive (added after its last archived state)`);
        continue;
      }
      const target = attachmentPath(uuid);
      if (!existsSync(target) || sha256(readFileSync(target)) !== a.sha256) need.push(a);
    }
    if (need.length) {
      recoverArtifacts(card, artDir, need.map((a) => a.uuid));
      for (const a of need) installAttachment(path.join(artDir, a.uuid), a.uuid, a.sha256);
      result.attachments = need.length;
      say(`${where.full}: ${need.length} attachment(s) restored`);
    }
  } finally {
    const working = [indexDir, artDir].filter((d) => existsSync(d));
    if (working.length) moveAside(working, 'restore-working-files');
  }
  return result;
}

/** `uuids`: the attachments to download and decrypt (none: the index only). */
function recoverArtifacts(card, dir, uuids) {
  cliJson(['recover', '--card', card.file, '--dest', `${dir}.unused`, '--artifacts-only', '--artifacts-dir', dir,
    '--artifacts-uuids', uuids.join(','),
    '--recovery-key', recoveryKey, '--devnet-state-dir', DEVNET_STATE, '--timeout-secs', '120']);
}

try {
  const report = mode === 'prove' ? await prove() : await restore();
  const dir = path.join(home, 'proofs');
  mkdirSync(dir, { recursive: true });
  const file = path.join(dir, `${mode}-${new Date().toISOString().replace(/[:.]/g, '-')}.json`);
  writeFileSync(file, `${JSON.stringify(report, null, 2)}\n`);
  if (mode === 'prove' && report.not_proven?.length) {
    say(`RESTORE PROOF PARTIAL: ${report.repositories.length} repositories proven, ${report.not_proven.length} NOT PROVEN (left in place): ${report.not_proven.map((n) => n.repo).join(', ')} (report: ${file})`);
  } else if (mode === 'prove') say(`RESTORE PROOF PASSED: ${report.repositories.length} repositories (report: ${file})`);
  else {
    // How many were rebuilt, and how many were already in place.
    const n = (kind) => report.repositories.filter((r) => r.repository === kind).length;
    const empty = n('empty') ? `, ${n('empty')} empty (nothing archived)` : '';
    say(`RESTORE DONE: ${report.repositories.length} repositories: ${n('rebuilt')} rebuilt from Autonomi, ${n('present')} already in place${empty} (report: ${file})`);
  }
  if (mode === 'prove' && report.not_proven?.length) process.exitCode = 3;
} catch (e) {
  // The destruction stopped part-way (before the rebuild): what moved, and
  // how to go on.
  if (mode === 'prove' && proofState.destroyed && !e.message.includes('The originals are in') && !e.message.includes('The rebuilt repositories')) {
    const pr = proofState.progress;
    e.message = `${e.message}\nThe destruction had started: moved so far ${pr.moved.length ? pr.moved.join(', ') : 'nothing'}${pr.dest ? ` -> ${pr.dest}` : ''}. To rebuild from Autonomi: scripts/forge.sh stop, then scripts/forge.sh restore; or move them back from there, then scripts/forge.sh start.`;
  }
  // Stopped, nothing destroyed yet: the instance is started again.
  if (mode === 'prove' && proofState.stopped && !proofState.destroyed) {
    try {
      forge('start');
      e.message = `${e.message}\nNothing was moved; the instance was started again.`;
    } catch (s) {
      e.message = `${e.message}\nNothing was moved; starting the instance again failed (${s.message.slice(0, 200)}): scripts/forge.sh start`;
    }
  }
  console.error(`${mode === 'prove' ? 'RESTORE PROOF FAILED' : 'RESTORE FAILED'}: ${e.message}`);
  process.exit(1);
}
