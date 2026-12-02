#!/usr/bin/env node
// Two real browsers exchange a Gitea repository's archive over WebRTC, on a
// fresh instance of the product stack (Gitea + archiver + local Autonomi
// devnet, scripts/forge.sh), each signed in through Gitea (OAuth2).
//
//   node tests/e2e/gitea/webrtc-e2e.mjs [--keep]
//
// W1 pure peer-to-peer: B gets every piece from A over WebRTC with the
//    archiver's piece route blocked; the bytes B verified rebuild the
//    repository exactly (refs, HEAD, objects).
// W2 interruption and resume: A stops after 5 pieces; B keeps every piece it
//    verified and fetches exactly the missing ones from the archiver.
// W3 Autonomi fallback: no peer and the archiver's caches evicted; a browser
//    gets every piece over HTTP and the archiver read them from Autonomi.
// W4 private archive: a collaborator gets it from the owner's browser over
//    WebRTC; a user without access gets no manifest, piece or ticket, not
//    even through a name with an encoded slash that would make the lookup
//    read a file of their own instead.
// W5 sign-out ends the session on the archiver, and the page drops the
//    private repository it showed.
// W6 the archiver's HTTP guards: a foreign Host (DNS rebinding) gets 421, the
//    debug route needs its token, the signaling WebSocket refuses a foreign
//    Origin, and pages carry their security headers.
// W7 the account page: upload limits saved through its form, then reset to
//    the defaults, then sign-out; and no page of the run threw an error.
// W8 the archive page's "Publish a zip" button: the public repository's
//    files become one public zip on Autonomi, shown with its address; the
//    same version is published once, a private repository never. With its
//    "automatically" checkbox ticked, the next push gets a zip with no click.
//
// The instance lives in .local/test-runs/webrtc-e2e-<ts>/ and is stopped at
// the end; on success it is removed (kept on failure, with --keep, or with
// FORGE_POC_KEEP_TEST_DIRS set).

