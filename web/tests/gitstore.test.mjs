// The in-browser inflater and Git store against Node's zlib and real git.
// Run: node --test web/tests/*.test.mjs (git must be installed).
import { test } from 'node:test';
import assert from 'node:assert/strict';
import zlib from 'node:zlib';
import { execFileSync } from 'node:child_process';
import { mkdirSync, writeFileSync, readFileSync } from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { inflateZlib, InflateError } from '../inflate.js';
import { GitStore, parseBundle, objectId, LIMITS } from '../gitstore.js';
import { createHash } from 'node:crypto';
import { scratchDir } from '../../tests/lib/scratch.mjs';

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', '..');

function pseudoRandom(n, seed) {
  const out = new Uint8Array(n);
  let x = seed >>> 0;
  for (let i = 0; i < n; i++) {
    x ^= x << 13;
    x ^= x >>> 17;
    x ^= x << 5;
    out[i] = x & 0xff;
  }
  return out;
}

test('inflate matches zlib for stored, fixed and dynamic blocks', () => {
  const text = new TextEncoder().encode('Autonomi archive '.repeat(5000));
  const cases = [new Uint8Array(0), new TextEncoder().encode('hi'), text, pseudoRandom(200_000, 7)];
  for (const data of cases) {
    for (const level of [0, 1, 6, 9]) {
      const z = new Uint8Array(zlib.deflateSync(data, { level }));
      const { data: out, end } = inflateZlib(z, 0, data.length);
      assert.deepEqual(out, data);
      assert.equal(end, z.length, 'reports exactly the bytes used');
    }
  }
});

test('inflate walks back-to-back streams (as in a pack) and checks Adler-32', () => {
  const a = new Uint8Array(zlib.deflateSync(Buffer.from('first object')));
  const b = new Uint8Array(zlib.deflateSync(Buffer.from('second object, longer')));
  const both = new Uint8Array([...a, ...b]);
  const one = inflateZlib(both, 0, 12);
  const two = inflateZlib(both, one.end, 21);
  assert.equal(new TextDecoder().decode(two.data), 'second object, longer');
  const bad = a.slice();
  bad[bad.length - 1] ^= 1;
  assert.throws(() => inflateZlib(bad, 0, 12), InflateError);
  assert.throws(() => inflateZlib(a, 0, 11), /larger than declared|expected/);
});

function repoDir(label) {
  return scratchDir(`js-${label}`);
}

function git(cwd, args, t = 0) {
  return execFileSync('git', args, {
    cwd,
    env: { ...process.env, GIT_AUTHOR_NAME: 'Ada', GIT_AUTHOR_EMAIL: 'ada@x.invalid', GIT_COMMITTER_NAME: 'Ada', GIT_COMMITTER_EMAIL: 'ada@x.invalid', GIT_AUTHOR_DATE: `@${1700000000 + t} +0000`, GIT_COMMITTER_DATE: `@${1700000000 + t} +0000`, GIT_CONFIG_GLOBAL: '/dev/null', GIT_CONFIG_NOSYSTEM: '1' },
  });
}

function commitFile(dir, rel, content, t, msg) {
  mkdirSync(path.dirname(path.join(dir, rel)), { recursive: true });
  writeFileSync(path.join(dir, rel), content);
  git(dir, ['add', '--', rel]);
  git(dir, ['commit', '-q', '-m', msg], t);
}

function buildRepo() {
  const dir = repoDir('gitstore');
  git(dir, ['init', '-q', '-b', 'main']);
  const big = Array.from({ length: 400 }, (_, i) => `line ${i}: the quick brown fox ${i % 7}`).join('\n');
  commitFile(dir, 'README.md', '# Store test\n\nHello.\n', 0, 'init');
  commitFile(dir, 'src/big.txt', `${big}\n`, 10, 'add big');
  commitFile(dir, 'bin/blob.bin', Buffer.from(pseudoRandom(70_000, 3)), 20, 'add binary');
  git(dir, ['tag', '-a', 'v1', '-m', 'release 1'], 25);
  git(dir, ['branch', 'base']);
  commitFile(dir, 'src/big.txt', `${big.replace('line 200', 'LINE 200')}\n`, 30, 'edit big (delta)');
  commitFile(dir, 'docs/a/b/deep.md', 'deep\n', 40, 'deep path');
  git(dir, ['checkout', '-q', '-b', 'feature']);
  commitFile(dir, 'feature.txt', 'f\n', 50, 'feature');
  git(dir, ['checkout', '-q', 'main']);
  return dir;
}

function gitObjects(dir) {
  const out = git(dir, ['cat-file', '--batch-all-objects', '--batch-check=%(objectname) %(objecttype) %(objectsize)']).toString().trim().split('\n');
  return out.map((l) => {
    const [oid, type, size] = l.split(' ');
    return { oid, type, size: Number(size) };
  });
}

