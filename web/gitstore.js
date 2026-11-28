// A Git object store built in the browser from verified archive segments.
//
// Segments are v2 Git bundles (a ref header + a thin pack). Each one was
// verified against the signed manifest (whole-segment SHA-256) before it gets
// here. This module unpacks them: zlib entries, offset and ref deltas (bases
// may live in earlier segments), and the SHA-1 of every object, so an object
// is stored only under the id its bytes hash to. Refs come from the signed
// manifest, so everything the UI shows is reachable from signed data through
// hashes only.

import { inflateZlib } from './inflate.js';

const TYPES = { 1: 'commit', 2: 'tree', 3: 'blob', 4: 'tag' };
// Memory budget: sizes declared by pack headers and deltas are checked before
// anything is allocated (a crafted entry could otherwise ask for gigabytes).
export const LIMITS = { object: 100 * 1024 * 1024, total: 512 * 1024 * 1024, objects: 2_000_000, deltaDepth: 64 };
const OFS_DELTA = 6;
const REF_DELTA = 7;
const enc = new TextEncoder();
const dec = new TextDecoder();

export class GitError extends Error {}

const hex = (bytes) => Array.from(bytes, (b) => b.toString(16).padStart(2, '0')).join('');

async function sha1Hex(bytes) {
  return hex(new Uint8Array(await crypto.subtle.digest('SHA-1', bytes)));
}

/** Object id: SHA-1 of "<type> <size>\0" + body. */
export async function objectId(type, body) {
  const head = enc.encode(`${type} ${body.length}\0`);
  const all = new Uint8Array(head.length + body.length);
  all.set(head);
  all.set(body, head.length);
  return sha1Hex(all);
}

/** Split a v2 bundle into its header (prerequisites, refs) and its pack bytes. */
export function parseBundle(bytes) {
  const sig = '# v2 git bundle\n';
  if (dec.decode(bytes.subarray(0, sig.length)) !== sig) throw new GitError('not a v2 git bundle');
  let pos = sig.length;
  const prerequisites = [];
  const refs = [];
  for (;;) {
    const nl = bytes.indexOf(10, pos);
    if (nl < 0) throw new GitError('bundle header not terminated');
    const line = dec.decode(bytes.subarray(pos, nl));
    pos = nl + 1;
    if (line === '') break;
    if (line.startsWith('-')) prerequisites.push(line.slice(1, 41));
    else refs.push({ oid: line.slice(0, 40), name: line.slice(41) });
  }
  return { prerequisites, refs, pack: bytes.subarray(pos) };
}

function applyDelta(base, delta, budget) {
  let pos = 0;
  const varint = () => {
    let v = 0;
    let shift = 0;
    let b;
    do {
      if (pos >= delta.length) throw new GitError('truncated delta');
      b = delta[pos++];
      v += (b & 0x7f) * 2 ** shift;
      shift += 7;
    } while (b & 0x80);
    return v;
  };
  const srcSize = varint();
  if (srcSize !== base.length) throw new GitError('delta base size mismatch');
  const targetSize = varint();
  budget(targetSize);
  const out = new Uint8Array(targetSize);
  let o = 0;
  while (pos < delta.length) {
    const op = delta[pos++];
    if (op & 0x80) {
      let off = 0;
      let size = 0;
      for (let i = 0; i < 4; i++) if (op & (1 << i)) off += delta[pos++] * 2 ** (8 * i);
      for (let i = 0; i < 3; i++) if (op & (0x10 << i)) size += delta[pos++] * 2 ** (8 * i);
      if (size === 0) size = 0x10000;
      if (off + size > base.length || o + size > out.length) throw new GitError('delta copy out of range');
      out.set(base.subarray(off, off + size), o);
      o += size;
    } else if (op) {
      if (pos + op > delta.length || o + op > out.length) throw new GitError('delta insert out of range');
      out.set(delta.subarray(pos, pos + op), o);
      pos += op;
      o += op;
    } else {
      throw new GitError('reserved delta opcode');
    }
  }
  if (o !== out.length) throw new GitError('delta result size mismatch');
  return out;
}

