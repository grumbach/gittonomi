// Archive page controller: verify the signed manifest, fetch immutable pieces
// from peers over WebRTC (verified per piece), fall back to the archiver over
// HTTP for whatever is missing, then seed. Everything is checked against the
// signed manifest; neither peers nor the archiver's transport are trusted for
// integrity. The verified segments are unpacked into an in-browser Git store
// (every object id recomputed) that the UI (ui.js) renders.
//
// One test mode, a URL flag rather than a server feature (a flaky *client* is
// just different code): ?stopAfter=K closes each channel after K pieces.

import { openManifest, checkFreshness, pieceOk, sha256Hex, keyId, bytesToB64, VerifyError } from './verify.js';
import { PeerNode, newIdentity } from './peer.js';
import { GitStore } from './gitstore.js';
import { extendsShown, piecesOf, segmentsToKeep } from './segments.js';
import { initUI, update as uiUpdate, notify } from './ui.js';

const params = new URLSearchParams(location.search);
// ?stopAfter=N (tests only): this page's peer closes each channel after
// serving N pieces.
const test = {
  stopAfter: params.has('stopAfter') ? Number(params.get('stopAfter')) : undefined,
};

// Tickets are renewed at half their lifetime (120 s tickets: every 60 s).
function renewMs(ticketText) {
  try {
    const claims = JSON.parse(atob(JSON.parse(ticketText).payload_b64));
    return Math.max(500, ((claims.exp - claims.iat) * 1000) / 2);
  } catch {
    return 60_000;
  }
}

const state = {
  session: null,
  login: null,
  archiverKey: null,
  repo: null,
  archiveId: null,
  manifest: null,
  verified: null,
  node: null,
  ws: null,
  peerId: null,
  segments: new Map(),
  errors: [],
  status: 'idle',
  storeVersion: null,
  candidate: null,
  // What the UI shows: one complete snapshot bound to its repository (owner,
  // name, archive id, manifest, verified envelope, store), published atomically
  // after the store was fully built. A newer version or another repository
  // replaces it only once it is completely fetched, verified and unpacked.
  view: null,
  // Navigation generation: loads and live refreshes of an older generation stop.
  nav: 0,
  live: null,
  // The last live refresh's failure (cleared by the next success): shown in the status line.
  liveError: null,
  rejoinTimer: null,
  // The page's swarm membership (see endMembership), or null.
  swarm: null,
  // The manifest version the running live refresh loads (named if it fails).
  refreshAttempt: null,
  // Result of the freshness check of the last manifest opened (kind first |
  // same | advanced, and the version seen before).
  freshness: null,
  // Per archive, what this page did to get its bytes (for the UI): pieces and
  // bytes from peers (and which peers) and from the archiver, the number of
  // peers the tracker offered at the last fetch, and the swarm membership.
  xfer: new Map(),
};

function xferFor(aid) {
  let x = state.xfer.get(aid);
  if (!x) {
    x = { peerPieces: 0, peerBytes: 0, peerIds: new Set(), httpPieces: 0, httpBytes: 0, peersAvailable: null, swarm: 'none', swarmError: null };
    state.xfer.set(aid, x);
  }
  return x;
}
const stats = { httpBytes: 0, httpPieces: 0, peerBytes: 0, peerPieces: 0, rejectedPieces: 0, bannedPeers: 0, servedPieces: 0, rejectedTickets: 0, renewedTickets: 0, ownRenewals: 0, joinAcks: 0 };
const $ = (id) => document.getElementById(id);
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

function log(msg) {
  const line = `${new Date().toLocaleTimeString()} ${msg}`;
  const el = $('log');
  if (el) el.textContent = `${line}\n${el.textContent}`.slice(0, 20000);
  console.log(`[archive] ${msg}`);
}

function fail(msg) {
  state.errors.push(msg);
  state.status = 'error';
  log(`ERROR ${msg}`);
  render();
}

function syncStats() {
  if (state.node) {
    for (const k of ['peerBytes', 'peerPieces', 'rejectedPieces', 'bannedPeers', 'servedPieces', 'rejectedTickets', 'renewedTickets']) stats[k] = state.node.stats[k];
  }
}

function render() {
  syncStats();
  const total = state.manifest ? state.manifest.segments.reduce((n, s) => n + s.pieces.length, 0) : 0;
  const have = [...state.segments.values()].reduce((n, s) => n + s.pieces.filter(Boolean).length, 0);
  $('status').textContent = state.status;
  $('who').textContent = state.login ? `signed in as ${state.login}` : 'not signed in';
  $('progress').value = total ? have / total : 0;
  $('stats').textContent = JSON.stringify(stats, null, 1);
  $('errors').textContent = state.errors.join('\n');
  if (state.manifest) {
    const m = state.manifest;
    $('manifest').textContent = [
      `archive ${m.archive_id.slice(0, 16)}...  v${m.version}  ${m.forge.full_name} (${m.forge.visibility})`,
      `HEAD -> ${m.head}`,
      ...m.refs.map((r) => `  ${r.oid.slice(0, 12)}  ${r.name}`),
      ...m.segments.map((s, i) => `segment ${i}: ${s.sha256.slice(0, 16)}...  ${s.size} bytes, ${s.pieces.length} pieces`),
    ].join('\n');
  } else {
    $('manifest').textContent = '';
  }
  uiUpdate();
}

async function api(path, opts = {}) {
  const headers = { ...(opts.headers || {}) };
  const session = state.session;
  if (session) headers.authorization = `Bearer ${session}`;
  const res = await fetch(path, { ...opts, headers });
  // 401 means the archiver no longer knows this session (it restarted, or the session
  // expired). Say so and continue signed out, rather than showing a user who is not
  // signed in any more; public reads work without a session.
  if (res.status === 401 && session && state.session === session) {
    sessionEnded();
    delete headers.authorization;
    return fetch(path, { ...opts, headers });
  }
  return res;
}

