// What the commit view lists as changed, from two trees.
import { test } from 'node:test';
import assert from 'node:assert/strict';

import { changedFiles } from '../ui.js';

const X = 'a'.repeat(40);
const Y = 'b'.repeat(40);
const S1 = 'c'.repeat(40);
const S2 = 'd'.repeat(40);

// A fake store: trees by id, entries as gitstore.js gives them.
const trees = {
  before: [
    { name: 'run.sh', mode: '100644', kind: 'file', oid: X },
    { name: 'same.txt', mode: '100644', kind: 'file', oid: X },
    { name: 'edited.txt', mode: '100644', kind: 'file', oid: X },
    { name: 'vendor', mode: '160000', kind: 'submodule', oid: S1 },
  ],
  after: [
    { name: 'run.sh', mode: '100755', kind: 'file', oid: X },
    { name: 'same.txt', mode: '100644', kind: 'file', oid: X },
    { name: 'edited.txt', mode: '100644', kind: 'file', oid: Y },
    { name: 'vendor', mode: '160000', kind: 'submodule', oid: S2 },
    { name: 'new.txt', mode: '100644', kind: 'file', oid: Y },
  ],
};
const store = { tree: (oid) => trees[oid] || [] };

test('an executable bit alone is a change; an unchanged file is not', () => {
  const files = changedFiles(store, 'before', 'after');
  const by = Object.fromEntries(files.map((f) => [f.path, f]));
  assert.equal(by['same.txt'], undefined, 'unchanged: not listed');
  assert.deepEqual([by['run.sh'].status, by['run.sh'].before.mode, by['run.sh'].after.mode], ['modified', '100644', '100755']);
  assert.equal(by['run.sh'].before.oid, by['run.sh'].after.oid, 'same content');
  assert.equal(by['edited.txt'].after.oid, Y);
  assert.equal(by['new.txt'].status, 'added');
});

test('a submodule names a commit, marked as such (never read as a blob)', () => {
  const files = changedFiles(store, 'before', 'after');
  const sub = files.find((f) => f.path === 'vendor');
  assert.deepEqual([sub.before.kind, sub.before.oid, sub.after.oid], ['submodule', S1, S2]);
});

test('a final newline added or removed is a change, in both directions', async () => {
  const { fileLines, lineDiff } = await import('../ui.js');
  for (const [a, b] of [['foo\n', 'foo'], ['foo', 'foo\n']]) {
    const ops = lineDiff(fileLines(a), fileLines(b));
    assert.ok(ops.some((o) => o.t === '-') && ops.some((o) => o.t === '+'), `${JSON.stringify(a)} -> ${JSON.stringify(b)}`);
  }
  assert.ok(lineDiff(fileLines('foo\n'), fileLines('foo\n')).every((o) => o.t === ' '), 'unchanged');
  assert.deepEqual(fileLines(''), []);
});

test('an added or deleted file of many lines is not diffed (either side empty)', async () => {
  const { lineDiff } = await import('../ui.js');
  const many = new Array(30_000).fill('\n');
  const started = Date.now();
  assert.equal(lineDiff(many, []), null, 'deleted');
  assert.equal(lineDiff([], many), null, 'added');
  assert.ok(Date.now() - started < 1000, 'refused before any allocation');
  assert.notEqual(lineDiff(new Array(100).fill('x'), []), null, 'a small one still is');
});

// A store of blobs too, for the whole commit view.
function blobStore(before, after, blobs) {
  const t = { before, after };
  return { tree: (oid) => t[oid] || [], blob: (oid) => blobs[oid] };
}
const text = (s) => new TextEncoder().encode(s);