test('a full bundle unpacks to exactly git\'s objects, with history and trees', async () => {
  const dir = buildRepo();
  git(dir, ['bundle', 'create', '-q', 'full.bundle', '--all']);
  const bytes = new Uint8Array(readFileSync(path.join(dir, 'full.bundle')));
  const store = new GitStore();
  const { refs } = await store.addBundle(bytes);
  assert.ok(refs.some((r) => r.name === 'refs/heads/main'));
  for (const o of gitObjects(dir)) {
    assert.ok(store.has(o.oid), `missing ${o.type} ${o.oid}`);
    assert.equal(store.get(o.oid).type, o.type);
    assert.equal(store.get(o.oid).data.length, o.size);
  }
  const main = git(dir, ['rev-parse', 'main']).toString().trim();
  assert.deepEqual(store.log(main).map((c) => c.message.trim()), git(dir, ['log', '--format=%s', 'main']).toString().trim().split('\n'));
  assert.deepEqual(store.list(main, '').map((e) => e.name), ['bin', 'docs', 'src', 'README.md']);
  assert.equal(new TextDecoder().decode(store.blob(store.lookup(main, 'docs/a/b/deep.md').oid)), 'deep\n');
  assert.equal(store.peel(git(dir, ['rev-parse', 'v1']).toString().trim()), git(dir, ['rev-parse', 'v1^{commit}']).toString().trim());
  const last = store.lastCommits(main, 'src', ['big.txt']);
  assert.equal(last.get('big.txt').message.trim(), 'edit big (delta)');
  assert.equal(store.count(main), 5);
  assert.deepEqual(store.findPaths(main, 'deep.md').paths, ['docs/a/b/deep.md']);
});

test('thin incremental bundles need their prerequisites (as segments do)', async () => {
  const dir = buildRepo();
  git(dir, ['bundle', 'create', '-q', 'a.bundle', 'base']);
  git(dir, ['bundle', 'create', '-q', 'b.bundle', 'base..main', 'base..feature']);
  const a = new Uint8Array(readFileSync(path.join(dir, 'a.bundle')));
  const b = new Uint8Array(readFileSync(path.join(dir, 'b.bundle')));
  assert.ok(parseBundle(b).prerequisites.length > 0, 'b is incremental');
  await assert.rejects(new GitStore().addBundle(b), /prerequisite/);
  const store = new GitStore();
  await store.addBundle(a);
  const stats = await store.addBundle(b);
  assert.ok(stats.refDeltasFromEarlierSegments > 0, `a delta against an earlier segment was resolved: ${JSON.stringify(stats)}`);
  const reachable = git(dir, ['rev-list', '--objects', 'base', 'main', 'feature']).toString().trim().split('\n').map((l) => l.slice(0, 40));
  for (const oid of reachable) assert.ok(store.has(oid), `missing ${oid}`);
  const big = store.lookup(git(dir, ['rev-parse', 'main']).toString().trim(), 'src/big.txt');
  assert.match(new TextDecoder().decode(store.blob(big.oid)), /LINE 200/);
});

/** Recompute a pack's SHA-1 trailer after editing it. */
function resealPack(bundle) {
  const { pack } = parseBundle(bundle);
  const start = bundle.length - pack.length;
  const body = bundle.subarray(start, bundle.length - 20);
  bundle.set(createHash('sha1').update(body).digest(), bundle.length - 20);
  return bundle;
}

function packOf(entries) {
  // entries: [{ type, declaredSize, payload(zlib bytes) }]
  const parts = [Buffer.from('PACK'), Buffer.from([0, 0, 0, 2]), Buffer.alloc(4)];
  parts[2].writeUInt32BE(entries.length);
  for (const e of entries) {
    let size = e.declaredSize;
    const head = [(e.type << 4) | (size & 15) | (size > 15 ? 0x80 : 0)];
    size = Math.floor(size / 16);
    while (size > 0) {
      head.push((size & 0x7f) | (size > 0x7f ? 0x80 : 0));
      size = Math.floor(size / 128);
    }
    parts.push(Buffer.from(head), e.payload);
  }
  const body = Buffer.concat(parts);
  return new Uint8Array(Buffer.concat([body, createHash('sha1').update(body).digest()]));
}

test('tampered objects are refused even when the pack checksum is repaired', async () => {
  const dir = buildRepo();
  git(dir, ['bundle', 'create', '-q', 'full.bundle', '--all']);
  const bytes = new Uint8Array(readFileSync(path.join(dir, 'full.bundle')));
  const outer = bytes.slice();
  outer[outer.length - 100] ^= 0xff;
  await assert.rejects(new GitStore().addBundle(outer), /pack checksum mismatch/);
  // Flip a byte inside the compressed data, then repair the pack checksum: the
  // deflate decoder / Adler-32 / object-id checks must catch it.
  const inner = bytes.slice();
  inner[inner.length - 2000] ^= 0x10;
  resealPack(inner);
  await assert.rejects(new GitStore().addBundle(inner), /Adler|Huffman|distance|inflat|stored|delta|bundle tip|block|symbol|lengths|expected/i);
  assert.equal(await objectId('blob', new TextEncoder().encode('hello\n')), 'ce013625030ba8dba906f756967f9e9ca394464a');
});

test('sizes declared by a crafted pack are refused before anything is allocated', async () => {
  // One blob entry that claims 1 GiB, followed by an (empty) zlib stream.
  const huge = packOf([{ type: 3, declaredSize: 1 << 30, payload: zlib.deflateSync(Buffer.alloc(0)) }]);
  const store = new GitStore();
  await assert.rejects(store.addPack(huge), /over the .*-byte limit/);
  assert.equal(store.bytes, 0, 'nothing reserved');
  // Many small objects beyond the cumulative budget.
  const small = { ...LIMITS, total: 10_000 };
  const blobs = packOf(Array.from({ length: 5 }, (_, i) => ({ type: 3, declaredSize: 4000, payload: zlib.deflateSync(Buffer.alloc(4000, i)) })));
  await assert.rejects(new GitStore(small).addPack(blobs), /memory budget/);
  // An object count beyond the limit is refused from the header.
  const header = packOf([]);
  new DataView(header.buffer).setUint32(8, LIMITS.objects + 1);
  await assert.rejects(new GitStore().addPack(resealRaw(header)), /declares/);
});

