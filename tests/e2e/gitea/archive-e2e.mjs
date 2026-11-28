#!/usr/bin/env node
// Archive behaviour on a fresh instance of the product stack (Gitea +
// archiver + local Autonomi devnet):
//
//   node tests/e2e/gitea/archive-e2e.mjs [--keep]
//
// A1 granularity at its minimum (1), a middle value (4) and its default and
//    maximum (256): six pushes each; how many segments the head lists.
// A2 changing it later (256 -> 1): the next version is one checkpoint; no
//    history is lost.
// A3 an archiver that is down refuses pushes (fail closed), in words.
// A4 restart recovery: the archiver killed (SIGKILL) right after a push
//    converges once restarted, with that push archived.
// A5 the destructive restore proof (scripts/forge.sh prove-restore) passes
//    for every repository, whatever its granularity.
// A6 a full stop ends the local devnet: start refuses a new, empty network
//    under existing archives; start --new-network archives everything again.
// A7 the stopped instance's directory moves first (a checkout renamed):
//    start rewrites its paths, and pushes to old and new repositories are
//    admitted and archived; nothing is written at the old place.
// A8 one archive stopped (a branch renamed to a name it cannot store): the
//    proof leaves that repository in place, proves the others, ends PARTIAL.

import { existsSync, readFileSync, readdirSync } from 'node:fs';
import path from 'node:path';
import { chromium } from '../node_modules/playwright/index.mjs';
import { Instance, checks, fetchRetry, git, signedIn, sleep } from './instance.mjs';

const keep = process.argv.includes('--keep');
const inst = new Instance('archive-e2e');
const { check, failed, results } = checks();

/** Change a granularity as `auth` (an Authorization header value). */
async function setGranularity(full, n, auth) {
  const r = await fetchRetry(`${inst.archiver}/api/repos/${full}/archive-settings`, { method: 'POST', headers: { authorization: auth, 'content-type': 'application/json' }, body: JSON.stringify({ max_segments: n }) });
  return { status: r.status, json: await r.json().catch(() => null) };
}

async function granularity(full) {
  return (await fetchRetry(`${inst.archiver}/api/repos/${full}/archive-settings`)).json();
}

function lsRemote(full) {
  return git(inst.home, ['ls-remote', inst.pushUrl(full, 'alice')]).trim().split('\n').filter(Boolean).map((l) => l.split('\t').reverse())
    .filter(([n]) => n !== 'HEAD' && !n.startsWith('refs/retained/')).sort((a, b) => (a[0] < b[0] ? -1 : 1));
}

async function pushes(full, clone, count, label) {
  let v = (await inst.status(full))?.head_version || 0;
  for (let i = 0; i < count; i++) {
    git(clone, ['commit', '-q', '--allow-empty', '-m', `${label} ${i}`]);
    git(clone, ['push', '-q', 'origin', 'main']);
    v = (await inst.waitArchived(full, v + 1)).head_version;
  }
  return v;
}