/**
 * Commits by committer time, newest first; equal times in the order pushed
 * (a binary heap with a sequence number: what sorting the waiting commits
 * before each step gave, at a logarithm per commit).
 */
class CommitQueue {
  constructor() {
    this.items = [];
    this.seq = 0;
  }

  get size() {
    return this.items.length;
  }

  static before(a, b) {
    const ta = a.c.committer?.time ?? 0;
    const tb = b.c.committer?.time ?? 0;
    return ta !== tb ? ta > tb : a.seq < b.seq;
  }

  push(c) {
    const items = this.items;
    items.push({ c, seq: this.seq++ });
    let i = items.length - 1;
    while (i > 0) {
      const up = (i - 1) >> 1;
      if (!CommitQueue.before(items[i], items[up])) break;
      [items[i], items[up]] = [items[up], items[i]];
      i = up;
    }
  }

  pop() {
    const items = this.items;
    const top = items[0];
    const last = items.pop();
    if (items.length) {
      items[0] = last;
      let i = 0;
      for (;;) {
        const l = 2 * i + 1;
        const r = l + 1;
        let best = i;
        if (l < items.length && CommitQueue.before(items[l], items[best])) best = l;
        if (r < items.length && CommitQueue.before(items[r], items[best])) best = r;
        if (best === i) break;
        [items[i], items[best]] = [items[best], items[i]];
        i = best;
      }
    }
    return top.c;
  }
}

/** File names: a leading byte-order mark is kept (it is part of the name),
 * and invalid UTF-8 is an error, handled by [`decodeName`]. */
const NAME_DECODER = new TextDecoder('utf-8', { ignoreBOM: true, fatal: true });

/**
 * A tree entry's name, as `{ name, valid }`: one string per distinct name,
 * so two names never merge. Valid UTF-8 decodes as is (a leading byte-order
 * mark included). A byte that is not part of valid UTF-8 becomes a lone
 * surrogate (U+DC80 to U+DCFF), which no valid name can contain; such a name
 * is `valid: false` (listed, never linked: a URL cannot carry it).
 */
export function decodeName(bytes) {
  try {
    return { name: NAME_DECODER.decode(bytes), valid: true };
  } catch {
    return { name: escapeInvalidUtf8(bytes), valid: false };
  }
}

/**
 * `bytes` decoded by one linear scan: each valid UTF-8 sequence (the rules
 * of a fatal decoder: no overlong forms, no surrogates, nothing past
 * U+10FFFF) as its character, each other byte as a lone surrogate
 * (U+DC80 to U+DCFF). Into one buffer of UTF-16 units (never more units than
 * bytes), made a string in chunks: no exception or string join per byte.
 */
function escapeInvalidUtf8(bytes) {
  const units = new Uint16Array(bytes.length);
  let n = 0;
  const cont = (k) => k < bytes.length && (bytes[k] & 0xc0) === 0x80;
  let i = 0;
  while (i < bytes.length) {
    const b = bytes[i];
    let len = 0;
    let cp = 0;
    if (b < 0x80) {
      len = 1;
      cp = b;
    } else if (b >= 0xc2 && b <= 0xdf && cont(i + 1)) {
      len = 2;
      cp = ((b & 0x1f) << 6) | (bytes[i + 1] & 0x3f);
    } else if (b >= 0xe0 && b <= 0xef && cont(i + 1) && cont(i + 2)) {
      const b1 = bytes[i + 1];
      const ok = b === 0xe0 ? b1 >= 0xa0 : b === 0xed ? b1 <= 0x9f : true;
      if (ok) {
        len = 3;
        cp = ((b & 0x0f) << 12) | ((b1 & 0x3f) << 6) | (bytes[i + 2] & 0x3f);
      }
    } else if (b >= 0xf0 && b <= 0xf4 && cont(i + 1) && cont(i + 2) && cont(i + 3)) {
      const b1 = bytes[i + 1];
      const ok = b === 0xf0 ? b1 >= 0x90 : b === 0xf4 ? b1 <= 0x8f : true;
      if (ok) {
        len = 4;
        cp = ((b & 0x07) << 18) | ((b1 & 0x3f) << 12) | ((bytes[i + 2] & 0x3f) << 6) | (bytes[i + 3] & 0x3f);
      }
    }
    if (!len) {
      units[n++] = 0xdc00 + b;
      i += 1;
    } else if (cp > 0xffff) {
      const v = cp - 0x10000;
      units[n++] = 0xd800 + (v >> 10);
      units[n++] = 0xdc00 + (v & 0x3ff);
      i += len;
    } else {
      units[n++] = cp;
      i += len;
    }
  }
  const parts = [];
  for (let k = 0; k < n; k += 8192) parts.push(String.fromCharCode.apply(null, units.subarray(k, Math.min(n, k + 8192))));
  return parts.join('');
}