function resealRaw(pack) {
  const body = pack.subarray(0, pack.length - 20);
  pack.set(createHash('sha1').update(body).digest(), pack.length - 20);
  return pack;
}

/**
 * A pack from entries: { blob: bytes }, { deltaOf: index, delta: bytes } (offset
 * delta) or { refTo: hex oid, delta: bytes } (reference delta).
 */
function packWithDeltas(entries) {
  const out = [Buffer.from('PACK'), Buffer.from([0, 0, 0, 2]), Buffer.alloc(4)];
  out[2].writeUInt32BE(entries.length);
  const offsets = [];
  let pos = 12;
  const header = (type, size) => {
    const h = [(type << 4) | (size & 15) | (size > 15 ? 0x80 : 0)];
    let rest = Math.floor(size / 16);
    while (rest > 0) {
      h.push((rest & 0x7f) | (rest > 0x7f ? 0x80 : 0));
      rest = Math.floor(rest / 128);
    }
    return Buffer.from(h);
  };
  for (const e of entries) {
    offsets.push(pos);
    let chunk;
    if (e.blob) {
      chunk = Buffer.concat([header(3, e.blob.length), zlib.deflateSync(e.blob)]);
    } else if (e.refTo) {
      chunk = Buffer.concat([header(7, e.delta.length), Buffer.from(e.refTo, 'hex'), zlib.deflateSync(e.delta)]);
    } else {
      let back = pos - offsets[e.deltaOf];
      const ofs = [back & 127];
      while ((back = Math.floor(back / 128))) {
        back -= 1;
        ofs.unshift(128 | (back & 127));
      }
      chunk = Buffer.concat([header(6, e.delta.length), Buffer.from(ofs), zlib.deflateSync(e.delta)]);
    }
    out.push(chunk);
    pos += chunk.length;
  }
  const body = Buffer.concat(out);
  return new Uint8Array(Buffer.concat([body, createHash('sha1').update(body).digest()]));
}

// Delta: copy 4096 bytes from offset 0 of a 4096-byte base.
const COPY_4K = Buffer.from([0x80, 0x20, 0x80, 0x20, 0xa0, 0x10]);

test('duplicate delta results keep their reservation while their buffers live', async () => {
  const base = Buffer.alloc(4096, 7);
  const entries = [{ blob: base }, ...Array.from({ length: 100 }, () => ({ deltaOf: 0, delta: COPY_4K }))];
  const store = new GitStore({ ...LIMITS, total: 12 * 1024 });
  await assert.rejects(store.addPack(packWithDeltas(entries)), /memory budget/);
  // Within a large enough budget it unpacks to one blob, and the budget then
  // counts exactly what is held.
  const roomy = new GitStore();
  await roomy.addBundle(new Uint8Array([...Buffer.from('# v2 git bundle\n\n'), ...packWithDeltas(entries.slice(0, 3))]));
  assert.equal(roomy.objects.size, 1);
  assert.equal(roomy.bytes, 4096);
});

test('delta chains deeper than the limit are refused (delta work is bounded)', async () => {
  const entries = [{ blob: Buffer.alloc(4096, 1) }];
  for (let i = 1; i <= 100; i++) entries.push({ deltaOf: i - 1, delta: COPY_4K });
  await assert.rejects(new GitStore().addPack(packWithDeltas(entries)), /delta chain deeper than 64/);
  const ok = [{ blob: Buffer.alloc(4096, 1) }];
  for (let i = 1; i <= 10; i++) ok.push({ deltaOf: i - 1, delta: COPY_4K });
  const stats = await new GitStore().addPack(packWithDeltas(ok));
  assert.equal(stats.maxDepth, 10);
});

test('reference deltas against earlier segments resolve in linear work', async () => {
  // An earlier segment holds a 16-byte base; this pack holds N reference deltas
  // to it, each producing a distinct 4-byte blob (found in review: each delta used
  // to scan every entry of the pack, twice).
  const base = Buffer.alloc(16, 9);
  const store = new GitStore();
  await store.addPack(packWithDeltas([{ blob: base }]));
  const baseOid = await objectId('blob', base);
  const N = 20_000;
  const entries = Array.from({ length: N }, (_, i) => {
    const delta = Buffer.from([16, 4, 4, 0, 0, 0, 0]);
    delta.writeUInt32BE(i, 3);
    return { refTo: baseOid, delta };
  });
  const pack = packWithDeltas(entries);
  // Count the elements every linear array search in the run could visit.
  const searches = ['find', 'findIndex', 'some', 'every', 'filter', 'includes', 'indexOf'];
  const real = Object.fromEntries(searches.map((m) => [m, Array.prototype[m]]));
  let scanned = 0;
  for (const m of searches) {
    Array.prototype[m] = function (...args) {
      scanned += this.length;
      return real[m].apply(this, args);
    };
  }
  let stats;
  try {
    stats = await store.addPack(pack);
  } finally {
    for (const m of searches) Array.prototype[m] = real[m];
  }
  assert.equal(stats.refDeltas, N);
  assert.equal(stats.refDeltasFromEarlierSegments, N);
  assert.equal(stats.maxDepth, 1);
  assert.equal(store.objects.size, N + 1);
  assert.ok(scanned < 4 * N, `array searches visited ${scanned} elements for ${N} deltas`);
});