async function pinArchiverKey() {
  const res = await api('/api/archive-key');
  if (!res.ok) throw new Error(`archive key: HTTP ${res.status}`);
  const k = await res.json();
  if ((await keyId(k.public_key)) !== k.key_id) throw new Error('archive key id mismatch');
  let pinned = null;
  try {
    pinned = localStorage.getItem('archive-key-pin');
  } catch {
    /* storage unavailable: no TOFU persistence */
  }
  if (pinned && pinned !== k.public_key) {
    throw new Error('archive key changed since first use (TOFU pin): if this instance was reset or given a new signing key on purpose, clear this site\'s data in the browser once (or use a new browser profile); otherwise do not trust what it serves');
  }
  try {
    if (!pinned) localStorage.setItem('archive-key-pin', k.public_key);
  } catch {
    /* ignore */
  }
  state.archiverKey = k.public_key;
  log(`archive key ${k.key_id} pinned`);
}

function saveSession() {
  try {
    if (state.session) sessionStorage.setItem('forge-session', JSON.stringify({ session: state.session, login: state.login }));
    else sessionStorage.removeItem('forge-session');
  } catch {
    /* per-tab convenience only */
  }
}

/**
 * A sign-in with the forge (OAuth2) ends at `/#signin=<code>`: a one-use code
 * that only this browser (its sign-in cookie) can trade, within a minute, for
 * the session (`POST /auth/claim`). The code is erased from the address bar
 * and the history at once. `#signin-error=<code>` says why a sign-in failed,
 * in the page's own words: a link can carry any text there, so none of it is
 * shown.
 */
const SIGNIN_ERRORS = {
  denied: 'The forge did not authorize the sign-in.',
};
async function adoptSignIn() {
  const h = location.hash;
  if (h.startsWith('#signin-error=')) {
    const code = h.slice('#signin-error='.length);
    state.signinError = Object.hasOwn(SIGNIN_ERRORS, code) ? SIGNIN_ERRORS[code] : 'The sign-in did not complete. Sign in again.';
    history.replaceState(null, '', '/#/login');
    return;
  }
  if (!h.startsWith('#signin=')) return;
  // Off the address bar first: a malformed link must not stop the page.
  history.replaceState(null, '', '/');
  let code = '';
  try {
    code = decodeURIComponent(h.slice('#signin='.length));
  } catch {
    code = '';
  }
  const res = await fetch('/auth/claim', { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify({ code }) }).catch(() => null);
  const v = res?.ok ? await res.json().catch(() => null) : null;
  if (!v?.session) {
    state.signinError = 'That sign-in could not be completed (it expired, was used already, or was started in another browser). Sign in again.';
    history.replaceState(null, '', '/#/login');
    return;
  }
  state.session = v.session;
  state.login = v.login;
  saveSession();
  let ret = typeof v.return === 'string' ? v.return : '/';
  // Only a path of this site (as the archiver allowed it).
  if (!ret.startsWith('/') || ret.startsWith('//') || ret.includes('\\')) ret = '/';
  history.replaceState(null, '', ret);
}

async function restoreSession() {
  await adoptSignIn();
  let saved = null;
  try {
    saved = JSON.parse(sessionStorage.getItem('forge-session') || 'null');
  } catch {
    saved = null;
  }
  if (!saved?.session) return;
  const res = await fetch('/api/session', { headers: { authorization: `Bearer ${saved.session}` } }).catch(() => null);
  const who = res?.ok ? await res.json().catch(() => null) : null;
  if (who?.login) {
    // The server says whose session this is (never what the tab stored).
    state.session = saved.session;
    state.login = who.login;
    if (who.login !== saved.login) saveSession();
  } else {
    saveSession();
  }
}

/**
 * The page's membership of one archive's peer swarm (at most one, in
 * state.swarm): bound to a session, a repository and its archive, with its own
 * key, peer node, signaling socket and ticket order. Every join creates a new
 * one and every leave ends it; anything that waited (a ticket, a socket event,
 * a timer) acts only if its membership is still the page's (state.swarm === m).
 * state.node and state.ws mirror the current membership's.
 */
function endMembership(m) {
  if (!m) return;
  clearInterval(m.renewTimer);
  clearTimeout(m.coverTimer);
  for (const conn of [...(m.node?.connections.values() || [])]) conn.close('left the swarm');
  try {
    m.ws?.close();
  } catch {
    /* already closed */
  }
}

function leaveSwarm() {
  const m = state.swarm;
  state.swarm = null;
  for (const x of state.xfer.values()) if (x.swarm === 'joined' || x.swarm === 'joining' || x.swarm === 'reconnecting') x.swarm = 'left';
  clearTimeout(state.rejoinTimer);
  state.rejoinTimer = null;
  // Close the peer connections too: a signed-out page (or one on another
  // repository) must not keep serving or fetching pieces on old tickets.
  endMembership(m);
  state.ws = null;
  state.node = null;
  state.peerId = null;
}

/**
 * A private repository is shown only to the session that verified it: when the
 * session ends or changes, its unpacked contents and segments are dropped and
 * any load or refresh in flight can no longer publish (navigation generation).
 * Public archives stay shown: anyone may read them.
 */
/** Bumped on every session change (sign-in, sign-out, session ended). */
let sessionEpoch = 0;

function forgetPrivateView() {
  // The repository list belongs to the session that asked for it.
  sessionEpoch += 1;
  archives = [];
  ctx.archives = [];
  const priv = (m) => m?.forge?.visibility === 'private';
  // Whatever loads or refreshes started under the old session can no longer
  // publish (navigation generation), and cached segment bytes go, except those
  // of a public view that stays shown (public data: downloads and seeding keep
  // working): a late answer cannot rebuild a private view.
  state.nav += 1;
  state.candidate = null;
  // The page's diagnostics (log, errors, manifest dump) may name private
  // repositories, refs and object ids: they start afresh with the new session.
  state.errors = [];
  for (const id of ['log', 'errors', 'manifest']) {
    const el = $(id);
    if (el) el.textContent = '';
  }
  const keep = state.view && !priv(state.view.manifest) ? new Set(state.view.segments) : new Set();
  state.segments = new Map([...state.segments].filter(([sha]) => keep.has(sha)));
  if (!priv(state.view?.manifest) && !priv(state.manifest)) return false;
  state.live = null;
  state.view = null;
  state.manifest = null;
  state.verified = null;
  state.verifiedFor = null;
  state.storeVersion = null;
  state.envelope = null;
  log('signed out of a private repository: its verified contents were dropped from this page');
  return true;
}