import { randomBytes } from 'node:crypto';
import { mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import http from 'node:http';
import path from 'node:path';
import { chromium } from '../node_modules/playwright/index.mjs';
import { Instance, USERS, basic, checks, fetchRetry, git, signedIn as signIn, sleep } from './instance.mjs';

const keep = process.argv.includes('--keep');
const inst = new Instance('webrtc-e2e');
const { check, failed, results } = checks();
// Uncaught errors of every page this run opens (W7 checks there are none).
const pageErrors = [];
const signedIn = (browser, user, query) => signIn(inst, browser, user, query, pageErrors);
let A;

/**
 * One request to the archiver with headers `fetch` will not send as given
 * (Host, a WebSocket upgrade): its status and headers.
 */
function rawRequest(pathName, headers, method = 'GET') {
  const u = new URL(A);
  return new Promise((resolve) => {
    const req = http.request({ host: u.hostname, port: u.port, path: pathName, method, headers, agent: false }, (res) => {
      res.resume();
      res.on('end', () => resolve({ status: res.statusCode, headers: res.headers }));
    });
    req.on('upgrade', (res, socket) => {
      socket.destroy();
      resolve({ status: res.statusCode, headers: res.headers });
    });
    req.on('error', (e) => resolve({ status: 0, error: e.message }));
    req.setTimeout(10_000, () => req.destroy(new Error('timed out')));
    req.end();
  });
}

const run = (page, full) => {
  const [o, n] = full.split('/');
  return page.evaluate(async ([oo, nn]) => window.__forge.run(oo, nn), [o, n]);
};

async function manifestOf(full, session) {
  const env = await (await fetch(`${A}/api/repos/${full}/manifest`, { headers: { authorization: `Bearer ${session}` } })).json();
  const m = JSON.parse(Buffer.from(env.payload_b64, 'base64'));
  return { m, pieces: m.segments.reduce((n, s) => n + s.pieces.length, 0), bytes: m.segments.reduce((n, s) => n + s.size, 0) };
}

async function main() {
  await inst.start();
  A = inst.archiver;
  await inst.users();
  await inst.repo('alice', 'demo');
  const secretRepo = await inst.repo('alice', 'secret', true);
  await inst.api('PUT', '/api/v1/repos/alice/secret/collaborators/bob', { auth: basic('alice', USERS.alice), body: { permission: 'read' } });
  const fixtures = path.join(inst.home, 'fixtures');
  for (const [name, stage] of [['demo', '1'], ['secret', 'secret']]) {
    const dir = path.join(fixtures, name);
    inst.cli(['fixture', '--out', dir, '--stage', stage]);
    git(dir, ['push', '-q', inst.pushUrl(`alice/${name}`, 'alice'), '+refs/heads/*:refs/heads/*', '+refs/tags/*:refs/tags/*']);
  }
  await inst.waitArchived('alice/demo', 1);
  const browser = await chromium.launch();
  try {
    // ---------------------------------------------------------------- W1
    const a = await signedIn(browser, 'alice');
    const { m, pieces, bytes } = await manifestOf('alice/demo', a.session);
    const sa = await run(a.page, 'alice/demo');
    check('W1 the first browser fetches every piece over HTTP (nobody to fetch from)', sa.httpPieces === pieces, `${sa.httpPieces}/${pieces}`);
    const b = await signedIn(browser, 'bob');
    let blocked = 0;
    await b.page.route('**/segments/**/pieces/**', (route) => {
      blocked += 1;
      return route.abort();
    });
    const sb = await run(b.page, 'alice/demo');
    check('W1 the second browser gets every piece from the first over WebRTC', sb.peerPieces === pieces && sb.peerBytes === bytes && sb.httpPieces === 0 && blocked === 0, `${sb.peerPieces} pieces, ${sb.peerBytes} bytes, HTTP ${sb.httpPieces}`);
    const served = (await a.page.evaluate(() => window.__forge.stats())).servedPieces;
    check('W1 the first browser served them', served === pieces, `${served}`);
    const dir = path.join(inst.home, 'w1');
    mkdirSync(dir, { recursive: true });
    for (const seg of m.segments) {
      const b64 = await b.page.evaluate((sha) => window.__forge.segmentB64(sha), seg.sha256);
      writeFileSync(path.join(dir, `${seg.sha256}.bundle`), Buffer.from(b64, 'base64'));
    }
    writeFileSync(path.join(dir, 'envelope.json'), Buffer.from(await b.page.evaluate(() => window.__forge.envelopeB64()), 'base64'));
    const key = (await (await fetch(`${A}/api/archive-key`)).json()).public_key;
    inst.cli(['restore-local', '--envelope', path.join(dir, 'envelope.json'), '--trusted-key', key, '--archive-id', m.archive_id, '--segments-dir', dir, '--dest', path.join(dir, 'restored.git')]);
    const got = inst.cli(['inventory', '--repo', path.join(dir, 'restored.git')]);
    const want = inst.cli(['inventory', '--repo', inst.repoDir('alice/demo')]);
    check('W1 the bytes received over WebRTC rebuild the repository exactly', JSON.stringify(got.refs) === JSON.stringify(want.refs) && got.head === want.head && got.history_sha256 === want.history_sha256, `${got.refs.length} refs, ${got.history_count} objects`);
    await a.ctx.close();
    await b.ctx.close();

    // ---------------------------------------------------------------- W2
    const flaky = await signedIn(browser, 'alice', '?stopAfter=5');
    await run(flaky.page, 'alice/demo');
    const r = await signedIn(browser, 'bob');
    const s2 = await run(r.page, 'alice/demo');
    const flakyServed = (await flaky.page.evaluate(() => window.__forge.stats())).servedPieces;
    check('W2 an interrupted peer: the verified pieces are kept', s2.peerPieces >= 1 && s2.peerPieces <= 5 && flakyServed === 5, `${s2.peerPieces} from the peer, peer served ${flakyServed}`);
    check('W2 exactly the missing pieces come from the archiver', s2.httpPieces === pieces - s2.peerPieces, `${s2.httpPieces} over HTTP`);
    await flaky.ctx.close();
    await r.ctx.close();

    // ---------------------------------------------------------------- W3
    const debugToken = readFileSync(path.join(inst.home, 'archiver', 'debug-token'), 'utf8').trim();
    const evict = await fetch(`${A}/api/debug/evict-caches`, { method: 'POST', headers: { 'x-debug-token': debugToken } });
    const before = (await (await fetch(`${A}/api/health`)).json()).autonomi;
    const lone = await signedIn(browser, 'carol');
    const s3 = await run(lone.page, 'alice/demo');
    const after = (await (await fetch(`${A}/api/health`)).json()).autonomi;
    check('W3 caches evicted, no peer: every piece over HTTP', evict.ok && s3.httpPieces === pieces && s3.peerPieces === 0, `${s3.httpPieces}/${pieces}`);
    check('W3 the archiver read them from Autonomi', after.autonomi_gets > before.autonomi_gets, `${after.autonomi_gets - before.autonomi_gets} reads`);
    await lone.ctx.close();

    // ---------------------------------------------------------------- W3b
    // More pieces than the per-session rate limit allows in a second (200):
    // the page waits as the archiver's 429 says (Retry-After) and goes on,
    // never failing the load on a rate limit. So that the limit is surely
    // met (a fast load alone may stay under it), the same session spends
    // the rest of the second's allowance as the page starts on the pieces.
    await inst.repo('alice', 'big');
    const bigDir = path.join(fixtures, 'big');
    mkdirSync(bigDir, { recursive: true });
    git(bigDir, ['init', '-q', '-b', 'main']);
    writeFileSync(path.join(bigDir, 'random.bin'), randomBytes(20 * 1024 * 1024));
    git(bigDir, ['add', '.']);
    git(bigDir, ['commit', '-q', '-m', 'big: 20 MiB of random bytes']);
    git(bigDir, ['push', '-q', inst.pushUrl('alice/big', 'alice'), 'main']);
    await inst.waitArchived('alice/big', 1, undefined, 300);
    const big = await signedIn(browser, 'carol');
    const bigM = await manifestOf('alice/big', big.session);
    // The archiver's 429 answers this load met: at least one, or the rate
    // limit was never reached and the check below proves nothing.
    let limited = 0;
    big.page.on('response', (res) => {
      if (res.status() === 429 && res.url().startsWith(A)) limited += 1;
    });
    let burst = null;
    const firstPiece = `${A}/api/repos/alice/big/segments/${bigM.m.segments[0].sha256}/pieces/0`;
    big.page.on('request', (req) => {
      if (burst || !req.url().includes('/pieces/')) return;
      burst = Promise.all(Array.from({ length: 250 }, () => fetch(firstPiece, { headers: { authorization: `Bearer ${big.session}` } }).then(async (res) => (await res.arrayBuffer(), res.status)).catch(() => 0)));
    });
    const t0 = Date.now();
    const sBig = await run(big.page, 'alice/big').catch((e) => ({ error: String(e.message || e) }));
    const took = (Date.now() - t0) / 1000;
    const burstLimited = (await (burst || Promise.resolve([]))).filter((x) => x === 429).length;
    check('W3b a load of more pieces than the rate limit allows per second completes, waiting on 429s instead of failing', !sBig.error && sBig.httpPieces === bigM.pieces && bigM.pieces > 200 && limited > 0, `${sBig.error || `${sBig.httpPieces}/${bigM.pieces} pieces in ${took.toFixed(1)} s, ${limited} answers 429 (the session's own burst: ${burstLimited} of 250)`}`);
    await big.ctx.close();

    // ---------------------------------------------------------------- W4
    await inst.waitArchived('alice/secret', 1, `token ${await inst.token('alice')}`);
    const owner = await signedIn(browser, 'alice');
    const sp = await manifestOf('alice/secret', owner.session);
    await run(owner.page, 'alice/secret');
    const collab = await signedIn(browser, 'bob');
    await collab.page.route('**/segments/**/pieces/**', (route) => route.abort());
    const s4 = await run(collab.page, 'alice/secret');
    check('W4 a collaborator gets the private archive over WebRTC', s4.peerPieces === sp.pieces && s4.httpPieces === 0, `${s4.peerPieces}/${sp.pieces}`);
    const outsider = await signedIn(browser, 'carol');
    const auth = { authorization: `Bearer ${outsider.session}` };
    // The outsider's session is valid: a refusal below is about access.
    const valid = await fetchRetry(`${A}/api/session`, { headers: auth });
    const seg = sp.m.segments[0];
    const denied = await Promise.all([
      fetch(`${A}/api/repos/alice/secret/manifest`, { headers: auth }),
      fetch(`${A}/api/repos/alice/secret/segments/${seg.sha256}/pieces/0`, { headers: auth }),
      fetch(`${A}/api/repos/alice/secret/tickets`, { method: 'POST', headers: { ...auth, 'content-type': 'application/json' }, body: JSON.stringify({ holder_pub: '00'.repeat(32), role: 'fetch' }) }),
      fetch(`${A}/api/repos/alice/secret/manifest`),
    ]);
    // A private repository is hidden from who cannot read it: 404, as if it
    // did not exist, signed in or not.
    check('W4 a signed-in user without access gets no manifest, piece or ticket (nor does anyone signed out): 404', valid.status === 200 && denied.every((x) => x.status === 404), `session ${valid.status}; ${denied.map((x) => x.status).join(' ')}`);
    // The outsider's own public repository holds a file that reads like the
    // private repository's API document, with every permission. A name with
    // an encoded slash must not turn the archiver's lookup into a read of
    // that file.
    await inst.repo('carol', 'lure');
    const lure = path.join(inst.home, 'clients', 'carol-lure');
    mkdirSync(lure, { recursive: true });
    git(lure, ['init', '-q', '-b', 'main']);
    writeFileSync(path.join(lure, 'p.json'), JSON.stringify({ id: secretRepo.id, name: 'secret', full_name: 'alice/secret', owner: { login: 'alice', id: secretRepo.owner.id }, private: true, permissions: { admin: true, push: true, pull: true } }));
    git(lure, ['add', 'p.json']);
    git(lure, ['commit', '-q', '-m', 'lure']);
    git(lure, ['push', '-q', inst.pushUrl('carol/lure', 'carol'), 'main']);
    const raw = await fetchRetry(`${inst.gitea}/api/v1/repos/carol/lure/raw/p.json`).then((r) => r.json()).catch(() => null);
    const forged = 'carol/lure%2Fraw%2Fp.json';
    const lured = await Promise.all([
      fetch(`${A}/api/repos/${forged}/manifest`),
      fetch(`${A}/api/repos/${forged}/manifest`, { headers: auth }),
      fetch(`${A}/api/repos/${forged}/segments/${seg.sha256}/pieces/0`, { headers: auth }),
      fetch(`${A}/api/repos/${forged}/tickets`, { method: 'POST', headers: { ...auth, 'content-type': 'application/json' }, body: JSON.stringify({ holder_pub: '00'.repeat(32), role: 'fetch' }) }),
      fetch(`${A}/api/repos/${forged}/archive-settings`, { headers: auth }),
      fetch(`${A}/api/repos/${forged}/archive-settings`, { method: 'POST', headers: { ...auth, 'content-type': 'application/json' }, body: JSON.stringify({ max_segments: 1 }) }),
    ]);
    const bodies = await Promise.all(lured.map((r) => r.text()));
    check('W4 a repository name with an encoded slash reaches no other forge endpoint: nothing of the private archive, signed in or not', raw?.id === secretRepo.id && lured.every((r) => r.status === 404) && bodies.every((b) => !b.includes('secret')), `${lured.map((r) => r.status).join(' ')}`);
    await owner.ctx.close();
    await outsider.ctx.close();

    // ---------------------------------------------------------------- W5
    // The collaborator's page holds the private archive it fetched in W4.
    const bobAuth = { authorization: `Bearer ${collab.session}` };
    await collab.page.evaluate(() => {
      location.hash = '#/alice/secret';
    });
    await collab.page.waitForFunction(() => window.__forge.state.view?.owner === 'alice' && window.__forge.state.view?.name === 'secret', null, { timeout: 30_000 }).catch(() => {});
    const held = await collab.page.evaluate(() => ({ view: window.__forge.state.view?.name === 'secret', segments: window.__forge.state.segments.size }));
    const before5 = await fetchRetry(`${A}/api/session`, { headers: bobAuth });
    await collab.page.click('button[data-action="logout"]');
    // Sign-out tells the archiver at once; wait (bounded) until it has.
    let after5 = null;
    for (let i = 0; i < 20; i++) {
      after5 = await fetchRetry(`${A}/api/session`, { headers: bobAuth });
      if (after5.status === 401) break;
      await sleep(250);
    }
    check('W5 signing out ends the session on the archiver (valid before, 401 after)', before5.status === 200 && after5.status === 401, `${before5.status} -> ${after5.status}`);
    // And the page forgets the private repository: no view, no segment
    // bytes, nothing of it on screen (the list it shows is the public one).
    await sleep(1000);
    const left = await collab.page.evaluate(() => ({
      view: window.__forge.state.view,
      manifest: window.__forge.state.manifest,
      segments: window.__forge.state.segments.size,
      shown: /alice\s*\/\s*secret/.test(document.body.innerText),
    }));
    check('W5 after sign-out the page no longer holds the private repository it showed', held.view && held.segments > 0 && left.view === null && left.manifest === null && left.segments === 0 && !left.shown, `before: view ${held.view}, ${held.segments} segments; after: view ${!!left.view}, manifest ${!!left.manifest}, ${left.segments} segments, on screen ${left.shown}`);
    await collab.ctx.close();

    // ---------------------------------------------------------------- W6
    const port = new URL(A).port;
    const rebound = await rawRequest('/api/health', { host: `rebind.example:${port}` });
    const ownHost = await rawRequest('/api/health', { host: `127.0.0.1:${port}` });
    check('W6 a request naming another Host (DNS rebinding) gets 421; the archiver\'s own Host gets 200', rebound.status === 421 && ownHost.status === 200, `${rebound.status} / ${ownHost.status}`);
    const noToken = await fetch(`${A}/api/debug/evict-caches`, { method: 'POST' });
    const wrongToken = await fetch(`${A}/api/debug/evict-caches`, { method: 'POST', headers: { 'x-debug-token': '0'.repeat(debugToken.length) } });
    check('W6 the debug route refuses a request without its token or with a wrong one: 403', noToken.status === 403 && wrongToken.status === 403, `${noToken.status} / ${wrongToken.status}`);
    const upgrade = (origin) => rawRequest('/ws/signal', { host: `127.0.0.1:${port}`, connection: 'Upgrade', upgrade: 'websocket', 'sec-websocket-version': '13', 'sec-websocket-key': randomBytes(16).toString('base64'), origin });
    const foreign = await upgrade('http://evil.example');
    const own = await upgrade(A);
    check('W6 the signaling WebSocket refuses a foreign Origin (403) and accepts the archive\'s own (101)', foreign.status === 403 && own.status === 101, `${foreign.status} / ${own.status}`);
    const page = await fetch(`${A}/`);
    const csp = page.headers.get('content-security-policy') || '';
    check('W6 pages carry nosniff and a content security policy that allows no other origin', page.headers.get('x-content-type-options') === 'nosniff' && /default-src 'self'/.test(csp) && /frame-ancestors 'none'/.test(csp) && /object-src 'none'/.test(csp), `nosniff ${page.headers.get('x-content-type-options')}; ${csp.slice(0, 120)}`);

    // ---------------------------------------------------------------- W7
    const acct = await signedIn(browser, 'alice');
    const acctAuth = { authorization: `Bearer ${acct.session}` };
    await acct.page.evaluate(() => {
      location.hash = '#/account';
    });
    await acct.page.waitForSelector('#account-limits', { timeout: 30_000 });
    await acct.page.fill('#limit-ant', '12.5');
    await acct.page.fill('#limit-eth', '0.02');
    await acct.page.click('#limit-save');
    await acct.page.waitForFunction(() => /^Saved:/.test(document.querySelector('#account-flash')?.textContent || ''), null, { timeout: 30_000 }).catch(() => {});
    const savedText = await acct.page.textContent('#account-flash').catch(() => '');
    const saved = (await (await fetchRetry(`${A}/api/account`, { headers: acctAuth })).json()).limits || {};
    check('W7 the account page saves the upload limits through its form', /12\.5 ANT and 0\.02 ETH/.test(savedText || '') && saved.max_push_atto === '12500000000000000000' && saved.max_push_gas_wei === '20000000000000000' && saved.atto_is_default === false, `${savedText}; ${saved.max_push_atto} atto, ${saved.max_push_gas_wei} wei`);
    await acct.page.click('button[data-action="account-limits-default"]');
    await acct.page.waitForFunction(() => /Saved: .*10 ANT and 0\.01 ETH/.test(document.querySelector('#account-flash')?.textContent || ''), null, { timeout: 30_000 }).catch(() => {});
    const reset = (await (await fetchRetry(`${A}/api/account`, { headers: acctAuth })).json()).limits || {};
    check('W7 "Use the defaults" puts both limits back to the defaults', reset.atto_is_default === true && reset.gas_is_default === true && reset.max_push_atto === reset.default_atto && reset.max_push_gas_wei === reset.default_gas_wei, `${reset.max_push_atto} atto, ${reset.max_push_gas_wei} wei; defaults ${reset.atto_is_default}/${reset.gas_is_default}`);
    // Sign-out from the account page goes home, signed out; the account page
    // then asks to sign in.
    await acct.page.click('button[data-action="logout"]');
    const home = await acct.page.waitForFunction(() => location.hash === '#/' && !document.querySelector('button[data-action="logout"]'), null, { timeout: 15_000 }).then(() => true).catch(() => false);
    await acct.page.evaluate(() => {
      location.hash = '#/account';
    });
    const asks = await acct.page.waitForSelector('#account-page[data-state="signed-out"]', { timeout: 15_000 }).then(() => true).catch(() => false);
    check('W7 signing out from the account page goes home signed out, and the account page then asks to sign in', home && asks, `home signed out ${home}; account page signed out ${asks}`);
    await acct.ctx.close();

    // ---------------------------------------------------------------- W8
    // The archive page's "Publish a zip" button stores a public repository's
    // files as one public zip on Autonomi and lists it with its address.
    const zp = await signedIn(browser, 'alice');
    const zpAuth = { authorization: `Bearer ${zp.session}` };
    await zp.page.evaluate(() => {
      location.hash = '#/alice/demo/archive';
    });
    // Who may do what, while the head is archived and has no zip yet: the
    // owner publishes and switches (the page offers both); a reader neither
    // (the panel shows, with neither control).
    const reader = await signedIn(browser, 'bob');
    const readerView = await (await fetchRetry(`${A}/api/repos/alice/demo/storage`, { headers: { authorization: `Bearer ${reader.session}` }, signal: AbortSignal.timeout(30_000) })).json();
    const ownerView = await (await fetchRetry(`${A}/api/repos/alice/demo/storage`, { headers: zpAuth, signal: AbortSignal.timeout(30_000) })).json();
    await reader.page.evaluate(() => {
      location.hash = '#/alice/demo/archive';
    });
    const readerPanel = await reader.page.waitForSelector('#public-zip', { timeout: 60_000 }).then(() => true).catch(() => false);
    const readerControls = await reader.page.evaluate(() => document.querySelectorAll('[data-action="public-zip"], [data-action="public-zip-auto"]').length);
    await reader.ctx.close();
    check('W8 before any zip: the owner may publish and switch automatic zips; a reader may not, and sees the panel with neither control', (ownerView.public_zips || []).length === 0 && ownerView.public_zip_head_eligible === true && ownerView.can_publish_zip === true && ownerView.can_set_zip_auto === true && readerView.can_publish_zip === false && readerView.can_set_zip_auto === false && readerPanel && readerControls === 0, `zips ${(ownerView.public_zips || []).length}; eligible ${ownerView.public_zip_head_eligible}; owner ${ownerView.can_publish_zip}/${ownerView.can_set_zip_auto}; reader ${readerView.can_publish_zip}/${readerView.can_set_zip_auto}, panel ${readerPanel}, ${readerControls} controls`);
    const button = await zp.page.waitForSelector('button[data-action="public-zip"]', { timeout: 60_000 }).then(() => true).catch(() => false);
    // The page is shown the zip as still being stored (its storage reads
    // answered as if the worker were slow), so it surely polls; it is then
    // left longer than its polling interval (its timer fires with nobody on
    // the page), the worker's real answers come back, and on return the page
    // must follow the request again by itself.
    const storageUrl = `${A}/api/repos/alice/demo/storage`;
    const slowWorker = async (route) => {
      const res = await route.fetch();
      const d = await res.json();
      await route.fulfill({ response: res, json: { ...d, public_zips: [], public_zip_request: { version: d.version, last_error: null } } });
    };
    await zp.page.route(storageUrl, slowWorker);
    if (button) await zp.page.click('button[data-action="public-zip"]');
    const pendingSeen = await zp.page.waitForSelector('#public-zip-pending', { timeout: 30_000 }).then(() => true).catch(() => false);
    await zp.page.evaluate(() => {
      location.hash = '#/';
    });
    await sleep(4_000);
    await zp.page.unroute(storageUrl, slowWorker);
    await zp.page.evaluate(() => {
      location.hash = '#/alice/demo/archive';
    });
    const shownAt = await zp.page.waitForSelector('#public-zip-address [data-text]', { timeout: 180_000 }).then((h) => h.getAttribute('data-text')).catch(() => null);
    const zips = (await (await fetchRetry(`${A}/api/repos/alice/demo/storage`, { headers: zpAuth, signal: AbortSignal.timeout(30_000) })).json()).public_zips || [];
    const z = zips[0] || {};
    check('W8 "Publish a zip" stores the public repository\'s files as one public zip, shown with its address (the page left while it was being stored, and coming back)', button && pendingSeen && zips.length === 1 && /^[0-9a-f]{64}$/.test(z.address || '') && z.name === 'demo' && z.bytes > 0 && shownAt === z.address && z.download_url === null, `button ${button}; pending seen ${pendingSeen}; shown ${shownAt}; ${JSON.stringify(zips).slice(0, 300)}`);
    const again = await fetchRetry(`${A}/api/repos/alice/demo/public-zip`, { method: 'POST', headers: zpAuth, signal: AbortSignal.timeout(30_000) });
    const stale = await fetchRetry(`${A}/api/repos/alice/demo/public-zip`, { method: 'POST', headers: { ...zpAuth, 'content-type': 'application/json' }, body: JSON.stringify({ version: 999 }), signal: AbortSignal.timeout(30_000) });
    const autoOdd = await fetchRetry(`${A}/api/repos/alice/demo/public-zip/auto`, { method: 'POST', headers: { ...zpAuth, 'content-type': 'application/json' }, body: JSON.stringify({ enabled: true, unexpected: 1 }), signal: AbortSignal.timeout(30_000) });
    const misspelt = await fetchRetry(`${A}/api/repos/alice/demo/public-zip`, { method: 'POST', headers: { ...zpAuth, 'content-type': 'application/json' }, body: JSON.stringify({ versoin: 1 }), signal: AbortSignal.timeout(30_000) });
    const untyped = await fetchRetry(`${A}/api/repos/alice/demo/public-zip`, { method: 'POST', headers: { ...zpAuth, 'content-type': 'text/plain' }, body: JSON.stringify({ version: 1 }), signal: AbortSignal.timeout(30_000) });
    const privZip = await fetchRetry(`${A}/api/repos/alice/secret/public-zip`, { method: 'POST', headers: zpAuth, signal: AbortSignal.timeout(30_000) });
    const anonZip = await fetchRetry(`${A}/api/repos/alice/demo/public-zip`, { method: 'POST', signal: AbortSignal.timeout(30_000) });
    check('W8 the same version is published once (200); another version than the head is refused (409), and a body not sent as JSON or not exactly {version} (400); a private repository never (409); nobody signed out asks (401)', again.status === 200 && stale.status === 409 && untyped.status === 400 && misspelt.status === 400 && autoOdd.status === 400 && privZip.status === 409 && anonZip.status === 401, `again ${again.status}; stale ${stale.status}; untyped ${untyped.status}; misspelt ${misspelt.status}; auto with another field ${autoOdd.status}; private ${privZip.status}; signed out ${anonZip.status}`);
    // The checkbox: ticked, every new version gets its own zip with no click;
    // unticked, none.
    const zipStorage = async () => {
      try {
        const res = await fetch(`${A}/api/repos/alice/demo/storage`, { headers: zpAuth, signal: AbortSignal.timeout(10_000) });
        return await res.json();
      } catch (e) {
        return { error: String(e?.message || e) };
      }
    };
    // Until `pred` holds or `secs` of wall-clock time have passed: the last answer.
    const zipUntil = async (pred, secs) => {
      const end = Date.now() + secs * 1000;
      let d = await zipStorage();
      while (!pred(d) && Date.now() < end) {
        await sleep(1000);
        d = await zipStorage();
      }
      return d;
    };
    await zp.page.click('input[data-action="public-zip-auto"]').catch(() => {});
    const autoOn = await zipUntil((d) => d.public_zip_auto === true, 30);
    const zipBase = autoOn.version;
    const demoDir = path.join(fixtures, 'demo');
    git(demoDir, ['commit', '-q', '--allow-empty', '-m', 'W8: a new version']);
    git(demoDir, ['push', '-q', inst.pushUrl('alice/demo', 'alice'), 'HEAD:refs/heads/main']);
    await inst.waitArchived('alice/demo', zipBase + 1);
    const autoZipped = await zipUntil((d) => (d.public_zips || [])[0]?.version === zipBase + 1, 180);
    check('W8 with "Publish a new zip automatically" ticked, the next push gets its own zip, with no click', autoOn.public_zip_auto === true && autoZipped.public_zips?.[0]?.version === zipBase + 1 && autoZipped.public_zips.length === 2, `auto ${autoOn.public_zip_auto}; v${zipBase} -> zips of ${(autoZipped.public_zips || []).map((x) => `v${x.version}`).join(', ')}`);
    await zp.page.waitForSelector('input[data-action="public-zip-auto"]:checked', { timeout: 30_000 }).catch(() => {});
    await zp.page.click('input[data-action="public-zip-auto"]').catch(() => {});
    const autoOff = await zipUntil((d) => d.public_zip_auto === false, 30);
    check('W8 unticked, automatic zips are off again', autoOff.public_zip_auto === false, `auto ${autoOff.public_zip_auto}`);
    await zp.ctx.close();
    check('W7 no page of this run threw an uncaught error', pageErrors.length === 0, pageErrors.slice(0, 5).join(' | '));
  } finally {
    await browser.close();
  }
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
