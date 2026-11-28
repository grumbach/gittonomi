// The pure parts of the peer protocol (strict scoped SDP
// fingerprints, certificate fingerprints, transcript, role-separated
// signatures, framing). Run: node --test web/tests/*.test.mjs
import { test } from 'node:test';
import assert from 'node:assert/strict';
import {
  effectiveFingerprint, certFingerprint, SdpError, transcript, signTranscript, verifyTranscript, newIdentity,
  encodeFrames, Reassembler, Connection, FRAME_PAYLOAD, MAX_FRAME, MAX_QUEUED, MAX_INBOX, ROLE_OFFERER, ROLE_ANSWERER,
} from '../peer.js';
import { DOMAIN_TICKET, keyId, bytesToB64, bytesToHex, sha256Hex } from '../verify.js';

const hex32 = (b) => Array.from({ length: 32 }, () => b).join(':');
const FP_A = `sha-256 ${hex32('AA')}`;
const FP_B = `sha-256 ${hex32('BB')}`;
const FP_M = `sha-256 ${hex32('EE')}`;

/** A Chrome-shaped data-channel SDP (fingerprint at media level only). */
function sdp({ session = [], media = [FP_A], extraM = false } = {}) {
  return [
    'v=0',
    'o=- 4611731400430051336 2 IN IP4 127.0.0.1',
    's=-',
    't=0 0',
    ...session.map((f) => `a=fingerprint:${f}`),
    'a=group:BUNDLE 0',
    'a=msid-semantic: WMS',
    'm=application 9 UDP/DTLS/SCTP webrtc-datachannel',
    'c=IN IP4 0.0.0.0',
    'a=ice-ufrag:abcd',
    'a=ice-pwd:abcdefghijklmnopqrstuvwx',
    ...media.map((f) => `a=fingerprint:${f}`),
    'a=setup:actpass',
    'a=mid:0',
    'a=sctp-port:5000',
    'a=max-message-size:262144',
    ...(extraM ? ['m=application 9 UDP/DTLS/SCTP webrtc-datachannel', `a=fingerprint:${FP_M}`] : []),
    '',
  ].join('\r\n');
}

test('effective fingerprint: media level, normalized', () => {
  assert.equal(effectiveFingerprint(sdp()), FP_A);
  assert.equal(effectiveFingerprint(sdp({ media: [FP_A.toLowerCase().replace('sha-256', 'SHA-256')] })), FP_A);
  assert.equal(effectiveFingerprint(sdp({ session: [FP_A], media: [] })), FP_A, 'session level applies when media has none');
  assert.equal(effectiveFingerprint(sdp({ session: [FP_A], media: [FP_A] })), FP_A, 'identical at both levels');
});

test('relay scenario: genuine session-level + attacker media-level fingerprint is rejected', () => {
  // The old parser took the first a=fingerprint anywhere (the genuine one at
  // session level) while DTLS uses the media-level one (the relay's).
  assert.throws(() => effectiveFingerprint(sdp({ session: [FP_B], media: [FP_M] })), SdpError);
});

test('ambiguous or malformed SDP is rejected', () => {
  assert.throws(() => effectiveFingerprint(sdp({ media: [FP_A, FP_M] })), /several fingerprints/);
  assert.throws(() => effectiveFingerprint(sdp({ session: [FP_A, FP_B], media: [] })), /several fingerprints/);
  assert.throws(() => effectiveFingerprint(sdp({ extraM: true })), /more than one m-section/);
  assert.throws(() => effectiveFingerprint(sdp({ media: [] })), /no DTLS fingerprint/);
  assert.throws(() => effectiveFingerprint(sdp({ media: ['sha-256 AA:BB:CC'] })), /malformed/);
  assert.throws(() => effectiveFingerprint(sdp({ media: [`sha-256 ${hex32('AA')} extra`] })), /malformed/);
  assert.throws(() => effectiveFingerprint(sdp().replace('a=fingerprint:', 'a=Fingerprint :')), /unexpected fingerprint/);
  assert.throws(() => effectiveFingerprint(sdp().replace('m=application 9 UDP/DTLS/SCTP webrtc-datachannel', 'm=audio 9 UDP/TLS/RTP/SAVPF 111')), /data-channel/);
  assert.throws(() => effectiveFingerprint(undefined), /SDP missing/);
});