test('the whole commit view is bounded: many files sharing one large change cost what one file may', async () => {
  const { commitDiffs } = await import('../ui.js');
  const old = text(Array.from({ length: 2_000 }, (_, i) => `old ${i}\n`).join(''));
  const neu = text(Array.from({ length: 2_000 }, (_, i) => `new ${i}\n`).join(''));
  const blobs = { [X]: old, [Y]: neu };
  const n = 50;
  const before = Array.from({ length: n }, (_, i) => ({ name: `f${i}.txt`, mode: '100644', kind: 'file', oid: X }));
  const after = before.map((f) => ({ ...f, oid: Y }));
  const started = Date.now();
  const d = commitDiffs(blobStore(before, after, blobs), 'before', 'after');
  const rows = d.listed.reduce((k, f) => k + (f.ops ? f.ops.length : 0), 0);
  assert.equal(d.files, n);
  assert.ok(rows <= 20_000, `${rows} rows`);
  assert.ok(d.omitted > 0, 'the rest are not diffed');
  assert.equal(d.listed.filter((f) => f.kind === 'budget').length, d.omitted);
  // The totals count the diffed files only.
  const diffed = d.listed.filter((f) => f.kind === 'diff');
  assert.equal(d.adds, diffed.reduce((k, f) => k + f.add, 0));
  assert.ok(Date.now() - started < 5_000, 'quick');
});

test('a file not diffed is marked, not counted as zero lines', async () => {
  const { commitDiffs } = await import('../ui.js');
  const big = text('x\n'.repeat(30_000));
  const d = commitDiffs(blobStore([], [{ name: 'big.txt', mode: '100644', kind: 'file', oid: X }], { [X]: big }), 'before', 'after');
  assert.deepEqual([d.files, d.omitted, d.adds, d.listed[0].kind], [1, 1, 0, 'large']);
  const small = text('a\nb\n');
  const two = commitDiffs(
    blobStore([], [{ name: 'big.txt', mode: '100644', kind: 'file', oid: X }, { name: 'small.txt', mode: '100644', kind: 'file', oid: Y }], { [X]: big, [Y]: small }),
    'before',
    'after',
  );
  assert.deepEqual([two.files, two.omitted, two.adds], [2, 1, 2], 'partly shown: the shown file counted, the other marked');
});

// Trees sharing one subtree at every level: 16 levels of 2 names name 65,536
// paths with 17 tree objects.
function sharedTrees(levels) {
  const trees = { t0: [{ name: 'f', mode: '100644', kind: 'file', oid: X }] };
  for (let k = 1; k <= levels; k++) {
    trees[`t${k}`] = [
      { name: 'a', mode: '40000', kind: 'dir', oid: `t${k - 1}` },
      { name: 'b', mode: '40000', kind: 'dir', oid: `t${k - 1}` },
    ];
  }
  let reads = 0;
  return {
    store: { tree: (oid) => { reads += 1; return trees[oid] || []; }, blob: () => text('x\n') },
    reads: () => reads,
  };
}

test('an unchanged tree is skipped unread, however many paths it names', async () => {
  const { diffTrees } = await import('../ui.js');
  const { store, reads } = sharedTrees(16);
  const d = diffTrees(store, 't16', 't16');
  assert.deepEqual([d.files.length, d.complete, reads()], [0, true, 0]);
});

test('a tree naming millions of paths through shared subtrees stops within the limits, and says so', async () => {
  const { commitDiffs, TREE_MAX_VISITS, COMMIT_MAX_FILES } = await import('../ui.js');
  const { store, reads } = sharedTrees(24);
  const started = Date.now();
  const d = commitDiffs(store, null, 't24');
  assert.equal(d.complete, false);
  assert.ok(d.files <= COMMIT_MAX_FILES, `${d.files} listed`);
  assert.ok(reads() <= TREE_MAX_VISITS, `${reads()} trees read`);
  assert.ok(Date.now() - started < 5_000, 'quick');
});

test('a file replaced by a submodule, and the reverse: the file side is diffed, the submodule named', async () => {
  const { commitDiffs } = await import('../ui.js');
  const blobs = { [X]: text('one\ntwo\n') };
  const file = { name: 'vendor', mode: '100644', kind: 'file', oid: X };
  const sub = { name: 'vendor', mode: '160000', kind: 'submodule', oid: S1 };
  const toSub = commitDiffs(blobStore([file], [sub], blobs), 'before', 'after');
  const a = toSub.listed[0];
  assert.deepEqual([a.kind, a.del, a.add, a.afterIsFile, toSub.dels], ['diff', 2, 0, false, 2]);
  assert.match(a.subNote, new RegExp(`\\(none\\) → ${S1}`));
  const toFile = commitDiffs(blobStore([sub], [file], blobs), 'before', 'after');
  const b = toFile.listed[0];
  assert.deepEqual([b.kind, b.add, b.del, b.afterIsFile, toFile.adds], ['diff', 2, 0, true, 2]);
  assert.match(b.subNote, new RegExp(`${S1} → \\(none\\)`));
});

