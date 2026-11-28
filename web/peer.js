// WebRTC peer exchange of immutable archive pieces.
//
// Handshake on an ordered, reliable data channel:
//   1. both sides send {t:"hello", ticket, nonce, pub}
//   2. transcript = DOMAIN || offerer_nonce || answerer_nonce || sha256(offerer_ticket)
//        || sha256(answerer_ticket) || len||offerer_fp || len||answerer_fp || archive_id
//   3. each side signs role_byte || transcript with its ticketed Ed25519 key
// The fingerprints are those of the certificates DTLS actually uses: our own
// generated certificate, and the peer certificate the DTLS transport reports
// (`getRemoteCertificates`). Each must also equal the single, unambiguous
// fingerprint of the matching SDP. A relay that terminates DTLS on both sides
// therefore yields different transcripts and the proofs fail (RFC 8122 §5).
// Piece requests are refused before both proofs verify and whenever a ticket has
// expired (checked per request); tickets are renewed in-channel. Pieces travel as
// 16-byte-header frames of <= 16 KiB, one piece at a time per connection.

import { DOMAIN_PEER_AUTH, sha256Hex, hexToBytes, bytesToHex, verifyTicket, pieceOk, pieceLen } from './verify.js';

export const ROLE_OFFERER = 1;
export const ROLE_ANSWERER = 2;
export const FRAME_PAYLOAD = 16 * 1024;
export const HEADER = 16;
export const MAX_FRAME = HEADER + FRAME_PAYLOAD;
/** How long a fetch waits for a reused connection's handshake. */
const AUTH_WAIT_MS = 10_000;
const WINDOW = 4;
// An honest requester keeps at most WINDOW requests outstanding; more queued
// than this is a flood and closes the connection.
export const MAX_QUEUED = 2 * WINDOW;
const PIECE_TIMEOUT_MS = 8000;
const MAX_BUFFERED = 1 << 20;
// Messages wait in a per-connection inbox and are handled strictly in order;
// a peer that outruns the handler by this many messages is closed.
export const MAX_INBOX = 256;
const MAX_PIECE = 65536;
const enc = new TextEncoder();
const subtle = globalThis.crypto.subtle;

export class SdpError extends Error {}

const FP_VALUE = /^[0-9A-Fa-f]{2}(:[0-9A-Fa-f]{2}){19,63}$/;
const FP_ALG = /^[A-Za-z0-9-]{1,16}$/;

function parseFingerprint(rest) {
  const parts = rest.trim().split(/\s+/);
  if (parts.length !== 2 || !FP_ALG.test(parts[0]) || !FP_VALUE.test(parts[1])) throw new SdpError(`malformed a=fingerprint: ${rest}`);
  return `${parts[0].toLowerCase()} ${parts[1].toUpperCase()}`;
}

/**
 * The fingerprint that applies to the single data-channel m-section of `sdp`,
 * parsed with RFC 8122 scoping (media level overrides session level). Anything
 * ambiguous is rejected: several m-sections, several fingerprints in one scope,
 * or session- and media-level values that differ.
 */
export function effectiveFingerprint(sdp) {
  if (typeof sdp !== 'string' || sdp.length > 64 * 1024) throw new SdpError('SDP missing or too large');
  const lines = sdp.split(/\r?\n/).filter((l) => l.length > 0);
  const session = [];
  const media = [];
  let mLine = null;
  for (const line of lines) {
    if (line.startsWith('m=')) {
      if (mLine !== null) throw new SdpError('more than one m-section');
      mLine = line;
      continue;
    }
    const lower = line.toLowerCase();
    if (lower.startsWith('a=fingerprint:')) {
      (mLine === null ? session : media).push(parseFingerprint(line.slice('a=fingerprint:'.length)));
    } else if (lower.includes('fingerprint')) {
      throw new SdpError(`unexpected fingerprint syntax: ${line}`);
    }
  }
  if (mLine === null || !/^m=application \d+ (UDP\/)?DTLS\/SCTP webrtc-datachannel$/.test(mLine)) throw new SdpError('not a single data-channel m-section');
  if (session.length > 1 || media.length > 1) throw new SdpError('several fingerprints in one scope');
  const [s] = session;
  const [m] = media;
  if (s && m && s !== m) throw new SdpError('session- and media-level fingerprints differ');
  const fp = m || s;
  if (!fp) throw new SdpError('no DTLS fingerprint in SDP');
  return fp;
}

