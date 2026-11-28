// Helpers for the Gitea forge acceptance suite (tests/e2e/gitea/forge-e2e.mjs):
// a check ledger, free ports, process runners, a Gitea API / web client with a
// cookie jar, git with an isolated configuration, and archiver reads.
// Plain Node built-ins only.
import { spawn, spawnSync } from 'node:child_process';
import { createHash, randomBytes } from 'node:crypto';
import { mkdirSync, writeFileSync } from 'node:fs';
import net from 'node:net';
import { join } from 'node:path';

export const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
export const sha256 = (b) => createHash('sha256').update(b).digest('hex');
export const hex = (n) => randomBytes(n).toString('hex');

// ------------------------------------------------------------------ ledger

/** PASS/FAIL checks count; INFO lines do not. */
export class Ledger {
  constructor(t0 = Date.now()) {
    this.t0 = t0;
    this.rows = [];
  }

  stamp() {
    return `[${((Date.now() - this.t0) / 1000).toFixed(0).padStart(4)}s]`;
  }

  say(msg) {
    console.log(`${this.stamp()} ${msg}`);
  }

  add(kind, id, name, detail) {
    const row = { kind, id, name, detail: detail === undefined || detail === '' ? '' : String(detail) };
    this.rows.push(row);
    const tail = row.detail ? ` -- ${row.detail.replace(/\s+/g, ' ').slice(0, 900)}` : '';
    console.log(`${this.stamp()} ${kind.padEnd(5)} ${id} ${name}${tail}`);
    return kind === 'PASS';
  }

  check(id, name, ok, detail) {
    return this.add(ok ? 'PASS' : 'FAIL', id, name, detail);
  }

  info(id, name, detail) {
    this.add('INFO', id, name, detail);
  }

  get failed() {
    return this.rows.filter((r) => r.kind === 'FAIL');
  }

  summary() {
    const counted = this.rows.filter((r) => r.kind === 'PASS' || r.kind === 'FAIL');
    const passed = counted.filter((r) => r.kind === 'PASS').length;
    const notes = this.rows.filter((r) => r.kind === 'INFO');
    const lines = ['', '==================== SUMMARY ===================='];
    lines.push(`${passed}/${counted.length} checks passed`);
    if (this.failed.length) {
      lines.push('', 'FAILED:');
      for (const r of this.failed) lines.push(`  FAIL ${r.id} ${r.name}${r.detail ? ` -- ${r.detail.replace(/\s+/g, ' ').slice(0, 400)}` : ''}`);
    }
    if (notes.length) {
      lines.push('', 'INFO (not counted):');
      for (const r of notes) lines.push(`  ${r.kind.padEnd(5)} ${r.id} ${r.name}${r.detail ? ` -- ${r.detail.replace(/\s+/g, ' ').slice(0, 400)}` : ''}`);
    }
    return { passed, total: counted.length, text: lines.join('\n') };
  }
}

// ------------------------------------------------------------------- ports

function portFree(port) {
  return new Promise((resolve) => {
    const s = net.createServer();
    s.once('error', () => resolve(false));
    s.listen({ port, host: '127.0.0.1', exclusive: true }, () => s.close(() => resolve(true)));
  });
}

/**
 * `n` distinct free loopback ports in 12000-19999: below the devnet's random
 * node range (ant-node picks base ports in 20000-60000) and away from the
 * instances' own ports (3300-3480).
 */
export async function freePorts(n) {
  const out = [];
  for (let tries = 0; out.length < n && tries < 500; tries++) {
    const p = 12000 + Math.floor(Math.random() * 8000);
    if (out.includes(p)) continue;
    if (await portFree(p)) out.push(p);
  }
  if (out.length < n) throw new Error('no free ports found');
  return out;
}

// --------------------------------------------------------------- processes

/** Run a command to completion (async, so signal handlers keep working). */
export function run(cmd, args, { cwd, env, input, timeoutMs = 0, echo = false } = {}) {
  return new Promise((resolve) => {
    const p = spawn(cmd, args, { cwd, env: env || process.env, stdio: ['pipe', 'pipe', 'pipe'] });
    let out = '';
    let err = '';
    let timer = null;
    if (timeoutMs > 0) timer = setTimeout(() => p.kill('SIGTERM'), timeoutMs);
    p.stdout.on('data', (d) => {
      out += d;
      if (echo) process.stdout.write(`    | ${String(d).replace(/\n(?=.)/g, '\n    | ')}`);
    });
    p.stderr.on('data', (d) => {
      err += d;
      if (echo) process.stdout.write(`    | ${String(d).replace(/\n(?=.)/g, '\n    | ')}`);
    });
    p.on('error', (e) => {
      err += String(e);
    });
    p.on('close', (code, signal) => {
      if (timer) clearTimeout(timer);
      resolve({ code: code ?? (signal ? 128 : 1), out, err, all: `${out}${err}` });
    });
    if (input !== undefined) p.stdin.end(input);
    else p.stdin.end();
  });
}