/**
 * The repository at this name is another archive now (deleted, then a new one
 * created with the same name): drop everything of the old one (view, segments,
 * swarm, pending operations), so the page loads the new archive.
 */
function dropView() {
  state.nav += 1;
  state.live = null;
  leaveSwarm();
  state.view = null;
  state.candidate = null;
  state.manifest = null;
  state.verified = null;
  state.verifiedFor = null;
  state.storeVersion = null;
  state.envelope = null;
  state.segments = new Map();
  log('this name now belongs to another archive: the earlier one was dropped from this page');
}

/** After a session change: reload the page's route with the new rights; a public view that stays keeps following new versions. */
function afterSessionChange() {
  if (state.view) focusRepo(state.view.owner, state.view.name);
  ctx.onViewDropped?.();
}

function sessionEnded() {
  leaveSwarm();
  const dropped = forgetPrivateView();
  state.session = null;
  state.login = null;
  saveSession();
  log('session ended (the archiver restarted or the session expired): signed out');
  notify('Your session ended (the archiver restarted or it expired). Sign in again to use peers.', 'err');
  render();
  if (dropped !== undefined) afterSessionChange();
}

function logout() {
  // End the session on the archiver too (signed in with the forge, it holds
  // the forge's access token for this session).
  if (state.session) {
    fetch('/api/logout', { method: 'POST', headers: { authorization: `Bearer ${state.session}` } }).catch(() => {});
  }
  leaveSwarm();
  const dropped = forgetPrivateView();
  state.live = null;
  state.session = null;
  state.login = null;
  saveSession();
  log('signed out');
  render();
  if (dropped !== undefined) afterSessionChange();
}

function seenKey(aid) {
  return `seen:${aid}`;
}

function loadSeen(aid) {
  try {
    return JSON.parse(localStorage.getItem(seenKey(aid)) || 'null');
  } catch {
    return null;
  }
}

function saveSeen(aid, s) {
  try {
    localStorage.setItem(seenKey(aid), JSON.stringify(s));
  } catch {
    /* ignore */
  }
}

/** The archiver's reason for a failed request (its JSON `error`), if any. */
async function errorText(res) {
  const text = await res.text().catch(() => '');
  try {
    return String(JSON.parse(text).error || '');
  } catch {
    return text.slice(0, 300);
  }
}

async function fetchEnvelope(owner, name, version) {
  const q = version ? `?version=${version}` : '';
  const res = await api(`/api/repos/${owner}/${name}/manifest${q}`);
  if (!res.ok) {
    // 503: Autonomi could not provide the manifest (there is no local fallback copy).
    const why = await errorText(res);
    throw new Error(`manifest: HTTP ${res.status}${why ? `: ${why}` : ''}`);
  }
  return new Uint8Array(await res.arrayBuffer());
}

/** GET a JSON endpoint of the archiver: { ok, status, data, error } (never throws; an answer that takes over 20 s counts as a failed read). */
async function getJson(path) {
  try {
    const res = await api(path, { signal: AbortSignal.timeout(20_000) });
    if (res.ok) return { ok: true, status: res.status, data: await res.json(), error: null };
    return { ok: false, status: res.status, data: null, error: (await errorText(res)) || `HTTP ${res.status}` };
  } catch (e) {
    return { ok: false, status: 0, data: null, error: `archiver unreachable (${e.message || e})` };
  }
}

const repoPath = (owner, name) => `/api/repos/${encodeURIComponent(owner)}/${encodeURIComponent(name)}`;

/** Archive status of owner/name (head version, generations, last error). */
function repoStatus(owner, name) {
  return getJson(repoPath(owner, name));
}

/** Where the archive of owner/name is stored (durable, cache, metadata) and read counters. */
function storage(owner, name) {
  return getJson(`${repoPath(owner, name)}/storage`);
}

/** Load, verify and freshness-check the manifest of owner/name. */
async function openRepo(owner, name, gen = state.nav) {
  try {
    return await verifyRepo(owner, name, gen);
  } catch (e) {
    // Visible failure (status, error list and log), as for transfers: a manifest
    // that is rejected or that Autonomi cannot provide (503) is an error too.
    // A superseded operation is not a failure: it just stops.
    if (!(e instanceof Superseded)) fail(String(e.message || e));
    throw e;
  }
}

class Superseded extends Error {
  constructor(msg = 'navigation moved on') {
    super(msg);
  }
}

/**
 * Stop an operation whose navigation (or session) is no longer current. Checked
 * after every wait: a late answer must not write into the shared state (manifest,
 * segments) after a sign-out or another navigation.
 */
function current(gen) {
  if (gen !== state.nav) throw new Superseded();
}