/** Whether `s` can be written in a URL (no lone surrogate: see
 * [`decodeName`]). */
export function linkable(s) {
  return !/[\uD800-\uDBFF](?![\uDC00-\uDFFF])|(?<![\uD800-\uDBFF])[\uDC00-\uDFFF]/.test(s);
}

/** Characters of names and paths a history cache key may hold: a longer
 * key is not kept (the answer is computed again, within its budgets). */
const CACHE_KEY_MAX = 4_096;

/** Directory names, compared as the listing sorts them. */
const NAMES = new Intl.Collator();
const NO_ENTRIES = new Map();

export class GitStore {
  constructor(limits = LIMITS) {
    /** oid -> { type, data } */
    this.objects = new Map();
    this.limits = limits;
    /** Bytes of expanded objects held (and being expanded). */
    this.bytes = 0;
  }

  /** A new store holding the same objects (shared, immutable buffers): imports
   * into the fork never change this store. */
  fork() {
    const f = new GitStore(this.limits);
    f.objects = new Map(this.objects);
    f.bytes = this.bytes;
    return f;
  }

  /** Bytes held by stored objects (the exact figure after a pack is done). */
  heldBytes() {
    let n = 0;
    for (const o of this.objects.values()) n += o.data.length;
    return n;
  }

  /** Reserve `size` bytes of expansion, or refuse before allocating. */
  reserve(size) {
    if (!Number.isSafeInteger(size) || size < 0) throw new GitError('object size out of range');
    if (size > this.limits.object) throw new GitError(`object of ${size} bytes is over the ${this.limits.object}-byte limit`);
    if (this.bytes + size > this.limits.total) throw new GitError('archive expands beyond the browser memory budget');
    this.bytes += size;
  }

  has(oid) {
    return this.objects.has(oid);
  }

  get(oid) {
    const o = this.objects.get(oid);
    if (!o) throw new GitError(`object ${oid} is not in the archive`);
    return o;
  }

  async put(type, data) {
    const oid = await objectId(type, data);
    if (!this.objects.has(oid)) this.objects.set(oid, { type, data });
    return oid;
  }

  /** Add one bundle (segment). Its prerequisites must already be present. */
  async addBundle(bytes) {
    const { prerequisites, refs, pack } = parseBundle(bytes);
    for (const p of prerequisites) if (!this.has(p)) throw new GitError(`segment prerequisite ${p} missing`);
    let stats;
    try {
      stats = await this.addPack(pack);
    } finally {
      // Reservations are kept while the pack's buffers live; once it is done
      // (or failed) the budget is exactly what the store holds.
      this.bytes = this.heldBytes();
    }
    for (const r of refs) if (!this.has(r.oid)) throw new GitError(`bundle tip ${r.oid} missing after unpacking`);
    return { prerequisites, refs, ...stats };
  }