test('certificate fingerprint is sha-256 of the DER, colon hex', async () => {
  const fp = await certFingerprint(new TextEncoder().encode('abc'));
  assert.equal(fp, 'sha-256 BA:78:16:BF:8F:01:CF:EA:41:41:40:DE:5D:AE:22:23:B0:03:61:A3:96:17:7A:9C:B4:10:FF:61:F2:00:15:AD');
  assert.equal(effectiveFingerprint(sdp({ media: [fp] })), fp);
});

async function pair() {
  const a = await newIdentity();
  const b = await newIdentity();
  const parts = {
    offererNonce: 'aa'.repeat(32), answererNonce: 'bb'.repeat(32),
    offererTicket: new TextEncoder().encode('ticket-a'), answererTicket: new TextEncoder().encode('ticket-b'),
    offererFp: FP_A, answererFp: FP_B,
    archiveId: 'cc'.repeat(32),
  };
  return { a, b, parts, t: await transcript(parts) };
}

test('mutual proof verifies; reflection and wrong key fail', async () => {
  const { a, b, t } = await pair();
  const sigA = await signTranscript(a, ROLE_OFFERER, t);
  const sigB = await signTranscript(b, ROLE_ANSWERER, t);
  assert.equal(await verifyTranscript(a.pubHex, ROLE_OFFERER, t, sigA), true);
  assert.equal(await verifyTranscript(b.pubHex, ROLE_ANSWERER, t, sigB), true);
  assert.equal(await verifyTranscript(a.pubHex, ROLE_ANSWERER, t, sigA), false, 'reflection: role is signed');
  assert.equal(await verifyTranscript(b.pubHex, ROLE_OFFERER, t, sigA), false, 'wrong key');
});

test('a relay terminating DTLS on both sides yields different transcripts', async () => {
  const { a, b, parts } = await pair();
  // A sees (A, M1) as the real certificates; B sees (M2, B).
  const seenByA = await transcript({ ...parts, answererFp: FP_M });
  const seenByB = await transcript({ ...parts, offererFp: `sha-256 ${hex32('DD')}` });
  const sigA = await signTranscript(a, ROLE_OFFERER, seenByA);
  const sigB = await signTranscript(b, ROLE_ANSWERER, seenByB);
  assert.equal(await verifyTranscript(a.pubHex, ROLE_OFFERER, seenByB, sigA), false);
  assert.equal(await verifyTranscript(b.pubHex, ROLE_ANSWERER, seenByA, sigB), false);
});

test('replay with fresh nonces fails', async () => {
  const { a, parts, t } = await pair();
  const sigA = await signTranscript(a, ROLE_OFFERER, t);
  const fresh = await transcript({ ...parts, answererNonce: 'dd'.repeat(32) });
  assert.equal(await verifyTranscript(a.pubHex, ROLE_OFFERER, fresh, sigA), false);
});

test('frames are bounded and reassemble exactly', () => {
  const piece = new Uint8Array(65536).map((_, i) => i % 251);
  const frames = encodeFrames(3, 7, piece);
  assert.equal(frames.length, Math.ceil(65536 / FRAME_PAYLOAD));
  assert.ok(frames.every((f) => f.byteLength <= MAX_FRAME));
  const r = new Reassembler((seg, index) => (seg === 3 && index === 7 ? 65536 : null));
  let done = null;
  for (const f of frames) done = r.push(f) ?? done;
  assert.deepEqual([done.seg, done.index], [3, 7]);
  assert.deepEqual(done.bytes, piece);
});