/** `sha-256 AA:BB:...` of a DER certificate. */
export async function certFingerprint(der) {
  const d = new Uint8Array(await subtle.digest('SHA-256', der));
  return `sha-256 ${[...d].map((b) => b.toString(16).padStart(2, '0').toUpperCase()).join(':')}`;
}

function lenPrefixed(text) {
  const b = enc.encode(text);
  const out = new Uint8Array(2 + b.length);
  out[0] = (b.length >> 8) & 0xff;
  out[1] = b.length & 0xff;
  out.set(b, 2);
  return out;
}

function concat(...parts) {
  const out = new Uint8Array(parts.reduce((n, p) => n + p.length, 0));
  let o = 0;
  for (const p of parts) {
    out.set(p, o);
    o += p.length;
  }
  return out;
}

export async function transcript({ offererNonce, answererNonce, offererTicket, answererTicket, offererFp, answererFp, archiveId }) {
  return concat(
    enc.encode(DOMAIN_PEER_AUTH),
    hexToBytes(offererNonce),
    hexToBytes(answererNonce),
    hexToBytes(await sha256Hex(offererTicket)),
    hexToBytes(await sha256Hex(answererTicket)),
    lenPrefixed(offererFp),
    lenPrefixed(answererFp),
    hexToBytes(archiveId),
  );
}

export async function newIdentity() {
  const keyPair = await subtle.generateKey({ name: 'Ed25519' }, false, ['sign', 'verify']);
  const raw = new Uint8Array(await subtle.exportKey('raw', keyPair.publicKey));
  return { keyPair, pubHex: bytesToHex(raw) };
}

export async function signTranscript(identity, role, t) {
  return new Uint8Array(await subtle.sign({ name: 'Ed25519' }, identity.keyPair.privateKey, concat(Uint8Array.of(role), t)));
}

export async function verifyTranscript(pubHex, role, t, sig) {
  try {
    const key = await subtle.importKey('raw', hexToBytes(pubHex), { name: 'Ed25519' }, false, ['verify']);
    return await subtle.verify({ name: 'Ed25519' }, key, sig, concat(Uint8Array.of(role), t));
  } catch {
    return false;
  }
}

function u32(view, off, v) {
  view.setUint32(off, v, false);
}

export function encodeFrames(seg, index, bytes) {
  const frames = [];
  for (let off = 0; off < bytes.length || (off === 0 && bytes.length === 0); off += FRAME_PAYLOAD) {
    const chunk = bytes.subarray(off, Math.min(off + FRAME_PAYLOAD, bytes.length));
    const f = new Uint8Array(HEADER + chunk.length);
    const v = new DataView(f.buffer);
    u32(v, 0, seg);
    u32(v, 4, index);
    u32(v, 8, off);
    u32(v, 12, bytes.length);
    f.set(chunk, HEADER);
    frames.push(f);
    if (bytes.length === 0) break;
  }
  return frames;
}

/**
 * Reassembles one piece at a time (the sender serializes pieces per
 * connection). `expectedLen(seg, index)` gives the manifest length of a piece
 * (null when the manifest has no such piece, undefined when unchecked).
 */
export class Reassembler {
  constructor(expectedLen = () => undefined) {
    this.cur = null;
    this.expectedLen = expectedLen;
  }