test('reference delta chains inside one pack keep their depth and are bounded', async () => {
  const base = Buffer.alloc(16, 0xff); // link i differs in its first byte (i <= 70)
  const baseOid = await objectId('blob', base);
  // A chain base <- d1 <- d2 ..., listed in reverse so each pass resolves one link.
  const chain = [];
  let prev = baseOid;
  let prevData = base;
  for (let i = 1; i <= 70; i++) {
    const data = Buffer.from(prevData);
    data.writeUInt8(i, 0);
    // Insert all 16 bytes literally: a valid delta whose base is the previous link.
    const delta = Buffer.concat([Buffer.from([16, 16, 16]), data]);
    chain.push({ refTo: prev, delta });
    prev = await objectId('blob', data);
    prevData = data;
  }
  const ok = [{ blob: base }, ...chain.slice(0, 10).reverse()];
  const stats = await new GitStore().addPack(packWithDeltas(ok));
  assert.equal(stats.maxDepth, 10);
  assert.equal(stats.refDeltasFromEarlierSegments, 0);
  const deep = [{ blob: base }, ...chain.reverse()];
  await assert.rejects(new GitStore().addPack(packWithDeltas(deep)), /delta chain(s)? deeper than/);
});

test('a forked store is isolated from imports into the fork', async () => {
  const dir = buildRepo();
  git(dir, ['bundle', 'create', '-q', 'a.bundle', 'base']);
  git(dir, ['bundle', 'create', '-q', 'b.bundle', 'base..main']);
  const shown = new GitStore();
  await shown.addBundle(new Uint8Array(readFileSync(path.join(dir, 'a.bundle'))));
  const before = shown.objects.size;
  const next = shown.fork();
  await next.addBundle(new Uint8Array(readFileSync(path.join(dir, 'b.bundle'))));
  const mainTip = git(dir, ['rev-parse', 'main']).toString().trim();
  assert.ok(next.has(mainTip));
  assert.equal(shown.has(mainTip), false, 'the shown snapshot did not gain the newer commit');
  assert.equal(shown.objects.size, before);
});

test('peel follows tag chains of any length (40 nested annotated tags)', async () => {
  const dir = buildRepo();
  const env = { ...process.env, GIT_COMMITTER_NAME: 't', GIT_COMMITTER_EMAIL: 't@example.invalid' };
  let cur = git(dir, ['rev-parse', 'main']).toString().trim();
  let kind = 'commit';
  for (let i = 0; i < 40; i++) {
    const text = `object ${cur}\ntype ${kind}\ntag t${i}\ntagger t <t@example.invalid> 1700000000 +0000\n\nlevel ${i}\n`;
    cur = execFileSync('git', ['-C', dir, 'mktag'], { input: text, env }).toString().trim();
    kind = 'tag';
  }
  git(dir, ['update-ref', 'refs/tags/deep', cur]);
  git(dir, ['bundle', 'create', '-q', 'deep.bundle', '--all']);
  const store = new GitStore();
  await store.addBundle(new Uint8Array(readFileSync(path.join(dir, 'deep.bundle'))));
  assert.equal(store.peel(cur), git(dir, ['rev-parse', 'main']).toString().trim());
});

test('a commit changing only a file mode touches it (history and last commits)', () => {
  const X = 'a'.repeat(40);
  const commits = {
    c1: { oid: 'c1', parents: [], tree: 't1' },
    c2: { oid: 'c2', parents: ['c1'], tree: 't2' },
  };
  const trees = {
    t1: [{ name: 'run.sh', mode: '100644', kind: 'file', oid: X }],
    t2: [{ name: 'run.sh', mode: '100755', kind: 'file', oid: X }],
  };
  const changed = parsedStore(commits, trees);
  assert.equal(changed.touches(commits.c2, 'run.sh'), true, 'mode alone');
  assert.equal(changed.lastCommits('c2', '', ['run.sh']).get('run.sh').oid, 'c2');
  const same = parsedStore(commits, { ...trees, t2: trees.t1 });
  assert.equal(same.touches(commits.c2, 'run.sh'), false, 'nothing changed');
});

// A store of parsed objects (commits and trees as gitstore.js gives them),
// without packs: enough for the directory helpers.
function parsedStore(commits, trees) {
  const s = new GitStore();
  for (const [oid, c] of Object.entries(commits)) s.objects.set(oid, { type: 'commit', data: new Uint8Array(), parsed: c });
  for (const [oid, t] of Object.entries(trees)) s.objects.set(oid, { type: 'tree', data: new Uint8Array(), parsed: t });
  return s;
}

test('a directory of 100,000 names: one page of history in well under a second, no search per name', () => {
  const X = 'a'.repeat(40);
  const names = Array.from({ length: 100_000 }, (_, i) => ({ name: `f${i}`, mode: '100644', kind: 'file', oid: X }));
  const s = parsedStore({ c1: { oid: 'c1', parents: [], tree: 'root', committer: { time: 1 } } }, { root: names });
  const started = Date.now();
  const listed = s.list('c1', '');
  const page = listed.slice(0, 1_000).map((x) => x.name);
  const last = s.lastCommits('c1', '', page);
  assert.equal(listed.length, 100_000);
  assert.equal([...last.values()].filter((c) => c?.oid === 'c1').length, 1_000);
  assert.ok(Date.now() - started < 3_000, `${Date.now() - started} ms`);
});

