// Branches and tags in routes. A route ref is a short name, a full name
// (`refs/heads/…`, `refs/tags/…`) or a commit id. A short name can be read
// two ways when a branch and a tag share it, when it itself starts with
// `refs/` (a branch may be called `refs/tags/release`), or when it looks like
// a commit id: such refs always link by their full name, a full name resolves
// to its own kind first, and a full commit id the archive holds is that
// commit (a branch named like it never takes its links over). A link never
// shows another ref than the one it names. A commit id is read in any case
// (as Git and the agent API read it): a name of 40 hexadecimal digits,
// upper- or mixed-case too, always links by its full name.

const COMMIT_ID = /^[0-9a-fA-F]{40}$/;

/** `s` as a commit id (lowercase), or null when it is not one. */
export function commitIdOf(s) {
  const t = String(s || '');
  return COMMIT_ID.test(t) ? t.toLowerCase() : null;
}

/** The name a link to branch or tag `name` (`kind`: 'branch' | 'tag') must
 * carry: the short name when it can mean nothing else, the full name
 * otherwise. */
export function refLinkName(md, kind, name) {
  const other = kind === 'tag' ? md.branches : md.tags;
  const ambiguous = name.startsWith('refs/') || COMMIT_ID.test(name) || other.some((x) => x.name === name);
  if (!ambiguous) return name;
  return kind === 'tag' ? `refs/tags/${name}` : `refs/heads/${name}`;
}

/** Resolve route ref `ref` (empty: the default ref, `md.defaultBranch` of
 * kind `md.defaultKind`, a branch unless said otherwise) to `{ ref, label,
 * kind, commit }`: `ref` is the name links to it carry ([`refLinkName`], or
 * the commit id), `label` its short name; `error` instead of `commit` when it
 * cannot be peeled. Null when the archive has no such ref. */
export function resolveRef(md, ref) {
  let b;
  let t;
  if (!ref) {
    if ((md.defaultKind || 'branch') === 'tag') t = md.tags.find((x) => x.name === md.defaultBranch);
    else b = md.branches.find((x) => x.name === md.defaultBranch);
  } else if (archivedCommit(md.store, ref)) {
    // A commit link (browse at a commit, view a file of it): immutable.
    return resolveCommit(commitIdOf(ref), md.store);
  } else {
    if (ref.startsWith('refs/heads/')) b = md.branches.find((x) => x.name === ref.slice('refs/heads/'.length));
    else if (ref.startsWith('refs/tags/')) t = md.tags.find((x) => x.name === ref.slice('refs/tags/'.length));
    if (!b && !t) {
      // A short name (or a full-looking one no ref of that kind has): the
      // branch of that name, else the tag.
      b = md.branches.find((x) => x.name === ref);
      t = b ? undefined : md.tags.find((x) => x.name === ref);
    }
  }
  const oid = b?.oid || t?.oid;
  if (!oid) return null;
  const kind = b ? 'branch' : t ? 'tag' : 'commit';
  const label = b?.name || t?.name || ref;
  const name = kind === 'commit' ? ref : refLinkName(md, kind, label);
  try {
    return { ref: name, label, commit: md.store.peel(oid), kind };
  } catch (err) {
    // An archived ref that cannot be resolved is an error, not an absent ref.
    return { ref: name, label, error: String(err?.message || err), kind };
  }
}

/** Whether `ref` is the id of an archived object leading to a commit (a
 * commit, or a tag of one), as the agent API counts it: the id of a blob or
 * a tree is not, and a branch named so is then that branch. */
function archivedCommit(store, ref) {
  const id = commitIdOf(ref);
  if (!id || !store.has(id)) return false;
  try {
    store.peel(id);
    return true;
  } catch {
    return false;
  }
}

function resolveCommit(oid, store) {
  try {
    return { ref: oid, label: oid, commit: store.peel(oid), kind: 'commit' };
  } catch (err) {
    return { ref: oid, label: oid, error: String(err?.message || err), kind: 'commit' };
  }
}
