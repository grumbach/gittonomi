// Browser-side verification of archive manifests, tickets and pieces.
// Mirrors crates/forge-core exactly: Ed25519 over domain || exact payload bytes,
// payload must equal its canonical re-serialization, strict schema, freshness.
// Works in Chromium and in Node >= 22 (globalThis.crypto.subtle).

export const DOMAIN_MANIFEST = 'autonomi-forge/manifest/v1\0';
export const DOMAIN_TICKET = 'autonomi-forge/ticket/v1\0';
export const DOMAIN_PEER_AUTH = 'autonomi-forge/peer-auth/v1\0';
export const SCHEMA = 'autonomi-forge/manifest/v1';
export const PIECE_SIZE = 65536;
const MAX_SAFE = Number.MAX_SAFE_INTEGER;
const MAX_ENVELOPE = 6 * 1024 * 1024;
const MAX_PAYLOAD = 4 * 1024 * 1024;

export class VerifyError extends Error {
  constructor(code, message) {
    super(`${code}: ${message}`);
    this.code = code;
  }
}

const enc = new TextEncoder();
const subtle = globalThis.crypto.subtle;

export function hexToBytes(hex) {
  if (typeof hex !== 'string' || hex.length % 2 || /[^0-9a-f]/.test(hex)) throw new VerifyError('malformed', 'bad hex');
  const out = new Uint8Array(hex.length / 2);
  for (let i = 0; i < out.length; i++) out[i] = parseInt(hex.substr(i * 2, 2), 16);
  return out;
}

export function bytesToHex(bytes) {
  return Array.from(bytes, (b) => b.toString(16).padStart(2, '0')).join('');
}

/**
 * Whether `s` has the shape of padded standard base64: a multiple of four
 * characters of the alphabet, with one or two `=` at the end only. A loop,
 * not a pattern with a repeated group (which overflows the regexp stack on
 * a manifest of megabytes); canonical form is checked after decoding.
 */
function base64Shape(s) {
  if (s.length % 4 !== 0) return false;
  const pad = s.endsWith('==') ? 2 : s.endsWith('=') ? 1 : 0;
  for (let i = 0; i < s.length - pad; i++) {
    const c = s.charCodeAt(i);
    const ok = (c >= 65 && c <= 90) || (c >= 97 && c <= 122) || (c >= 48 && c <= 57) || c === 43 || c === 47;
    if (!ok) return false;
  }
  return true;
}

export function bytesToB64(bytes) {
  let s = '';
  for (let i = 0; i < bytes.length; i += 0x8000) s += String.fromCharCode(...bytes.subarray(i, i + 0x8000));
  return btoa(s);
}

/** Standard, padded, canonical base64 only (as Rust's `STANDARD` engine). */
export function b64ToBytes(b64) {
  if (typeof b64 !== 'string' || !base64Shape(b64)) throw new VerifyError('malformed', 'bad base64');
  const bytes = Uint8Array.from(atob(b64), (c) => c.charCodeAt(0));
  if (bytesToB64(bytes) !== b64) throw new VerifyError('malformed', 'non-canonical base64');
  return bytes;
}

/**
 * Reject duplicate object keys anywhere in `text` (serde rejects duplicate
 * fields; JSON.parse silently keeps the last). Keys are compared decoded.
 */
export function assertNoDuplicateKeys(text) {
  let i = 0;
  const n = text.length;
  const bad = (m) => {
    throw new VerifyError('malformed', `json: ${m}`);
  };
  const skipWs = () => {
    while (i < n && (text[i] === ' ' || text[i] === '\t' || text[i] === '\n' || text[i] === '\r')) i++;
  };
  const str = () => {
    const start = i;
    i++;
    while (i < n && text[i] !== '"') i += text[i] === '\\' ? 2 : 1;
    if (i >= n) bad('unterminated string');
    i++;
    try {
      return JSON.parse(text.slice(start, i));
    } catch {
      return bad('bad string');
    }
  };
  const val = (depth) => {
    if (depth > 64) bad('nesting too deep');
    skipWs();
    const c = text[i];
    if (c === '{' || c === '[') {
      const close = c === '{' ? '}' : ']';
      const keys = new Set();
      i++;
      skipWs();
      if (text[i] === close) {
        i++;
        return;
      }
      for (;;) {
        skipWs();
        if (c === '{') {
          if (text[i] !== '"') bad('expected key');
          const k = str();
          if (keys.has(k)) bad(`duplicate key ${JSON.stringify(k).slice(0, 40)}`);
          keys.add(k);
          skipWs();
          if (text[i] !== ':') bad('expected colon');
          i++;
        }
        val(depth + 1);
        skipWs();
        if (text[i] === ',') {
          i++;
        } else if (text[i] === close) {
          i++;
          return;
        } else {
          bad(`expected , or ${close}`);
        }
      }
    } else if (c === '"') {
      str();
    } else {
      const start = i;
      while (i < n && !',]} \t\n\r'.includes(text[i])) i++;
      if (i === start) bad('unexpected token');
    }
  };
  val(0);
  skipWs();
  if (i !== n) bad('trailing data');
}