async function verifyRepo(owner, name, gen = state.nav) {
  state.status = 'verifying';
  state.repo = { owner, name };
  // Which repository the current state.manifest was verified for (UI stages).
  state.verifiedFor = null;
  render();
  const st = await api(`/api/repos/${owner}/${name}`);
  current(gen);
  if (!st.ok) throw new Error(`repository: HTTP ${st.status}`);
  const info = await st.json();
  current(gen);
  state.archiveId = info.archive_id;
  // The signing key failed to load at boot (a passing failure): fetch it now.
  // A key that changed since first use still fails (the TOFU pin).
  if (!state.archiverKey) {
    await pinArchiverKey();
    current(gen);
  }
  let opened;
  const envBytes = await fetchEnvelope(owner, name);
  current(gen);
  try {
    opened = await openManifest(envBytes, state.archiverKey, state.archiveId);
  } catch (e) {
    throw new Error(e instanceof VerifyError ? `manifest rejected: ${e.message}` : String(e.message || e));
  }
  current(gen);
  // The version being loaded is known from here (a later failure names it).
  state.refreshAttempt = opened.manifest.version;
  const seen = loadSeen(state.archiveId);
  const fresh = checkFreshness(seen, { keyId: opened.keyId, version: opened.manifest.version, payloadSha256: opened.payloadSha256 });
  if (!fresh.ok) throw new Error(`manifest rejected: ${fresh.error}`);
  if (fresh.kind === 'advanced' && seen) {
    // Walk prev links back to the last accepted version.
    let cur = opened;
    while (cur.manifest.version > seen.version) {
      const prevV = cur.manifest.version - 1;
      const older = await openManifest(await fetchEnvelope(owner, name, prevV), state.archiverKey, state.archiveId);
      current(gen);
      if (older.payloadSha256 !== cur.manifest.prev?.sha256) throw new Error(`manifest rejected: broken chain at v${cur.manifest.version}`);
      cur = older;
    }
    if (cur.payloadSha256 !== seen.payloadSha256) throw new Error('manifest rejected: history does not extend the version seen before');
  }
  saveSeen(state.archiveId, { keyId: opened.keyId, version: opened.manifest.version, payloadSha256: opened.payloadSha256 });
  state.freshness = { kind: fresh.kind, seen: seen ? seen.version : null, version: opened.manifest.version };
  state.manifest = opened.manifest;
  state.verified = opened;
  state.envelope = envBytes;
  state.verifiedFor = `${owner}/${name}`;
  if (state.node && state.node.archiveId === state.archiveId) state.node.manifest = state.manifest;
  state.status = 'verified';
  log(`manifest v${opened.manifest.version} verified (${fresh.kind})`);
  render();
  return opened.manifest;
}

async function getTicket(holderPub, repo = state.repo) {
  const { owner, name } = repo;
  const res = await api(`/api/repos/${owner}/${name}/tickets`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ holder_pub: holderPub, role: 'seed' }),
  });
  if (!res.ok) throw new Error(`ticket: HTTP ${res.status}`);
  return res.text();
}

/** A ticket's claims (the signed payload; its signature is checked by peers and the server). */
function ticketClaims(ticketText) {
  return JSON.parse(atob(JSON.parse(ticketText).payload_b64));
}

/** A ticket is installed only for the key and archive of its membership. */
function checkTicket(ticketText, m) {
  const c = ticketClaims(ticketText);
  if (c.holder_pub !== m.identity.pubHex || c.archive_id !== m.archiveId) {
    throw new Error('the archiver answered with a ticket for another key or archive');
  }
}

/** Whether m's ticket lists every segment of `manifest`. */
function ticketCovers(m, manifest) {
  if (!m?.node || !manifest) return false;
  const listed = new Set(ticketClaims(m.node.ticketText).segments);
  return manifest.segments.every((g) => listed.has(g.sha256));
}

function wsSendOn(m, msg) {
  if (m?.ws?.readyState === WebSocket.OPEN) m.ws.send(JSON.stringify(msg));
}

/** What a join is for: the session, and a repository with its archive (taken
 * together from state that one operation made coherent). */
function swarmTarget() {
  return { session: state.session, owner: state.repo?.owner, name: state.repo?.name, archiveId: state.archiveId };
}

/**
 * Present a fresh ticket (same key) to the server and to open peers. Answers
 * are applied in the order they were asked: an older answer arriving after a
 * newer one was applied would take the newer segments away; a newer request
 * that failed does not discard an older valid answer.
 */
async function renewTicket(m = state.swarm) {
  if (!m?.node || state.swarm !== m) return;
  const seq = ++m.issued;
  const fresh = await getTicket(m.identity.pubHex, m);
  if (state.swarm !== m || state.session !== m.session || seq <= m.applied) return;
  checkTicket(fresh, m);
  m.applied = seq;
  m.node.renewTicket(fresh);
  wsSendOn(m, { t: 'join', archive: m.archiveId, ticket: JSON.parse(fresh) });
  stats.ownRenewals += 1;
}

/** Renew m's ticket until it lists every segment of the manifest being
 * fetched (a renewal that failed or came too early is retried: 2 s, doubling,
 * five times), so peers can ask this page for the new segments. */
function coverManifest(m, manifest, attempt = 0) {
  clearTimeout(m.coverTimer);
  if (state.swarm !== m || ticketCovers(m, manifest) || attempt >= 5) return;
  m.coverTimer = setTimeout(async () => {
    await renewTicket(m).catch((e) => log(`ticket renewal failed: ${e.message}`));
    coverManifest(m, manifest, attempt + 1);
  }, 2_000 * 2 ** attempt);
}

/** Join signaling with a fresh membership for `target`; resolves once joined. */
async function joinSwarm(target = swarmTarget()) {
  leaveSwarm();
  const m = { ...target, identity: null, node: null, ws: null, renewTimer: null, coverTimer: null, issued: 0, applied: 0, joined: false };
  state.swarm = m;
  const x = xferFor(m.archiveId);
  x.swarm = 'joining';
  x.swarmError = null;
  try {
    await enterSwarm(m);
    if (state.swarm === m && x.swarm === 'joining') x.swarm = 'joined';
  } catch (e) {
    // A failed join leaves no membership behind (a later one starts afresh).
    if (state.swarm === m) leaveSwarm();
    else endMembership(m);
    x.swarm = 'failed';
    x.swarmError = String(e.message || e);
    throw e;
  } finally {
    render();
  }
}