  push(frame) {
    const u8 = frame instanceof Uint8Array ? frame : new Uint8Array(frame);
    if (u8.length < HEADER) throw new Error('short frame');
    if (u8.length > MAX_FRAME) throw new Error('frame too large');
    const v = new DataView(u8.buffer, u8.byteOffset, u8.byteLength);
    const seg = v.getUint32(0, false);
    const index = v.getUint32(4, false);
    const off = v.getUint32(8, false);
    const total = v.getUint32(12, false);
    if (total > MAX_PIECE) throw new Error('piece too large');
    if (!this.cur || this.cur.seg !== seg || this.cur.index !== index) {
      if (this.cur) throw new Error('interleaved pieces');
      if (off !== 0) throw new Error('frame out of order');
      const want = this.expectedLen(seg, index);
      if (want === null) throw new Error('no such piece in the manifest');
      if (want !== undefined && want !== total) throw new Error('piece length differs from the manifest');
      this.cur = { seg, index, total, bytes: new Uint8Array(total), filled: 0 };
    }
    if (total !== this.cur.total || off !== this.cur.filled || off + (u8.length - HEADER) > total) throw new Error('frame out of order');
    this.cur.bytes.set(u8.subarray(HEADER), off);
    this.cur.filled += u8.length - HEADER;
    if (this.cur.filled === total) {
      const done = { seg, index, bytes: this.cur.bytes };
      this.cur = null;
      return done;
    }
    return null;
  }
}

function randomHex(n) {
  const b = new Uint8Array(n);
  globalThis.crypto.getRandomValues(b);
  return bytesToHex(b);
}

const nowSecs = () => Math.floor(Date.now() / 1000);

/**
 * One authenticated data-channel connection. `role` is ROLE_OFFERER for the
 * requester (it creates the offer) and ROLE_ANSWERER for the seeder. Create it
 * with `Connection.create` (the DTLS certificate is generated first).
 */
class Connection {
  static async create(node, peerId, role) {
    const cert = await node.certificate();
    return new Connection(node, peerId, role, cert);
  }

  constructor(node, peerId, role, cert) {
    this.node = node;
    this.peerId = peerId;
    this.role = role;
    this.cert = cert;
    this.pc = new RTCPeerConnection({ iceServers: [], certificates: [cert.certificate] });
    this.nonce = randomHex(32);
    this.peerHello = null;
    this.peerTicket = null;
    this.myTicket = null;
    this.authed = false;
    this.closed = false;
    this.pending = new Map();
    this.reasm = new Reassembler((seg, index) => node.expectedLen(seg, index));
    this.serveChain = Promise.resolve();
    this.queued = 0;
    this.inbox = Promise.resolve();
    this.inboxDepth = 0;
    this.sentPieces = 0;
    this.outq = [];
    // Handshake trail (diagnostics): control messages sent and received, in order.
    this.trail = [];
    this.iceQueue = [];
    this.pc.onicecandidate = (e) => {
      if (e.candidate) node.signal(peerId, { kind: 'ice', candidate: e.candidate.toJSON() });
    };
    this.ready = new Promise((resolve, reject) => {
      this.resolveReady = resolve;
      this.rejectReady = reject;
    });
    this.ready.catch(() => {});
  }

  attach(channel) {
    this.dc = channel;
    channel.binaryType = 'arraybuffer';
    // Only the offerer speaks first. Chromium can silently drop a message the
    // answerer sends as soon as the channel is announced (`ondatachannel`, even
    // with readyState 'open'): observed in B1/L3 as "unexpected auth" (the
    // answerer's hello lost, its later auth delivered) and reproduced by a
    // browser-only probe. The answerer therefore sends its hello only in reply
    // to the offerer's, once data has come through the channel.
    channel.onopen = () => {
      this.flush();
      if (this.role === ROLE_OFFERER) this.sendHello();
    };
    channel.onclose = () => this.close('channel closed');
    // In order: a `want` that arrives while the peer's `auth` is still being
    // verified is handled after it, never concurrently.
    channel.onmessage = (m) => {
      if (this.inboxDepth >= MAX_INBOX) {
        this.close(`inbox flood: more than ${MAX_INBOX} pending messages`);
        return;
      }
      this.inboxDepth += 1;
      this.inbox = this.inbox
        .then(() => (this.closed ? undefined : this.onMessage(m.data)))
        .catch((e) => this.close(String(e.message || e)))
        .finally(() => {
          this.inboxDepth -= 1;
        });
    };
    if (channel.readyState === 'open') {
      this.flush();
      if (this.role === ROLE_OFFERER) this.sendHello();
    }
  }

  /**
   * Send a control message, never dropping one silently. While the channel is
   * still connecting, messages queue and go out in order when it opens. (B1,
   * 2026-11-14: a hello handled before our channel reported open used to be
   * dropped here and still counted as sent, so the peer received our auth
   * without our hello: "unexpected auth".) A channel that refuses a message
   * closes the connection with the reason.
   */
  note(entry) {
    if (this.trail.length < 24) this.trail.push(entry);
  }