test('reassembler rejects short, oversized, interleaved, unknown and mis-sized pieces', () => {
  assert.throws(() => new Reassembler().push(new Uint8Array(8)), /short frame/);
  assert.throws(() => new Reassembler().push(new Uint8Array(MAX_FRAME + 1)), /frame too large/);
  const a = encodeFrames(0, 0, new Uint8Array(40000));
  const b = encodeFrames(0, 1, new Uint8Array(40000));
  const r = new Reassembler();
  r.push(a[0]);
  assert.throws(() => r.push(b[0]), /interleaved/);
  assert.throws(() => new Reassembler(() => null).push(a[0]), /no such piece/);
  assert.throws(() => new Reassembler(() => 65536).push(a[0]), /length differs/);
});

// Connection-level behaviour with an in-memory transport (no browser).
class FakePeerConnection {
  constructor() {
    this.sctp = { maxMessageSize: 262144 };
  }

  close() {}
}

function stubConnection({ maxMessageSize = 262144, bufferedAmount = 0 } = {}) {
  globalThis.RTCPeerConnection = FakePeerConnection;
  const logs = [];
  const node = {
    log: (m) => logs.push(m), connections: new Map(), test: {}, ticketText: '{}', identity: { pubHex: '00'.repeat(32) },
    stats: { rejectedTickets: 0, renewedTickets: 0, servedPieces: 0 }, signal: () => {}, expectedLen: () => undefined,
    manifest: { segments: [] }, pieces: new Map(),
  };
  const conn = new Connection(node, 'peer-1', ROLE_ANSWERER, { certificate: {}, fingerprint: FP_A });
  conn.pc.sctp.maxMessageSize = maxMessageSize;
  const sent = [];
  conn.dc = { readyState: 'open', bufferedAmount, send: (d) => sent.push(d), close() {} };
  node.connections.set('peer-1', conn);
  return { conn, sent, logs };
}

test('requests before authentication are refused', async () => {
  const { conn } = stubConnection();
  await assert.rejects(conn.onMessage(JSON.stringify({ t: 'want', seg: 0, i: 0 })), /before authentication/);
  assert.equal(conn.queued, 0);
});

test('a negotiated maxMessageSize below one frame closes before hello', () => {
  const { conn, sent, logs } = stubConnection({ maxMessageSize: 1024 });
  conn.sendHello();
  assert.equal(conn.closed, true);
  assert.equal(sent.length, 0, 'no hello sent');
  assert.match(logs.join('\n'), /maxMessageSize 1024/);
  const fine = stubConnection({ maxMessageSize: MAX_FRAME });
  fine.conn.node.ticketText = '{"t":1}';
  fine.conn.sendHello();
  assert.equal(fine.conn.closed, false);
  assert.equal(JSON.parse(fine.sent[0]).t, 'hello');
});

test('channel messages are handled strictly in order (a want waits for the auth before it)', async () => {
  const { conn } = stubConnection();
  const order = [];
  conn.onMessage = async (d) => {
    order.push(`start ${d}`);
    await new Promise((r) => setTimeout(r, d === 'auth' ? 30 : 0));
    order.push(`end ${d}`);
  };
  const channel = { readyState: 'connecting', binaryType: '', close() {} };
  conn.attach(channel);
  channel.onmessage({ data: 'auth' });
  channel.onmessage({ data: 'want' });
  await new Promise((r) => setTimeout(r, 80));
  assert.deepEqual(order, ['start auth', 'end auth', 'start want', 'end want']);
});

test('an inbox flood closes the connection', async () => {
  const { conn } = stubConnection();
  conn.onMessage = () => new Promise(() => {}); // the handler never finishes
  const channel = { readyState: 'connecting', binaryType: '', close() {} };
  conn.attach(channel);
  for (let i = 0; i <= MAX_INBOX; i++) channel.onmessage({ data: 'x' });
  assert.equal(conn.closed, true);
});

// --- serving through the real message path, with properly signed tickets ---