test('file history: an unchanged directory is skipped; each name gets the newest commit changing it', () => {
  const [X, Y] = ['a'.repeat(40), 'b'.repeat(40)];
  const commits = {
    c1: { oid: 'c1', parents: [], tree: 't1', committer: { time: 1 } },
    c2: { oid: 'c2', parents: ['c1'], tree: 't2', committer: { time: 2 } },
    c3: { oid: 'c3', parents: ['c2'], tree: 't3', committer: { time: 3 } },
  };
  const trees = {
    d1: [{ name: 'a', mode: '100644', kind: 'file', oid: X }, { name: 'b', mode: '100644', kind: 'file', oid: X }],
    d2: [{ name: 'a', mode: '100755', kind: 'file', oid: X }, { name: 'b', mode: '100644', kind: 'file', oid: X }],
    t1: [{ name: 'd', mode: '40000', kind: 'dir', oid: 'd1' }],
    t2: [{ name: 'd', mode: '40000', kind: 'dir', oid: 'd2' }],
    // c3 changes only another file: d is the same tree.
    t3: [{ name: 'd', mode: '40000', kind: 'dir', oid: 'd2' }, { name: 'z', mode: '100644', kind: 'file', oid: Y }],
  };
  const last = parsedStore(commits, trees).lastCommits('c3', 'd', ['a', 'b']);
  assert.deepEqual([last.get('a').oid, last.get('b').oid], ['c2', 'c1']);
});

test('Go to file finds a match past the first 5,000 paths, and says when a search stopped early', () => {
  const X = 'a'.repeat(40);
  const names = Array.from({ length: 20_000 }, (_, i) => ({ name: `f${i}.txt`, mode: '100644', kind: 'file', oid: X }));
  const s = parsedStore({ c1: { oid: 'c1', parents: [], tree: 'root', committer: { time: 1 } } }, { root: names });
  const found = s.findPaths('c1', 'f19999.txt');
  assert.deepEqual([found.paths, found.complete], [['f19999.txt'], true]);
  const none = s.findPaths('c1', 'nothing');
  assert.deepEqual([none.paths.length, none.complete], [0, true]);
  const cut = s.findPaths('c1', 'nothing', { names: 1_000 });
  assert.deepEqual([cut.paths.length, cut.complete], [0, false], 'stopped: not a "no match"');
});

test('a merge of 30,000 parents: counted, logged and searched for last commits quickly', () => {
  const n = 30_000;
  const commits = { m: { oid: 'm', parents: [], tree: 'empty', committer: { time: n + 1 } } };
  for (let i = 0; i < n; i++) {
    commits[`p${i}`] = { oid: `p${i}`, parents: [], tree: 'empty', committer: { time: i } };
    commits.m.parents.push(`p${i}`);
  }
  const s = parsedStore(commits, { empty: [] });
  const started = Date.now();
  assert.equal(s.count('m'), n + 1);
  assert.equal(s.count('m'), n + 1, 'kept');
  const log = s.log('m', { limit: 3 });
  assert.deepEqual(log.map((c) => c.oid), ['m', `p${n - 1}`, `p${n - 2}`], 'newest first');
  assert.equal(s.log('m').length, n + 1);
  assert.equal(s.lastCommits('m', '', []).size, 0);
  assert.ok(Date.now() - started < 3_000, `${Date.now() - started} ms`);
});

test('equal commit times keep the order commits were reached (as the sorted list did)', () => {
  const commits = {
    m: { oid: 'm', parents: ['a', 'b', 'c'], tree: 'empty', committer: { time: 5 } },
    a: { oid: 'a', parents: [], tree: 'empty', committer: { time: 1 } },
    b: { oid: 'b', parents: [], tree: 'empty', committer: { time: 1 } },
    c: { oid: 'c', parents: [], tree: 'empty', committer: { time: 1 } },
  };
  assert.deepEqual(parsedStore(commits, { empty: [] }).log('m').map((c) => c.oid), ['m', 'a', 'b', 'c']);
});

test('a tree 6,000 levels deep: Go to file stops and says so, never overflows the stack', () => {
  const trees = {};
  for (let k = 0; k < 6_000; k++) trees[`t${k}`] = [{ name: 'd', mode: '40000', kind: 'dir', oid: `t${k + 1}` }];
  trees.t6000 = [{ name: 'deep.txt', mode: '100644', kind: 'file', oid: 'a'.repeat(40) }];
  const s = parsedStore({ c1: { oid: 'c1', parents: [], tree: 't0', committer: { time: 1 } } }, trees);
  const found = s.findPaths('c1', 'deep');
  assert.deepEqual([found.paths.length, found.complete], [0, false]);
});

test('a search stopped early says so even beside its matches', async () => {
  const { searchNote } = await import('../ui.js');
  const X = 'a'.repeat(40);
  const names = Array.from({ length: 3_000 }, (_, i) => ({ name: `f${i}.txt`, mode: '100644', kind: 'file', oid: X }));
  const s = parsedStore({ c1: { oid: 'c1', parents: [], tree: 'root', committer: { time: 1 } } }, { root: names });
  const cut = s.findPaths('c1', 'f', { limit: 12, names: 5 });
  assert.equal(cut.complete, false);
  assert.ok(cut.paths.length > 0, 'some matches');
  assert.match(searchNote(cut), /Only part of this tree was searched/);
  assert.equal(searchNote({ paths: [], complete: true }), '');
});

// Real tree bytes ("<mode> <name>\0<20-byte id>" per entry), names as raw bytes.
function treeBytes(entries) {
  const parts = [];
  for (const [mode, nameBytes, oid] of entries) {
    parts.push(Buffer.from(`${mode} `), Buffer.from(nameBytes), Buffer.from([0]), Buffer.from(oid, 'hex'));
  }
  return new Uint8Array(Buffer.concat(parts));
}