  async addPack(pack) {
    if (dec.decode(pack.subarray(0, 4)) !== 'PACK') throw new GitError('not a pack');
    const view = new DataView(pack.buffer, pack.byteOffset, pack.byteLength);
    const version = view.getUint32(4);
    if (version !== 2 && version !== 3) throw new GitError(`pack version ${version}`);
    const count = view.getUint32(8);
    if (pack.length < 32) throw new GitError('pack too short');
    if (count > this.limits.objects) throw new GitError(`pack declares ${count} objects`);
    const body = pack.subarray(0, pack.length - 20);
    if ((await sha1Hex(body)) !== hex(pack.subarray(pack.length - 20))) throw new GitError('pack checksum mismatch');
    const entries = [];
    const byOffset = new Map();
    let pos = 12;
    for (let i = 0; i < count; i++) {
      const offset = pos;
      let c = pack[pos++];
      const type = (c >> 4) & 7;
      let size = c & 15;
      let shift = 4;
      while (c & 0x80) {
        if (shift > 49) throw new GitError('entry size field too long');
        c = pack[pos++];
        size += (c & 0x7f) * 2 ** shift;
        shift += 7;
      }
      const e = { offset, type };
      if (type === OFS_DELTA) {
        c = pack[pos++];
        let back = c & 0x7f;
        while (c & 0x80) {
          c = pack[pos++];
          back = (back + 1) * 128 + (c & 0x7f);
        }
        e.baseOffset = offset - back;
      } else if (type === REF_DELTA) {
        e.baseOid = hex(pack.subarray(pos, pos + 20));
        pos += 20;
      } else if (!TYPES[type]) {
        throw new GitError(`bad pack entry type ${type}`);
      }
      this.reserve(size); // the inflated entry (object, or delta instructions)
      const { data, end } = inflateZlib(body, pos, size);
      e.raw = data;
      pos = end;
      entries.push(e);
      byOffset.set(offset, e);
    }
    if (pos !== body.length) throw new GitError('trailing bytes in pack');
    // Resolve: plain objects first, then deltas whose base is known, until done.
    let pending = entries;
    const stats = { objects: count, ofsDeltas: 0, refDeltas: 0, refDeltasFromEarlierSegments: 0, maxDepth: 0 };
    const reserve = (n) => this.reserve(n);
    // Objects of this pack, by id, as they resolve (no scans of the entry list).
    const resolvedHere = new Map();
    // Each pass resolves every entry whose base is known, so a pack within the
    // depth limit needs at most depth + 1 passes.
    for (let pass = 0; pending.length; pass++) {
      if (pass > this.limits.deltaDepth + 1) throw new GitError('delta chains deeper than the limit');
      const next = [];
      for (const e of pending) {
        let base = null;
        if (e.type === OFS_DELTA) {
          const b = byOffset.get(e.baseOffset);
          if (!b) throw new GitError('offset delta base not found');
          if (b.resolved) {
            base = b.resolved;
            e.depth = (b.depth || 0) + 1;
          }
        } else if (e.type === REF_DELTA) {
          const fromStore = this.objects.get(e.baseOid);
          if (fromStore) {
            base = fromStore;
            const inPack = resolvedHere.get(e.baseOid);
            e.depth = (inPack?.depth || 0) + 1;
            if (!inPack) stats.refDeltasFromEarlierSegments += 1;
          }
        }
        if (e.type === OFS_DELTA || e.type === REF_DELTA) {
          if (!base) {
            next.push(e);
            continue;
          }
          // Delta work is bounded by chain depth and by the reserved target sizes.
          if (e.depth > this.limits.deltaDepth) throw new GitError(`delta chain deeper than ${this.limits.deltaDepth}`);
          stats.maxDepth = Math.max(stats.maxDepth, e.depth);
          e.resolved = { type: base.type, data: applyDelta(base.data, e.raw, reserve) };
          e.raw = null;
          if (e.type === OFS_DELTA) stats.ofsDeltas += 1;
          else stats.refDeltas += 1;
        } else {
          e.resolved = { type: TYPES[e.type], data: e.raw };
        }
        e.oid = await this.put(e.resolved.type, e.resolved.data);
        if (!resolvedHere.has(e.oid)) resolvedHere.set(e.oid, e);
      }
      if (next.length === pending.length) throw new GitError(`${next.length} delta(s) have no base`);
      pending = next;
    }
    return stats;
  }