async function ticketIssuer() {
  const kp = await crypto.subtle.generateKey({ name: 'Ed25519' }, true, ['sign', 'verify']);
  const pub = bytesToHex(new Uint8Array(await crypto.subtle.exportKey('raw', kp.publicKey)));
  const kid = await keyId(pub);
  const sign = async (claims) => {
    const payload = new TextEncoder().encode(JSON.stringify(claims));
    const domain = new TextEncoder().encode(DOMAIN_TICKET);
    const msg = new Uint8Array(domain.length + payload.length);
    msg.set(domain);
    msg.set(payload, domain.length);
    const sig = new Uint8Array(await crypto.subtle.sign({ name: 'Ed25519' }, kp.privateKey, msg));
    return JSON.stringify({ payload_b64: bytesToB64(payload), alg: 'ed25519', key_id: kid, sig_b64: bytesToB64(sig) });
  };
  return { pub, sign };
}

/** An authenticated seeder connection holding one 40 000-byte piece. */
async function seederConnection({ bufferedAmount = 0, drainTimeoutMs } = {}) {
  const piece = new Uint8Array(40_000).map((_, i) => i % 199);
  const sha = await sha256Hex(piece);
  const desc = { sha256: sha, size: piece.length, piece_size: 65536, pieces: [sha] };
  const issuer = await ticketIssuer();
  const archiveId = 'ab'.repeat(32);
  const now = Math.floor(Date.now() / 1000);
  const claims = (holder) => ({ archive_id: archiveId, segments: [sha], holder_pub: holder, session: 's', role: 'seed', iat: now, exp: now + 60 });
  const own = '01'.repeat(32);
  const peer = '02'.repeat(32);
  const { conn, logs } = stubConnection();
  Object.assign(conn.node, {
    archiveId, archiverKey: issuer.pub, identity: { pubHex: own }, ticketText: await issuer.sign(claims(own)),
    manifest: { segments: [desc] }, pieces: new Map([[sha, [piece]]]), drainTimeoutMs,
  });
  const peerTicket = await issuer.sign(claims(peer));
  const sent = [];
  const channel = { readyState: 'open', bufferedAmount, binaryType: '', send: (d) => sent.push(d), close() {} };
  conn.attach(channel); // sends our hello
  conn.peerHello = { pub: peer, ticket: peerTicket, nonce: '00'.repeat(32) };
  conn.peerTicket = peerTicket;
  conn.authed = true;
  const want = () => channel.onmessage({ data: JSON.stringify({ t: 'want', seg: 0, i: 0 }) });
  const wantSha = (seg, s) => channel.onmessage({ data: JSON.stringify({ t: 'want', seg, i: 0, sha: s }) });
  return { conn, sent, logs, want, wantSha, sha };
}

const tick = (ms) => new Promise((r) => setTimeout(r, ms));

test('serving a requested piece sends bounded frames after per-request ticket checks', async () => {
  const { conn, sent, want } = await seederConnection();
  want();
  await tick(100);
  const frames = sent.filter((d) => d instanceof Uint8Array);
  assert.equal(frames.length, Math.ceil(40_000 / FRAME_PAYLOAD));
  assert.ok(frames.every((f) => f.byteLength <= MAX_FRAME));
  assert.equal(conn.node.stats.servedPieces, 1);
  assert.equal(conn.closed, false);
});

test('a peer that stops reading is closed while serving (send buffer never drains)', async () => {
  const { conn, sent, logs, want } = await seederConnection({ bufferedAmount: 4 << 20, drainTimeoutMs: 50 });
  want();
  await tick(200);
  assert.equal(conn.closed, true);
  assert.match(logs.join('\n'), /output stalled/);
  assert.equal(sent.filter((d) => d instanceof Uint8Array).length, 0, 'nothing sent into a full buffer');
});

test('a request flood beyond the bounded queue closes the connection', async () => {
  const { conn, logs, want } = await seederConnection({ bufferedAmount: 4 << 20, drainTimeoutMs: 10_000 });
  for (let i = 0; i <= MAX_QUEUED; i++) want();
  await tick(100);
  assert.equal(conn.closed, true);
  assert.match(logs.join('\n'), new RegExp(`request flood: more than ${MAX_QUEUED} queued`));
});