test('names differing only by a leading byte-order mark, or by bytes that are not UTF-8, stay distinct', async () => {
  const { diffTrees, shownName } = await import('../ui.js');
  const { linkable } = await import('../gitstore.js');
  const [X, Y, Z] = ['a'.repeat(40), 'b'.repeat(40), 'c'.repeat(40)];
  const plain = Buffer.from('a.txt');
  const bom = Buffer.concat([Buffer.from([0xef, 0xbb, 0xbf]), plain]);
  const bad1 = Buffer.from([0x62, 0xff]);
  const bad2 = Buffer.from([0x62, 0xfe]);
  const s = new GitStore();
  s.objects.set('t1', { type: 'tree', data: treeBytes([['100644', plain, X], ['100644', bom, Z], ['100644', bad1, Z], ['100644', bad2, Z]]) });
  s.objects.set('t2', { type: 'tree', data: treeBytes([['100644', plain, Y], ['100644', bom, Z], ['100644', bad1, Z], ['100644', bad2, Z]]) });
  s.objects.set('c2', { type: 'commit', data: new Uint8Array(), parsed: { oid: 'c2', parents: [], tree: 't2', committer: { time: 1 } } });
  const names = s.tree('t2').map((t) => t.name);
  assert.equal(new Set(names).size, 4, 'four entries, four names');
  assert.ok(names.includes('﻿a.txt'), 'the mark is kept');
  // Only the plain file changed, and it is the one found by its name.
  const d = diffTrees(s, 't1', 't2');
  assert.deepEqual(d.files.map((f) => f.path), ['a.txt']);
  assert.equal(s.lookup('c2', 'a.txt').oid, Y);
  assert.equal(s.lookup('c2', '﻿a.txt').oid, Z);
  const bad = s.tree('t2').filter((t) => t.invalidName);
  assert.equal(bad.length, 2);
  assert.ok(bad.every((t) => !linkable(t.name)));
  assert.deepEqual(bad.map((t) => shownName(t.name)).sort(), ['b\\xFE', 'b\\xFF']);
  assert.ok(linkable('﻿a.txt') && linkable('a\u{1F600}.txt'));
});

test('4,000 tags into one 4,000-tag chain: each tag object read once in all, failures kept too', () => {
  const s = new GitStore();
  const id = (k) => k.toString(16).padStart(40, '0');
  const C = 'c'.repeat(40);
  s.objects.set(C, { type: 'commit', data: new Uint8Array(), parsed: { oid: C, parents: [], tree: 'empty', committer: { time: 1 } } });
  for (let k = 0; k < 4_000; k++) {
    const next = k === 3_999 ? C : id(k + 1);
    s.objects.set(id(k), { type: 'tag', data: new TextEncoder().encode(`object ${next}\ntype tag\ntag t${k}\n\nm\n`) });
  }
  let reads = 0;
  const get = s.get.bind(s);
  s.get = (oid) => {
    reads += 1;
    return get(oid);
  };
  const started = Date.now();
  for (let k = 0; k < 4_000; k++) assert.equal(s.peel(id(k)), C);
  assert.ok(reads < 20_000, `${reads} reads`);
  assert.ok(Date.now() - started < 2_000, `${Date.now() - started} ms`);
  // A chain that fails fails the same way again, without re-reading it.
  const B = 'b'.repeat(40);
  s.objects.set(B, { type: 'blob', data: new Uint8Array() });
  s.objects.set('d'.repeat(40), { type: 'tag', data: new TextEncoder().encode(`object ${B}\ntype blob\n\n`) });
  assert.throws(() => s.peel('d'.repeat(40)), /does not lead to a commit/);
  assert.throws(() => s.peel('d'.repeat(40)), /does not lead to a commit/);
});

test('Go to file under a 128 KiB folder name: path characters are charged, the search stops and says so', () => {
  const X = 'a'.repeat(40);
  const files = Array.from({ length: 100_000 }, (_, i) => ({ name: `f${i}`, mode: '100644', kind: 'file', oid: X }));
  const s = parsedStore(
    { c1: { oid: 'c1', parents: [], tree: 'root', committer: { time: 1 } } },
    { root: [{ name: '&'.repeat(128 * 1024), mode: '40000', kind: 'dir', oid: 'wide' }], wide: files },
  );
  const started = Date.now();
  const found = s.findPaths('c1', 'nothing-matches');
  assert.ok(Date.now() - started < 2_000, `${Date.now() - started} ms`);
  assert.deepEqual([found.paths.length, found.complete], [0, false]);
});

test('a compaction replacing the shown segments is built afresh: importing it on top would double-count the budget', async () => {
  const { extendsShown, segmentsToKeep, piecesOf } = await import('../segments.js');
  const dir = buildRepo();
  git(dir, ['bundle', 'create', '-q', 'a.bundle', 'base']);
  git(dir, ['bundle', 'create', '-q', 'b.bundle', 'base..main', 'base..feature']);
  git(dir, ['bundle', 'create', '-q', 'all.bundle', '--all']);
  const read = (f) => new Uint8Array(readFileSync(path.join(dir, f)));
  // The incremental store, as the page built it.
  const shown = new GitStore();
  await shown.addBundle(read('a.bundle'));
  await shown.addBundle(read('b.bundle'));
  const held = shown.heldBytes();
  // A budget a cold load of the compacted list fits in, with little room beyond.
  const limits = { ...LIMITS, total: Math.ceil(held * 1.4) };
  const tight = new GitStore(limits);
  await tight.addBundle(read('a.bundle'));
  await tight.addBundle(read('b.bundle'));
  await assert.rejects(tight.fork().addBundle(read('all.bundle')), /memory budget/, 'on top: counted twice');
  const fresh = new GitStore(limits);
  await fresh.addBundle(read('all.bundle'));
  assert.ok(fresh.objects.size >= shown.objects.size, 'afresh: the same objects (and the tag), within the budget');
  // The page's decision: a list replacing shown segments is not an extension.
  assert.equal(extendsShown(['a', 'b'], ['a', 'b', 'c']), true);
  assert.equal(extendsShown(['a', 'b'], ['ab']), false);
  assert.equal(extendsShown([], ['a']), false);
  // What stays downloaded: the shown and the fetched versions' segments only.
  const keep = segmentsToKeep({ segments: [{ sha256: 'ab' }] }, { segments: [{ sha256: 'ab' }, { sha256: 'c' }] }, null);
  assert.deepEqual([...keep].sort(), ['ab', 'c']);
  // Verified pieces are views of the segment's buffer (one allocation).
  const whole = new Uint8Array([1, 2, 3, 4, 5]);
  const pieces = piecesOf(whole, [2, 3]);
  assert.ok(pieces.every((p) => p.buffer === whole.buffer));
  assert.deepEqual(pieces.map((p) => [...p]), [[1, 2], [3, 4, 5]]);
});