  // --- object parsing -------------------------------------------------------

  commit(oid) {
    const o = this.get(oid);
    if (o.type !== 'commit') throw new GitError(`${oid} is a ${o.type}, not a commit`);
    if (o.parsed) return o.parsed;
    const text = dec.decode(o.data);
    const split = text.indexOf('\n\n');
    const head = split < 0 ? text : text.slice(0, split);
    const message = split < 0 ? '' : text.slice(split + 2);
    const c = { oid, tree: '', parents: [], author: null, committer: null, message };
    for (const line of head.split('\n')) {
      if (line.startsWith('tree ')) c.tree = line.slice(5);
      else if (line.startsWith('parent ')) c.parents.push(line.slice(7));
      else if (line.startsWith('author ')) c.author = person(line.slice(7));
      else if (line.startsWith('committer ')) c.committer = person(line.slice(10));
    }
    o.parsed = c;
    return c;
  }

  tree(oid) {
    const o = this.get(oid);
    if (o.type !== 'tree') throw new GitError(`${oid} is a ${o.type}, not a tree`);
    if (o.parsed) return o.parsed;
    const d = o.data;
    const out = [];
    let pos = 0;
    while (pos < d.length) {
      const sp = d.indexOf(32, pos);
      const nul = d.indexOf(0, sp);
      if (sp < 0 || nul < 0 || nul + 21 > d.length) throw new GitError('malformed tree');
      const mode = dec.decode(d.subarray(pos, sp));
      const { name, valid } = decodeName(d.subarray(sp + 1, nul));
      const entryOid = hex(d.subarray(nul + 1, nul + 21));
      pos = nul + 21;
      const kind = mode === '40000' ? 'dir' : mode === '160000' ? 'submodule' : mode === '120000' ? 'symlink' : 'file';
      out.push(valid ? { mode, name, oid: entryOid, kind } : { mode, name, oid: entryOid, kind, invalidName: true });
    }
    o.parsed = out;
    return out;
  }

  /**
   * Peel tags until a commit, however long the chain (each tag is visited
   * once: a cycle, impossible with real hashes, is refused, not looped).
   */
  peel(oid) {
    let cur = oid;
    const seen = new Set();
    const chain = [];
    let result;
    let failure = null;
    for (;;) {
      if (seen.has(cur)) {
        failure = `tag cycle at ${cur}`;
        break;
      }
      seen.add(cur);
      const o = this.get(cur);
      // A tag peeled before (alone or as part of another chain): its answer,
      // so tags sharing a chain read it once in all.
      if (o.peeled !== undefined) {
        if (o.peeled.error) failure = o.peeled.error;
        else result = o.peeled.commit;
        break;
      }
      if (o.type === 'commit') {
        result = cur;
        break;
      }
      if (o.type !== 'tag') {
        failure = `${cur} does not lead to a commit`;
        break;
      }
      chain.push(o);
      const m = /^object ([0-9a-f]{40})$/m.exec(dec.decode(o.data));
      if (!m) {
        failure = 'malformed tag';
        break;
      }
      cur = m[1];
    }
    // Every tag of the chain keeps the answer (the objects never change).
    for (const t of chain) t.peeled = failure ? { error: failure } : { commit: result };
    if (failure) throw new GitError(failure);
    return result;
  }

  tag(oid) {
    const o = this.get(oid);
    if (o.type !== 'tag') return null;
    if (!o.tagParsed) {
      const text = dec.decode(o.data);
      const split = text.indexOf('\n\n');
      const tagger = /^tagger (.*)$/m.exec(text);
      o.tagParsed = { message: split < 0 ? '' : text.slice(split + 2), tagger: tagger ? person(tagger[1]) : null };
    }
    return o.tagParsed;
  }