test('the stored line names merged segments without a fixed segment limit', async () => {
  const { storedLine } = await import('../ui.js');
  const line = storedLine({ stored_segments: 3, stored_bytes: 2048, checkpoints: 2 });
  assert.match(line, /2 checkpoints or compactions/);
  assert.doesNotMatch(line, /256/);
  assert.match(storedLine({ stored_segments: null }), /not counted/);
});

test('a wide subtree shared by 1,000 directories, changed in one bit: compared once, quickly', async () => {
  const { commitDiffs, COMMIT_MAX_FILES } = await import('../ui.js');
  const wide = (mode) => Array.from({ length: 100_000 }, (_, i) => ({ name: `f${i}`, mode: i === 0 ? mode : '100644', kind: 'file', oid: X }));
  const trees = {
    w1: wide('100644'),
    w2: wide('100755'),
    r1: Array.from({ length: 1_000 }, (_, i) => ({ name: `d${i}`, mode: '40000', kind: 'dir', oid: 'w1' })),
    r2: Array.from({ length: 1_000 }, (_, i) => ({ name: `d${i}`, mode: '40000', kind: 'dir', oid: 'w2' })),
  };
  let reads = 0;
  const store = { tree: (oid) => { reads += 1; return trees[oid] || []; }, blob: () => text('x\n') };
  const started = Date.now();
  const d = commitDiffs(store, 'r1', 'r2');
  assert.ok(Date.now() - started < 3_000, `${Date.now() - started} ms`);
  assert.equal(reads, 4, 'each tree read once');
  assert.equal(d.files, COMMIT_MAX_FILES);
  assert.equal(d.listed.every((f) => f.kind === 'mode' && f.path.endsWith('/f0')), true);
});

test('a shared wide subtree whose change lies below the depth limit: compared once per depth, bounded, said incomplete', async () => {
  const { diffTrees } = await import('../ui.js');
  const trees = {};
  // Two chains 300 levels deep, differing only at the bottom.
  for (const side of ['a', 'b']) {
    for (let k = 0; k < 300; k++) trees[`${side}${k}`] = [{ name: 'd', mode: '40000', kind: 'dir', oid: `${side}${k + 1}` }];
    trees[`${side}300`] = [{ name: 'f', mode: '100644', kind: 'file', oid: side === 'a' ? X : Y }];
  }
  const wide = (side) => [
    { name: 'deep', mode: '40000', kind: 'dir', oid: `${side}0` },
    ...Array.from({ length: 100_000 }, (_, i) => ({ name: `f${i}`, mode: '100644', kind: 'file', oid: X })),
  ];
  trees.w1 = wide('a');
  trees.w2 = wide('b');
  trees.r1 = Array.from({ length: 1_000 }, (_, i) => ({ name: `d${i}`, mode: '40000', kind: 'dir', oid: 'w1' }));
  trees.r2 = Array.from({ length: 1_000 }, (_, i) => ({ name: `d${i}`, mode: '40000', kind: 'dir', oid: 'w2' }));
  const store = { tree: (oid) => trees[oid] || [] };
  const started = Date.now();
  const d = diffTrees(store, 'r1', 'r2', 1_000);
  assert.ok(Date.now() - started < 3_000, `${Date.now() - started} ms`);
  assert.equal(d.complete, false, 'cut short at the depth limit: said');
  assert.equal(d.files.length, 0);
});