  send(obj) {
    if (this.closed) return;
    const text = JSON.stringify(obj);
    const state = this.dc?.readyState;
    this.note(`tx:${obj.t}${state === 'open' ? '' : `(${state || 'no channel'})`}`);
    if (!this.dc || state === 'connecting') {
      this.outq.push(text);
      return;
    }
    if (state !== 'open') {
      this.close(`cannot send ${obj.t}: channel ${state}`);
      return;
    }
    try {
      this.dc.send(text);
    } catch (e) {
      this.close(`send ${obj.t} failed: ${e.message || e}`);
    }
  }

  /** Send what queued while the channel was connecting, in order. */
  flush() {
    for (const text of this.outq.splice(0)) {
      if (this.closed) return;
      try {
        this.dc.send(text);
      } catch (e) {
        this.close(`send failed: ${e.message || e}`);
        return;
      }
    }
  }

  sendHello() {
    if (this.helloSent) return;
    this.helloSent = true;
    const maxMsg = this.pc.sctp?.maxMessageSize;
    if (maxMsg !== undefined && maxMsg !== 0 && maxMsg < MAX_FRAME) {
      this.close(`peer maxMessageSize ${maxMsg} is below the ${MAX_FRAME}-byte frame`);
      return;
    }
    this.myTicket = this.node.ticketText;
    this.send({ t: 'hello', ticket: this.myTicket, nonce: this.nonce, pub: this.node.identity.pubHex });
  }

  /** Fingerprints of the certificates this DTLS association really uses. */
  async binding() {
    const localSdp = effectiveFingerprint(this.pc.localDescription?.sdp);
    const remoteSdp = effectiveFingerprint(this.pc.remoteDescription?.sdp);
    if (localSdp !== this.cert.fingerprint) throw new SdpError('local SDP fingerprint is not our certificate');
    const transport = this.pc.sctp?.transport;
    if (!transport || transport.state !== 'connected') throw new SdpError('DTLS transport not connected');
    const certs = transport.getRemoteCertificates?.() || [];
    if (certs.length === 0) throw new SdpError('no remote DTLS certificate');
    const remote = await certFingerprint(certs[0]);
    if (remote !== remoteSdp) throw new SdpError('remote DTLS certificate does not match the remote SDP fingerprint');
    return { local: this.cert.fingerprint, remote };
  }

  async transcript() {
    const { local, remote } = await this.binding();
    const offerer = this.role === ROLE_OFFERER;
    const mine = enc.encode(this.myTicket);
    const theirs = enc.encode(this.peerHello.ticket);
    return transcript({
      offererNonce: offerer ? this.nonce : this.peerHello.nonce,
      answererNonce: offerer ? this.peerHello.nonce : this.nonce,
      offererTicket: offerer ? mine : theirs,
      answererTicket: offerer ? theirs : mine,
      offererFp: offerer ? local : remote,
      answererFp: offerer ? remote : local,
      archiveId: this.node.archiveId,
    });
  }

  async checkTicket(text, segmentSha) {
    const claims = await verifyTicket(enc.encode(text), this.node.archiverKey, nowSecs(), this.node.archiveId, segmentSha, this.peerHello.pub);
    if (this.role === ROLE_OFFERER && claims.role !== 'seed') throw new Error('seeder ticket lacks the seed role');
    return claims;
  }