/** Synchronous variant for quick commands. */
export function runSync(cmd, args, { cwd, env, input } = {}) {
  const r = spawnSync(cmd, args, { cwd, env: env || process.env, input, encoding: 'utf8', maxBuffer: 64 << 20 });
  const out = r.stdout || '';
  const err = `${r.stderr || ''}${r.error ? String(r.error) : ''}`;
  return { code: r.status ?? 1, out, err, all: `${out}${err}` };
}

// ---------------------------------------------------------------- web/API

/** A minimal cookie jar for one origin. */
export class Jar {
  constructor() {
    this.c = new Map();
  }

  take(res) {
    for (const sc of res.headers.getSetCookie()) {
      const [nv, ...attrs] = sc.split(';');
      const i = nv.indexOf('=');
      if (i < 0) continue;
      const name = nv.slice(0, i).trim();
      const value = nv.slice(i + 1).trim();
      const expired = value === '' || attrs.some((a) => /^\s*max-age=0\s*$/i.test(a));
      if (expired) this.c.delete(name);
      else this.c.set(name, value);
    }
  }

  get(name) {
    return this.c.get(name);
  }

  header() {
    return [...this.c].map(([n, v]) => `${n}=${v}`).join('; ');
  }

  clone() {
    const j = new Jar();
    for (const [k, v] of this.c) j.c.set(k, v);
    return j;
  }
}

const basic = (u, p) => `Basic ${Buffer.from(`${u}:${p}`).toString('base64')}`;

/** Authorization header for {user, pass} | {token} | {bearer} | undefined. */
export function authHeader(auth) {
  if (!auth) return {};
  if (auth.token) return { authorization: `token ${auth.token}` };
  if (auth.bearer) return { authorization: `Bearer ${auth.bearer}` };
  if (auth.user) return { authorization: basic(auth.user, auth.pass) };
  return {};
}

export class Gitea {
  constructor(origin) {
    this.origin = origin;
  }

  /** JSON API call under /api/v1. `form` is a FormData for multipart bodies. */
  async api(method, path, { auth, json, form, headers = {} } = {}) {
    const h = { accept: 'application/json', ...authHeader(auth), ...headers };
    let body;
    if (json !== undefined) {
      body = JSON.stringify(json);
      h['content-type'] = 'application/json';
    } else if (form) {
      body = form;
    }
    const res = await fetch(`${this.origin}/api/v1${path}`, { method, headers: h, body, redirect: 'manual', signal: AbortSignal.timeout(120000) });
    const text = await res.text();
    let data = null;
    try {
      data = JSON.parse(text);
    } catch {
      data = null;
    }
    return { status: res.status, data, text, headers: res.headers };
  }

  /** A web (HTML) request with an optional cookie jar and form body. */
  async web(method, path, { jar, form, headers = {}, auth } = {}) {
    const h = { ...authHeader(auth), ...headers };
    if (jar && jar.c.size) h.cookie = jar.header();
    let body;
    if (form) {
      body = new URLSearchParams(form).toString();
      h['content-type'] = 'application/x-www-form-urlencoded';
    }
    const url = path.startsWith('http') ? path : `${this.origin}${path}`;
    const res = await fetch(url, { method, headers: h, body, redirect: 'manual', signal: AbortSignal.timeout(120000) });
    if (jar) jar.take(res);
    const buf = Buffer.from(await res.arrayBuffer());
    return { status: res.status, location: res.headers.get('location'), text: buf.toString('utf8'), bytes: buf, headers: res.headers };
  }

  /** Sign in through the login form; returns { ok, jar, before, status }. */
  async login(user, pass) {
    const jar = new Jar();
    const page = await this.web('GET', '/user/login', { jar });
    const before = jar.get('af_gitea_session');
    const r = await this.web('POST', '/user/login', { jar, form: { user_name: user, password: pass } });
    return { ok: r.status === 303 && r.location === '/', jar, before, status: r.status, pageStatus: page.status, text: r.text };
  }
}

// --------------------------------------------------------------------- git