export async function sha256Hex(bytes) {
  return bytesToHex(new Uint8Array(await subtle.digest('SHA-256', bytes)));
}

function concat(...parts) {
  const len = parts.reduce((n, p) => n + p.length, 0);
  const out = new Uint8Array(len);
  let off = 0;
  for (const p of parts) {
    out.set(p, off);
    off += p.length;
  }
  return out;
}

export async function keyId(publicKeyHex) {
  return (await sha256Hex(hexToBytes(publicKeyHex))).slice(0, 16);
}

export async function verifyEd25519(publicKeyHex, message, sig) {
  const key = await subtle.importKey('raw', hexToBytes(publicKeyHex), { name: 'Ed25519' }, false, ['verify']);
  return subtle.verify({ name: 'Ed25519' }, key, sig, message);
}

/** Verify an envelope under `domain`; returns the exact payload bytes. */
export async function openPayload(envelopeBytes, trustedKeyHex, domain) {
  if (envelopeBytes.length > MAX_ENVELOPE) throw new VerifyError('too_large', 'envelope too large');
  let env;
  try {
    const text = new TextDecoder('utf-8', { fatal: true }).decode(envelopeBytes);
    env = JSON.parse(text);
    assertNoDuplicateKeys(text);
  } catch (e) {
    throw new VerifyError('malformed', `envelope json: ${e.message}`);
  }
  const keys = env && typeof env === 'object' && !Array.isArray(env) ? Object.keys(env).sort().join(',') : '';
  if (keys !== 'alg,key_id,payload_b64,sig_b64') throw new VerifyError('malformed', 'envelope fields');
  for (const k of ['alg', 'key_id', 'payload_b64', 'sig_b64']) {
    if (typeof env[k] !== 'string') throw new VerifyError('malformed', `envelope ${k} must be a string`);
  }
  if (env.alg !== 'ed25519') throw new VerifyError('unsupported_alg', env.alg);
  if (env.key_id !== (await keyId(trustedKeyHex))) throw new VerifyError('unknown_key', 'signed by another key');
  const payload = b64ToBytes(env.payload_b64);
  if (payload.length > MAX_PAYLOAD) throw new VerifyError('too_large', 'payload too large');
  const sig = b64ToBytes(env.sig_b64);
  const ok = await verifyEd25519(trustedKeyHex, concat(enc.encode(domain), payload), sig).catch(() => false);
  if (!ok) throw new VerifyError('bad_signature', 'signature does not verify');
  return payload;
}

/** Parse JSON and require the bytes to equal the canonical re-serialization. */
export function parseCanonical(payload) {
  const text = new TextDecoder('utf-8', { fatal: true }).decode(payload);
  let value;
  try {
    value = JSON.parse(text);
  } catch (e) {
    throw new VerifyError('malformed', `payload json: ${e.message}`);
  }
  if (JSON.stringify(value) !== text) throw new VerifyError('malformed', 'payload is not in canonical form');
  return value;
}

const HEX64 = /^[0-9a-f]{64}$/;
const OID = /^[0-9a-f]{40}$/;
const isHex64 = (v) => typeof v === 'string' && HEX64.test(v);
const isOid = (v) => typeof v === 'string' && OID.test(v);
const utf8Len = (s) => enc.encode(s).length;

/** Rust `text_ok`: non-empty, <= `max` UTF-8 bytes, no Cc control characters. */
export function textOk(s, max) {
  return typeof s === 'string' && s.length > 0 && s.isWellFormed() && utf8Len(s) <= max && !/[\u0000-\u001f\u007f-\u009f]/.test(s);
}