  async onMessage(data) {
    if (typeof data === 'string') {
      if (data.length > 64 * 1024) throw new Error('control message too large');
      const msg = JSON.parse(data);
      this.note(`rx:${msg.t}`);
      if (msg.t === 'hello') {
        if (this.peerHello) throw new Error('duplicate hello');
        this.sendHello();
        if (!this.myTicket) throw new Error('hello before ours');
        this.peerHello = msg;
        try {
          const first = this.node.manifest.segments[0];
          if (!first) throw new Error('empty manifest');
          await this.checkTicket(msg.ticket, first.sha256);
        } catch (e) {
          this.node.stats.rejectedTickets += 1;
          this.send({ t: 'err', error: `ticket rejected: ${e.message}` });
          throw new Error(`peer ticket rejected: ${e.message}`);
        }
        this.peerTicket = msg.ticket;
        const t = await this.transcript();
        const sig = await signTranscript(this.node.identity, this.role, t);
        this.send({ t: 'auth', sig: bytesToHex(sig) });
      } else if (msg.t === 'auth') {
        if (!this.peerHello || this.authed) throw new Error(`unexpected auth (${this.role === ROLE_OFFERER ? 'offerer' : 'answerer'}; trail ${this.trail.join(' ')})`);
        const t = await this.transcript();
        const peerRole = this.role === ROLE_OFFERER ? ROLE_ANSWERER : ROLE_OFFERER;
        if (!(await verifyTranscript(this.peerHello.pub, peerRole, t, hexToBytes(msg.sig)))) throw new Error('peer proof does not verify (channel binding)');
        this.authed = true;
        this.node.log(`authenticated peer ${this.peerId}`);
        this.resolveReady(this);
      } else if (msg.t === 'ticket') {
        // Renewal: same key, still valid; the transcript stays bound to the first one.
        if (!this.authed) throw new Error('ticket renewal before authentication');
        const first = this.node.manifest.segments[0];
        await this.checkTicket(msg.ticket, first?.sha256);
        this.peerTicket = msg.ticket;
        this.node.stats.renewedTickets += 1;
      } else if (msg.t === 'want') {
        if (!this.authed) throw new Error('request before authentication');
        if (this.queued >= MAX_QUEUED) throw new Error(`request flood: more than ${MAX_QUEUED} queued requests`);
        // One piece at a time per connection, in request order, bounded queue.
        this.queued += 1;
        this.serveChain = this.serveChain
          .then(() => this.serve(msg.seg, msg.i, msg.sha))
          .catch((e) => this.close(String(e.message || e)))
          .finally(() => {
            this.queued -= 1;
          });
      } else if (msg.t === 'err') {
        this.close(`peer error: ${msg.error}`);
      }
      return;
    }
    // binary piece frame
    if (!this.authed) throw new Error('data before authentication');
    const done = this.reasm.push(data);
    if (done) {
      const key = `${done.seg}:${done.index}`;
      const p = this.pending.get(key);
      if (p) {
        this.pending.delete(key);
        clearTimeout(p.timer);
        p.resolve(done.bytes);
      }
    }
  }

  async serve(segIdx, index, sha) {
    if (this.closed) return;
    if (!Number.isInteger(segIdx) || !Number.isInteger(index)) throw new Error('bad request');
    if (sha !== undefined && !/^[0-9a-f]{64}$/.test(String(sha))) throw new Error('bad request');
    // The segment asked for is named by its hash: the requester's list and
    // this seeder's may differ (one of them saw a compaction). Its frames
    // carry the requester's index (`segIdx`), which the requester expects.
    const desc = sha === undefined ? this.node.manifest.segments[segIdx] : this.node.manifest.segments.find((d) => d.sha256 === sha);
    if (!desc) {
      if (sha === undefined) throw new Error('unknown segment');
      this.send({ t: 'err', error: 'piece not held' });
      return;
    }
    await verifyTicket(enc.encode(this.node.ticketText), this.node.archiverKey, nowSecs(), this.node.archiveId, desc.sha256, this.node.identity.pubHex)
      .catch((e) => { throw new Error(`own ticket no longer valid: ${e.message}`); });
    await this.checkTicket(this.peerTicket, desc.sha256);
    const pieces = this.node.pieces.get(desc.sha256);
    const piece = pieces?.[index];
    if (!piece) {
      this.send({ t: 'err', error: 'piece not held' });
      return;
    }
    if (this.node.test.stopAfter !== undefined && this.sentPieces >= this.node.test.stopAfter) {
      this.node.log(`test: closing channel after ${this.sentPieces} pieces`);
      this.close('test stopAfter');
      return;
    }
    for (const f of encodeFrames(segIdx, index, piece)) {
      await this.waitDrain();
      if (this.closed) return;
      this.dc.send(f);
    }
    this.sentPieces += 1;
    this.node.stats.servedPieces += 1;
  }