async function enterSwarm(m) {
  // Bound to its membership: a sign-out, another session, another repository
  // or another join while it waited abandons it before it touches the page.
  const live = () => {
    if (state.swarm !== m || state.session !== m.session || state.archiveId !== m.archiveId) throw new Error('the swarm changed while joining');
  };
  m.identity = await newIdentity();
  live();
  const ticketText = await getTicket(m.identity.pubHex, m);
  live();
  checkTicket(ticketText, m);
  m.node = new PeerNode({
    archiveId: m.archiveId,
    archiverKey: state.archiverKey,
    manifest: state.manifest,
    ticketText,
    identity: m.identity,
    sendSignal: (to, data) => wsSendOn(m, { t: 'signal', to, data }),
    log,
    test,
  });
  m.applied = 0;
  state.node = m.node;
  for (const [sha, seg] of state.segments) if (seg.pieces.every(Boolean)) m.node.addSegment(sha, seg.pieces);
  const url = `${location.protocol === 'https:' ? 'wss' : 'ws'}://${location.host}/ws/signal`;
  const ws = new WebSocket(url);
  m.ws = ws;
  state.ws = ws;
  await new Promise((resolve, reject) => {
    // Until the first `joined`, any error, a close or 15 s of silence fails the
    // join, so the caller falls back to the archiver instead of waiting forever
    // (for example when this user already has 4 signaling connections).
    const fail = (why) => {
      if (m.joined) return;
      clearTimeout(timer);
      reject(new Error(why));
    };
    const timer = setTimeout(() => fail('signaling: no answer within 15 s'), 15000);
    ws.onopen = () => wsSendOn(m, { t: 'auth', session: m.session });
    ws.onerror = () => fail('signaling connection failed');
    ws.onclose = () => {
      log('signaling closed');
      if (!m.joined) {
        fail('signaling closed before joining');
        return;
      }
      // Joined, then the connection dropped (an archiver restart, a network
      // blip): rejoin, unless the page left this membership itself.
      if (state.swarm === m) scheduleRejoin(m);
    };
    ws.onmessage = async (msg0) => {
      // An ended membership's late messages are not this page's any more.
      if (state.swarm !== m) return;
      const msg = JSON.parse(msg0.data);
      if (msg.t === 'welcome') {
        state.peerId = msg.peer;
        wsSendOn(m, { t: 'join', archive: m.archiveId, ticket: JSON.parse(ticketText) });
      } else if (msg.t === 'joined') {
        stats.joinAcks += 1;
        if (stats.joinAcks === 1) log(`joined swarm as ${state.peerId}`);
        m.joined = true;
        clearTimeout(timer);
        resolve();
      } else if (msg.t === 'signal') {
        await m.node.onSignal(msg.from, msg.data).catch((e) => log(`signal from ${msg.from}: ${e.message}`));
      } else if (msg.t === 'peers') {
        state.peerWaiter?.(msg.peers);
      } else if (msg.t === 'error') {
        log(`signaling: ${msg.error}`);
        fail(`signaling: ${msg.error}`);
      }
    };
  });
  live();
  // Keep seeding past the ticket lifetime: a fresh ticket for the same key is
  // re-presented to the signaling server and to open peer connections.
  m.renewTimer = setInterval(() => renewTicket(m).catch((e) => log(`ticket renewal failed: ${e.message}`)), renewMs(ticketText));
  render();
}

/**
 * Join `target`'s swarm again later, with backoff (1 s, doubling, at most
 * 30 s): after a joined membership's connection dropped, or (quiet: the page
 * keeps saying "swarm unavailable") after a join failed. Only while the page
 * still wants that swarm: same session and archive, and no other membership
 * begun meanwhile. Without it a page would find no peer from then on (and,
 * with HTTP unavailable, never advance).
 */
function scheduleRejoin(m, attempt = 0, { quiet = false } = {}) {
  clearTimeout(state.rejoinTimer);
  const target = { session: m.session, owner: m.owner, name: m.name, archiveId: m.archiveId };
  const x = xferFor(target.archiveId);
  if (!quiet) x.swarm = 'reconnecting';
  render();
  const was = state.swarm;
  const still = () => !!target.session && state.session === target.session && state.archiveId === target.archiveId && state.swarm === was;
  state.rejoinTimer = setTimeout(() => {
    state.rejoinTimer = null;
    // Like loads and refreshes, one at a time: a rejoin never replaces the
    // peer node under a fetch.
    serial(async () => {
      if (!still()) return;
      try {
        await joinSwarm(target);
        log('signaling: rejoined the swarm');
      } catch (e) {
        log(`signaling: rejoin failed (${e.message}); retrying`);
        if (state.swarm === null && state.session === target.session && state.archiveId === target.archiveId) scheduleRejoin(target, attempt + 1, { quiet });
      }
    });
  }, Math.min(30_000, 1_000 * 2 ** attempt));
}

/** The swarm of `target` could not be joined (no ticket, signaling refused or
 * closed): the archiver serves the pieces meanwhile, and the join is retried
 * (from 4 s) while the page still wants it. */
function swarmUnavailable(e, target) {
  // A join abandoned because the page moved on is not a failure to retry.
  if (/changed while joining/.test(e.message)) {
    log(`swarm join abandoned: ${e.message}`);
    return;
  }
  log(`swarm unavailable, using the archiver: ${e.message}`);
  if (target?.session && target.archiveId && state.session === target.session && !state.rejoinTimer && !state.swarm) scheduleRejoin(target, 2, { quiet: true });
}

/** Wait (up to ms) for the swarm of archiveId to be joined; else throw `cause`. */
async function waitJoined(archiveId, ms, cause) {
  const until = Date.now() + ms;
  while (Date.now() < until) {
    if (state.swarm?.archiveId === archiveId && state.swarm.joined) return;
    await sleep(250);
  }
  throw cause;
}

function listPeers() {
  return new Promise((resolve) => {
    const timer = setTimeout(() => resolve([]), 3000);
    state.peerWaiter = (peers) => {
      clearTimeout(timer);
      resolve(peers);
    };
    wsSendOn(state.swarm, { t: 'want', archive: state.swarm?.archiveId });
  });
}