// B1 flake (2026-11-14): bob logged "unexpected auth" (alice's auth arrived with
// no hello before it). In peer.js the one way to get there was send() silently
// dropping alice's hello while her channel was not yet 'open' (and marking it
// sent, so it never went out). The real RTCDataChannel throws on send() while
// 'connecting'; this fake does the same.
function connectingChannel() {
  const ch = {
    readyState: 'connecting', binaryType: '', sent: [],
    send(d) {
      if (this.readyState !== 'open') throw new Error(`InvalidStateError: send while ${this.readyState}`);
      this.sent.push(JSON.parse(d).t);
    },
    close() {},
    open() {
      this.readyState = 'open';
      this.onopen?.();
    },
  };
  return ch;
}

async function handshakeWhileConnecting(conn, channel, peerHello, openDuring) {
  conn.node.ticketText = '{"t":"mine"}';
  conn.node.manifest = { segments: [{ sha256: 'aa'.repeat(32) }] };
  conn.node.identity = await newIdentity();
  conn.checkTicket = async () => {
    if (openDuring) channel.open(); // the channel opens while the peer's hello is being handled
    return { role: 'seed' };
  };
  conn.transcript = async () => new Uint8Array(32);
  conn.attach(channel);
  channel.onmessage({ data: JSON.stringify(peerHello) });
  for (let i = 0; i < 20 && conn.inboxDepth > 0; i++) await new Promise((r) => setTimeout(r, 5));
}

test('a peer hello handled before our channel reports open: our hello still precedes our auth', async () => {
  const peer = await newIdentity();
  const hello = { t: 'hello', ticket: '{"t":"theirs"}', nonce: '11'.repeat(32), pub: peer.pubHex };
  // Opens in the middle of the handshake (the B1 timing).
  const a = stubConnection();
  const ch = connectingChannel();
  await handshakeWhileConnecting(a.conn, ch, hello, true);
  assert.equal(a.conn.closed, false, a.logs.join('\n'));
  assert.deepEqual(ch.sent, ['hello', 'auth']);
  // Opens only after the handshake messages were produced: queued, sent in order.
  const b = stubConnection();
  const ch2 = connectingChannel();
  await handshakeWhileConnecting(b.conn, ch2, hello, false);
  assert.deepEqual(ch2.sent, []);
  ch2.open();
  assert.deepEqual(ch2.sent, ['hello', 'auth']);
  assert.equal(b.conn.closed, false, b.logs.join('\n'));
});

test('a control message the channel refuses closes the connection loudly (never a silent drop)', async () => {
  const { conn, logs } = stubConnection();
  conn.dc = { readyState: 'open', send() { throw new Error('OperationError: queue full'); }, close() {} };
  conn.node.ticketText = '{"t":"mine"}';
  conn.sendHello();
  assert.equal(conn.closed, true);
  assert.match(logs.join('\n'), /hello.*queue full/);
  const late = stubConnection();
  late.conn.dc = { readyState: 'closed', send() { throw new Error('must not be called'); }, close() {} };
  late.conn.send({ t: 'auth', sig: '' });
  assert.equal(late.conn.closed, true);
  assert.match(late.logs.join('\n'), /cannot send auth: channel closed/);
});