test('history searches under a 1 MiB folder name over 20,002 commits sharing one tree: the path is resolved once per tree', () => {
  const X = 'a'.repeat(40);
  const long = 'L'.repeat(1024 * 1024);
  const commits = {};
  for (let k = 0; k < 20_002; k++) commits[`c${k}`] = { oid: `c${k}`, parents: k ? [`c${k - 1}`] : [], tree: 'root', committer: { time: k } };
  const s = parsedStore(commits, {
    root: [{ name: long, mode: '40000', kind: 'dir', oid: 'dir' }],
    dir: [{ name: 'f', mode: '100644', kind: 'file', oid: X }],
  });
  const started = Date.now();
  const last = s.lastCommits('c20001', long, ['f']);
  const latest = s.log('c20001', { limit: 1, path: long, maxVisits: 20_000 });
  assert.ok(Date.now() - started < 1_500, `${Date.now() - started} ms`);
  // The first commit (which added it) lies past the 20,000 commits searched: said.
  assert.deepEqual([last.get('f'), last.complete], [null, false]);
  assert.deepEqual(latest, [], 'the folder never changes within the commits searched');
  // Within the budget, the answer: the commit that added it.
  const short = {};
  for (let k = 0; k < 100; k++) short[`c${k}`] = { oid: `c${k}`, parents: k ? [`c${k - 1}`] : [], tree: 'root', committer: { time: k } };
  const t = parsedStore(short, {
    root: [{ name: long, mode: '40000', kind: 'dir', oid: 'dir' }],
    dir: [{ name: 'f', mode: '100644', kind: 'file', oid: X }],
  });
  assert.equal(t.lastCommits('c99', long, ['f']).get('f').oid, 'c0');
  assert.equal(t.log('c99', { limit: 1, path: long })[0].oid, 'c0');
  const again = Date.now();
  s.log('c20001', { limit: 1, path: long, maxVisits: 20_000 });
  assert.ok(Date.now() - again < 50, 'kept');
});

test('a 4 MiB tree entry name that is not UTF-8 decodes in one linear pass, as the per-byte decoding did', async () => {
  const { decodeName } = await import('../gitstore.js');
  // The decoding this replaces (per byte, with a throwing decoder): the reference.
  const fatal = new TextDecoder('utf-8', { ignoreBOM: true, fatal: true });
  const reference = (bytes) => {
    let out = '';
    let i = 0;
    while (i < bytes.length) {
      const b = bytes[i];
      const len = b < 0x80 ? 1 : b >= 0xc2 && b <= 0xdf ? 2 : b >= 0xe0 && b <= 0xef ? 3 : b >= 0xf0 && b <= 0xf4 ? 4 : 0;
      let part = null;
      if (len && i + len <= bytes.length) {
        try {
          part = fatal.decode(bytes.subarray(i, i + len));
        } catch {
          part = null;
        }
      }
      if (part !== null) {
        out += part;
        i += len;
      } else {
        out += String.fromCharCode(0xdc00 + b);
        i += 1;
      }
    }
    return out;
  };
  let seed = 7;
  const rnd = () => ((seed = (seed * 1103515245 + 12345) % 2 ** 31) % 256);
  const pick = [0x41, 0x80, 0xbf, 0xc2, 0xdf, 0xe0, 0xa0, 0xed, 0x9f, 0xef, 0xf0, 0x90, 0xf4, 0x8f, 0xff, 0xfe];
  for (let t = 0; t < 3_000; t++) {
    const bytes = Uint8Array.from({ length: 1 + (rnd() % 12) }, () => (rnd() % 2 ? pick[rnd() % pick.length] : rnd()));
    const got = decodeName(bytes);
    let valid = true;
    try {
      fatal.decode(bytes);
    } catch {
      valid = false;
    }
    assert.equal(got.valid, valid);
    if (!valid) assert.equal(got.name, reference(bytes), `${[...bytes]}`);
  }
  // A raw tree entry named by 4 MiB of 0xC2: parsed quickly, the name kept whole.
  const name = new Uint8Array(4 * 1024 * 1024).fill(0xc2);
  const data = new Uint8Array(Buffer.concat([Buffer.from('100644 '), Buffer.from(name), Buffer.from([0]), Buffer.alloc(20, 1)]));
  const store = new GitStore();
  store.objects.set('t', { type: 'tree', data });
  const started = Date.now();
  const [entry] = store.tree('t');
  assert.ok(Date.now() - started < 1_500, `${Date.now() - started} ms`);
  assert.equal(entry.name.length, name.length);
  assert.equal(entry.invalidName, true);
});

