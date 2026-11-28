// A branch and a tag with the same short name stay apart in routes.
import { test } from 'node:test';
import assert from 'node:assert/strict';

import { refLinkName, resolveRef } from '../refs.js';

const A = 'a'.repeat(40);
const B = 'b'.repeat(40);
const C = 'c'.repeat(40);

function md() {
  return {
    defaultBranch: 'main',
    branches: [{ name: 'main', oid: C }, { name: 'release', oid: A }],
    tags: [{ name: 'release', oid: B }, { name: 'v1', oid: C }],
    store: {
      has: (oid) => [A, B, C].includes(oid),
      peel: (oid) => {
        if (oid === 'broken') throw new Error('tag cycle');
        return oid;
      },
    },
  };
}

test('a tag sharing a branch name links by its full name', () => {
  const m = md();
  assert.equal(refLinkName(m, 'tag', 'release'), 'refs/tags/release');
  assert.equal(refLinkName(m, 'branch', 'release'), 'refs/heads/release');
  assert.equal(refLinkName(m, 'tag', 'v1'), 'v1', 'no clash: the short name');
  assert.equal(refLinkName(m, 'branch', 'main'), 'main');
});

test('the full names resolve to their own kind; a short name means the branch', () => {
  const m = md();
  const tag = resolveRef(m, 'refs/tags/release');
  assert.deepEqual([tag.kind, tag.commit, tag.label], ['tag', B, 'release']);
  const branch = resolveRef(m, 'refs/heads/release');
  assert.deepEqual([branch.kind, branch.commit, branch.label], ['branch', A, 'release']);
  const short = resolveRef(m, 'release');
  assert.deepEqual([short.kind, short.commit], ['branch', A]);
  assert.equal(resolveRef(m, 'v1').kind, 'tag');
  assert.equal(resolveRef(m, null).label, 'main', 'empty: the default branch');
  assert.equal(resolveRef(m, 'refs/tags/missing'), null);
  assert.equal(resolveRef(m, C).kind, 'commit');
});

test('a short name that itself starts with refs/ links by its full name', () => {
  const D = 'd'.repeat(40);
  const m = md();
  m.branches.push({ name: 'refs/tags/release', oid: D });
  const link = refLinkName(m, 'branch', 'refs/tags/release');
  assert.equal(link, 'refs/heads/refs/tags/release');
  const b = resolveRef(m, link);
  assert.deepEqual([b.kind, b.commit, b.label, b.ref], ['branch', D, 'refs/tags/release', link]);
  // The tag `release` keeps its own full name.
  assert.equal(resolveRef(m, 'refs/tags/release').commit, B);
  // Without the tag, the branch is still found (not absent).
  m.tags = m.tags.filter((t) => t.name !== 'release');
  assert.equal(resolveRef(m, link).commit, D);
  assert.equal(resolveRef(m, 'refs/tags/release').commit, D, 'a full-looking name no tag has: the branch of that name');
});

test('the default ref resolves by its kind, with a link name that cannot mislead', () => {
  const D = 'd'.repeat(40);
  const m = md();
  // HEAD is the branch called `refs/tags/release`, and a tag `release` exists.
  m.branches.push({ name: 'refs/tags/release', oid: D });
  m.defaultBranch = 'refs/tags/release';
  const head = resolveRef(m, null);
  assert.deepEqual([head.kind, head.commit, head.ref], ['branch', D, 'refs/heads/refs/tags/release']);
  // No branch at all: the tag shown instead, as a tag.
  const t = { ...md(), branches: [], defaultBranch: 'release', defaultKind: 'tag' };
  const shown = resolveRef(t, null);
  assert.deepEqual([shown.kind, shown.commit, shown.ref], ['tag', B, 'release']);
});

test('a commit link is that commit, whatever branch or tag is named like it', () => {
  const m = md();
  // A branch named after commit A's id, pointing at B; a tag named after C's, at A.
  m.branches.push({ name: A, oid: B });
  m.tags.push({ name: C, oid: A });
  assert.deepEqual([resolveRef(m, A).kind, resolveRef(m, A).commit], ['commit', A], 'A, not the branch named A');
  assert.equal(resolveRef(m, C).commit, C, 'C, not the tag named C');
  const branch = refLinkName(m, 'branch', A);
  assert.equal(branch, `refs/heads/${A}`);
  assert.deepEqual([resolveRef(m, branch).kind, resolveRef(m, branch).commit], ['branch', B]);
  const tag = refLinkName(m, 'tag', C);
  assert.equal(tag, `refs/tags/${C}`);
  assert.equal(resolveRef(m, tag).commit, A);
});

test('an archived ref that cannot be peeled is an error, not absent', () => {
  const m = md();
  m.tags.push({ name: 'bad', oid: 'broken' });
  const r = resolveRef(m, 'bad');
  assert.equal(r.kind, 'tag');
  assert.match(r.error, /tag cycle/);
});

test('a full ref name survives the route, in tree and blob links', async () => {
  const { link, parseRoute } = await import('../ui.js');
  for (const view of ['tree', 'blob']) {
    const r = { owner: 'alice', name: 'demo', view, ref: 'refs/tags/release', path: 'src/a.txt' };
    const back = parseRoute(link(r));
    assert.equal(back.ref, 'refs/tags/release');
    assert.equal(back.path, 'src/a.txt');
  }
});

test('a branch named like a commit id in upper or mixed case links by its full name and never takes the commit over', () => {
  const m = md();
  const upper = A.toUpperCase();
  const mixed = `A${A.slice(1)}`;
  m.branches.push({ name: upper, oid: B }, { name: mixed, oid: B });
  assert.equal(refLinkName(m, 'branch', upper), `refs/heads/${upper}`);
  assert.equal(refLinkName(m, 'branch', mixed), `refs/heads/${mixed}`);
  // The short form is the commit (in any case, as the agent API reads it).
  for (const ref of [upper, mixed]) {
    const r = resolveRef(m, ref);
    assert.deepEqual([r.kind, r.commit, r.ref], ['commit', A, A], ref);
  }
  const full = resolveRef(m, `refs/heads/${upper}`);
  assert.deepEqual([full.kind, full.commit], ['branch', B]);
});

test('a branch named after an archived blob or tree id is that branch (the id leads to no commit)', () => {
  const m = md();
  const BLOB = 'e'.repeat(40);
  const has = m.store.has;
  const peel = m.store.peel;
  m.store.has = (oid) => oid === BLOB || has(oid);
  m.store.peel = (oid) => {
    if (oid === BLOB) throw new Error(`${oid} does not lead to a commit`);
    return peel(oid);
  };
  m.branches.push({ name: BLOB, oid: B });
  const r = resolveRef(m, BLOB);
  assert.deepEqual([r.kind, r.commit, r.ref], ['branch', B, `refs/heads/${BLOB}`]);
});