async function httpPiece(segIdx, index) {
  const { owner, name } = state.repo;
  const desc = state.manifest.segments[segIdx];
  const url = `/api/repos/${owner}/${name}/segments/${desc.sha256}/pieces/${index}`;
  let res = await api(url);
  // A rate limit (per second, per session) is not a failure: wait as told
  // (Retry-After, a second by default) and ask again, for about a minute.
  for (let tries = 0; res.status === 429 && tries < 60; tries++) {
    const after = Math.min(10, Math.max(1, Number(res.headers.get('retry-after')) || 1));
    await res.text().catch(() => '');
    await new Promise((resolve) => setTimeout(resolve, after * 1000));
    res = await api(url);
  }
  if (!res.ok) throw new Error(`piece ${index}: HTTP ${res.status} ${await res.text()}`);
  const bytes = new Uint8Array(await res.arrayBuffer());
  if (!(await pieceOk(desc, index, bytes))) {
    stats.rejectedPieces += 1;
    throw new Error(`piece ${index} from the archiver failed verification`);
  }
  stats.httpBytes += bytes.length;
  stats.httpPieces += 1;
  const x = xferFor(state.archiveId);
  x.httpBytes += bytes.length;
  x.httpPieces += 1;
  return bytes;
}

/** Fetch every segment: peers first (if any), then HTTP for what is missing. */
async function fetchAll(opts = {}) {
  // Nothing can be fetched without a verified manifest of this repository (for
  // example when Autonomi could not provide it): verify it first. openRepo
  // reports its own failure.
  if (state.repo && state.verifiedFor !== `${state.repo.owner}/${state.repo.name}`) await openRepo(state.repo.owner, state.repo.name, opts.gen ?? state.nav);
  try {
    return await fetchSegments(opts);
  } catch (e) {
    // Visible failure: status, error list and log (B5); a superseded fetch just stops.
    if (!(e instanceof Superseded)) fail(String(e.message || e));
    throw e;
  }
}

/**
 * Unpack verified segments (in manifest order) into the Git store. Only new
 * segments are added; every object id is recomputed and every manifest ref
 * must resolve.
 */
async function buildStore(gen) {
  // Build a *candidate* snapshot. For the archive already shown, start from a
  // fork of its store, so the displayed snapshot is never mutated by imports.
  const shownSnap = state.view && state.view.archiveId === state.archiveId ? state.view : null;
  const list = state.manifest.segments.map((d) => d.sha256);
  // Only a list that adds to the shown one starts from its store (see
  // extendsShown: a compaction's list is built afresh, as a cold load is).
  const shown = shownSnap && extendsShown(shownSnap.segments, list) ? shownSnap : null;
  const store = shown ? shown.store.fork() : new GitStore();
  const applied = new Set(shown ? shown.segments : []);
  for (const desc of state.manifest.segments) {
    if (applied.has(desc.sha256)) continue;
    const seg = state.segments.get(desc.sha256);
    if (!seg?.whole) throw new Error(`segment ${desc.sha256.slice(0, 12)} is not verified yet`);
    await store.addBundle(seg.whole);
    applied.add(desc.sha256);
  }
  for (const r of state.manifest.refs) if (!store.has(r.oid)) throw new Error(`${r.name} points to an object missing from the archive`);
  state.candidate = {
    owner: state.repo.owner,
    name: state.repo.name,
    archiveId: state.archiveId,
    manifest: state.manifest,
    verified: state.verified,
    freshness: state.freshness,
    store,
    // Exactly this manifest's list (every one applied, or this threw).
    segments: list,
    version: state.manifest.version,
    // The generation of the operation that built it (not the current global one).
    nav: gen,
  };
  log(`git objects unpacked and verified: ${store.objects.size}`);
  // Outside a UI navigation (tests, console), publish at once; navigations
  // publish through publish(gen), only if they are still current.
  if (!opDepth) publish(gen);
}

/** Show the candidate snapshot, if it belongs to the current navigation. */
function publish(gen) {
  const c = state.candidate;
  if (!c || gen !== state.nav || c.nav !== gen) {
    // A candidate from a superseded navigation is never shown: drop it (and its memory).
    if (c && c.nav !== state.nav) state.candidate = null;
    return false;
  }
  state.view = c;
  state.candidate = null;
  state.storeVersion = c.version;
  pruneSegments();
  return true;
}

/** Drop the downloaded segments neither the snapshot shown nor the one being
 * fetched lists (another repository's, those a compaction replaced): from the
 * page and from what it seeds to peers. */
function pruneSegments() {
  const keep = segmentsToKeep(state.view?.manifest, state.manifest);
  for (const sha of [...state.segments.keys()]) {
    if (keep.has(sha)) continue;
    state.segments.delete(sha);
    state.node?.dropSegment?.(sha);
  }
}

async function fetchSegments({ usePeers = true, gen = state.nav } = {}) {
  // Whatever an earlier load left (failed, superseded, another repository):
  // only the shown snapshot's segments and this manifest's stay.
  pruneSegments();
  state.status = 'fetching';
  render();
  const x = xferFor(state.archiveId);
  const node = state.swarm?.archiveId === state.archiveId ? state.swarm.node : null;
  const peers = usePeers && node ? (await listPeers()).filter((p) => !node.banned.has(p)) : [];
  current(gen);
  // null: this fetch did not ask the tracker (signed out, or peers not used).
  x.peersAvailable = usePeers && node ? peers.length : null;
  log(`peers available: ${peers.length}`);
  for (let segIdx = 0; segIdx < state.manifest.segments.length; segIdx++) {
    current(gen);
    const desc = state.manifest.segments[segIdx];
    const seg = state.segments.get(desc.sha256) || { pieces: new Array(desc.pieces.length).fill(null) };
    // Where each piece of this segment came from ('peer' or 'http'), so the
    // transfer bar describes the version shown, not every version ever fetched.
    if (!seg.sources) seg.sources = new Array(desc.pieces.length).fill(null);
    state.segments.set(desc.sha256, seg);
    let missing = seg.pieces.map((p, i) => (p ? -1 : i)).filter((i) => i >= 0);
    for (const peer of peers) {
      if (!missing.length || node.banned.has(peer) || state.swarm?.node !== node) break;
      try {
        const conn = node.connections.get(peer) || (await node.connect(peer));
        missing = await node.fetchFromPeer(conn, segIdx, missing, (i, bytes) => {
          // Called for pieces that matched the signed manifest.
          seg.pieces[i] = bytes;
          seg.sources[i] = 'peer';
          x.peerPieces += 1;
          x.peerBytes += bytes.length;
          x.peerIds.add(peer);
          render();
        });
      } catch (e) {
        log(`peer ${peer}: ${e.message}`);
      }
      current(gen);
    }
    for (const i of missing) {
      const bytes = await httpPiece(segIdx, i);
      current(gen);
      seg.pieces[i] = bytes;
      seg.sources[i] = 'http';
      render();
    }
    if (!seg.whole) {
      const whole = new Uint8Array(desc.size);
      let off = 0;
      for (const p of seg.pieces) {
        whole.set(p, off);
        off += p.length;
      }
      if ((await sha256Hex(whole)) !== desc.sha256) throw new Error(`segment ${segIdx} failed whole-segment verification`);
      current(gen);
      seg.whole = whole;
      // The pieces become views of the buffer: one allocation per segment.
      seg.pieces = piecesOf(whole, seg.pieces.map((p) => p.length));
    }
    state.node?.addSegment(desc.sha256, seg.pieces);
  }
  current(gen);
  try {
    state.viewError = null;
    await buildStore(gen);
  } catch (e) {
    // The pieces verified, but the history does not unpack: show it, keep the bytes.
    state.viewError = e.message;
    state.errors.push(`view: ${e.message}`);
    log(`ERROR unpacking the archive: ${e.message}`);
  }
  state.status = 'complete';
  syncStats();
  log(`all segments verified: peer ${stats.peerPieces} pieces, http ${stats.httpPieces} pieces`);
  render();
  return { ...stats };
}