async function main() {
  await inst.start();
  await inst.users(['alice']);
  const token = await inst.token('alice');
  // Settings change only from a sign-in to the archive's pages (Gitea OAuth).
  const browser = await chromium.launch();
  const signin = await signedIn(inst, browser, 'alice');
  const auth = `Bearer ${signin.session}`;
  // g256 keeps the default (and maximum) until the proof; gmig is the one
  // whose setting changes.
  const repos = { 'alice/g1': 1, 'alice/g4': 4, 'alice/g256': null, 'alice/gmig': null };
  const clones = {};
  for (const [full, n] of Object.entries(repos)) {
    await inst.repo('alice', full.split('/')[1]);
    if (n !== null) {
      const r = await setGranularity(full, n, auth);
      check(`A1 granularity of ${full} set to ${n}`, r.status === 200 && r.json?.max_segments === n, `${r.status}`);
    }
    const dir = path.join(inst.home, 'clients', full.replace('/', '-'));
    git(inst.home, ['clone', '-q', inst.pushUrl(full, 'alice'), dir]);
    git(dir, ['checkout', '-q', '-b', 'main']);
    clones[full] = dir;
  }
  const bad = await setGranularity('alice/g256', 0, auth);
  check('A1 a granularity out of bounds is refused', bad.status === 400 && /whole number from 1 to 256/.test(bad.json?.error || ''), `${bad.status} ${bad.json?.error}`);
  const malformed = await setGranularity('alice/g256', -1, auth);
  check('A1 a malformed granularity gets the same answer, in words (400 JSON, not a parser error)', malformed.status === 400 && /whole number from 1 to 256/.test(malformed.json?.error || ''), `${malformed.status} ${malformed.json?.error}`);
  const byToken = await setGranularity('alice/g256', 8, `token ${token}`);
  check("A1 a forge token (even the admin's) cannot change the granularity, a paid write", byToken.status === 403 && (await granularity('alice/g256')).max_segments === 256, `${byToken.status}`);
  await browser.close();
  for (const full of Object.keys(repos)) await pushes(full, clones[full], 6, 'push');
  const listed = {};
  for (const full of Object.keys(repos)) listed[full] = (await granularity(full)).segments_listed;
  check('A1 minimum (1): every version is one checkpoint', listed['alice/g1'] === 1, `${listed['alice/g1']} segment(s)`);
  check('A1 middle (4): at most 4 segments per version', listed['alice/g4'] >= 1 && listed['alice/g4'] <= 4, `${listed['alice/g4']}`);
  check('A1 default and maximum (256): one segment per push', listed['alice/g256'] === 6 && listed['alice/gmig'] === 6, `${listed['alice/g256']}`);
  for (const full of Object.keys(repos)) {
    const m = await inst.manifest(full);
    const archived = m.refs.map((r) => [r.name, r.oid]).sort((a, b) => (a[0] < b[0] ? -1 : 1));
    check(`A1 ${full}: the archived refs are Gitea's`, JSON.stringify(archived) === JSON.stringify(lsRemote(full)));
  }
  // A public repository's archive is sealed, and says the repository is
  // public: its stored `visibility` ("private": sealed) is not the forge's.
  const pub = await inst.status('alice/g256');
  check('A1 a public repository reads as public and sealed', pub?.repository_visibility === 'public' && pub?.sealed === true && pub?.visibility === 'private', JSON.stringify({ repository_visibility: pub?.repository_visibility, sealed: pub?.sealed, visibility: pub?.visibility }));
  // A2: migration of the setting.
  const before = await inst.status('alice/gmig');
  const changed = await setGranularity('alice/gmig', 1, auth);
  check('A2 the granularity of an archive with history can be changed', changed.status === 200 && changed.json.segments_listed === 6, `${changed.json?.segments_listed} listed before the next version`);
  await pushes('alice/gmig', clones['alice/gmig'], 1, 'after-change');
  const g = await granularity('alice/gmig');
  const after = await inst.status('alice/gmig');
  check('A2 the next version is one checkpoint', g.segments_listed === 1 && after.head_version === before.head_version + 1, `${g.segments_listed} segment(s), v${after.head_version}`);
  // A3: fail closed.
  const pidFile = path.join(inst.home, 'run', 'archiver.pid');
  const pid = Number(readFileSync(pidFile, 'utf8').trim());
  process.kill(pid, 'SIGKILL');
  await sleep(500);
  git(clones['alice/g4'], ['commit', '-q', '--allow-empty', '-m', 'while down']);
  let refused = '';
  try {
    git(clones['alice/g4'], ['push', '-q', 'origin', 'main']);
  } catch (e) {
    refused = String(e.stderr || e.message);
  }
  check('A3 with the archiver down, a push is refused (every push must be archived)', /refusing the push: the archiver could not be reached/.test(refused), refused.split('\n').find((l) => l.includes('autonomi-forge'))?.trim().slice(0, 120));
  // A4: crash right after an accepted push.
  inst.forge('start');
  const v4 = (await inst.status('alice/g4')).head_version;
  git(clones['alice/g4'], ['push', '-q', 'origin', 'main']);
  const pid2 = Number(readFileSync(pidFile, 'utf8').trim());
  process.kill(pid2, 'SIGKILL');
  await sleep(300);
  inst.forge('start');
  const st4 = await inst.waitArchived('alice/g4', v4 + 1);
  const m4 = await inst.manifest('alice/g4');
  const tip = git(clones['alice/g4'], ['rev-parse', 'HEAD']).trim();
  check('A4 killed right after a push, the archiver converges once restarted', st4.head_version >= v4 + 1 && m4.refs.some((r) => r.name === 'refs/heads/main' && r.oid === tip), `v${st4.head_version}`);
  // A5: destructive restore at every granularity: what each archive is set
  // to and lists right before the destruction.
  const settings = {};
  for (const full of Object.keys(repos)) settings[full] = await granularity(full);
  check('A5 before the proof the archives are at 1, 4, 256 and (changed) 1', settings['alice/g1'].max_segments === 1 && settings['alice/g4'].max_segments === 4 && settings['alice/g256'].max_segments === 256 && settings['alice/g256'].segments_listed === 6 && settings['alice/gmig'].max_segments === 1, Object.entries(settings).map(([k, v]) => `${k}=${v.max_segments}/${v.segments_listed}`).join(' '));
  const out = inst.forge('prove-restore', '--yes');
  check('A5 the destructive restore proof passes for every granularity', /RESTORE PROOF PASSED: 4 repositories/.test(out), out.split('\n').filter((l) => /rebuilt|PASSED|FAILED/.test(l)).join(' | ').slice(0, 400));
  for (const full of Object.keys(repos)) {
    const served = lsRemote(full);
    const m = await inst.manifest(full);
    const archived = m.refs.map((r) => [r.name, r.oid]).sort((a, b) => (a[0] < b[0] ? -1 : 1));
    check(`A5 ${full}: Gitea serves the archived refs after the restore`, JSON.stringify(served) === JSON.stringify(archived));
  }
  await newNetwork(repos, clones);
}