  /** Wait until the send buffer drains below 1 MiB; a peer that stops reading is closed. */
  async waitDrain(timeoutMs = this.node.drainTimeoutMs ?? PIECE_TIMEOUT_MS) {
    const deadline = Date.now() + timeoutMs;
    while (!this.closed && this.dc.bufferedAmount > MAX_BUFFERED) {
      if (Date.now() > deadline) throw new Error('output stalled: peer is not reading');
      await new Promise((r) => setTimeout(r, 5));
    }
  }

  request(segIdx, index, sha) {
    return new Promise((resolve, reject) => {
      if (this.closed) return reject(new Error('closed'));
      const timer = setTimeout(() => {
        this.pending.delete(`${segIdx}:${index}`);
        reject(new Error('piece timeout'));
      }, PIECE_TIMEOUT_MS);
      this.pending.set(`${segIdx}:${index}`, { resolve, reject, timer });
      this.send(sha === undefined ? { t: 'want', seg: segIdx, i: index } : { t: 'want', seg: segIdx, i: index, sha });
    });
  }

  close(reason) {
    if (this.closed) return;
    this.closed = true;
    // Closed before authenticating (timeout, refused send, protocol error): log
    // the handshake trail, so any lost handshake message can be told apart.
    const trail = !this.authed && !String(reason).includes('trail ') ? ` (handshake trail: ${this.trail.join(' ') || 'nothing sent or received'})` : '';
    this.node.log(`connection ${this.peerId} closed: ${reason}${trail}`);
    for (const p of this.pending.values()) {
      clearTimeout(p.timer);
      p.reject(new Error(reason));
    }
    this.pending.clear();
    this.rejectReady(new Error(reason));
    try {
      this.dc?.close();
      this.pc.close();
    } catch {
      /* already closed */
    }
    if (this.node.connections.get(this.peerId) === this) this.node.connections.delete(this.peerId);
  }
}

export { Connection };

/** A peer: seeds pieces it holds and fetches pieces from other peers. */
export class PeerNode {
  constructor({ archiveId, archiverKey, manifest, ticketText, identity, sendSignal, log, test }) {
    this.archiveId = archiveId;
    this.archiverKey = archiverKey;
    this.manifest = manifest;
    this.ticketText = ticketText;
    this.identity = identity;
    this.sendSignal = sendSignal;
    this.log = log;
    this.test = test || {};
    this.pieces = new Map();
    this.connections = new Map();
    this.banned = new Set();
    this.earlyIce = new Map();
    this.stats = { peerBytes: 0, peerPieces: 0, rejectedPieces: 0, rejectedTickets: 0, bannedPeers: 0, servedPieces: 0, renewedTickets: 0 };
  }

  /** One ECDSA P-256 DTLS certificate per node, with its sha-256 fingerprint. */
  certificate() {
    if (!this.certPromise) {
      this.certPromise = RTCPeerConnection.generateCertificate({ name: 'ECDSA', namedCurve: 'P-256' }).then((certificate) => {
        const fps = certificate.getFingerprints().filter((f) => f.algorithm.toLowerCase() === 'sha-256');
        if (fps.length !== 1) throw new Error('certificate has no unique sha-256 fingerprint');
        return { certificate, fingerprint: parseFingerprint(`${fps[0].algorithm} ${fps[0].value}`) };
      });
    }
    return this.certPromise;
  }

  signal(to, data) {
    this.sendSignal(to, data);
  }

  /** A fresh ticket for the same key: used for new hellos and sent to open peers. */
  renewTicket(ticketText) {
    this.ticketText = ticketText;
    for (const conn of this.connections.values()) if (conn.authed) conn.send({ t: 'ticket', ticket: ticketText });
  }

  async flushIce(conn) {
    const queued = conn.iceQueue.splice(0);
    for (const c of queued) await conn.pc.addIceCandidate(c).catch((e) => this.log(`ice: ${e.message}`));
  }