  /** Entry at `path` (dir or file) in `commit`; root when path is ''. */
  /** Tree `oid`'s entries by name (indexed once, kept with the tree). */
  entries(oid) {
    const o = this.get(oid);
    if (!o.byName) o.byName = new Map(this.tree(oid).map((e) => [e.name, e]));
    return o.byName;
  }

  lookup(commitOid, path) {
    let node = { kind: 'dir', oid: this.commit(commitOid).tree, name: '', mode: '40000' };
    if (!path) return node;
    for (const part of path.split('/')) {
      if (node.kind !== 'dir') return null;
      const next = this.entries(node.oid).get(part);
      if (!next) return null;
      node = next;
    }
    return node;
  }

  /** Directory listing, folders first then files, both by name (sorted once
   * per tree, kept with it). */
  list(commitOid, path) {
    const node = this.lookup(commitOid, path);
    if (!node || node.kind !== 'dir') return null;
    const o = this.get(node.oid);
    if (!o.listed) o.listed = [...this.tree(node.oid)].sort((a, b) => (a.kind === 'dir') !== (b.kind === 'dir') ? (a.kind === 'dir' ? -1 : 1) : NAMES.compare(a.name, b.name));
    return o.listed;
  }

  blob(oid) {
    const o = this.get(oid);
    if (o.type !== 'blob') throw new GitError(`${oid} is not a blob`);
    return o.data;
  }

  /**
   * Commits reachable from `start`, newest first (by committer time; equal
   * times in the order reached), one at a time: a caller stops when it has
   * what it needs. A priority queue: each commit costs a logarithm of the
   * commits waiting, however many parents a merge has.
   */
  *walk(start) {
    const seen = new Set([start]);
    const queue = new CommitQueue();
    queue.push(this.commit(start));
    while (queue.size) {
      const c = queue.pop();
      yield c;
      for (const p of c.parents) {
        if (!seen.has(p) && this.has(p)) {
          seen.add(p);
          queue.push(this.commit(p));
        }
      }
    }
  }

  /** Commits reachable from `start`, newest first (by committer time), at
   * most `limit`; with `path`, those changing it, among at most `maxVisits`
   * commits walked. */
  log(start, { limit = Infinity, path = '', maxVisits = Infinity, maxWork = 2_000_000 } = {}) {
    const out = [];
    if (out.length >= limit) return out;
    // The latest change of a path is kept (history never changes).
    const latestKey = path && limit === 1 && path.length <= CACHE_KEY_MAX ? `${start}\u0000${maxVisits}\u0000${path}` : null;
    if (latestKey) {
      if (!this.latestCache) this.latestCache = new Map();
      const known = this.latestCache.get(latestKey);
      if (known !== undefined) return known ? [known] : [];
      if (this.latestCache.size >= 256) this.latestCache.clear();
    }
    // The path split once, resolved once per tree; each resolution's
    // components charged against `maxWork`.
    const parts = path ? path.split('/') : [];
    const memo = new Map();
    let visits = 0;
    let work = 0;
    for (const c of this.walk(start)) {
      visits += 1;
      if (visits > maxVisits) break;
      if (path) {
        work += 2 * (parts.length + 1);
        if (work > maxWork) break;
      }
      if (!path || this.touchesParts(c, parts, memo)) out.push(c);
      if (out.length >= limit) break;
    }
    if (latestKey) this.latestCache.set(latestKey, out[0] || null);
    return out;
  }