async function newNetwork(repos, clones) {
  const before = {};
  for (const full of Object.keys(repos)) before[full] = (await inst.status(full)).archive_id;
  inst.forge('stop', '--all');
  // A7: the stopped instance moves (its clients with it).
  const oldHome = inst.home;
  inst.relocate(`${oldHome}-moved`);
  for (const full of Object.keys(clones)) clones[full] = path.join(inst.home, path.relative(oldHome, clones[full]));
  let refused = '';
  try {
    inst.forge('start');
  } catch (e) {
    refused = e.message;
  }
  check('A6 after a full stop, start refuses a new network under existing archives', /a new, empty network/.test(refused) && /--new-network/.test(refused), refused.split('\n').find((l) => l.includes('ERROR'))?.slice(0, 160));
  inst.forge('start', '--new-network');
  let again = 0;
  for (const full of Object.keys(repos)) {
    const st = await inst.waitArchived(full, 1, undefined, 180);
    const m = await inst.manifest(full);
    const archived = m.refs.map((r) => [r.name, r.oid]).sort((a, b) => (a[0] < b[0] ? -1 : 1));
    if (st.archive_id !== before[full] && JSON.stringify(archived) === JSON.stringify(lsRemote(full))) again++;
  }
  check('A6 start --new-network archives every repository again, as new archives, with Gitea\'s refs', again === Object.keys(repos).length, `${again}/${Object.keys(repos).length}`);
  // A7: only the new place is named, and both kinds of repository work.
  const ini = readFileSync(path.join(inst.home, 'gitea', 'custom', 'conf', 'app.ini'), 'utf8');
  const giteaHook = readFileSync(path.join(inst.repoDir('alice/g1'), 'hooks', 'pre-receive.d', 'gitea'), 'utf8');
  check('A7 after the move, the configuration and Gitea\'s own hooks name only the new place', ini.includes(`WORK_PATH = ${inst.home}/gitea\n`) && !ini.includes(`${oldHome}/`) && giteaHook.includes(inst.home) && !giteaHook.includes(`${oldHome}/`));
  const v1 = (await inst.status('alice/g1')).head_version;
  const v2 = await pushes('alice/g1', clones['alice/g1'], 1, 'after the move');
  await inst.repo('alice', 'moved');
  const ours = readFileSync(path.join(inst.repoDir('alice/moved'), 'hooks', 'pre-receive.d', 'zz-autonomi-forge'), 'utf8');
  const dir = path.join(inst.home, 'clients', 'alice-moved');
  git(inst.home, ['clone', '-q', inst.pushUrl('alice/moved', 'alice'), dir]);
  git(dir, ['checkout', '-q', '-b', 'main']);
  const vNew = await pushes('alice/moved', dir, 1, 'new after the move');
  check('A7 after the move, a new repository gets the archive\'s hooks at the new place', ours.includes(`${inst.home}/`) && !ours.includes(`${oldHome}/`));
  check('A7 after the move, pushes to an existing and a new repository are admitted and archived', v2 === v1 + 1 && vNew >= 1, `v${v1} -> v${v2}, new v${vNew}`);
  check('A7 nothing was written at the old place', !existsSync(oldHome));
  await partialProof();
}