// B1 root cause (2026-11-17): Chromium can drop a message the answerer sends as
// soon as the channel is announced. The answerer must stay silent until the
// offerer's hello has arrived; the offerer speaks first, on open.
test('the answerer sends nothing before the offerer\'s hello; the offerer speaks first on open', async () => {
  const peer = await newIdentity();
  const ans = stubConnection();
  ans.conn.node.ticketText = '{"t":"mine"}';
  ans.conn.node.manifest = { segments: [{ sha256: 'aa'.repeat(32) }] };
  ans.conn.node.identity = await newIdentity();
  ans.conn.checkTicket = async () => ({ role: 'seed' });
  ans.conn.transcript = async () => new Uint8Array(32);
  const ch = connectingChannel();
  ch.readyState = 'open'; // ondatachannel announces an open channel
  ans.conn.attach(ch);
  ch.open();
  assert.deepEqual(ch.sent, [], 'answerer silent on announce and open');
  ch.onmessage({ data: JSON.stringify({ t: 'hello', ticket: '{"t":"theirs"}', nonce: '22'.repeat(32), pub: peer.pubHex }) });
  for (let i = 0; i < 20 && ans.conn.inboxDepth > 0; i++) await new Promise((r) => setTimeout(r, 5));
  assert.deepEqual(ch.sent, ['hello', 'auth'], 'hello in reply, then auth');
  // The offerer says hello as soon as its channel opens.
  globalThis.RTCPeerConnection = class { constructor() { this.sctp = { maxMessageSize: 262144 }; } close() {} };
  const off = new Connection(ans.conn.node, 'peer-2', ROLE_OFFERER, { certificate: {}, fingerprint: FP_A });
  const och = connectingChannel();
  off.attach(och);
  assert.deepEqual(och.sent, []);
  och.open();
  assert.deepEqual(och.sent, ['hello']);
});

test('a connection closed before authenticating logs its handshake trail (a lost hello or auth is visible)', async () => {
  const { conn, logs } = stubConnection();
  const sent = [];
  conn.dc = { readyState: 'open', send(m) { sent.push(m); }, close() {} };
  conn.node.ticketText = '{"t":"mine"}';
  conn.sendHello();
  conn.close('connect timeout');
  assert.match(logs.join('\n'), /closed: connect timeout \(handshake trail: tx:hello\)/);
});

test('a piece is asked for by its segment hash: served under the requester\'s index; a segment not held is said, not substituted', async () => {
  const { conn, sent, wantSha, sha } = await seederConnection();
  // The requester's list has this segment at index 3 (its list and the seeder's differ).
  wantSha(3, sha);
  await tick(100);
  const frames = sent.filter((d) => d instanceof Uint8Array);
  assert.ok(frames.length > 0);
  assert.ok(frames.every((f) => new DataView(f.buffer, f.byteOffset).getUint32(0) === 3), 'framed under the index asked for');
  // A hash the seeder does not hold (a compaction replaced it): "not held", nothing else served.
  const before = sent.length;
  wantSha(0, 'f'.repeat(64));
  await tick(50);
  const after = sent.slice(before);
  assert.equal(after.filter((d) => d instanceof Uint8Array).length, 0);
  assert.ok(after.some((d) => typeof d === 'string' && /piece not held/.test(d)));
  assert.equal(conn.closed, false);
});

test('a reused connection still in its handshake: no request is sent before it is authenticated', async () => {
  const { PeerNode } = await import('../peer.js');
  const piece = new Uint8Array(1_000).map((_, i) => i % 251);
  const sha = await sha256Hex(piece);
  const desc = { sha256: sha, size: piece.length, piece_size: 65536, pieces: [sha] };
  const node = { manifest: { segments: [desc] }, stats: { rejectedPieces: 0, peerBytes: 0, peerPieces: 0 }, banned: new Set(), log() {} };
  let resolveReady;
  const requests = [];
  const conn = {
    peerId: 'p',
    authed: false,
    ready: new Promise((r) => {
      resolveReady = r;
    }),
    request: async (seg, i, s) => {
      requests.push([seg, i, s, conn.authed]);
      return piece;
    },
    close() {},
  };
  const got = [];
  const fetching = PeerNode.prototype.fetchFromPeer.call(node, conn, 0, [0], (i, b) => got.push([i, b.length]));
  await tick(50);
  assert.equal(requests.length, 0, 'nothing sent during the handshake');
  conn.authed = true;
  resolveReady(conn);
  const missing = await fetching;
  assert.deepEqual(missing, []);
  assert.deepEqual(requests, [[0, 0, sha, true]]);
  assert.deepEqual(got, [[0, 1_000]]);
});