  /**
   * The `candidates` that none of `starts` reaches, through tags to what
   * they name and through commits to their parents: history held only as an
   * archived tip, such as a commit a force-push rewound or the tag object a
   * moved tag replaced. Null past `maxVisits` objects (too large to tell).
   */
  unreachable(starts, candidates, { maxVisits = 2_000_000 } = {}) {
    const seen = new Set();
    const todo = [];
    const visit = (oid) => {
      if (!seen.has(oid) && this.has(oid)) {
        seen.add(oid);
        todo.push(oid);
      }
    };
    for (const s of starts) visit(s);
    let visits = 0;
    while (todo.length) {
      visits += 1;
      if (visits > maxVisits) return null;
      const oid = todo.pop();
      const o = this.get(oid);
      if (o.type === 'commit') {
        for (const p of this.commit(oid).parents) visit(p);
      } else if (o.type === 'tag') {
        const m = /^object ([0-9a-f]{40})$/m.exec(dec.decode(o.data));
        if (m) visit(m[1]);
      }
    }
    return candidates.filter((c) => !seen.has(c));
  }

  /** How many commits `start` reaches (counted once per commit, unordered;
   * kept: a commit's history never changes). */
  count(start) {
    if (!this.counts) this.counts = new Map();
    const known = this.counts.get(start);
    if (known !== undefined) return known;
    const seen = new Set([start]);
    const todo = [start];
    while (todo.length) {
      const c = this.commit(todo.pop());
      for (const p of c.parents) {
        if (!seen.has(p) && this.has(p)) {
          seen.add(p);
          todo.push(p);
        }
      }
    }
    this.counts.set(start, seen.size);
    return seen.size;
  }

  oidAt(commitOid, path) {
    const e = this.lookup(commitOid, path);
    return e ? e.oid : null;
  }

  /**
   * Did `c` change `path` relative to its first parent (or add it)? Its
   * content or its mode (an executable bit alone is a change).
   */
  touches(c, path) {
    return this.touchesParts(c, path ? path.split('/') : [], new Map());
  }

  /** The entry at `parts` (a path split once) under tree `treeOid`; `memo`
   * keeps it per tree (commits often share a root tree). */
  resolveParts(treeOid, parts, memo) {
    const known = memo.get(treeOid);
    if (known !== undefined) return known;
    let node = { kind: 'dir', oid: treeOid, name: '', mode: '40000' };
    for (const part of parts) {
      if (!node || node.kind !== 'dir') {
        node = null;
        break;
      }
      node = this.entries(node.oid).get(part) || null;
    }
    memo.set(treeOid, node);
    return node;
  }

  /** [`touches`] with the path split once and resolutions kept in `memo`. */
  touchesParts(c, parts, memo) {
    const mine = this.resolveParts(c.tree, parts, memo);
    const first = c.parents.find((p) => this.has(p));
    const theirs = first ? this.resolveParts(this.commit(first).tree, parts, memo) : null;
    return (mine?.oid ?? null) !== (theirs?.oid ?? null) || (mine?.mode ?? null) !== (theirs?.mode ?? null);
  }

  /**
   * For each name in dir `path`, the newest commit that changed it. Each
   * commit compares the directory once: an unchanged directory (the same tree
   * on both sides) is skipped, a changed one is compared name by name through
   * its index, never searched per name.
   */
  lastCommits(start, path, names, { maxVisits = 20_000, maxCompares = 2_000_000 } = {}) {
    // Kept per page of a directory at a commit (the history never changes).
    if (!this.lastCache) this.lastCache = new Map();
    // A key of long names or paths is not kept (each would copy them):
    // such a page is searched again, within the same budgets.
    const first = names[0] ?? '';
    const last = names[names.length - 1] ?? '';
    const key = path.length + first.length + last.length <= CACHE_KEY_MAX ? `${start}\u0000${path}\u0000${names.length}\u0000${first}\u0000${last}` : null;
    const known = key && this.lastCache.get(key);
    if (known) return known;
    if (this.lastCache.size >= 64) this.lastCache.clear();
    const want = new Map(names.map((n) => [n, null]));
    // `complete: false` when the budgets stopped the walk before every name
    // was placed (the rest changed before the commits searched, or never).
    want.complete = true;
    let visits = 0;
    let compares = 0;
    let left = [...want.keys()];
    // The directory's path split once, resolved once per root tree, each
    // resolution charged as comparisons.
    const parts = path ? path.split('/') : [];
    const memo = new Map();
    const dirOf = (oid) => {
      compares += parts.length + 1;
      const n = this.resolveParts(this.commit(oid).tree, parts, memo);
      return n && n.kind === 'dir' ? n.oid : null;
    };
    for (const c of this.walk(start)) {
      if (!left.length) break;
      visits += 1;
      if (visits > maxVisits || compares > maxCompares) {
        want.complete = false;
        break;
      }
      const first = c.parents.find((p) => this.has(p));
      const mine = dirOf(c.oid);
      const theirs = first ? dirOf(first) : null;
      if (mine === theirs) continue;
      const a = mine ? this.entries(mine) : NO_ENTRIES;
      const b = theirs ? this.entries(theirs) : NO_ENTRIES;
      compares += left.length;
      left = left.filter((name) => {
        const x = a.get(name);
        const y = b.get(name);
        const changed = (x?.oid ?? null) !== (y?.oid ?? null) || (x?.mode ?? null) !== (y?.mode ?? null);
        if (changed) want.set(name, c);
        return !changed;
      });
    }
    if (key) this.lastCache.set(key, want);
    return want;
  }