  async onSignal(from, data) {
    if (data?.kind === 'offer') {
      const existing = this.connections.get(from);
      this.log(`offer from peer ${from}${existing ? ` (replaces a${existing.role === ROLE_OFFERER ? 'n outgoing' : 'n incoming'} connection)` : ''}`);
      existing?.close('renegotiation');
      const conn = await Connection.create(this, from, ROLE_ANSWERER);
      this.connections.set(from, conn);
      conn.iceQueue.push(...(this.earlyIce.get(from) || []));
      this.earlyIce.delete(from);
      conn.pc.ondatachannel = (e) => conn.attach(e.channel);
      await conn.pc.setRemoteDescription(data.sdp);
      await this.flushIce(conn);
      await conn.pc.setLocalDescription(await conn.pc.createAnswer());
      this.signal(from, { kind: 'answer', sdp: conn.pc.localDescription.toJSON() });
      return;
    }
    const conn = this.connections.get(from);
    if (data?.kind === 'answer' && conn) {
      await conn.pc.setRemoteDescription(data.sdp);
      await this.flushIce(conn);
    } else if (data?.kind === 'ice') {
      // Candidates can overtake the description they belong to: queue until it is set.
      if (!conn) {
        const q = this.earlyIce.get(from) || [];
        if (q.length < 64) q.push(data.candidate);
        this.earlyIce.set(from, q);
        return;
      }
      if (!conn.pc.remoteDescription) conn.iceQueue.push(data.candidate);
      else await conn.pc.addIceCandidate(data.candidate).catch((e) => this.log(`ice: ${e.message}`));
    }
  }

  async connect(peerId, timeoutMs = 10000) {
    this.log(`connecting to peer ${peerId}`);
    const conn = await Connection.create(this, peerId, ROLE_OFFERER);
    this.connections.set(peerId, conn);
    conn.attach(conn.pc.createDataChannel('pieces', { ordered: true }));
    await conn.pc.setLocalDescription(await conn.pc.createOffer());
    this.signal(peerId, { kind: 'offer', sdp: conn.pc.localDescription.toJSON() });
    const timer = setTimeout(() => conn.close('connect timeout'), timeoutMs);
    try {
      return await conn.ready;
    } finally {
      clearTimeout(timer);
    }
  }

  /** Fetch `indices` of segment `segIdx` from one peer; returns indices still missing. */
  async fetchFromPeer(conn, segIdx, indices, onPiece) {
    // A connection reused while its handshake is still going (one the peer
    // opened to us): no request before it is authenticated, within a deadline.
    if (!conn.authed) {
      let timer;
      const deadline = new Promise((_, reject) => {
        timer = setTimeout(() => reject(new Error('not authenticated in time')), AUTH_WAIT_MS);
      });
      try {
        await Promise.race([conn.ready, deadline]);
      } catch (e) {
        this.log(`peer ${conn.peerId}: ${e.message}`);
        return [...indices];
      } finally {
        clearTimeout(timer);
      }
    }
    const desc = this.manifest.segments[segIdx];
    const queue = [...indices];
    const missing = new Set(indices);
    let failed = null;
    const worker = async () => {
      while (queue.length && !failed) {
        const i = queue.shift();
        try {
          const bytes = await conn.request(segIdx, i, desc.sha256);
          if (!(await pieceOk(desc, i, bytes))) {
            this.stats.rejectedPieces += 1;
            this.banned.add(conn.peerId);
            this.stats.bannedPeers = this.banned.size;
            failed = new Error(`piece ${i} from ${conn.peerId}: hash mismatch, peer banned`);
            conn.close('bad piece');
            return;
          }
          this.stats.peerBytes += bytes.length;
          this.stats.peerPieces += 1;
          missing.delete(i);
          onPiece(i, bytes);
        } catch (e) {
          failed = e;
          return;
        }
      }
    };
    await Promise.all(Array.from({ length: Math.min(WINDOW, queue.length) }, worker));
    if (failed) this.log(`peer ${conn.peerId}: ${failed.message}`);
    return [...missing];
  }

  addSegment(sha, pieces) {
    this.pieces.set(sha, pieces);
  }

  /** Stop seeding a segment the page no longer keeps. */
  dropSegment(sha) {
    this.pieces.delete(sha);
  }

  expectedLen(segIdx, index) {
    const desc = this.manifest.segments[segIdx];
    return desc ? pieceLen(desc, index) : null;
  }
}