// ---------------------------------------------------------------- UI glue

// Repository loads and live refreshes run one at a time (they share the
// verification state), and each checks that its navigation is still current.
let opChain = Promise.resolve();
let opDepth = 0;
function serial(fn) {
  const wrapped = async () => {
    opDepth += 1;
    try {
      return await fn();
    } finally {
      opDepth -= 1;
    }
  };
  const run = opChain.then(wrapped, wrapped);
  opChain = run.catch(() => {});
  return run;
}

/** Every repository navigation starts a new generation (loads and live
 * refreshes of older ones stop and never publish); an already loaded
 * repository just resumes following new versions. */
function focusRepo(owner, name) {
  state.nav += 1;
  state.live = null;
  state.liveError = null;
  const v = state.view;
  if (!v || v.owner !== owner || v.name !== name) return;
  // A load of another repository may have begun replacing the working state
  // (and its swarm join may be waiting for a ticket): the shown snapshot's
  // state is the working state again, and that membership is ended.
  if (state.swarm && state.swarm.archiveId !== v.archiveId) leaveSwarm();
  state.repo = { owner, name };
  state.archiveId = v.archiveId;
  state.manifest = v.manifest;
  state.verified = v.verified;
  state.freshness = v.freshness;
  state.verifiedFor = `${owner}/${name}`;
  startLive(owner, name, state.nav);
  // Its swarm, if the other repository's load left it.
  const wanted = () => state.session && !(state.swarm && state.swarm.archiveId === v.archiveId && state.swarm.session === state.session) && !state.rejoinTimer;
  if (wanted()) {
    serial(async () => {
      if (state.view !== v || state.archiveId !== v.archiveId || !wanted()) return;
      const target = { session: state.session, owner, name, archiveId: v.archiveId };
      await joinSwarm(target).catch((e) => swarmUnavailable(e, target));
    });
  }
}

/** This operation must have built its own snapshot (a build failure is an error). */
function ownCandidate(gen) {
  if (!state.candidate || state.candidate.nav !== gen) throw new Error(`could not unpack the archive: ${state.viewError || 'no snapshot built'}`);
}

/** Open owner/name for the UI: verify, join the swarm (signed in), fetch, unpack. */
function loadRepo(owner, name, { live = false } = {}) {
  const gen = ++state.nav;
  state.live = null;
  state.liveError = null;
  return serial(async () => {
    if (gen !== state.nav) throw new Superseded('navigation moved on');
    try {
      await openRepo(owner, name, gen);
      if (state.session) {
        const target = swarmTarget();
        await joinSwarm(target).catch((e) => swarmUnavailable(e, target));
      } else leaveSwarm();
      current(gen);
      state.candidate = null;
      await fetchAll({ gen });
      ownCandidate(gen);
    } catch (e) {
      if (!(e instanceof Superseded) && state.status !== 'error') fail(String(e.message || e));
      throw e;
    }
    if (!publish(gen)) throw new Superseded('navigation moved on');
    if (live) startLive(owner, name, gen);
  });
}

/** For a refresh: the shown archive's swarm under this session, joined if it
 * is not (a failed first join, another archive or session, a closed socket
 * with no rejoin pending), else its ticket renewed until it covers the
 * manifest being fetched. */
async function ensureSwarm() {
  if (!state.session) return;
  const m = state.swarm;
  if (m && m.joined && m.archiveId === state.archiveId && m.session === state.session && m.ws?.readyState === WebSocket.OPEN) {
    await renewTicket(m).catch((e) => log(`ticket renewal failed: ${e.message}`));
    coverManifest(m, state.manifest);
    return;
  }
  if (state.rejoinTimer && (!m || m.archiveId === state.archiveId)) return;
  const target = swarmTarget();
  await joinSwarm(target).catch((e) => swarmUnavailable(e, target));
}

