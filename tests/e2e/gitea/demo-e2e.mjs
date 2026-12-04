#!/usr/bin/env node
// The demo of docs/DEMO.md, rehearsed by itself on a local Autonomi test
// network (free), with the very commands the presenter types: ./run.sh,
// scripts/demo.sh and ordinary git, and three independent browsers driven by
// Playwright (the presenter, a second account, an anonymous visitor).
//
//   scripts/demo.sh rehearse [--try-address ADDRESS] [--keep]
//   (node tests/e2e/gitea/demo-e2e.mjs, from a checkout with no .local/forge)
//
// D1 preflight passes; ./run.sh --local starts everything and prints a
//    one-time sign-in link, which signs the presenter's browser in on Gitea's
//    "New repository" page.
// D2 the repository is created in Gitea's form (public).
// D3 the demo project (a clone of this checkout) is pushed with plain git:
//    no password asked, the push's cost on a remote: line, archived as v1.
// D4 the Archive tab: the presenter signs in to the archive (Gitea OAuth);
//    "Publish a new zip automatically" ticked publishes v1's zip.
// D5 a change and a tag pushed: the new version gets its zip with no click;
//    an anonymous visitor sees its address on the archive page.
// D6 scripts/demo.sh download fetches the zip by its address alone and finds
//    exactly the project's files.
// D7 WebRTC: a second account (scripts/demo.sh user) opens the repository
//    and gets its pieces from the presenter's browser; with the presenter's
//    browser closed, a fresh browser gets them from the archiver instead.
// D8 scripts/demo.sh restore: the server's copies are moved to the Trash and
//    every branch and tag comes back from the test network alone.
// D9 scripts/demo.sh reset: everything stopped and moved to the Trash, Git's
//    credential helper gone, the ports free.
// Throughout: no output shows the test network's wallet key.
// With --try-address A (a zip already published on mainnet): try.autonomi.com
// downloads it in a browser, byte for byte what scripts/demo.sh download
// --mainnet gets (reading only, free).
//
// Git's global configuration is a scratch file (GIT_CONFIG_GLOBAL), so the
// user's own is never touched. The run's logs and timings are kept in
// .local/test-runs/demo-rehearsal-<ts>/.