function need(cond, what) {
  if (!cond) throw new VerifyError('malformed', what);
}

function exactKeys(obj, keys, what) {
  need(obj && typeof obj === 'object' && !Array.isArray(obj), `${what} must be an object`);
  need(JSON.stringify(Object.keys(obj)) === JSON.stringify(keys), `${what} fields`);
}

function safeInt(v, what, min = 0) {
  need(Number.isSafeInteger(v) && v >= min && v <= MAX_SAFE, `${what} out of range`);
}

function sortedUnique(list) {
  for (let i = 1; i < list.length; i++) if (!(list[i - 1] < list[i])) return false;
  return true;
}

export const ARCHIVED_REF_PREFIXES = ['refs/heads/', 'refs/tags/', 'refs/pull/', 'refs/notes/'];

export function validRefName(name) {
  if (typeof name !== 'string' || name.length > 255) return false;
  // Archived namespaces (forge-core ARCHIVED_REF_PREFIXES): branches, tags,
  // pull-request heads and notes.
  const prefix = ARCHIVED_REF_PREFIXES.find((p) => name.startsWith(p));
  const rest = prefix === undefined ? null : name.slice(prefix.length);
  if (!rest) return false;
  if (/[^\x21-\x7e]/.test(name) || /[~^:?*[\\]/.test(name)) return false;
  if (name.includes('..') || name.includes('//') || name.includes('@{')) return false;
  if (name.endsWith('/') || name.endsWith('.')) return false;
  return rest.split('/').every((c) => c.length && !c.startsWith('.') && !c.endsWith('.lock'));
}

/** Same invariants as `Manifest::validate` (forge-core). */
export function validateManifest(m) {
  exactKeys(m, ['schema', 'archive_id', 'forge', 'epoch', 'version', 'prev', 'created_at', 'object_format', 'head', 'refs', 'segments'], 'manifest');
  need(m.schema === SCHEMA, 'unsupported schema');
  need(m.object_format === 'sha1', 'unsupported object_format');
  need(isHex64(m.archive_id), 'archive_id');
  exactKeys(m.forge, ['instance', 'repo_id', 'full_name', 'visibility'], 'forge');
  need(textOk(m.forge.instance, 128), 'forge.instance');
  need(textOk(m.forge.full_name, 200), 'forge.full_name');
  need(m.forge.visibility === 'public' || m.forge.visibility === 'private', 'visibility');
  safeInt(m.forge.repo_id, 'repo_id');
  need(m.epoch === 1, 'unsupported epoch');
  safeInt(m.version, 'version', 1);
  safeInt(m.created_at, 'created_at');
  if (m.prev === null) need(m.version === 1, 'prev mismatch');
  else {
    need(m.version > 1, 'prev mismatch');
    exactKeys(m.prev, ['sha256', 'autonomi'], 'prev');
    need(isHex64(m.prev.sha256) && (m.prev.autonomi === null || isHex64(m.prev.autonomi)), 'prev fields');
  }
  need(Array.isArray(m.refs) && m.refs.length <= 10000, 'too many refs');
  for (const r of m.refs) {
    exactKeys(r, ['name', 'oid'], 'ref');
    need(validRefName(r.name) && isOid(r.oid), `bad ref ${r.name}`);
  }
  need(sortedUnique(m.refs.map((r) => r.name)), 'refs not sorted');
  need(typeof m.head === 'string' && m.head.startsWith('refs/heads/') && validRefName(m.head), 'bad head');
  need(Array.isArray(m.segments) && m.segments.length <= 256, 'too many segments');
  need(sortedUnique(m.segments.map((s) => s.sha256).sort()), 'duplicate segment');
  for (const s of m.segments) {
    exactKeys(s, ['sha256', 'size', 'piece_size', 'pieces', 'tips', 'prerequisites', 'autonomi'], 'segment');
    need(isHex64(s.sha256), 'segment sha256');
    safeInt(s.size, 'segment.size', 1);
    need(s.size <= 64 * 1024 * 1024, 'segment.size out of range');
    need(s.piece_size === PIECE_SIZE, 'piece_size');
    need(Array.isArray(s.pieces) && s.pieces.length === Math.ceil(s.size / s.piece_size) && s.pieces.every(isHex64), 'piece count');
    need(Array.isArray(s.tips) && s.tips.every(isOid) && sortedUnique(s.tips), 'tips');
    need(Array.isArray(s.prerequisites) && s.prerequisites.every(isOid) && sortedUnique(s.prerequisites), 'prerequisites');
    const published = s.autonomi !== null;
    need(published === (m.forge.visibility === 'public') && (s.autonomi === null || isHex64(s.autonomi)), 'visibility mismatch');
  }
  return m;
}

/** Verify, strictly parse and validate a manifest envelope for `expectedArchive`. */
export async function openManifest(envelopeBytes, trustedKeyHex, expectedArchive) {
  const payload = await openPayload(envelopeBytes, trustedKeyHex, DOMAIN_MANIFEST);
  const manifest = validateManifest(parseCanonical(payload));
  if (manifest.archive_id !== expectedArchive) throw new VerifyError('wrong_archive', 'manifest is for another archive');
  return { manifest, payloadSha256: await sha256Hex(payload), keyId: await keyId(trustedKeyHex) };
}

/** Same typed schema as `TicketClaims` + `ticket::validate` (forge-core). */
export function validateTicket(t) {
  exactKeys(t, ['archive_id', 'segments', 'holder_pub', 'session', 'role', 'iat', 'exp'], 'ticket');
  need(isHex64(t.archive_id), 'ticket.archive_id');
  need(Array.isArray(t.segments) && t.segments.length >= 1 && t.segments.length <= 256 && t.segments.every(isHex64), 'ticket.segments');
  need(typeof t.holder_pub === 'string' && /^[0-9a-fA-F]{64}$/.test(t.holder_pub), 'ticket.holder_pub');
  need(typeof t.session === 'string' && t.session.isWellFormed() && utf8Len(t.session) <= 128, 'ticket.session');
  need(t.role === 'fetch' || t.role === 'seed', 'ticket.role');
  safeInt(t.iat, 'ticket.iat');
  safeInt(t.exp, 'ticket.exp');
  return t;
}

/** Verify a ticket for (archive, segment, holder) at unix time `now`. */
export async function verifyTicket(envelopeBytes, trustedKeyHex, now, archive, segment, holderPub) {
  let payload;
  try {
    payload = await openPayload(envelopeBytes, trustedKeyHex, DOMAIN_TICKET);
  } catch (e) {
    throw new VerifyError('bad_ticket', `ticket signature: ${e.message}`);
  }
  const t = parseCanonical(payload);
  validateTicket(t);
  if (!(t.exp > t.iat && t.exp - t.iat <= 120)) throw new VerifyError('bad_ticket', 'ticket lifetime');
  if (now > t.exp) throw new VerifyError('bad_ticket', 'ticket expired');
  if (t.iat > now + 5) throw new VerifyError('bad_ticket', 'ticket not yet valid');
  if (t.archive_id !== archive) throw new VerifyError('bad_ticket', 'ticket for another archive');
  if (!t.segments.includes(segment)) throw new VerifyError('bad_ticket', 'segment not covered by ticket');
  if (t.holder_pub !== holderPub) throw new VerifyError('bad_ticket', 'ticket holder mismatch');
  return t;
}

/** Freshness vs the last accepted state (rollback / equivocation / key change). */
export function checkFreshness(seen, offered) {
  if (!seen) return { ok: true, kind: 'first' };
  if (seen.keyId !== offered.keyId) return { ok: false, error: 'archive key changed' };
  if (offered.version < seen.version) return { ok: false, error: `stale manifest: seen v${seen.version}, got v${offered.version}` };
  if (offered.version === seen.version) {
    return offered.payloadSha256 === seen.payloadSha256 ? { ok: true, kind: 'same' } : { ok: false, error: `equivocation at v${offered.version}` };
  }
  return { ok: true, kind: 'advanced', skipped: offered.version - seen.version - 1 };
}

export function pieceLen(desc, index) {
  const start = index * desc.piece_size;
  if (!Number.isSafeInteger(index) || index < 0 || start >= desc.size) return null;
  return Math.min(desc.piece_size, desc.size - start);
}

export async function pieceOk(desc, index, bytes) {
  const len = pieceLen(desc, index);
  if (len === null || bytes.length !== len) return false;
  return (await sha256Hex(bytes)) === desc.pieces[index];
}