/** Follow new archived versions (long-poll) and refresh the view. */
function startLive(owner, name, gen = state.nav) {
  const token = gen;
  state.live = token;
  (async () => {
    while (state.live === token && state.nav === token) {
      // Compare with what is *shown*: a refresh that failed (e.g. no peer has
      // the new segment yet) is retried until the view catches up.
      const shown = state.storeVersion ?? 0;
      let attempted = null;
      try {
        const res = await api(`/api/repos/${owner}/${name}/wait?after=${shown}&timeout=25`);
        if (state.live !== token) return;
        if (!res.ok) {
          await sleep(3000);
          continue;
        }
        const j = await res.json();
        if (j.changed && j.version > shown) {
          attempted = j.version;
          await refresh(owner, name, token);
        }
      } catch (e) {
        if (e instanceof Superseded) return;
        log(`live refresh failed, retrying: ${e.message}`);
        // Said on the page (the status line): a newer archived version that
        // cannot be loaded is not silently left behind. A failed wait for news
        // (the archiver unreachable) is not a version that failed to load.
        if (state.live === token && attempted !== null) {
          state.liveError = { archiveId: state.view?.archiveId ?? null, version: state.refreshAttempt, message: String(e.message || e) };
          render();
        }
        await sleep(2000);
      }
    }
  })();
  render();
}

function refresh(owner, name, gen) {
  return serial(async () => {
    if (gen !== state.nav) return;
    const before = state.view?.version;
    state.refreshAttempt = null;
    await openRepo(owner, name, gen);
    await ensureSwarm();
    current(gen);
    state.candidate = null;
    await fetchAll({ gen });
    ownCandidate(gen);
    if (!publish(gen)) return;
    state.liveError = null;
    // Announce only a real change (a refresh can also re-verify the same version).
    if (state.view?.version === before) return;
    log(`live: v${before} -> v${state.view?.version}`);
    notify(`Updated to archived version v${state.view?.version}`);
  });
}

let archives = [];
let info = null;

async function refreshArchives() {
  // Every repository this caller can read, with its archive state (version 0:
  // nothing archived yet), not only the archived ones. An answer for another
  // session (sign-out or another user since the request) is dropped.
  const asked = sessionEpoch;
  const res = await api('/api/repos').catch(() => null);
  const list = res?.ok ? await res.json().catch(() => []) : [];
  if (asked !== sessionEpoch) return;
  archives = list;
  ctx.archives = archives;
  ctx.archivesPartial = !!res?.ok && res.headers.get('x-repos-complete') === 'false';
  ctx.archivesError = res ? (res.ok ? null : `the archiver answered HTTP ${res.status}`) : 'the archiver is unreachable';
}

/** A JSON call for the settings page: resolves to the data, rejects with the archiver's message. */
async function settingsCall(path, method = 'GET', body, signal) {
  // A deadline on every settings request; the page also cancels them (signal)
  // when it locks.
  const deadline = AbortSignal.timeout(20_000);
  const opts = { method, signal: signal ? AbortSignal.any([signal, deadline]) : deadline };
  const res = await api(path, body === undefined ? opts : { ...opts, headers: { 'content-type': 'application/json' }, body: JSON.stringify(body) });
  const data = await res.json().catch(() => null);
  if (!res.ok) throw new Error(data?.error || `the archiver answered HTTP ${res.status}`);
  return data;
}

/** The account page's calls (amounts are decimal strings: atto and wei). */
const accountApi = {
  get: (signal) => settingsCall('/api/account', 'GET', undefined, signal),
  setLimits: (body, signal) => settingsCall('/api/account/limits', 'POST', body, signal),
};

const settingsApi = {
  get: (owner, name, signal) => settingsCall(`${repoPath(owner, name)}/settings`, 'GET', undefined, signal),
  granularity: (owner, name, signal) => settingsCall(`${repoPath(owner, name)}/archive-settings`, 'GET', undefined, signal),
  setGranularity: (owner, name, body, signal) => settingsCall(`${repoPath(owner, name)}/archive-settings`, 'POST', body, signal),
  unlock: (owner, name, signal) => settingsCall(`${repoPath(owner, name)}/settings/unlock`, 'POST', undefined, signal),
};

const ctx = {
  state,
  stats: () => (syncStats(), { ...stats }),
  logout,
  settingsApi,
  accountApi,
  loadRepo,
  focusRepo,
  dropView,
  refreshArchives,
  repoStatus,
  storage,
  /** Ask for a public zip of owner/name's archived files (resolves to the archiver's answer). */
  publishZip: (owner, name, version) => settingsCall(`${repoPath(owner, name)}/public-zip`, 'POST', version ? { version } : undefined),
  /** Turn automatic public zips of owner/name on or off (repository admins). */
  publishZipAuto: (owner, name, enabled) => settingsCall(`${repoPath(owner, name)}/public-zip/auto`, 'POST', { enabled }),
  xfer: (aid) => state.xfer.get(aid) || null,
  archives,
  archivesError: null,
  info,
};

const b64 = bytesToB64;

// What the browser suites read and drive (also handy in the console).
window.__forge = {
  state,
  stats: () => (syncStats(), { ...stats }),
  segmentB64: (sha) => {
    const s = state.segments.get(sha);
    return s?.whole ? b64(s.whole) : null;
  },
  envelopeB64: () => (state.envelope ? b64(state.envelope) : null),
  // With the session this page already has (a sign-in with the forge).
  run: async (owner, name, opts = {}) => {
    await openRepo(owner, name);
    const target = swarmTarget();
    await joinSwarm(target).catch(async (e) => {
      swarmUnavailable(e, target);
      await waitJoined(target.archiveId, 30_000, e);
    });
    const out = await fetchAll(opts);
    if (opts.show) {
      if (opts.live) startLive(owner, name, state.nav);
      location.hash = `#/${encodeURIComponent(owner)}/${encodeURIComponent(name)}`;
    }
    return out;
  },
};

async function boot() {
  try {
    await pinArchiverKey();
  } catch (e) {
    fail(e.message);
  }
  if (test.stopAfter !== undefined) {
    $('mode').textContent = `TEST MODE ${JSON.stringify(test)}`;
  }
  await restoreSession();
  const res = await fetch('/api/info').catch(() => null);
  info = res?.ok ? await res.json() : null;
  ctx.info = info;
  // The URL's test switch (a stopping peer) only works against an archiver
  // started for tests (--test-hooks): never in normal use.
  if (!info?.test_hooks) {
    test.stopAfter = undefined;
    $('mode').textContent = '';
  }
  await refreshArchives();
  render();
  initUI(ctx);
  window.__forgeReady = true;
}

boot();
