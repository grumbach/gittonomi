// Segment bookkeeping for the page: which downloaded segments are kept, and
// how a verified segment's pieces share its buffer. Pure functions (tested
// in Node); app.js applies them.

/**
 * Whether a new manifest's segment list only adds to the shown one (`shown`:
 * the segment hashes the displayed snapshot was built from). When it does,
 * the new snapshot is the shown store plus the new segments; when it does
 * not (a compaction or checkpoint replaced segments), it is built afresh from
 * the new list, as a cold load builds it: the replacement segments hold
 * objects the shown store already has, and importing them on top would
 * count them twice against the memory budget.
 */
export function extendsShown(shown, next) {
  const now = new Set(next);
  return shown.length > 0 && shown.every((sha) => now.has(sha));
}

/**
 * The segment hashes worth keeping downloaded: those of the snapshot shown
 * and of the one being fetched (either may be null). Every other segment (a
 * repository left, segments a compaction replaced) is dropped, so the page
 * holds at most two versions' worth.
 */
export function segmentsToKeep(...manifests) {
  const keep = new Set();
  for (const m of manifests) for (const d of m?.segments || []) keep.add(d.sha256);
  return keep;
}

/**
 * `whole`'s pieces as views of it (no copy): once a segment is verified, its
 * pieces (kept for seeding) and its buffer share one allocation.
 */
export function piecesOf(whole, lengths) {
  const out = [];
  let off = 0;
  for (const n of lengths) {
    out.push(whole.subarray(off, off + n));
    off += n;
  }
  return out;
}
