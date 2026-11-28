#!/usr/bin/env node
// Sign a browser in to the instance's Gitea as its admin, with no password
// typed: ./run.sh runs this, then opens STATE_DIR/signin.html.
//
//   node scripts/signin.mjs --gitea ORIGIN --user LOGIN --password-file F \
//     --then PATH --state-dir DIR
//
// A background process signs in to Gitea itself (the password is read from
// its file, never passed on a command line), then serves that session once,
// on 127.0.0.1, at a random one-time path: the browser's visit sets Gitea's
// cookies (cookies do not depend on the port) and goes on to ORIGIN + PATH.
// This prints the one-time link and writes DIR/signin.html (mode 600), which
// leads to it. After one visit, or 10 minutes, the background process ends
// and the link is dead.
import { spawn } from 'node:child_process';
import { randomBytes } from 'node:crypto';
import { readFileSync, renameSync, writeFileSync } from 'node:fs';
import { createServer } from 'node:http';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';

const WAIT_MS = 10 * 60 * 1000;
const START_MS = 60 * 1000;

function args(argv) {
  const out = {};
  for (let i = 0; i < argv.length; i += 2) {
    const k = argv[i];
    const v = argv[i + 1];
    if (!k?.startsWith('--') || v === undefined) throw new Error(`bad arguments near ${k ?? 'the end'}`);
    out[k.slice(2)] = v;
  }
  for (const k of ['gitea', 'user', 'password-file', 'then', 'state-dir']) {
    if (!out[k]) throw new Error(`--${k} is required`);
  }
  if (!out.then.startsWith('/')) throw new Error('--then must be a path on the forge');
  return out;
}

/** The cookies a response sets: the raw headers, and name to value. */
function cookiesOf(res) {
  const raw = res.headers.getSetCookie?.() ?? [];
  const pairs = new Map();
  for (const line of raw) {
    const nv = line.split(';', 1)[0];
    const eq = nv.indexOf('=');
    if (eq > 0) pairs.set(nv.slice(0, eq).trim(), nv.slice(eq + 1).trim());
  }
  return { raw, pairs };
}

const cookieHeader = (pairs) => [...pairs].map(([k, v]) => `${k}=${v}`).join('; ');

/** Sign in to Gitea's web pages: the cookies a browser needs to be signed in. */
async function signIn(o) {
  const password = readFileSync(o['password-file'], 'utf8').replace(/\r?\n$/, '');
  const origin = o.gitea.replace(/\/$/, '');
  const signal = () => AbortSignal.timeout(20_000);
  const page = await fetch(`${origin}/user/login`, { redirect: 'manual', signal: signal() });
  const first = cookiesOf(page);
  const html = await page.text();
  const csrf = /name="_csrf"\s+value="([^"]*)"/.exec(html)?.[1] ?? '';
  const form = new URLSearchParams({ user_name: o.user, password, remember: 'on' });
  if (csrf) form.set('_csrf', csrf);
  const res = await fetch(`${origin}/user/login`, {
    method: 'POST',
    redirect: 'manual',
    signal: signal(),
    headers: { 'content-type': 'application/x-www-form-urlencoded', cookie: cookieHeader(first.pairs) },
    body: form.toString(),
  });
  await res.arrayBuffer();
  if (res.status < 300 || res.status >= 400) throw new Error(`Gitea did not sign ${o.user} in (HTTP ${res.status})`);
  const after = cookiesOf(res);
  // The sign-in's cookies, and those of the first visit it did not replace.
  const set = [...after.raw];
  for (const line of first.raw) {
    const name = line.split('=', 1)[0].trim();
    if (!after.pairs.has(name)) set.push(line);
  }
  if (!after.raw.length) throw new Error('Gitea set no session cookie on sign-in');
  return { origin, set };
}

/** The background process: sign in, serve the link once, then end. */
async function serve(o) {
  process.stdout.on('error', () => {});
  process.stderr.on('error', () => {});
  const { origin, set } = await signIn(o);
  const token = randomBytes(24).toString('hex');
  let served = false;
  const server = createServer((req, res) => {
    if (served || req.url !== `/${token}`) {
      res.writeHead(404, { 'content-type': 'text/plain' }).end('This sign-in link was used already, or is not one: run ./run.sh again.\n');
      return;
    }
    served = true;
    res.writeHead(303, {
      location: `${origin}${o.then}`,
      'set-cookie': set,
      'cache-control': 'no-store',
      'referrer-policy': 'no-referrer',
    });
    res.end(() => setTimeout(() => process.exit(0), 200));
  });
  await new Promise((ok, fail) => server.once('error', fail).listen(0, '127.0.0.1', ok));
  const url = `http://127.0.0.1:${server.address().port}/${token}`;
  const htmlPath = join(o['state-dir'], 'signin.html');
  const tmp = `${htmlPath}.${process.pid}`;
  writeFileSync(
    tmp,
    `<!doctype html><meta charset="utf-8"><meta name="referrer" content="no-referrer"><meta http-equiv="refresh" content="0;url=${url}"><title>Gittonomi</title><p>Signing you in to Gittonomi&hellip;</p>\n`,
    { mode: 0o600 },
  );
  renameSync(tmp, htmlPath);
  process.stdout.write(`${url}\n`);
  setTimeout(() => process.exit(0), WAIT_MS);
}

/** The caller's process: start the background one, and pass on its link. */
async function start() {
  const child = spawn(process.execPath, [fileURLToPath(import.meta.url), ...process.argv.slice(2)], {
    detached: true,
    stdio: ['ignore', 'pipe', 'pipe'],
    env: { ...process.env, GITTONOMI_SIGNIN_SERVE: '1' },
  });
  let out = '';
  let err = '';
  child.stderr.on('data', (d) => (err += d));
  const link = await new Promise((done) => {
    const timer = setTimeout(() => done(null), START_MS);
    child.stdout.on('data', (d) => {
      out += d;
      if (out.includes('\n')) {
        clearTimeout(timer);
        done(out.split('\n', 1)[0]);
      }
    });
    child.on('exit', () => {
      clearTimeout(timer);
      done(null);
    });
  });
  if (!link) {
    process.stderr.write(err || 'signin: the sign-in did not start in time\n');
    child.kill();
    process.exit(1);
  }
  process.stdout.write(`${link}\n`);
  child.stdout.destroy();
  child.stderr.destroy();
  child.unref();
  process.exit(0);
}

try {
  const o = args(process.argv.slice(2));
  await (process.env.GITTONOMI_SIGNIN_SERVE === '1' ? serve(o) : start());
} catch (e) {
  process.stderr.write(`signin: ${e.message}\n`);
  process.exit(1);
}