/** git with its own HOME and no system configuration (no credential store, no keychain). */
export class GitEnv {
  constructor(home) {
    this.home = home;
    mkdirSync(home, { recursive: true });
    mkdirSync(join(home, '.config'), { recursive: true });
    writeFileSync(
      join(home, '.gitconfig'),
      [
        '[user]',
        '\tname = Forge E2E',
        '\temail = e2e@example.invalid',
        '[init]',
        '\tdefaultBranch = main',
        '[credential]',
        '\thelper =',
        '[advice]',
        '\tdetachedHead = false',
        '[core]',
        '\taskPass =',
        '[push]',
        '\tdefault = simple',
        '',
      ].join('\n'),
    );
    this.env = {
      PATH: process.env.PATH,
      HOME: home,
      XDG_CONFIG_HOME: join(home, '.config'),
      GIT_CONFIG_NOSYSTEM: '1',
      GIT_TERMINAL_PROMPT: '0',
      GIT_ASKPASS: '',
      SSH_ASKPASS: '',
      LANG: 'C',
      LC_ALL: 'C',
    };
  }

  git(args, { cwd, env = {}, input } = {}) {
    return runSync('git', args, { cwd, env: { ...this.env, ...env }, input });
  }

  /** `git ls-remote` as a Map name -> oid (no HEAD, no peeled ^{} lines). */
  lsRemote(url, { env = {}, keepRetained = true } = {}) {
    const r = this.git(['ls-remote', url], { env });
    const refs = new Map();
    if (r.code !== 0) return { ok: false, refs, err: r.err };
    for (const line of r.out.split('\n')) {
      const [oid, name] = line.split('\t');
      if (!oid || !name || name === 'HEAD' || name.endsWith('^{}')) continue;
      if (!keepRetained && name.startsWith('refs/retained/')) continue;
      refs.set(name, oid);
    }
    return { ok: true, refs, err: r.err };
  }
}

/** Differences between two ref maps, in words (empty when equal). */
export function refDiff(a, b, labelA = 'a', labelB = 'b') {
  const out = [];
  for (const [n, o] of a) if (b.get(n) !== o) out.push(`${n}: ${labelA}=${o.slice(0, 10)} ${labelB}=${(b.get(n) || '-').slice(0, 10)}`);
  for (const [n, o] of b) if (!a.has(n)) out.push(`${n}: ${labelA}=- ${labelB}=${o.slice(0, 10)}`);
  return out;
}

// ---------------------------------------------------------------- archiver

export class Archiver {
  constructor(origin) {
    this.origin = origin;
  }

  async get(path, auth) {
    const res = await fetch(`${this.origin}${path}`, { headers: { accept: 'application/json', ...authHeader(auth) }, signal: AbortSignal.timeout(60000) });
    const buf = Buffer.from(await res.arrayBuffer());
    let data = null;
    try {
      data = JSON.parse(buf.toString('utf8'));
    } catch {
      data = null;
    }
    return { status: res.status, data, bytes: buf, text: buf.toString('utf8') };
  }

  async post(path, json, auth) {
    const res = await fetch(`${this.origin}${path}`, { method: 'POST', headers: { 'content-type': 'application/json', ...authHeader(auth) }, body: JSON.stringify(json), signal: AbortSignal.timeout(60000) });
    const text = await res.text();
    let data = null;
    try {
      data = JSON.parse(text);
    } catch {
      data = null;
    }
    return { status: res.status, data, text };
  }

  status(full, auth) {
    return this.get(`/api/repos/${full}`, auth);
  }

  /** The signed head manifest's payload (decoded), or null. */
  async manifest(full, auth) {
    const r = await this.get(`/api/repos/${full}/manifest`, auth);
    if (r.status !== 200 || !r.data?.payload_b64) return null;
    try {
      return JSON.parse(Buffer.from(r.data.payload_b64, 'base64').toString('utf8'));
    } catch {
      return null;
    }
  }
}

export const isSettled = (st) => !!st && st.change_gen <= st.clean_gen && !st.last_error && st.head_version > 0 && st.state === 'active';

/** Archived refs of a manifest as a Map (refs/retained excluded). */
export function manifestRefs(m) {
  const out = new Map();
  for (const r of m?.refs || []) if (!r.name.startsWith('refs/retained/')) out.set(r.name, r.oid);
  return out;
}

/** Every segment tip of a manifest (where retained history lives). */
export const segmentTips = (m) => new Set((m?.segments || []).flatMap((s) => s.tips || []));