test('author and tagger lines are parsed in linear time; malformed ones keep their text', () => {
  const s = new GitStore();
  const evil = `${'a <'.repeat(100_000)}x`;
  const C = 'c'.repeat(40);
  s.objects.set(C, { type: 'commit', data: new TextEncoder().encode(`tree ${'0'.repeat(40)}\nauthor ${evil} 1 +0000\ncommitter ${evil}\n\nmsg\n`) });
  const T = 'd'.repeat(40);
  s.objects.set(T, { type: 'tag', data: new TextEncoder().encode(`object ${C}\ntype commit\ntag v\ntagger ${evil} 2 +0000\n\nm\n`) });
  const started = Date.now();
  const c = s.commit(C);
  const t = s.tag(T);
  assert.ok(Date.now() - started < 1_000, `${Date.now() - started} ms`);
  assert.equal(c.author.time, 0, 'no email delimiter: kept as text');
  assert.equal(c.committer.name.length, evil.length);
  assert.equal(t.tagger.email, '');
  // Well-formed identities as before, the email after the last " <".
  const ok = new GitStore();
  ok.objects.set(C, { type: 'commit', data: new TextEncoder().encode(`tree ${'0'.repeat(40)}\nauthor A <a> b <a@x.invalid> 1700000000 +0100\ncommitter C <c@x.invalid> 5 -0230\n\nm\n`) });
  const p = ok.commit(C);
  assert.deepEqual([p.author.name, p.author.email, p.author.time, p.author.tz], ['A <a> b', 'a@x.invalid', 1700000000, '+0100']);
  assert.deepEqual([p.committer.name, p.committer.email, p.committer.time, p.committer.tz], ['C', 'c@x.invalid', 5, '-0230']);
});

test('history caches never key on a huge name or path (each key would copy it)', () => {
  const X = 'a'.repeat(40);
  const huge = 'n'.repeat(4 * 1024 * 1024);
  const commits = {};
  for (let k = 0; k < 32; k++) commits[`c${k}`] = { oid: `c${k}`, parents: k ? [`c${k - 1}`] : [], tree: 'root', committer: { time: k } };
  const s = parsedStore(commits, { root: [{ name: huge, mode: '100644', kind: 'file', oid: X }] });
  for (let k = 0; k < 32; k++) s.lastCommits(`c${k}`, '', [huge]);
  assert.equal(s.lastCache?.size ?? 0, 0, 'no key holds the 4 MiB name');
  const longPath = 'p'.repeat(1024 * 1024);
  const t = parsedStore(commits, { root: [{ name: longPath, mode: '40000', kind: 'dir', oid: 'd' }], d: [] });
  for (let k = 0; k < 32; k++) t.log(`c${k}`, { limit: 1, path: longPath, maxVisits: 1_000 });
  assert.equal(t.latestCache?.size ?? 0, 0, 'no key holds the 1 MiB path');
  // Short names and paths are kept as before.
  const u = parsedStore(commits, { root: [{ name: 'f', mode: '100644', kind: 'file', oid: X }] });
  assert.equal(u.lastCommits('c31', '', ['f']), u.lastCommits('c31', '', ['f']));
});

test('retained history: the archived tips no ref reaches (a rewound commit, a deleted branch, a replaced tag object)', async () => {
  const dir = buildRepo();
  const rev = (x) => git(dir, ['rev-parse', x]).toString().trim();
  const main = rev('main');
  const oldTag = rev('v1');
  const feature = rev('feature');
  // Rewind main by one commit, delete the feature branch and move v1 (a new
  // tag object): the bundle still holds every old object under other refs.
  const rewound = main;
  git(dir, ['update-ref', 'refs/keep/a', rewound]);
  git(dir, ['update-ref', 'refs/keep/b', feature]);
  git(dir, ['update-ref', 'refs/keep/c', oldTag]);
  git(dir, ['reset', '-q', '--hard', 'HEAD~1'], 60);
  git(dir, ['branch', '-q', '-D', 'feature']);
  git(dir, ['tag', '-f', '-a', 'v1', '-m', 'release 1 again'], 70);
  // A commit only an annotated tag names (its branch deleted).
  git(dir, ['switch', '-q', '-c', 'tagged-only']);
  git(dir, ['commit', '-q', '--allow-empty', '-m', 'only a tag names this'], 80);
  const taggedOnly = rev('HEAD');
  git(dir, ['tag', '-a', 'only-tag', '-m', 'the only name of it'], 81);
  const onlyTag = rev('only-tag');
  git(dir, ['switch', '-q', 'main']);
  git(dir, ['branch', '-q', '-D', 'tagged-only']);
  git(dir, ['bundle', 'create', '-q', 'all.bundle', '--all']);
  const store = new GitStore();
  await store.addBundle(new Uint8Array(readFileSync(path.join(dir, 'all.bundle'))));
  const refs = [rev('main'), rev('base'), rev('v1')];
  const tips = [rewound, feature, oldTag, rev('main'), rev('base')].sort();
  assert.deepEqual(store.unreachable(refs, tips), [rewound, feature, oldTag].sort());
  // An ancestor of a ref is reached; a walk past its bound says so.
  assert.deepEqual(store.unreachable([rewound], [rev('main'), rev('base')]), []);
  assert.equal(store.unreachable(refs, tips, { maxVisits: 2 }), null);
  // Reached only through an annotated tag (the tag object, then the commit
  // it names): not retained history; without that tag, it is.
  assert.notEqual(onlyTag, taggedOnly, 'an annotated tag is an object of its own');
  assert.deepEqual(store.unreachable([...refs, onlyTag], [taggedOnly]), []);
  assert.deepEqual(store.unreachable(refs, [taggedOnly]), [taggedOnly]);
});
