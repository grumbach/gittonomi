// The browser verifier must accept and reject exactly what Rust does.
// Run: node --test web/tests/
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import {
  openManifest, verifyTicket, checkFreshness, pieceOk, sha256Hex, VerifyError,
} from '../verify.js';

const vectors = JSON.parse(await readFile(new URL('./vectors.json', import.meta.url), 'utf8'));

const caseBytes = (c) => new TextEncoder().encode(c.envelope_text ?? JSON.stringify(c.envelope));

for (const c of vectors.manifest_cases) {
  test(`manifest vector: ${c.name} -> ${c.expect}`, async () => {
    const bytes = caseBytes(c);
    const aid = c.archive_id ?? vectors.archive_id;
    if (c.expect === 'ok') {
      const opened = await openManifest(bytes, vectors.public_key, aid);
      assert.equal(opened.manifest.version, 2);
      assert.equal(opened.manifest.archive_id, vectors.archive_id);
      assert.match(opened.payloadSha256, /^[0-9a-f]{64}$/);
    } else {
      await assert.rejects(openManifest(bytes, vectors.public_key, aid), (e) => {
        assert.ok(e instanceof VerifyError, `${e}`);
        assert.equal(e.code, c.expect, `${c.name}: ${e.message}`);
        return true;
      });
    }
  });
}

test('ticket vector: valid, expired, wrong segment, wrong holder', async () => {
  const t = vectors.ticket;
  const bytes = new TextEncoder().encode(JSON.stringify(t.envelope));
  const claims = await verifyTicket(bytes, vectors.public_key, t.now_ok, vectors.archive_id, t.segment, t.holder_pub);
  assert.equal(claims.role, 'seed');
  await assert.rejects(verifyTicket(bytes, vectors.public_key, t.now_expired, vectors.archive_id, t.segment, t.holder_pub), /expired/);
  await assert.rejects(verifyTicket(bytes, vectors.public_key, t.now_ok, vectors.archive_id, '00'.repeat(32), t.holder_pub), /segment/);
  await assert.rejects(verifyTicket(bytes, vectors.public_key, t.now_ok, vectors.archive_id, t.segment, '33'.repeat(32)), /holder/);
});

for (const c of vectors.ticket_cases) {
  test(`ticket vector: ${c.name} -> ${c.expect}`, async () => {
    const t = vectors.ticket;
    const run = verifyTicket(caseBytes(c), vectors.public_key, t.now_ok, vectors.archive_id, t.segment, t.holder_pub);
    if (c.expect === 'ok') assert.equal((await run).role, 'seed');
    else await assert.rejects(run, (e) => e instanceof VerifyError);
  });
}

test('freshness: rollback, equivocation, key change, advance', () => {
  const seen = { keyId: 'k', version: 3, payloadSha256: 'a' };
  assert.equal(checkFreshness(null, seen).ok, true);
  assert.equal(checkFreshness(seen, { keyId: 'k', version: 3, payloadSha256: 'a' }).kind, 'same');
  assert.equal(checkFreshness(seen, { keyId: 'k', version: 5, payloadSha256: 'c' }).kind, 'advanced');
  assert.match(checkFreshness(seen, { keyId: 'k', version: 2, payloadSha256: 'b' }).error, /stale/);
  assert.match(checkFreshness(seen, { keyId: 'k', version: 3, payloadSha256: 'b' }).error, /equivocation/);
  assert.match(checkFreshness(seen, { keyId: 'x', version: 4, payloadSha256: 'b' }).error, /key changed/);
});

test('pieces: hash and length checked against the signed descriptor', async () => {
  const bytes = new Uint8Array(70_000).fill(3);
  const desc = JSON.parse(new TextDecoder().decode(
    Uint8Array.from(atob(vectors.manifest_cases[0].envelope.payload_b64), (ch) => ch.charCodeAt(0)))).segments[0];
  assert.equal(await sha256Hex(bytes), desc.sha256);
  assert.equal(await pieceOk(desc, 0, bytes.subarray(0, 65536)), true);
  assert.equal(await pieceOk(desc, 1, bytes.subarray(65536)), true);
  const bad = bytes.slice(65536);
  bad[0] ^= 1;
  assert.equal(await pieceOk(desc, 1, bad), false);
  assert.equal(await pieceOk(desc, 1, bytes.subarray(65536, 69999)), false, 'short piece');
  assert.equal(await pieceOk(desc, 2, bytes.subarray(0, 10)), false, 'out of range');
});

test('a correctly signed manifest near the limits (10,000 refs, 20,000 tips, megabytes of base64) opens', async () => {
  const { bytesToB64, keyId, b64ToBytes, DOMAIN_MANIFEST } = await import('../verify.js');
  const ok = vectors.manifest_cases.find((c) => c.expect === 'ok');
  const env = ok.envelope ?? JSON.parse(ok.envelope_text);
  const m = JSON.parse(new TextDecoder().decode(b64ToBytes(env.payload_b64)));
  const oid = (k) => k.toString(16).padStart(40, '0');
  const refs = [...m.refs];
  for (let k = 0; refs.length < 10_000; k++) refs.push({ name: `refs/heads/z${String(k).padStart(5, '0')}`, oid: m.refs[0].oid });
  refs.sort((a, b) => (a.name < b.name ? -1 : a.name > b.name ? 1 : 0));
  m.refs = refs;
  const seg = m.segments[0];
  seg.tips = [...new Set([...seg.tips, ...Array.from({ length: 20_000 }, (_, k) => oid(k + 1))])].sort();
  const payload = new TextEncoder().encode(JSON.stringify(m));
  const kp = await crypto.subtle.generateKey({ name: 'Ed25519' }, true, ['sign', 'verify']);
  const pub = Array.from(new Uint8Array(await crypto.subtle.exportKey('raw', kp.publicKey)), (b) => b.toString(16).padStart(2, '0')).join('');
  const domain = new TextEncoder().encode(DOMAIN_MANIFEST);
  const msg = new Uint8Array(domain.length + payload.length);
  msg.set(domain);
  msg.set(payload, domain.length);
  const sig = new Uint8Array(await crypto.subtle.sign({ name: 'Ed25519' }, kp.privateKey, msg));
  const envelope = JSON.stringify({ payload_b64: bytesToB64(payload), alg: 'ed25519', key_id: await keyId(pub), sig_b64: bytesToB64(sig) });
  assert.ok(payload.length > 1_000_000, `${payload.length} bytes of payload`);
  const opened = await openManifest(new TextEncoder().encode(envelope), pub, m.archive_id);
  assert.equal(opened.manifest.refs.length, 10_000);
});

test('the base64 check takes no regexp stack, and still refuses what is not padded standard base64', async () => {
  const { b64ToBytes, bytesToB64 } = await import('../verify.js');
  const big = bytesToB64(new Uint8Array(6_000_000).fill(7));
  assert.equal(b64ToBytes(big).length, 6_000_000);
  for (const bad of ['abc', 'ab=c', 'a===', '====', 'ab-_', 'ab\n=', 'YQ']) assert.throws(() => b64ToBytes(bad), /base64/, bad);
  assert.equal(b64ToBytes('YQ==').length, 1);
  assert.throws(() => b64ToBytes('YR=='), /non-canonical/);
  assert.equal(b64ToBytes('').length, 0);
});