  /**
   * File paths under `commit` containing `query` (lowercase; for "Go to
   * file"): `{ paths, complete }`, up to `limit` matches, matched while
   * walking, so a match anywhere is found. The walk reads at most `visits`
   * trees and `names` entries (a few shared subtrees can name millions of
   * paths): `complete: false` when it stopped before the end.
   */
  findPaths(commitOid, query, { limit = 12, visits = 20_000, names = 500_000, depth = 256, chars = 8_000_000 } = {}) {
    const paths = [];
    // `chars`: characters of paths built and compared (a long folder name
    // repeats in every path under it).
    const left = { visits, names, chars };
    let stopped = false;
    const walk = (treeOid, prefix, level) => {
      if (stopped) return;
      // Deeper than any real project: stopped (said), never a stack overflow.
      if (--left.visits < 0 || level > depth) {
        stopped = true;
        return;
      }
      for (const e of this.tree(treeOid)) {
        if (paths.length >= limit || --left.names < 0) {
          stopped = true;
          return;
        }
        left.chars -= prefix.length + 1 + e.name.length;
        if (left.chars < 0) {
          stopped = true;
          return;
        }
        const p = prefix ? `${prefix}/${e.name}` : e.name;
        if (e.kind === 'dir') walk(e.oid, p, level + 1);
        else if (p.toLowerCase().includes(query)) paths.push(p);
        if (stopped) return;
      }
    };
    walk(this.commit(commitOid).tree, '', 0);
    // Stopped at `limit` matches is a complete answer for a list of `limit`.
    return { paths, complete: !stopped || paths.length >= limit };
  }
}

/**
 * A Git identity line, `Name <email> 1700000000 +0000`, read from its end
 * (linear: the email is after the last " <" and holds no ">", as the
 * pattern this replaces required). Anything else keeps its text as the
 * name, with no email and time 0.
 */
function person(text) {
  const raw = { name: text, email: '', time: 0, tz: '+0000' };
  const sp1 = text.lastIndexOf(' ');
  if (sp1 < 0) return raw;
  const tz = text.slice(sp1 + 1);
  if (!/^[+-]\d{4}$/.test(tz)) return raw;
  const sp2 = text.lastIndexOf(' ', sp1 - 1);
  if (sp2 < 0) return raw;
  const time = text.slice(sp2 + 1, sp1);
  if (!/^\d+$/.test(time)) return raw;
  const ident = text.slice(0, sp2);
  if (!ident.endsWith('>')) return raw;
  const lt = ident.lastIndexOf(' <');
  if (lt < 0) return raw;
  const email = ident.slice(lt + 2, -1);
  if (email.includes('>')) return raw;
  return { name: ident.slice(0, lt), email, time: Number(time), tz };
}
