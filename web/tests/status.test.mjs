// What the page says while it follows new archived versions, and when
// it retries a failed load.
import { test } from 'node:test';
import assert from 'node:assert/strict';

import { archiveStatusInfo, peerStateInfo, retryDue } from '../ui.js';

const polled = (data) => ({ ok: true, status: 200, data: { state: 'active', change_gen: 5, clean_gen: 5, last_error: null, ...data } });

test('a newer archived version this page could not load is said, with the reason', () => {
  const err = (version, message = 'piece 0: HTTP 503') => ({ archiveId: 'a', version, message });
  const st = archiveStatusInfo(polled({ head_version: 2 }), 1, null, err(2));
  assert.equal(st.state, 'behind');
  assert.equal(st.main, 'Archived v2 on Autonomi');
  assert.equal(st.note, 'Showing v1: v2 could not be loaded yet (piece 0: HTTP 503); retrying');
  // The version named is the one that failed, not a newer one archived since.
  assert.equal(archiveStatusInfo(polled({ head_version: 3 }), 1, null, err(2)).note, 'Showing v1: v2 could not be loaded yet (piece 0: HTTP 503); retrying');
  // Caught up, or no failure: the usual status.
  assert.equal(archiveStatusInfo(polled({ head_version: 2 }), 2, null, err(2)).state, 'archived');
  assert.equal(archiveStatusInfo(polled({ head_version: 2 }), 1, null, null).state, 'archived');
  // A failure before the version was known (the manifest could not be fetched) names none.
  assert.equal(archiveStatusInfo(polled({ head_version: 3 }), 1, null, err(null, 'manifest: HTTP 503')).note, 'Showing v1: the newer version could not be loaded yet (manifest: HTTP 503); retrying');
  // The archiver's own error comes first.
  assert.equal(archiveStatusInfo(polled({ head_version: 2, last_error: 'boom' }), 1, null, err(2)).state, 'error');
});

test('a worker stuck on one pass, or not running at all, is said', () => {
  const now = 1_000_000;
  const worker = (w) => polled({ head_version: 2, worker: { now, ...w } });
  // Busy for over 30 minutes on one pass: stuck.
  const stuck = archiveStatusInfo(worker({ busy_since: now - 31 * 60, last_pass_at: now - 31 * 60 }), 2, null, null);
  assert.equal(stuck.state, 'error');
  assert.match(stuck.note, /^Archiver stuck: its worker has been on one pass for /);
  // A long pass, not that long: archived as usual.
  assert.equal(archiveStatusInfo(worker({ busy_since: now - 10 * 60, last_pass_at: now - 10 * 60 }), 2, null, null).state, 'archived');
  // Idle, with no pass for over a minute: stalled.
  const stalled = archiveStatusInfo(worker({ busy_since: null, last_pass_at: now - 120 }), 2, null, null);
  assert.equal(stalled.state, 'error');
  assert.match(stalled.note, /^Archiver stalled: its worker has not run for /);
  assert.equal(archiveStatusInfo(worker({ busy_since: null, last_pass_at: now - 5 }), 2, null, null).state, 'archived');
});

test('a dropped signaling connection is said while the page rejoins', () => {
  const x = { swarm: 'reconnecting', peerPieces: 4, peerIds: new Set(['p']), httpPieces: 0 };
  const p = peerStateInfo({ signedIn: true, x, seeding: false, served: 0, rejected: 0, banned: 0 });
  assert.equal(p.text, 'Signaling connection lost: rejoining the peer swarm');
  assert.equal(p.state, 'fallback');
  assert.equal(peerStateInfo({ signedIn: true, x: { ...x, swarm: 'joined' }, seeding: true, served: 0, rejected: 0, banned: 0 }).state, 'connected');
});

test('a failed load is retried at once for a new version, then with backoff, never in a loop', () => {
  let t = 1_000_000;
  let r = retryDue(undefined, 'a@1', t);
  assert.deepEqual(r, { seen: 'a@1', tries: 0, next: t + 5_000 });
  // The same version, before its time: no retry.
  assert.equal(retryDue(r, 'a@1', t + 4_999), null);
  const delays = [];
  for (let i = 0; i < 8; i++) {
    t = r.next;
    const n = retryDue(r, 'a@1', t);
    delays.push(n.next - t);
    r = n;
  }
  assert.deepEqual(delays, [10_000, 20_000, 40_000, 60_000, 60_000, 60_000, 60_000, 60_000]);
  // A newly archived version (or another archive under the name): at once.
  assert.deepEqual(retryDue(r, 'a@2', t + 1), { seen: 'a@2', tries: 0, next: t + 1 + 5_000 });
  assert.equal(retryDue(r, 'b@1', t + 1).tries, 0);
});