test('a byte-order mark added is a visible change; a change of bytes that are not UTF-8 is said, not hidden', async () => {
  const { commitDiffs, visibleText } = await import('../ui.js');
  const file = (oid) => [{ name: 'run.sh', mode: '100755', kind: 'file', oid }];
  const plain = new Uint8Array(Buffer.from('#!/bin/sh\necho hi\n'));
  const marked = new Uint8Array(Buffer.concat([Buffer.from([0xef, 0xbb, 0xbf]), Buffer.from(plain)]));
  const bom = commitDiffs(blobStore(file(X), file(Y), { [X]: plain, [Y]: marked }), 'before', 'after');
  const f = bom.listed[0];
  assert.deepEqual([f.kind, f.add, f.del, bom.omitted], ['diff', 1, 1, 0]);
  const added = f.ops.find((o) => o.t === '+');
  assert.match(visibleText(added.s), /&lt;U\+FEFF&gt;<\/span>#!\/bin\/sh/);
  const b80 = new Uint8Array([0x61, 0x80, 0x0a]);
  const b81 = new Uint8Array([0x61, 0x81, 0x0a]);
  const bad = commitDiffs(blobStore(file(X), file(Y), { [X]: b80, [Y]: b81 }), 'before', 'after');
  assert.deepEqual([bad.listed[0].kind, bad.omitted, bad.adds, bad.dels], ['encoding', 1, 0, 0]);
});

test('a 1 MiB commit subject is clipped before any row repeats it (a pair of surrogates never split)', async () => {
  const { title, clip, TITLE_MAX } = await import('../ui.js');
  const subject = 'x'.repeat(1024 * 1024);
  const t = title(`${subject}\nbody`);
  assert.ok(t.length <= TITLE_MAX + 1, `${t.length}`);
  // 1,000 rows of it: under a megabyte, not a gigabyte.
  assert.ok(1_000 * t.length < 1024 * 1024);
  const emoji = '\u{1F480}'.repeat(150);
  const cut = clip(emoji, 201);
  assert.ok(Array.from(cut.slice(0, -1)).every((c) => c === '\u{1F480}'), 'no lone surrogate');
});

test('invisible characters: one mark per run, elements within a budget, the commit view within its HTML budget', async () => {
  const { visibleText, diffTable, diffBudget, COMMIT_HTML_MAX } = await import('../ui.js');
  const run = visibleText('​'.repeat(600_000));
  assert.ok(run.length < 200, run);
  assert.match(run, /U\+200B ×600000/);
  const budget = { marks: 2_000 };
  const alternating = visibleText('a​'.repeat(300_000), budget);
  const spans = alternating.split('<span').length - 1;
  assert.ok(spans <= 2_000, `${spans} elements`);
  // One long line is cut; many rows stop at the commit's HTML budget.
  const long = diffTable([{ t: '+', b: 1, s: 'y'.repeat(1_000_000) }]);
  assert.match(long, /line cut: 1,000,000 characters/);
  assert.ok(long.length < 100_000);
  const shared = diffBudget();
  const many = Array.from({ length: 20_000 }, (_, k) => ({ t: '+', b: k + 1, s: 'z'.repeat(19_000) }));
  const html = diffTable(many, shared);
  assert.ok(html.length < COMMIT_HTML_MAX + 100_000, `${html.length}`);
  assert.match(html, /Diff cut here/);
  assert.ok(shared.bytes <= 0);
});

test('long directory names repeated in 1,000 changed paths: the whole file list stays within the page budget', async () => {
  const { commitDiffs, commitFilesHtml, COMMIT_HTML_MAX } = await import('../ui.js');
  for (const [dirName, files] of [['D'.repeat(8_192), 1_000], ['&'.repeat(128 * 1024), 1_000]]) {
    const leaves = (mode) => Array.from({ length: files }, (_, i) => ({ name: `f${i}`, mode, kind: 'file', oid: X }));
    const trees = {
      l1: leaves('100644'),
      l2: leaves('100755'),
      r1: [{ name: dirName, mode: '40000', kind: 'dir', oid: 'l1' }],
      r2: [{ name: dirName, mode: '40000', kind: 'dir', oid: 'l2' }],
    };
    const store = { tree: (oid) => trees[oid] || [], blob: () => new Uint8Array() };
    const started = Date.now();
    const d = commitDiffs(store, 'r1', 'r2');
    const html = commitFilesHtml({ owner: 'alice', name: 'demo' }, 'c'.repeat(40), d);
    assert.ok(html.length < COMMIT_HTML_MAX + 2 * 1024 * 1024, `${dirName.length}: ${html.length} bytes`);
    assert.ok(Date.now() - started < 3_000, `${Date.now() - started} ms`);
    assert.ok(/commit-page-full/.test(html) || !d.complete, 'cut short, and said');
  }
});

test('a page referring to an image 65 times, or to 65 images, keeps every URL until a page without them replaces it', async () => {
  const { beginPage, imageUrl, swapPageUrls } = await import('../ui.js');
  const { resolveObjectURL } = await import('node:buffer');
  const png = new Uint8Array([137, 80, 78, 71]);
  beginPage();
  const same = Array.from({ length: 65 }, () => imageUrl('a'.repeat(40), png, 'image/png'));
  assert.equal(new Set(same).size, 1, 'one URL per image');
  const many = Array.from({ length: 65 }, (_, i) => imageUrl(String(i).padStart(40, '0'), png, 'image/png'));
  assert.equal(new Set(many).size, 65);
  assert.ok([...same, ...many].every((u) => resolveObjectURL(u)), 'all still readable while the page is built');
  swapPageUrls();
  assert.ok(many.every((u) => resolveObjectURL(u)), 'and once it is shown');
  // The next page shows only the first image: the others are revoked, it is kept.
  beginPage();
  assert.equal(imageUrl('a'.repeat(40), png, 'image/png'), same[0]);
  swapPageUrls();
  assert.ok(resolveObjectURL(same[0]));
  assert.ok(many.every((u) => !resolveObjectURL(u)), 'images no page shows are released');
});

test('archived SVG is never shown as an image: only raster types get an image URL', async () => {
  const { imageMime } = await import('../ui.js');
  for (const path of ['logo.svg', 'docs/a.SVG', 'x.svgz', 'icon.svg?raw', 'README', 'a.html', 'notes.txt', 'x.constructor', 'x.__proto__', 'png']) {
    assert.equal(imageMime(path), null, path);
  }
  assert.equal(imageMime('docs/images/a.PNG'), 'image/png');
  assert.equal(imageMime('a.b/photo.jpeg'), 'image/jpeg');
  assert.equal(imageMime('anim.gif'), 'image/gif');
  assert.equal(imageMime('x.webp'), 'image/webp');
});

test('a directory under a 32,768-character path: its rows stay within the list budget, and the page moves on', async () => {
  const { dirRowsHtml, LIST_HTML_MAX } = await import('../ui.js');
  const path = '&'.repeat(32_768);
  const page = Array.from({ length: 1_000 }, (_, i) => ({ name: `f${i}`, mode: '100644', kind: 'file', oid: X }));
  const { html, shown } = dirRowsHtml({ owner: 'alice', name: 'demo' }, { ref: 'main' }, path, page, new Map());
  // Links to paths that long are page tokens: every row fits, none repeats the path.
  assert.equal(shown, 1_000);
  assert.ok(html.length < LIST_HTML_MAX, `${html.length} bytes`);
  assert.ok(!html.includes('%26%26%26'), 'the path is not written in the rows');
  // Short names: the whole page.
  const short = dirRowsHtml({ owner: 'alice', name: 'demo' }, { ref: 'main' }, 'src', page, new Map());
  assert.equal(short.shown, 1_000);
});

test('the branch picker: 10,000 branches under a long path stay within the list budget, and say how many more', async () => {
  const { branchItems, LIST_HTML_MAX } = await import('../ui.js');
  const md = {
    branches: Array.from({ length: 10_000 }, (_, i) => ({ name: `b${i}`, oid: X })),
    tags: [],
    defaultBranch: 'b0',
    defaultKind: 'branch',
  };
  const rr = { label: 'b0', kind: 'branch' };
  const long = branchItems({ owner: 'alice', name: 'demo', view: 'tree', path: '&'.repeat(32_768) }, md, rr, 'branch', '');
  assert.ok(long.length < LIST_HTML_MAX + 10_000, `${long.length} bytes`);
  assert.ok(!long.includes('%26%26%26'), 'a long path is not repeated in every link');
  const kept = branchItems({ owner: 'alice', name: 'demo', view: 'blob', path: 'src/main.rs' }, md, rr, 'branch', 'b1');
  assert.match(kept, /src\/main\.rs/, 'a short path is kept');
  const names = { ...md, branches: Array.from({ length: 10_000 }, (_, i) => ({ name: `${'n'.repeat(4_096)}${i}`, oid: X })) };
  const many = branchItems({ owner: 'alice', name: 'demo', view: 'tree', path: '' }, names, rr, 'branch', '');
  assert.ok(many.length < LIST_HTML_MAX + 50_000, `${many.length} bytes`);
  assert.match(many, /more: type to narrow the list/);
});

test('long paths and names never repeat into a page: one huge name, deep breadcrumbs, README links, Go to file', async () => {
  const ui = await import('../ui.js');
  const { dirRowsHtml, crumbsPath, archiveResolver, gotoListing, link, expandLink, parseRoute, LIST_HTML_MAX } = ui;
  const { renderMarkdown } = await import('../markdown.js');
  const r = { owner: 'alice', name: 'demo' };
  const rr0 = { ref: 'main', commit: 'c'.repeat(40) };
  const rr = rr0;
  // One entry named with a million ampersands: a bounded row.
  const huge = '&'.repeat(1_048_576);
  const one = dirRowsHtml(r, rr, 'src', [{ name: huge, mode: '100644', kind: 'file', oid: X }], new Map());
  assert.equal(one.shown, 1);
  assert.ok(one.html.length < 20_000, `${one.html.length} bytes`);
  // A 32,768-ampersand folder, then 255 more levels: breadcrumbs stay small.
  const deep = ['&'.repeat(32_768), ...Array.from({ length: 255 }, (_, i) => `d${i}`)].join('/');
  const crumbs = crumbsPath(r, rr, deep, false);
  assert.ok(crumbs.length < 20_000, `${crumbs.length} bytes`);
  // A 7,000-byte README of 1,000 relative links under that folder, on a real store.
  const { GitStore } = await import('../gitstore.js');
  const long = '&'.repeat(32_768);
  const store = new GitStore();
  const C = 'c'.repeat(40);
  store.objects.set(C, { type: 'commit', data: new Uint8Array(), parsed: { oid: C, parents: [], tree: 'root', committer: { time: 1 } } });
  store.objects.set('root', { type: 'tree', data: new Uint8Array(), parsed: [{ name: long, mode: '40000', kind: 'dir', oid: 'dir' }] });
  store.objects.set('dir', { type: 'tree', data: new Uint8Array(), parsed: Array.from({ length: 1_000 }, (_, i) => ({ name: i ? `f${i}` : 'f', mode: '100644', kind: 'file', oid: X })) });
  let lookups = 0;
  const lookup = store.lookup.bind(store);
  store.lookup = (commit, path) => {
    lookups += 1;
    return lookup(commit, path);
  };
  const md = { store };
  const rrC = { ...rr0, commit: C };
  const readme = renderMarkdown('[x](f) '.repeat(1_000), { resolve: archiveResolver(md, rrC, r, long) });
  assert.ok(readme.length < LIST_HTML_MAX, `${readme.length} bytes`);
  const tokens = readme.match(/<a href="#\/~[0-9a-f]+-\d+">/g) || [];
  assert.equal(tokens.length, 1_000, 'every link a token');
  assert.equal(new Set(tokens).size, 1, 'one destination, one token');
  // Query and fragment aliases of one target, and 1,000 distinct targets:
  // the folder's long path is looked up once per README, never per link.
  lookups = 0;
  const aliases = renderMarkdown(Array.from({ length: 1_000 }, (_, i) => `[x](./f?q=${i}#a${i})`).join(' '), { resolve: archiveResolver(md, rrC, r, long) });
  assert.equal(new Set(aliases.match(/#\/~[0-9a-f]+-\d+/g)).size, 1, 'aliases: one token');
  assert.ok(lookups <= 1, `${lookups} full-path lookups`);
  lookups = 0;
  const distinct = renderMarkdown(Array.from({ length: 1_000 }, (_, i) => `[x](${i ? `f${i}` : 'f'})`).join(' '), { resolve: archiveResolver(md, rrC, r, long) });
  assert.equal(new Set(distinct.match(/#\/~[0-9a-f]+-\d+/g)).size, 1_000);
  assert.ok(lookups <= 1, `${lookups} full-path lookups`);
  // A token is the full route when followed.
  const token = link({ ...r, view: 'blob', ref: 'main', path: `${'&'.repeat(32_768)}/f` });
  assert.match(token, /^#\/~[0-9a-f]+-\d+$/);
  // A token of another page instance (another tab's) is never taken for one of this one.
  assert.equal(expandLink(token.replace(/~[0-9a-f]+-/, '~0000-')), '#/');
  const back = parseRoute(expandLink(token));
  assert.deepEqual([back.view, back.ref, back.path], ['blob', 'main', `${'&'.repeat(32_768)}/f`]);
  assert.equal(expandLink('#/~999999999'), '#/', 'an unknown token leads home');
  // Go to file: twelve matches under a 128 KiB folder are listed, or said.
  const dir = '&'.repeat(128 * 1024);
  const found = { paths: Array.from({ length: 12 }, (_, i) => `${dir}/m${i}.txt`), complete: true };
  const menu = gotoListing(r, rr, found);
  const items = (menu.match(/class="item"/g) || []).length;
  assert.ok(items === 12 || /more matching files? not listed/.test(menu), `${items} listed, none said`);
  assert.ok(menu.length < LIST_HTML_MAX + 100_000, `${menu.length} bytes`);
});

test('the code view is bounded before it decodes: an 8 MiB line of ampersands, 8 MiB of newlines', async () => {
  const { codeView } = await import('../ui.js');
  const amp = new Uint8Array(8 * 1024 * 1024).fill(0x26);
  let started = Date.now();
  const one = codeView(amp);
  assert.ok(Date.now() - started < 2_000, `${Date.now() - started} ms`);
  assert.equal(one.lines, 1);
  assert.ok(one.html.length < 100_000, `${one.html.length} bytes`);
  assert.match(one.html, /line cut/);
  assert.match(one.html, /showing the first 2(\.00)? MiB of 8(\.00)? MiB/);
  const nl = new Uint8Array(8 * 1024 * 1024).fill(0x0a);
  started = Date.now();
  const many = codeView(nl);
  assert.ok(Date.now() - started < 2_000, `${Date.now() - started} ms`);
  assert.equal(many.lines, 8 * 1024 * 1024);
  assert.ok(many.html.length < 4 * 1024 * 1024, `${many.html.length} bytes`);
  assert.match(many.html, /20,000 of 8,388,608 lines shown/);
  // An ordinary file: every line, no notice.
  const small = codeView(new TextEncoder().encode('a\nb\n'));
  assert.equal(small.lines, 2);
  assert.doesNotMatch(small.html, /Truncated/);
  assert.equal((small.html.match(/<tr>/g) || []).length, 2);
});

test('folder history within budgets: one file outside the page changes in every commit of a long history', async () => {
  const { GitStore } = await import('../gitstore.js');
  const s = new GitStore();
  const n = 100_000;
  const old = Array.from({ length: 1_000 }, (_, i) => ({ name: `old${i}`, mode: '100644', kind: 'file', oid: X }));
  // Commit k's root: the 1,000 old files and one file changed every commit.
  const rootOf = (k) => `t${k}`;
  for (let k = 0; k < n; k++) {
    const oid = `c${k}`;
    s.objects.set(oid, { type: 'commit', data: new Uint8Array(), parsed: { oid, parents: k ? [`c${k - 1}`] : [], tree: rootOf(k), committer: { time: k } } });
    s.objects.set(rootOf(k), { type: 'tree', data: new Uint8Array(), parsed: [...old, { name: 'zz-busy', mode: '100644', kind: 'file', oid: k.toString(16).padStart(40, '0') }] });
  }
  const started = Date.now();
  const last = s.lastCommits(`c${n - 1}`, '', old.map((f) => f.name));
  assert.ok(Date.now() - started < 3_000, `${Date.now() - started} ms`);
  assert.equal(last.complete, false, 'stopped within the budgets, and said');
  const again = Date.now();
  assert.equal(s.lastCommits(`c${n - 1}`, '', old.map((f) => f.name)), last, 'kept for the next render');
  assert.ok(Date.now() - again < 50);
});

test('content holding the old end-of-file marker text is a visible change', async () => {
  const { commitDiffs } = await import('../ui.js');
  const file = (oid) => [{ name: 'f.txt', mode: '100644', kind: 'file', oid }];
  const before = new TextEncoder().encode('a'.repeat(9_000));
  const after = new TextEncoder().encode(`${'a'.repeat(9_000)}\u0000no-eol\n`);
  const d = commitDiffs(blobStore(file(X), file(Y), { [X]: before, [Y]: after }), 'before', 'after');
  const f = d.listed[0];
  assert.ok(f.kind === 'diff' || f.kind === 'binary', f.kind);
  if (f.kind === 'diff') assert.ok(f.add + f.del > 0, 'a change shown, not an unchanged line');
});

test('a merge of 40,000 parents: its page links the first 8 and counts the rest', async () => {
  const { parentsHtml } = await import('../ui.js');
  const parents = Array.from({ length: 40_000 }, (_, i) => i.toString(16).padStart(40, '0'));
  const html = parentsHtml({ owner: 'o'.repeat(100), name: 'n'.repeat(100) }, parents);
  assert.equal((html.match(/<a /g) || []).length, 8);
  assert.match(html, /39,992 more/);
  assert.ok(html.length < 10_000, `${html.length} bytes`);
});

test('README paths are percent-decoded before lookup: My%20File.md is My File.md, not a file literally named so', async () => {
  const { archiveResolver, parseRoute } = await import('../ui.js');
  const { renderMarkdown } = await import('../markdown.js');
  const { GitStore } = await import('../gitstore.js');
  const s = new GitStore();
  const C = 'c'.repeat(40);
  s.objects.set(C, { type: 'commit', data: new Uint8Array(), parsed: { oid: C, parents: [], tree: 'root', committer: { time: 1 } } });
  s.objects.set('root', { type: 'tree', data: new Uint8Array(), parsed: [
    { name: 'My File.md', mode: '100644', kind: 'file', oid: X },
    { name: 'My%20File.md', mode: '100644', kind: 'file', oid: Y },
  ] });
  const resolve = archiveResolver({ store: s }, { ref: 'main', commit: C }, { owner: 'alice', name: 'demo' }, '');
  const html = renderMarkdown('[a](My%20File.md) [b](My%2520File.md) [c](a%2Fb) [d](%E0%A4%A)', { resolve });
  const hrefs = [...html.matchAll(/href="([^"]+)"/g)].map((m) => parseRoute(m[1].replace(/&amp;/g, '&')).path);
  assert.deepEqual(hrefs, ['My File.md', 'My%20File.md'], 'an encoded slash or a bad escape links nowhere');
});

test('"Go to file" results own their link tokens: 80 searches keep only the last results\' tokens, and old ones lead home', async () => {
  const { gotoRendering, gotoListing, heldLinkTokens, expandLink, beginPage, swapPageUrls } = await import('../ui.js');
  beginPage();
  swapPageUrls();
  const dir = '&'.repeat(128 * 1024);
  const r = { owner: 'alice', name: 'demo' };
  const rr = { ref: 'main', commit: 'c'.repeat(40) };
  const found = { paths: Array.from({ length: 12 }, (_, i) => `${dir}/m${i}.txt`), complete: true };
  const base = heldLinkTokens();
  let first;
  for (let k = 0; k < 80; k++) {
    const html = gotoRendering(() => gotoListing(r, rr, found));
    if (k === 0) first = html.match(/#\/~[0-9a-f]+-\d+/)[0];
  }
  assert.equal(heldLinkTokens() - base, 12, 'only the shown results hold tokens');
  assert.equal(expandLink(first), '#/', 'a replaced result no longer resolves');
});

test('a name of megabytes that is not UTF-8 is escaped only as far as its label shows', async () => {
  const { shownName, dirRowsHtml } = await import('../ui.js');
  const name = '\uDCFF'.repeat(4 * 1024 * 1024);
  const started = Date.now();
  const label = shownName(name, 256);
  assert.ok(Date.now() - started < 50, `${Date.now() - started} ms: built only as far as shown`);
  assert.ok(label.length <= 256 + 4 + 1, `${label.length}`);
  assert.ok(label.startsWith('\\xFF\\xFF'));
  const { html } = dirRowsHtml({ owner: 'alice', name: 'demo' }, { ref: 'main' }, '', [{ name, mode: '100644', kind: 'file', oid: X, invalidName: true }], new Map());
  assert.ok(html.length < 5_000, `${html.length} bytes`);
  // Pairs stay whole at the cut, and short names are as before.
  assert.equal(shownName('\u{1F600}'.repeat(10), 3), '\u{1F600}\u{1F600}…');
  assert.equal(shownName('b\uDCFF\u{1F600}'), 'b\\xFF\u{1F600}');
});