import { spawnSync } from 'node:child_process';
import { existsSync, mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { createServer } from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { chromium } from '../node_modules/playwright/index.mjs';
import { ROOT, checks, sleep } from './instance.mjs';

const args = process.argv.slice(2);
const keep = args.includes('--keep');
const tryAt = args.indexOf('--try-address');
const tryAddress = tryAt >= 0 ? args[tryAt + 1] : null;
const GITEA = 'http://127.0.0.1:3300';
const ARCHIVER = 'http://127.0.0.1:3380';
const ADMIN = 'forge-admin';
const REPO = 'antforge';
const FULL = `${ADMIN}/${REPO}`;
const PROJECT = path.join(ROOT, '.local', 'demo', 'project');
const runDir = path.join(ROOT, '.local', 'test-runs', `demo-rehearsal-${new Date().toISOString().replace(/[:.]/g, '-')}`);
mkdirSync(runDir, { recursive: true });
const gitConfig = path.join(runDir, 'gitconfig');
// The backups restore makes hold a (test) recovery root: kept outside this
// checkout, and outside the user's own ~/.antforge (or ~/.gittonomi).
const backups = path.join(os.tmpdir(), `antforge-rehearsal-${process.pid}-${Date.now()}`, 'backups');
writeFileSync(gitConfig, '[user]\n\tname = Demo Presenter\n\temail = presenter@demo.invalid\n');
const { check, failed, results } = checks();
const outputs = [];
const timings = [];
let stepStart = Date.now();
const step = (name) => {
  const now = Date.now();
  if (timings.length) timings[timings.length - 1].secs = Math.round((now - stepStart) / 1000);
  timings.push({ name, secs: 0 });
  stepStart = now;
  console.log(`\n== ${name}`);
};

/** The environment of every command: the scratch Git configuration, no prompts, no instance settings. */
function env() {
  const e = { ...process.env, GIT_CONFIG_GLOBAL: gitConfig, GIT_TERMINAL_PROMPT: '0', GIT_ASKPASS: '', ANTFORGE_DEMO_BACKUPS: backups };
  for (const k of Object.keys(e)) if (k.startsWith('AF_') || k.startsWith('POC_') || k === 'SECRET_KEY') delete e[k];
  return e;
}

/** Run a command as the presenter would; its output is kept (and checked for key material later). */
function sh(cmd, cmdArgs, { cwd = ROOT, input, timeoutMs = 20 * 60_000 } = {}) {
  const r = spawnSync(cmd, cmdArgs, { cwd, env: env(), encoding: 'utf8', input, timeout: timeoutMs, maxBuffer: 64 << 20 });
  const out = `${r.stdout || ''}${r.stderr || ''}`;
  outputs.push(out);
  writeFileSync(path.join(runDir, `cmd-${outputs.length}.log`), `$ ${cmd} ${cmdArgs.join(' ')}\n${out}\nexit ${r.status}\n`);
  return { code: r.status, out };
}

const demo = (...a) => sh(path.join(ROOT, 'scripts', 'demo.sh'), a);

async function portFree(port) {
  return new Promise((resolve) => {
    const s = createServer();
    s.once('error', () => resolve(false));
    s.listen(port, '127.0.0.1', () => s.close(() => resolve(true)));
  });
}

async function json(url, headers = {}) {
  try {
    const res = await fetch(url, { headers, signal: AbortSignal.timeout(10_000) });
    return res.ok ? await res.json() : { status: res.status };
  } catch (e) {
    return { error: String(e?.message || e) };
  }
}

/** Until `pred` holds or `secs` have passed: the last answer. */
async function until(get, pred, secs) {
  const end = Date.now() + secs * 1000;
  let v = await get();
  while (!pred(v) && Date.now() < end) {
    await sleep(1000);
    v = await get();
  }
  return v;
}

/** The local test network's funded key, to check no output shows it. */
function devnetKey() {
  const p = path.join(ROOT, '.local', 'forge', 'autonomi', 'devnet', 'manifest.json');
  try {
    return JSON.parse(readFileSync(p, 'utf8'))?.evm?.wallet_private_key?.replace(/^0x/, '') || null;
  } catch {
    return null;
  }
}

/** Sign a context in to the archive through Gitea (already signed in there): its session. */
async function archiveSignIn(page) {
  await page.goto(`${ARCHIVER}/auth/login?return=/`);
  if (page.url().includes('/login/oauth/authorize')) {
    await Promise.all([page.waitForNavigation(), page.locator('#authorize-app, button[name=granted][value=true]').first().click()]);
  }
  await page.waitForURL(`${ARCHIVER}/**`, { timeout: 60_000 });
  await page.waitForFunction(() => window.__forgeReady === true, null, { timeout: 60_000 });
  return page.evaluate(() => window.__forge.state.session);
}

const linkOf = (out) => out.match(/https?:\/\/127\.0\.0\.1:\d+\/\S+/g)?.find((u) => !u.startsWith(GITEA) && !u.startsWith(ARCHIVER)) || null;

async function main() {
  if (existsSync(path.join(ROOT, '.local', 'forge'))) throw new Error('a local instance is set up in this checkout: run scripts/demo.sh reset --local first');
  for (const p of [3300, 3322, 3380]) if (!(await portFree(p))) throw new Error(`port ${p} is in use`);

  step('D1 preflight and start');
  const pre = demo('preflight', '--local');
  check('D1 scripts/demo.sh preflight --local passes', pre.code === 0 && /PREFLIGHT OK/.test(pre.out), pre.out.split('\n').filter((l) => /FIX/.test(l)).join('; '));
  const start = sh(path.join(ROOT, 'run.sh'), ['--local', '--no-browser'], { timeoutMs: 40 * 60_000 });
  const signin = start.out.match(/sign in \(it works once, for 10 minutes\): (\S+)/)?.[1] || null;
  check('D1 ./run.sh --local starts the forge and prints a one-time sign-in link', start.code === 0 && !!signin && /antforge is running/.test(start.out), start.out.split('\n').slice(-12).join(' | '));
  const helper = sh('git', ['config', '--global', '--get-all', `credential.${GITEA}.helper`]);
  check('D1 Git is set up to push to the forge (credential helper, in the scratch global config)', /git-credential\.sh/.test(helper.out), helper.out.trim());

  const browser = await chromium.launch();
  try {
    const presenter = await browser.newContext();
    const pp = await presenter.newPage();
    await pp.goto(signin);
    await pp.waitForURL(`${GITEA}/repo/create`, { timeout: 30_000 }).catch(() => {});
    const onForm = pp.url() === `${GITEA}/repo/create` && (await pp.locator('input[name="repo_name"]').count()) === 1;
    check('D1 the link signs the presenter in, on Gitea\'s "New repository" page', onForm, pp.url());

    step('D2 create the repository in Gitea');
    await pp.fill('input[name="repo_name"]', REPO);
    const priv = pp.locator('input[name="private"]');
    if ((await priv.count()) && (await priv.isChecked())) await priv.uncheck({ force: true });
    await Promise.all([pp.waitForURL(`${GITEA}/${FULL}`, { timeout: 30_000 }).catch(() => {}), pp.locator('form.ui.form button.ui.primary.button').last().click()]);
    const repo = await json(`${GITEA}/api/v1/repos/${FULL}`);
    check('D2 the repository exists, public and empty', repo.full_name === FULL && repo.private === false && repo.empty === true, JSON.stringify({ name: repo.full_name, private: repo.private, empty: repo.empty, status: repo.status }));

    step('D3 the project, pushed with plain git');
    const proj = demo('project');
    check('D3 scripts/demo.sh project makes the demo project (a clone of this checkout)', proj.code === 0 && existsSync(path.join(PROJECT, '.git')), proj.out.trim().split('\n').pop());
    sh('git', ['-C', PROJECT, 'remote', 'add', 'antforge', `${GITEA}/${FULL}.git`]);
    const push = sh('git', ['-C', PROJECT, 'push', 'antforge', 'main', '--tags']);
    check('D3 git push needs no password and reports the archive on a remote: line', push.code === 0 && /remote: autonomi-forge:/.test(push.out), push.out.split('\n').filter((l) => l.startsWith('remote:')).slice(0, 3).join(' | '));
    const v1 = await until(() => json(`${ARCHIVER}/api/repos/${FULL}`), (s) => s.head_version >= 1 && s.change_gen <= s.clean_gen && !s.last_error, 180);
    check('D3 the push is archived on the test network as v1', v1.head_version >= 1 && !v1.last_error, JSON.stringify(v1).slice(0, 200));

    step('D4 the Archive tab, and automatic public zips');
    const session = await archiveSignIn(pp);
    const auth = { authorization: `Bearer ${session}` };
    await pp.evaluate((full) => {
      location.hash = `#/${full}/archive`;
    }, FULL);
    const box = await pp.waitForSelector('input[data-action="public-zip-auto"]', { timeout: 120_000 }).then(() => true).catch(() => false);
    if (box) await pp.click('input[data-action="public-zip-auto"]');
    const storage = () => json(`${ARCHIVER}/api/repos/${FULL}/storage`, auth);
    const first = await until(storage, (d) => d.public_zip_auto === true && (d.public_zips || []).some((z) => z.version === v1.head_version), 180);
    check('D4 the presenter signs in to the archive and ticks "Publish a new zip automatically": v1 gets its zip', !!session && box && first.public_zip_auto === true && first.public_zips?.[0]?.version === v1.head_version, `session ${!!session}; box ${box}; ${JSON.stringify(first.public_zips || first).slice(0, 200)}`);
    const shownV1 = await pp.waitForSelector('#public-zip-address [data-text]', { timeout: 60_000 }).then((h) => h.getAttribute('data-text')).catch(() => null);
    check('D4 the archive page shows the zip\'s address', shownV1 === first.public_zips?.[0]?.address, `${shownV1}`);

    step('D5 a change and a tag, pushed');
    writeFileSync(path.join(PROJECT, 'DEMO-CHANGE.md'), `A change made during the demo, ${new Date().toISOString()}.\n`);
    sh('git', ['-C', PROJECT, 'add', 'DEMO-CHANGE.md']);
    sh('git', ['-C', PROJECT, 'commit', '-q', '-m', 'docs: a change made during the demo']);
    sh('git', ['-C', PROJECT, 'tag', '-a', 'demo-1', '-m', 'Demo release']);
    const push2 = sh('git', ['-C', PROJECT, 'push', 'antforge', 'main', '--tags']);
    const head = sh('git', ['-C', PROJECT, 'rev-parse', 'HEAD']).out.trim();
    const v2 = await until(() => json(`${ARCHIVER}/api/repos/${FULL}`), (s) => s.head_version > v1.head_version && s.change_gen <= s.clean_gen, 180);
    const second = await until(storage, (d) => (d.public_zips || [])[0]?.version === v2.head_version, 180);
    const zip = second.public_zips?.[0] || {};
    check('D5 the new version gets its zip with no click, holding the new commit', push2.code === 0 && zip.version === v2.head_version && zip.commit === head && !second.public_zip_request, `v${v2.head_version}; zip ${JSON.stringify(zip).slice(0, 200)}`);
    const visitor = await browser.newContext();
    const vp = await visitor.newPage();
    await vp.goto(`${ARCHIVER}/#/${FULL}/archive`);
    const seen = await vp.waitForSelector('#public-zip-address [data-text]', { timeout: 90_000 }).then((h) => h.getAttribute('data-text')).catch(() => null);
    const visitorControls = await vp.evaluate(() => document.querySelectorAll('[data-action="public-zip"], [data-action="public-zip-auto"]').length);
    check('D5 an anonymous visitor sees the zip\'s address, and no control', seen === zip.address && visitorControls === 0, `${seen}; ${visitorControls} controls`);
    await visitor.close();

    step('D6 the zip, downloaded by its address alone');
    const dl = demo('download', zip.address || 'none', '--local', '--compare', PROJECT);
    check('D6 scripts/demo.sh download finds exactly the project\'s files at that commit', dl.code === 0 && /IDENTICAL: the zip holds exactly the \d+ files of/.test(dl.out) && dl.out.includes(head), dl.out.trim().split('\n').slice(-3).join(' | '));

    step('D7 WebRTC between two browsers, and the fallback');
    const run = (page) => page.evaluate(async (full) => {
      const [o, n] = full.split('/');
      await window.__forge.run(o, n, { show: true, live: true });
      return window.__forge.stats();
    }, FULL);
    // What the presenter shows: the Archive tab's transfer panel, visible.
    const panel = async (page, re) => {
      await page.evaluate((full) => { location.hash = `#/${full}/archive`; }, FULL);
      const el = page.locator('#transfer-panel');
      return el.filter({ hasText: re }).first().waitFor({ state: 'visible', timeout: 30_000 }).then(() => true, () => false);
    };
    const a = await run(pp);
    const user = demo('user', 'bob', '--local');
    const bobLink = linkOf(user.out);
    check('D7 scripts/demo.sh user makes a second account, which cannot spend, and its one-time link', user.code === 0 && !!bobLink, user.out.trim().split('\n').slice(-2).join(' | '));
    const bob = await browser.newContext();
    const bp = await bob.newPage();
    await bp.goto(bobLink);
    await bp.waitForURL(`${GITEA}/**`, { timeout: 30_000 }).catch(() => {});
    const bobSession = await archiveSignIn(bp);
    const b = await run(bp);
    check('D7 the second account\'s browser gets the archive\'s pieces from the presenter\'s, over WebRTC', !!bobSession && a.httpPieces + a.peerPieces > 0 && b.peerPieces > 0, `presenter: http ${a.httpPieces}, peer ${a.peerPieces}; second: http ${b.httpPieces}, peer ${b.peerPieces}`);
    check('D7 its Archive tab shows the WebRTC count', await panel(bp, /WebRTC from peers: [1-9]\d* piece/), 'no visible "WebRTC from peers" line on the Archive tab');
    const budget = await json(`${ARCHIVER}/api/account`, { authorization: `Bearer ${bobSession}` });
    check('D7 the second account has a budget of 0 (it cannot spend)', String(budget.budget_atto ?? budget.budget?.budget_atto ?? '') === '0' || /"budget_atto":"0"/.test(JSON.stringify(budget)), JSON.stringify(budget).slice(0, 200));
    await presenter.close();
    await bob.close();
    const again = demo('user', 'bob', '--local');
    const fresh = await browser.newContext();
    const fp = await fresh.newPage();
    await fp.goto(linkOf(again.out));
    await fp.waitForURL(`${GITEA}/**`, { timeout: 30_000 }).catch(() => {});
    await archiveSignIn(fp);
    const f = await run(fp);
    check('D7 with no other browser open, a fresh one gets every piece from the archiver instead', again.code === 0 && f.peerPieces === 0 && f.httpPieces > 0, `http ${f.httpPieces}, peer ${f.peerPieces}`);
    check('D7 its Archive tab shows the fallback counts', await panel(fp, /WebRTC from peers: 0 pieces[\s\S]*Archiver over HTTP: [1-9]/), 'no visible "WebRTC from peers: 0" and "Archiver over HTTP" on the Archive tab');
    await fresh.close();

    if (tryAddress) {
      step('D-try try.autonomi.com (mainnet, reading only)');
      const t = await browser.newContext();
      const tp = await t.newPage();
      await tp.goto(`https://try.autonomi.com/#${tryAddress}`);
      const got = await tp.waitForFunction(() => window.__tryAutonomi && (window.__tryAutonomi.sha256 || window.__tryAutonomi.error) && window.__tryAutonomi, null, { timeout: 300_000 }).then((h) => h.jsonValue()).catch((e) => ({ error: String(e.message).split('\n')[0] }));
      await t.close();
      const ref = demo('download', tryAddress, '--mainnet');
      const refSha = ref.out.match(/sha256 ([0-9a-f]{64})/)?.[1];
      check('D-try try.autonomi.com downloads the mainnet zip in a browser, the same bytes as scripts/demo.sh download --mainnet', !!got.sha256 && got.sha256.toLowerCase() === refSha && got.detected?.extension === 'zip', `try: ${got.sha256 || got.error}; cli: ${refSha}`);
    }
  } finally {
    await browser.close();
  }

  step('D8 the server lost: restore from the network alone');
  const key = devnetKey();
  const restore = demo('restore', '--local', '--yes', '--compare', PROJECT);
  check('D8 scripts/demo.sh restore moves the server\'s copies to the Trash and gets every branch and tag back from the test network', restore.code === 0 && /RECOVERY DONE/.test(restore.out) && /RESTORED: every branch and tag/.test(restore.out), restore.out.trim().split('\n').slice(-4).join(' | '));

  step('D9 teardown');
  const reset = demo('reset', '--local', '--yes');
  const helperAfter = sh('git', ['config', '--global', '--get-all', `credential.${GITEA}.helper`]);
  const free = (await Promise.all([3300, 3322, 3380].map(portFree))).every(Boolean);
  check('D9 scripts/demo.sh reset stops everything, moves the instance to the Trash, removes the credential helper; the ports are free', reset.code === 0 && /RESET DONE/.test(reset.out) && !existsSync(path.join(ROOT, '.local', 'forge')) && !existsSync(path.join(ROOT, '.local', 'demo')) && helperAfter.out.trim() === '' && free, `${reset.out.trim().split('\n').pop()}; helper "${helperAfter.out.trim()}"; ports free ${free}`);
  check('D9 no command\'s output shows the test network\'s wallet key', !!key && !outputs.some((o) => o.toLowerCase().includes(key.toLowerCase())), key ? 'checked' : 'key not found');
}

let crashed = null;
try {
  await main();
} catch (e) {
  crashed = e;
  console.log(`CRASH ${e?.stack || e}`);
}
if (timings.length) timings[timings.length - 1].secs = Math.round((Date.now() - stepStart) / 1000);
writeFileSync(path.join(runDir, 'report.json'), JSON.stringify({ results, timings, crashed: crashed ? String(crashed) : null }, null, 2));
console.log('\nTimings:');
for (const t of timings) console.log(`  ${String(t.secs).padStart(5)} s  ${t.name}`);
const bad = failed() + (crashed ? 1 : 0);
// Left running after a failure: stop it, keeping everything for a look.
if (bad && existsSync(path.join(ROOT, '.local', 'forge', 'forge.env')) && !keep) {
  console.log('stopping the instance (kept in .local/forge for a look; scripts/demo.sh reset --local --yes clears it)');
  sh(path.join(ROOT, 'run.sh'), ['stop', '--local']);
}
console.log(`\n${results.length - failed()} passed, ${failed()} failed${crashed ? ', crashed' : ''}; logs in ${path.relative(ROOT, runDir)}`);
console.log(bad ? 'DEMO REHEARSAL FAILED' : 'DEMO REHEARSAL PASSED');
process.exit(bad ? 1 : 0);