/** A8: one repository whose archive is stopped (a branch renamed to a name
 * the archive cannot store): the proof leaves it in place, proves the
 * others, and ends PARTIAL (exit 3) naming only that one. */
async function partialProof() {
  await inst.repo('alice', 'stuck');
  const dir = path.join(inst.home, 'clients', 'alice-stuck');
  git(inst.home, ['clone', '-q', inst.pushUrl('alice/stuck', 'alice'), dir]);
  git(dir, ['checkout', '-q', '-b', 'main']);
  git(dir, ['commit', '-q', '--allow-empty', '-m', 'stuck']);
  git(dir, ['push', '-q', 'origin', 'main', 'main:topic']);
  await inst.waitArchived('alice/stuck', 1);
  const renamed = await inst.api('PATCH', '/api/v1/repos/alice/stuck/branches/topic', { auth: inst.adminAuth, body: { name: 't\u00f3pico' } });
  let stopped = false;
  for (let i = 0; i < 45 && !stopped; i++) {
    const st = await inst.status('alice/stuck');
    stopped = !!st?.last_error?.includes('rename it in Gitea');
    if (!stopped) await sleep(2000);
  }
  const r = inst.forgeRun('prove-restore', '--yes');
  const out = `${r.stdout}${r.stderr}`;
  const code = r.status;
  const reports = readdirSync(path.join(inst.home, 'proofs')).filter((f) => f.startsWith('prove-')).sort();
  const report = JSON.parse(readFileSync(path.join(inst.home, 'proofs', reports[reports.length - 1]), 'utf8'));
  const notProven = (report.not_proven || []).map((n) => n.repo);
  check('A8 a stopped archive is left in place and named; the others are proven; the proof ends PARTIAL (exit 3)', [200, 204].includes(renamed.status) && stopped && code === 3 && /RESTORE PROOF PARTIAL/.test(out) && report.ok === false && JSON.stringify(notProven) === JSON.stringify(['alice/stuck']) && report.repositories.length >= 4, `rename ${renamed.status}; stopped ${stopped}; not proven [${notProven.join(',')}]; proven ${report.repositories?.length}`);
}

let crashed = null;
try {
  await main();
} catch (e) {
  crashed = e;
  console.log(`FAIL crashed: ${e.stack || e.message}`);
}
const bad = failed() + (crashed ? 1 : 0);
console.log(`\n${results.length - failed()}/${results.length} checks passed${crashed ? ', and the run crashed' : ''}`);
const stopped = inst.finish(!bad, keep);
process.exit(bad || !stopped ? 1 : 0);
