// Gittonomi archive UI: GitHub-dark-like repository views rendered entirely from
// the verified archive (the in-browser Git store built from segments whose
// bytes matched the signed manifest). Hash routes:
//   #/                         home (archived repositories)
//   #/login                    sign in (with the forge)
//   #/o/r                      code (default branch)
//   #/o/r/tree/<ref>/<path>    directory
//   #/o/r/blob/<ref>/<path>    file
//   #/o/r/commits/<ref>        history
//   #/o/r/commit/<oid>         one commit with its diff
//   #/o/r/archive              storage, provenance, signed manifest, segments, transfer, log
//   #/o/r/settings             access, archive granularity (repository admins), archiving and payment (read-only); the rest is the forge's
//   #/account                  the signed-in user's archiving: who pays, spending, upload limits
//
// Every status shown comes from real state: the signed manifest, this page's own
// verification and transfer counters, and the archiver's status and storage
// endpoints (GET /api/repos/o/r, polled while a repository page is open, and
// GET /api/repos/o/r/storage, read when the Archive tab renders).

import { icon, logo } from './icons.js';
import { renderMarkdown, escapeHtml as e, safeUrl } from './markdown.js';
import { commitIdOf, refLinkName, resolveRef } from './refs.js';
import { linkable } from './gitstore.js';

let ctx = null;
const ui = {
  dd: null,
  branchTab: 'branches',
  branchFilter: '',
  goto: '',
  mdMode: 'preview',
  flash: null,
  loading: null,
  objectUrls: [],
  // Image URLs of the page on screen, and of the page being built, by
  // "blob id|type" (see imageUrl).
  pageUrls: new Map(),
  nextUrls: null,
  // Routes of long-path links of the page on screen, and of the page being
  // built, by token number (see link).
  pageLinks: new Map(),
  nextLinks: null,
  // Tokens of the "Go to file" results rendered while typing (see
  // updateGoto): replaced with the results, dropped when the search is.
  gotoLinks: new Map(),
  // Where link() registers tokens while set (one rendering that owns them).
  linkOwner: null,
  // Archive status of the repository on screen (polled), by "owner/name".
  status: new Map(),
  statusKey: null,
  statusRepo: null,
  statusGen: 0,
  statusTimer: null,
  statusSeen: null,
  // Storage details for the Archive tab: { key, version, res, loading, at, token }.
  storage: null,
  returnTo: null,
  // The page of the directory on screen: { key, start } (see DIR_PAGE).
  dirShown: null,
};

/** Directory entries shown at once (more on request): a directory of any
 * width costs one page of history and rows. */
export const DIR_PAGE = 1_000;

/** Commits one history search (latest change of a path, contributors)
 * walks at most. */
export const HISTORY_SEARCH_MAX = 20_000;
/** Parents of a commit its page links (a merge of thousands: counted). */
const PARENTS_SHOWN = 8;

/** A commit's parents as its page shows them: the first [`PARENTS_SHOWN`]
 * as links, the rest counted. */
export function parentsHtml(r, parents) {
  const c = { parents };
  return `<span class="muted">${c.parents.length.toLocaleString('en')} parent${c.parents.length === 1 ? '' : 's'} ${c.parents.slice(0, PARENTS_SHOWN).map((p) => `<a class="sha" href="${link({ ...r, view: 'commit', oid: p })}">${e(String(p).slice(0, 7))}</a>`).join(' + ')}${c.parents.length > PARENTS_SHOWN ? ` + ${(c.parents.length - PARENTS_SHOWN).toLocaleString('en')} more` : ''}</span>`;
}
/** Commits one page of the commit list shows. */
export const COMMITS_PAGE = 300;

/** HTML one list (directory rows, branch-picker items, "Go to file"
 * results) builds at most: long names and paths repeat in every item's
 * link, so the items past it are counted, not built. */
export const LIST_HTML_MAX = 2 * 1024 * 1024;

/** Characters of a file name a row shows, and its tooltip. */
const NAME_LABEL_MAX = 256;
const NAME_TITLE_MAX = 1_024;

/**
 * `items` rendered by `render` until `max` characters of HTML are built
 * (one item at least, so a list always moves on): `{ html, shown }`, the
 * caller saying what is left (`items.length - shown`).
 */
export function boundedItems(items, render, max = LIST_HTML_MAX) {
  const out = [];
  let size = 0;
  for (const item of items) {
    if (out.length && size >= max) break;
    const html = render(item);
    size += html.length;
    out.push(html);
  }
  return { html: out.join(''), shown: out.length };
}

/** How often the archive status is polled while a repository page is open. */
const STATUS_MS = 3000;
/** How often the storage details are read again while a public zip is being stored. */
const ZIP_POLL_MS = 3000;
/** The longest wait between two reads after a failed one, while a zip is being stored. */
const ZIP_POLL_MAX_MS = 30_000;

// A few icons this view needs beyond icons.js (same 16px line style).
const EXTRA = {
  database: '<ellipse cx="8" cy="3.6" rx="5.25" ry="1.85" fill="none" stroke="currentColor" stroke-width="1.4"/><path d="M2.75 3.6v8.8c0 1 2.35 1.85 5.25 1.85s5.25-.85 5.25-1.85V3.6M2.75 8c0 1 2.35 1.85 5.25 1.85S13.25 9 13.25 8" fill="none" stroke="currentColor" stroke-width="1.4"/>',
  layers: '<path d="M8 1.9 14.1 5 8 8.1 1.9 5z" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linejoin="round"/><path d="M1.9 8.1 8 11.2l6.1-3.1M1.9 11 8 14.1l6.1-3.1" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linejoin="round"/>',
  alert: '<path d="M8 1.9 14.6 13.6H1.4z" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linejoin="round"/><path d="M8 6.1v3.4" stroke="currentColor" stroke-width="1.5" stroke-linecap="round"/><circle cx="8" cy="11.6" r=".9" fill="currentColor"/>',
};
const xicon = (name) => `<svg class="ic" viewBox="0 0 16 16" width="16" height="16" aria-hidden="true">${EXTRA[name] || ''}</svg>`;

/** A finite non-negative number from endpoint data (anything else is 0). */
const num = (v) => (Number.isFinite(Number(v)) && Number(v) > 0 ? Number(v) : 0);
const plural = (n, one, many = `${one}s`) => `${n} ${n === 1 ? one : many}`;
const repoKey = (r) => `${r.owner}/${r.name}`;
/** Long hex (addresses, hashes): head…tail, the whole value in the title. */
const shortHex = (h, head = 12, tail = 6) => {
  const s = String(h || '');
  return s.length > head + tail + 1 ? `${s.slice(0, head)}…${s.slice(-tail)}` : s;
};

// ---------------------------------------------------------------- helpers

export function parseRoute(hash) {
  const parts = String(hash || '').replace(/^#\/?/, '').split('/').filter(Boolean).map((p) => {
    try {
      return decodeURIComponent(p);
    } catch {
      return p;
    }
  });
  if (!parts.length) return { view: 'home' };
  if (parts[0] === 'login' && parts.length === 1) return { view: 'login' };
  if (parts[0] === 'account' && parts.length === 1) return { view: 'account' };
  const [owner, name, kind, ...rest] = parts;
  if (!name) return { view: 'home' };
  const r = { owner, name };
  if (kind === 'tree' || kind === 'blob') return { ...r, view: kind, ref: rest[0] || null, path: rest.slice(1).join('/') };
  if (kind === 'commits') return { ...r, view: 'commits', ref: rest[0] || null };
  if (kind === 'commit') return { ...r, view: 'commit', oid: rest[0] || '' };
  if (kind === 'archive') return { ...r, view: 'archive' };
  if (kind === 'settings') return { ...r, view: 'settings' };
  return { ...r, view: 'tree', ref: null, path: '' };
}

// A name with bytes that are not UTF-8 (see gitstore.js `decodeName`) cannot
// be written in a URL; pages never link one, and this never throws on one.
const LONE_SURROGATE = /[\uD800-\uDBFF](?![\uDC00-\uDFFF])|(?<![\uD800-\uDBFF])[\uDC00-\uDFFF]/g;
const enc = (s) => encodeURIComponent(linkable(s) ? s : String(s).replace(LONE_SURROGATE, '�'));
/** A name as shown: bytes that are not UTF-8 (lone surrogates U+DC80 to
 * U+DCFF, see gitstore.js `decodeName`) as \xNN escapes; every other
 * character, a pair of surrogates (an emoji) included, as it is. */
export function shownName(s, max = Infinity) {
  // Built only as far as it is shown: at most `max` characters, then an
  // ellipsis (a name of megabytes costs what its label shows).
  const t = String(s);
  let out = '';
  for (let i = 0; i < t.length; i++) {
    if (out.length >= max) return `${out}…`;
    const c = t.charCodeAt(i);
    if (c >= 0xd800 && c <= 0xdbff && i + 1 < t.length) {
      const d = t.charCodeAt(i + 1);
      if (d >= 0xdc00 && d <= 0xdfff) {
        out += t.slice(i, i + 2);
        i += 1;
        continue;
      }
    }
    out += c >= 0xdc80 && c <= 0xdcff ? `\\x${(c - 0xdc00).toString(16).toUpperCase()}` : t[i];
  }
  return out;
}
const encPath = (p) => p.split('/').filter(Boolean).map(enc).join('/');

/** Characters of a path a link writes into the page; a longer one is a
 * token (see link). */
export const LINK_PATH_MAX = 1_024;
let linkSeq = 0;
/** This page instance's token namespace: a token copied into another tab
 * (another registry) is never taken for one of its own. */
const LINK_NS = Array.from(crypto.getRandomValues(new Uint8Array(6)), (b) => b.toString(16).padStart(2, '0')).join('');

/**
 * The href of route `r`. A tree or file route whose path is longer than
 * [`LINK_PATH_MAX`] is not written out (a page would repeat it in every
 * link: directory rows, breadcrumbs, README links): it is `#/~<n>`, a token
 * of this page that [`expandLink`] turns into the full route when followed
 * (in this tab: a token opened elsewhere leads home).
 */
export function link(r) {
  if ((r.view === 'tree' || r.view === 'blob') && String(r.path || '').length > LINK_PATH_MAX) {
    linkSeq += 1;
    (ui.linkOwner || ui.nextLinks || ui.pageLinks).set(linkSeq, { ...r });
    return `#/~${LINK_NS}-${linkSeq}`;
  }
  return fullLink(r);
}

/** The full route of a token made by [`link`] on the page shown, or null. */
export function expandLink(hash) {
  const m = /^#\/~([0-9a-f]+)-(\d+)$/.exec(String(hash || ''));
  if (!m) return /^#\/~/.test(String(hash || '')) ? '#/' : null;
  if (m[1] !== LINK_NS) return '#/';
  const n = Number(m[2]);
  const r = ui.pageLinks.get(n) || ui.nextLinks?.get(n) || ui.gotoLinks.get(n);
  return r ? fullLink(r) : '#/';
}

/** The href of route `r`, written out whatever its length. */
export function fullLink(r) {
  const base = `#/${enc(r.owner)}/${enc(r.name)}`;
  switch (r.view) {
    case 'tree':
      return r.ref || r.path ? `${base}/tree/${enc(r.ref)}${r.path ? `/${encPath(r.path)}` : ''}` : base;
    case 'blob':
      return `${base}/blob/${enc(r.ref)}/${encPath(r.path)}`;
    case 'commits':
      // No ref: the default branch (a null ref must not become the name "null").
      return r.ref ? `${base}/commits/${enc(r.ref)}` : `${base}/commits`;
    case 'commit':
      return `${base}/commit/${enc(r.oid)}`;
    case 'archive':
      return `${base}/archive`;
    case 'settings':
      return `${base}/settings`;
    default:
      return base;
  }
}

export function timeAgo(t, now = Date.now() / 1000) {
  const s = Math.max(0, Math.round(now - t));
  const units = [[31536000, 'year'], [2592000, 'month'], [86400, 'day'], [3600, 'hour'], [60, 'minute']];
  if (s < 45) return 'just now';
  for (const [secs, name] of units) {
    const n = Math.floor(s / secs);
    if (n >= 1) {
      if (n === 1) return name === 'day' ? 'yesterday' : `last ${name}`.replace('last minute', 'a minute ago').replace('last hour', 'an hour ago');
      return `${n} ${name}s ago`;
    }
  }
  return 'just now';
}

export function fmtSize(n) {
  if (n < 1024) return `${n} Bytes`;
  if (n < 1024 * 1024) return `${(n / 1024).toFixed(1)} KiB`;
  return `${(n / 1024 / 1024).toFixed(2)} MiB`;
}

function day(t) {
  return new Date(t * 1000).toLocaleDateString('en-US', { year: 'numeric', month: 'short', day: 'numeric', timeZone: 'UTC' });
}

export function identicon(name, size = 20) {
  let h = 2166136261;
  for (const ch of String(name)) {
    h ^= ch.codePointAt(0);
    h = Math.imul(h, 16777619) >>> 0;
  }
  let bits = Math.imul(h ^ 0x9e3779b9, 2654435761) >>> 0;
  const color = `hsl(${h % 360} 60% 58%)`;
  let rects = '';
  for (let y = 0; y < 5; y++) {
    for (let x = 0; x < 3; x++) {
      if (bits & 1) {
        rects += `<rect x="${x}" y="${y}" width="1" height="1"/>`;
        if (x < 2) rects += `<rect x="${4 - x}" y="${y}" width="1" height="1"/>`;
      }
      bits >>>= 1;
    }
  }
  const svg = `<svg xmlns="http://www.w3.org/2000/svg" viewBox="-0.75 -0.75 6.5 6.5" shape-rendering="crispEdges"><rect x="-0.75" y="-0.75" width="6.5" height="6.5" fill="#262c36"/><g fill="${color}">${rects}</g></svg>`;
  return `<img class="avatar" width="${size}" height="${size}" alt="" src="data:image/svg+xml;utf8,${encodeURIComponent(svg)}">`;
}

/** `s` cut to `n` characters (a surrogate pair never split), with an
 * ellipsis when cut: what a row shows of a text of any length. */
export function clip(s, n) {
  const t = String(s ?? '');
  if (t.length <= n) return t;
  let k = n;
  const last = t.charCodeAt(k - 1);
  if (last >= 0xd800 && last <= 0xdbff) k -= 1;
  return `${t.slice(0, k)}…`;
}
/** Characters of a commit subject shown in a row (lists repeat it). */
export const TITLE_MAX = 200;
/** Characters of an author name shown. */
const NAME_MAX = 100;
/** Characters of a commit message's body shown on its page. */
const MESSAGE_MAX = 65_536;
/** A commit's subject as rows show it: its first line, clipped (the first
 * line is found without splitting the whole message). */
export const title = (msg) => {
  const m = String(msg || '');
  const nl = m.indexOf('\n');
  return clip(nl < 0 ? m : m.slice(0, Math.min(nl, TITLE_MAX + 1)), TITLE_MAX);
};
const who = (person) => clip(person?.name, NAME_MAX);

function isBinary(bytes) {
  const n = Math.min(bytes.length, 8000);
  for (let i = 0; i < n; i++) if (bytes[i] === 0) return true;
  return false;
}

const textDecoder = new TextDecoder('utf-8');

/** Distinct images one page shows (more are their alt text). */
export const PAGE_MAX_IMAGES = 256;

/**
 * The URL of image blob `oid` for the page being built: one per blob and
 * type, reused however many times the page refers to it, and kept until a
 * page that no longer shows it replaces this one (see render). Null past
 * [`PAGE_MAX_IMAGES`] distinct images.
 */
export function imageUrl(oid, bytes, type) {
  if (!ui.nextUrls) return objectUrl(bytes, type);
  const key = `${oid}|${type}`;
  let url = ui.nextUrls.get(key);
  if (url) return url;
  if (ui.nextUrls.size >= PAGE_MAX_IMAGES) return null;
  url = ui.pageUrls.get(key) || URL.createObjectURL(new Blob([bytes], { type }));
  ui.nextUrls.set(key, url);
  return url;
}

/** A page starts being built: its images get URLs of their own (see
 * imageUrl), the previous page's stay valid until it is replaced. */
export function beginPage() {
  ui.nextUrls = new Map();
  ui.nextLinks = new Map();
}

/** After a page is shown: the previous page's image URLs it does not use
 * any more are revoked. */
export function swapPageUrls() {
  const next = ui.nextUrls || new Map();
  for (const [key, url] of ui.pageUrls) if (!next.has(key)) URL.revokeObjectURL(url);
  ui.pageUrls = next;
  ui.nextUrls = null;
  ui.pageLinks = ui.nextLinks || new Map();
  ui.nextLinks = null;
}

/** A URL for a file the user opens or downloads now (Raw, Download): the
 * 64 newest are kept. */
function objectUrl(bytes, type = 'application/octet-stream') {
  const url = URL.createObjectURL(new Blob([bytes], { type }));
  ui.objectUrls.push(url);
  if (ui.objectUrls.length > 64) URL.revokeObjectURL(ui.objectUrls.shift());
  return url;
}

// Raster images only. SVG is a document that can run script: as a blob URL it
// would carry this page's origin (opened in a tab, it could rewrite local trust
// state), so archived SVG is shown as source text, never as an image.
const MIME = { png: 'image/png', jpg: 'image/jpeg', jpeg: 'image/jpeg', gif: 'image/gif', webp: 'image/webp' };

/** The image type a file is shown as, from its name: one of MIME, or null. */
export function imageMime(path) {
  const name = String(path).split('/').pop();
  const dot = name.lastIndexOf('.');
  const ext = dot < 0 ? '' : name.slice(dot + 1).toLowerCase();
  return Object.hasOwn(MIME, ext) ? MIME[ext] : null;
}

function joinPath(dir, rel) {
  const parts = rel.split('/').filter((p) => p && p !== '.');
  // The usual case, no "..": the folder kept as it is, the rest appended.
  if (!parts.includes('..')) return dir && parts.length ? `${dir}/${parts.join('/')}` : dir || parts.join('/');
  const out = dir ? dir.split('/') : [];
  for (const part of parts) {
    if (part === '..') out.pop();
    else out.push(part);
  }
  return out.join('/');
}

/** Characters of folder paths one page's README links may copy (a link
 * climbing with ".." rebuilds its folder's path): past it, such links are
 * text. */
const RESOLVE_MAX_CHARS = 8 * 1024 * 1024;

// ---------------------------------------------------------------- repo model

/** The shown snapshot (state.view): manifest, store and refs, all from one version. */
function model() {
  const v = ctx.state.view;
  const m = v.manifest;
  const branches = m.refs.filter((r) => r.name.startsWith('refs/heads/')).map((r) => ({ name: r.name.slice(11), oid: r.oid }));
  const tags = m.refs.filter((r) => r.name.startsWith('refs/tags/')).map((r) => ({ name: r.name.slice(10), oid: r.oid }));
  const head = m.head.replace(/^refs\/heads\//, '');
  // The default branch may be unborn (or deleted) while other refs exist: show
  // the first archived branch, else the highest tag (natural order), and say so.
  let shown = head;
  let shownKind = 'branch';
  if (!branches.some((b) => b.name === head)) {
    const byName = (a, b) => a.name.localeCompare(b.name, undefined, { numeric: true });
    // A tag shown as the fallback must not be mistaken for the HEAD branch.
    if (branches.length) shown = [...branches].sort(byName)[0].name;
    else if (tags.length) {
      shown = [...tags].sort(byName).pop().name;
      shownKind = 'tag';
    }
  }
  // Archived means the HEAD *branch* is there (a tag with the same name is not it).
  const headArchived = branches.some((b) => b.name === head);
  return { m, store: v.store, branches, tags, defaultBranch: headArchived ? head : shown, defaultKind: headArchived ? 'branch' : shownKind, headBranch: head, headArchived, view: v };
}

/** The repository is shown once a store exists for its archive (a newer
 * version keeps the previous view until it is completely unpacked). */
function loaded(r) {
  const v = ctx.state.view;
  return !!(v && v.owner === r.owner && v.name === r.name);
}

// ---------------------------------------------------------------- chrome

function header(r) {
  const s = ctx.state;
  const crumbs = r && r.owner
    ? `<span class="sep">/</span><a href="#/">${e(r.owner)}</a><span class="sep">/</span><a class="repo-name" href="${link({ ...r, view: 'tree' })}">${e(r.name)}</a>`
    : '';
  const user = s.login
    ? `<a class="icon-btn" id="new-repo-link" href="${e(forgeWeb())}/repo/create" title="New repository">${icon('plus')}</a><a class="user-chip" id="account-link" href="#/account" title="Your account: who pays for archiving">${identicon(s.login, 24)}<span>${e(s.login)}</span></a><button class="icon-btn" data-action="logout" title="Sign out">${icon('signout')}</button>`
    : `<a class="btn small" href="#/login">Sign in</a>`;
  return `<a class="brand" href="#/">${logo(32)}<span class="word">Gittonomi</span></a><div class="crumbs">${crumbs}</div>
    <div class="header-right">${archiveBadge(r)}${user}</div>`;
}

/**
 * The verification badge says only what is true for this page: green once the
 * repository shown was built from bytes checked against its signed manifest,
 * "verifying" while it loads, red when it failed, and nothing on pages that show
 * no archive content (home, sign-in).
 */
function archiveBadge(r) {
  if (!r || !r.owner) return '';
  const s = ctx.state;
  if (loaded(r)) {
    const v = s.view;
    return `<span class="Label success" id="archive-badge" data-state="verified" title="Everything shown for ${e(r.owner)}/${e(r.name)} was checked against signed manifest v${v.version} (key ${e(v.verified.keyId)})">${icon('shield')} verified archive v${v.version}</span>`;
  }
  if (ui.loading?.failed && ui.loading.notArchived && ui.loading.owner === r.owner && ui.loading.name === r.name) {
    return `<span class="Label" id="archive-badge" data-state="empty" title="This repository exists in the forge but has no archived version yet: nothing to verify">${icon('box')} not archived yet</span>`;
  }
  if (ui.loading?.failed && ui.loading.owner === r.owner && ui.loading.name === r.name) {
    return `<span class="Label danger" id="archive-badge" data-state="failed" title="This archive could not be verified; nothing from it is shown">${icon('x')} not verified</span>`;
  }
  return `<span class="Label attention" id="archive-badge" data-state="verifying" title="Checking the signed manifest and every piece before anything is shown">${icon('shield')} verifying</span>`;
}

function repoNav(r) {
  const s = ctx.state;
  const count = loaded(r) ? (() => {
    try {
      const md = model();
      const rr = resolveRef(md, null);
      return rr && !rr.error ? md.store.count(rr.commit) : '';
    } catch {
      return '';
    }
  })() : '';
  const tab = (view, label, ic, extra = '') => {
    const on = r.view === view || (view === 'tree' && (r.view === 'blob'));
    return `<a class="${on ? 'selected' : ''}" href="${link({ ...r, view, ref: null, path: '' })}">${icon(ic)}${label}${extra}</a>`;
  };
  const v = loaded(r) ? `<span class="counter">v${s.view.version}</span>` : '';
  return tab('tree', 'Code', 'code') + tab('commits', 'Commits', 'history', count !== '' ? `<span class="counter">${count}</span>` : '') + tab('archive', 'Archive', 'shield', v)
    + (s.login ? tab('settings', 'Settings', 'gear') : '');
}

function repoTitle(r) {
  const s = ctx.state;
  const m = loaded(r) ? s.view.manifest : null;
  const vis = m ? repoVisibilityHtml(r, m) : '';
  const live = s.live && m ? `<span class="Label" title="This page follows new archived versions and shows each one once it is verified">${icon('pulse')} Live</span>` : '';
  return `<div class="repo-title"><div class="repo-title-row">${identicon(r.owner, 24)}<h1><a href="${link({ ...r, view: 'tree' })}">${e(r.name)}</a></h1>${vis}${live}</div>
    <div class="repo-status">${archiveStatusHtml(r)}${peerStateHtml(r)}</div></div>`;
}

/**
 * The repository's visibility and how its archive is stored, as two labels.
 * The visibility is the forge's, now (the status poll, else the home page's
 * list); the manifest's `forge.visibility` is the archive's storage: `private`
 * means sealed, which every new archive is, public repositories included.
 */
function repoVisibilityHtml(r, m) {
  const sealed = m.forge.visibility === 'private';
  const polled = ui.status.get(repoKey(r))?.data?.repository_visibility;
  const listed = (ctx.archives || []).find((a) => a.owner === r.owner && a.name === r.name)?.visibility;
  // A plaintext archive is only ever a public repository's.
  const visibility = polled || listed || (sealed ? null : 'public');
  const vis = visibility ? `<span class="Label" data-visibility="${visibility}">${visibility === 'private' ? `${icon('lock')} Private` : 'Public'}</span>` : '';
  const store = sealed
    ? `<span class="Label" data-storage="sealed" title="Every segment and manifest is encrypted before it is stored on Autonomi">${icon('shield')} Sealed</span>`
    : '<span class="Label" data-storage="clear" title="Stored on Autonomi in clear: an older archive of a public repository">In clear</span>';
  return `<span id="repo-visibility">${vis}${store}</span>`;
}

// ---------------------------------------------------------------- archive status

/** The page's own failed load of r, if any: its error text. */
function loadError(r) {
  const l = ui.loading;
  if (!l || !l.failed || l.owner !== r.owner || l.name !== r.name) return null;
  return l.error || ctx.state.errors.at(-1) || 'error';
}

const AUTONOMI_DOWN = /store unavailable|not available from Autonomi/i;
// The archiver confirmed with the forge that the repository's Git working copy
// is missing (for example after the demo's destroy): an expected state, not an
// archiver fault. A forge that is merely busy (also 503) is not this.
const FORGE_COPY_MISSING = /^forge: no working copy\b/i;
const forgeCopyNote = (archived) =>
  `The forge has no working copy of this repository (it answers 503), so nothing new can be archived until it is restored. ${archived ? 'The repository shown here is the archived version, read from Autonomi.' : 'Nothing was archived from it yet.'}`;

/**
 * What the archiver says about r (polled status endpoint), plus what this page
 * saw itself (a 503 from Autonomi while loading). The text always starts with
 * the newest version known to be archived on Autonomi: the archiver's head
 * version, or the signed manifest this page verified, whichever is newer.
 */
/** "45 s", "5 min", "1 min 30 s", "2 h 5 min". */
function duration(secs) {
  const h = Math.floor(secs / 3600);
  const m = Math.floor((secs % 3600) / 60);
  const s = secs % 60;
  if (h) return m ? `${h} h ${m} min` : `${h} h`;
  if (!m) return `${s} s`;
  return s ? `${m} min ${s} s` : `${m} min`;
}

/**
 * An amount in the smallest unit (a decimal string of atto or wei, 10^18 per
 * unit) as units with up to 6 significant decimals: "0.000123 ANT".
 */
export function fmtUnits(raw, unit) {
  let v;
  try {
    v = BigInt(String(raw ?? '0'));
  } catch {
    return `? ${unit}`;
  }
  const neg = v < 0n;
  if (neg) v = -v;
  const whole = v / 10n ** 18n;
  let frac = (v % 10n ** 18n).toString().padStart(18, '0');
  // Keep up to 6 significant digits of the fraction.
  const firstSig = frac.search(/[1-9]/);
  frac = firstSig < 0 ? '' : frac.slice(0, Math.min(18, Math.max(6, firstSig + 4))).replace(/0+$/, '');
  return `${neg ? '-' : ''}${whole}${frac ? `.${frac}` : ''} ${unit}`;
}

/**
 * An amount in the smallest unit (atto or wei) as units, every decimal kept
 * ("0.0123"): what a field shows, so saving it again changes nothing.
 */
export function exactUnits(raw) {
  let v;
  try {
    v = BigInt(String(raw ?? '0'));
  } catch {
    return '';
  }
  if (v < 0n) return '';
  const whole = v / 10n ** 18n;
  const frac = (v % 10n ** 18n).toString().padStart(18, '0').replace(/0+$/, '');
  return `${whole}${frac ? `.${frac}` : ''}`;
}

/**
 * Units typed by a person ("2", "0.5", "0,01") as a decimal string of the
 * smallest unit (10^18 per unit), or null when it is not an amount above 0
 * with at most 18 decimals.
 */
export function parseUnits(text) {
  const t = String(text ?? '').trim().replace(',', '.');
  const m = /^(\d*)(?:\.(\d*))?$/.exec(t);
  if (!m || (m[1] === '' && (m[2] ?? '') === '')) return null;
  const frac = m[2] ?? '';
  if (frac.length > 18) return null;
  const v = BigInt(m[1] || '0') * 10n ** 18n + BigInt(frac.padEnd(18, '0') || '0');
  return v > 0n ? v.toString() : null;
}

export function archiveStatusInfo(polled, shownVersion, pageError, liveError = null) {
  const d = polled && polled.ok ? polled.data || {} : null;
  const head = Math.max(num(d?.head_version), num(shownVersion));
  const main = head > 0 ? `Archived v${head} on Autonomi` : '';
  const out = (state, mainText, note, tone = '') => ({ state, main: mainText, note, tone });
  if (pageError && AUTONOMI_DOWN.test(pageError)) {
    return out('error', main, `Autonomi unavailable: ${pageError.replace(/^manifest: HTTP 503: /, '').replace(/^manifest not available from Autonomi: /, '')}`, 'danger');
  }
  if (!polled) return out(head > 0 ? 'archived' : 'unknown', main || 'Checking the archive status…', '');
  if (!d) {
    if (polled.status === 404) return out('unknown', main || 'Not archived', main ? '' : 'there is no archive of this repository that you can read', '');
    if (polled.status === 0) return out('unknown', main || 'Archive status unknown', 'the archiver is unreachable', 'attention');
    return out('error', main, `Archiver error: ${polled.error || `HTTP ${polled.status}`}`, 'danger');
  }
  // The worker loop wakes at least every 2 s: idle with an old last pass means
  // it is stalled, and any error shown would be stale.
  const w = d.worker;
  if (w && !w.busy_since && w.last_pass_at && num(w.now) - num(w.last_pass_at) > 60) {
    return out('error', main, `Archiver stalled: its worker has not run for ${duration(num(w.now) - num(w.last_pass_at))}; restart the archiver`, 'danger');
  }
  // A pass may be long (a large split walks, uploads take minutes), not this
  // long: one busy for over BUSY_STALL_SECS is reported as stuck.
  if (w && w.busy_since && num(w.now) - num(w.busy_since) > BUSY_STALL_SECS) {
    return out('error', main, `Archiver stuck: its worker has been on one pass for ${duration(num(w.now) - num(w.busy_since))}; see its log, then restart it`, 'danger');
  }
  if (d.last_error) {
    const err = String(d.last_error);
    if (FORGE_COPY_MISSING.test(err)) return out('forge-missing', main, head > 0 ? 'Forge copy missing: serving the archived version from Autonomi' : 'Forge copy missing: nothing archived yet', 'attention');
    return out('error', main, AUTONOMI_DOWN.test(err) ? `Autonomi unavailable: ${err}` : `Archiver error: ${err}`, 'danger');
  }
  if (d.state === 'frozen') return out('error', main, 'Archiver error: archiving is stopped (the visibility changed in the forge; an operator must act)', 'danger');
  // A newer version is archived but this page could not load it yet: say what
  // is shown, which version failed, and why.
  if (liveError && num(shownVersion) > 0 && liveError.version != null && num(liveError.version) > num(shownVersion)) {
    return out('behind', main, `Showing v${num(shownVersion)}: v${num(liveError.version)} could not be loaded yet (${liveError.message}); retrying`, 'attention');
  }
  if (liveError && num(shownVersion) > 0 && liveError.version == null && num(d.head_version) > num(shownVersion)) {
    return out('behind', main, `Showing v${num(shownVersion)}: the newer version could not be loaded yet (${liveError.message}); retrying`, 'attention');
  }
  // A pending generation is opened by a push (the post-receive hook) and also by the archiver's
  // periodic reconcile check (every 30 s, for every archive), which archives
  // whatever the forge has that is not archived yet: say exactly that.
  if (num(d.change_gen) > num(d.clean_gen)) return out('archiving', main, head > 0 ? 'Archiving: checking the forge for a new push…' : 'Archiving: checking the forge for the first push…', 'attention');
  if (head > 0) return out('archived', main, d.state === 'tombstoned' ? 'the repository was deleted in the forge; its archive remains' : '', '');
  return out('unknown', 'Not archived yet', 'push to this repository on the forge to create the first version', '');
}

function archiveStatusHtml(r) {
  const polled = ui.status.get(repoKey(r)) || null;
  const shown = loaded(r) ? ctx.state.view.version : 0;
  const le = ctx.state.liveError;
  const st = archiveStatusInfo(polled, shown, loadError(r), loaded(r) && le && le.archiveId === ctx.state.view.archiveId ? le : null);
  const dot = st.state === 'archiving' ? '<span class="spinner small"></span>' : '<span class="dot"></span>';
  const text = st.main && st.note ? `<strong>${e(st.main)}</strong><span class="note ${st.tone}"> · ${e(st.note)}</span>` : st.main ? `<strong>${e(st.main)}</strong>` : `<span class="note ${st.tone}">${e(st.note)}</span>`;
  const checked = polled?.at ? ` Last checked ${new Date(polled.at).toLocaleTimeString()}.` : '';
  const detail = st.state === 'forge-missing' ? ` ${forgeCopyNote(num(polled?.data?.head_version) > 0)} Archiver: ${polled?.data?.last_error}` : '';
  const tip = `Archiver status of this repository (GET /api/repos/${r.owner}/${r.name}, checked every ${STATUS_MS / 1000} s while this page is open).${checked}${detail}`;
  return `<span class="status-item" id="archive-status" data-state="${st.state}" title="${e(tip)}">${dot}<span class="status-text">${text}</span></span>`;
}

// ---------------------------------------------------------------- peer state

/** The archive id of r, if this page opened it. */
function archiveIdOf(r) {
  const s = ctx.state;
  if (loaded(r)) return s.view.archiveId;
  // While loading: once its manifest verified (s.archiveId is then the archive of r).
  if (s.verifiedFor === repoKey(r)) return s.archiveId;
  return null;
}

/**
 * How this page got (and shares) the pieces of r, from its own counters:
 * connected (pieces over WebRTC), fallback (peers known but the archiver
 * supplied the bytes), alone (no other peer: fetched from the archiver, then
 * seeding), signed-out (no peer exchange without a session).
 */
export function peerStateInfo({ signedIn, x, seeding, served, rejected, banned, loading = false }) {
  const http = x ? num(x.httpPieces) : 0;
  const serving = seeding && !loading ? ` · seeding, ${plural(served, 'piece')} served` : '';
  // While the first load runs, say what is happening, not what is done.
  const fetchedOrFetching = loading ? 'fetching' : 'fetched';
  if (!signedIn) {
    return { state: 'signed-out', text: 'Sign in to exchange pieces with peers', note: http ? `this page ${fetchedOrFetching === 'fetched' ? 'fetched' : 'is fetching'} ${plural(http, 'piece')} from the archiver over HTTP` : '' };
  }
  if (!x) return null;
  if (x.swarm === 'reconnecting') {
    return { state: 'fallback', text: 'Signaling connection lost: rejoining the peer swarm', note: http ? `${plural(http, 'piece')} from the archiver over HTTP meanwhile` : '' };
  }
  const peerPieces = num(x.peerPieces);
  if (peerPieces > 0) {
    const peers = x.peerIds ? x.peerIds.size : 0;
    return { state: 'connected', text: `WebRTC: received ${plural(peerPieces, 'piece')} from ${plural(peers, 'peer')}`, note: `${http ? `${http} from the archiver over HTTP` : 'none from the archiver'}${serving}` };
  }
  if (x.swarm === 'failed') {
    return { state: 'fallback', text: `Peer swarm unavailable: ${fetchedOrFetching} from the archiver over HTTP`, note: x.swarmError || '' };
  }
  if (num(x.peersAvailable) > 0) {
    if (loading && !http) return null;
    if (rejected > 0) {
      return { state: 'fallback', text: `Peers sent ${plural(rejected, 'bad piece')} (rejected; ${plural(banned, 'peer')} banned): ${fetchedOrFetching} from the archiver over HTTP`, note: serving.replace(/^ · /, '') };
    }
    return { state: 'fallback', text: `No peer delivered the pieces (none reachable, or none had them): ${fetchedOrFetching} from the archiver over HTTP (the archiver reads its hot cache or Autonomi)`, note: serving.replace(/^ · /, '') };
  }
  if (x.peersAvailable === 0) {
    if (loading) return { state: 'alone', text: 'First in the swarm: fetching from the archiver over HTTP', note: '' };
    return seeding
      ? { state: 'alone', text: 'First in the swarm: fetched from the archiver; now seeding to peers', note: plural(served, 'piece') + ' served' }
      : { state: 'alone', text: 'First in the swarm: fetched from the archiver over HTTP', note: '' };
  }
  if (loading) return null;
  if (seeding) return { state: 'alone', text: 'In the peer swarm: seeding to peers', note: `${http ? `${plural(http, 'piece')} came from the archiver over HTTP · ` : ''}${plural(served, 'piece')} served` };
  if (x.swarm === 'joining') return null;
  return { state: 'fallback', text: 'Fetched from the archiver over HTTP', note: x.swarm === 'left' ? 'this page left the swarm of this archive' : '' };
}

function peerStateHtml(r) {
  const s = ctx.state;
  const st = ctx.stats();
  const aid = archiveIdOf(r);
  const x = aid ? ctx.xfer(aid) : null;
  const seeding = !!(s.session && s.node && aid && s.node.archiveId === aid && x && x.swarm === 'joined');
  const p = peerStateInfo({ signedIn: !!s.session, x, seeding, served: num(st.servedPieces), rejected: num(st.rejectedPieces), banned: num(st.bannedPeers), loading: !loaded(r) });
  if (!p) return '';
  // "Sign in" links to the sign-in page (only ever shown signed out).
  const text = p.state === 'signed-out' ? `<a href="#/login">Sign in</a> to exchange pieces with peers` : e(p.text);
  const tip = 'From this page\'s own counters: pieces received over WebRTC (each checked against the signed manifest), pieces fetched from the archiver over HTTP, pieces served to other browsers.';
  return `<span class="status-item" id="peer-state" data-state="${p.state}" title="${e(tip)}">${icon('peers')}<span class="status-text"><span class="main">${text}</span>${p.note ? `<span class="note"> · ${e(p.note)}</span>` : ''}</span></span>`;
}

/** Refresh the status line in place (keeps open menus and focus). */
function paintStatus(r) {
  const el = document.getElementById('archive-status');
  if (el) el.outerHTML = archiveStatusHtml(r);
  const vis = document.getElementById('repo-visibility');
  if (vis && loaded(r)) vis.outerHTML = repoVisibilityHtml(r, ctx.state.view.manifest);
  const holder = document.querySelector('.repo-status');
  if (!holder) return;
  const peer = document.getElementById('peer-state');
  const html = peerStateHtml(r);
  if (peer) peer.outerHTML = html || '';
  else if (html) holder.insertAdjacentHTML('beforeend', html);
}

/** Poll the archive status of the repository on screen; stops on navigation. */
function watchStatus(r) {
  const key = r && r.owner ? repoKey(r) : null;
  if (key === ui.statusKey) return;
  ui.statusKey = key;
  ui.statusRepo = key ? { owner: r.owner, name: r.name } : null;
  ui.statusSeen = null;
  pollStatus();
}

const pendingGen = (res) => !!(res && res.ok && res.data && num(res.data.change_gen) > num(res.data.clean_gen));

function pollStatus() {
  clearTimeout(ui.statusTimer);
  ui.statusTimer = null;
  const gen = ++ui.statusGen;
  const key = ui.statusKey;
  const repo = ui.statusRepo;
  if (!key || !repo) return;
  ctx.repoStatus(repo.owner, repo.name).then((res) => {
    if (gen !== ui.statusGen) return;
    const prev = ui.status.get(key);
    ui.status.set(key, { ...res, at: Date.now() });
    const r = parseRoute(location.hash);
    if (r.owner && repoKey(r) === key) {
      paintStatus(r);
      retryWhenArchived(r, res);
      // Another archive under this name (deleted, then re-created): the page
      // must not keep showing the old one's verified history.
      if (res.ok && res.data?.archive_id && loaded(r) && ctx.state.view.archiveId !== res.data.archive_id) {
        ctx.dropView();
        ui.loading = null;
        // Its settings too (an unlock): they were the other repository's.
        if (ui.settings?.key === key) {
          lockSettings();
          ui.settings = null;
        }
        // Keep polling: the new archive may have no version yet, and the page
        // must load its first one when it arrives (route() keeps this watch).
        ui.statusTimer = setTimeout(pollStatus, 1500);
        route();
        return;
      }
      // The Archive tab's storage panel repeats the archiver's error: refresh it
      // when the error appears, changes or clears.
      const errOf = (x) => (x?.ok ? x.data?.last_error ?? null : null);
      // And when the repository is made public or private: what may be
      // published (the public download) follows.
      const visOf = (x) => (x?.ok ? x.data?.repository_visibility ?? null : null);
      const visChanged = prev && visOf(prev) !== visOf(res);
      if (r.view === 'archive' && (errOf(prev) !== errOf(res) || visChanged)) loadStorage(r, { force: true });
      // On another tab: the storage details shown next are read afresh.
      else if (visChanged && ui.storage?.key?.startsWith(`${key}#`)) ui.storage = null;
    }
    // While a generation is pending, follow it more closely (jobs take seconds).
    ui.statusTimer = setTimeout(pollStatus, pendingGen(res) && !res.data.last_error ? 1500 : STATUS_MS);
  });
}

/** A version newly shown (or a load that finished): check the status again now. */
function noteShownVersion(r) {
  if (!r.owner || !loaded(r) || ui.statusKey !== repoKey(r)) return;
  const v = `${repoKey(r)}@${ctx.state.view.version}`;
  if (ui.statusSeen === v) return;
  ui.statusSeen = v;
  pollStatus();
}

/**
 * A load of r that failed (no archive yet: 404; or a passing failure: a 503,
 * a lost piece) is retried once a version is archived: at once for a version
 * not tried yet (a repository deleted and re-created under the same name is
 * another archive, with its own v1), then with backoff for the same version
 * (5 s, doubling, at most a minute), so a load that keeps failing does not
 * loop. A version already archived loads even while a newer push is still
 * being archived (live following then brings the newer one).
 */
export function retryDue(prev, seen, now) {
  if (prev?.seen !== seen) return { seen, tries: 0, next: now + RETRY_BASE_MS };
  if (now < prev.next) return null;
  const tries = prev.tries + 1;
  return { seen, tries, next: now + Math.min(RETRY_MAX_MS, RETRY_BASE_MS * 2 ** tries) };
}
const RETRY_BASE_MS = 5_000;
const RETRY_MAX_MS = 60_000;

function retryWhenArchived(r, res) {
  const l = ui.loading;
  if (!l || !l.failed || l.owner !== r.owner || l.name !== r.name) return;
  const head = num(res.data?.head_version);
  if (!res.ok || head < 1) return;
  ui.retried = ui.retried || new Map();
  const due = retryDue(ui.retried.get(repoKey(r)), `${res.data?.archive_id || ''}@${head}`, Date.now());
  if (!due) return;
  ui.retried.set(repoKey(r), due);
  ui.loading = null;
  route();
}

// ---------------------------------------------------------------- views

function flashHtml() {
  if (!ui.flash) return '';
  return `<div class="flash ${ui.flash.kind} toast">${icon(ui.flash.kind === 'err' ? 'x' : 'check')}<span>${e(ui.flash.text)}</span></div>`;
}

/** Where things live: the storage boundary of this POC, in one place. */
function boundaryList() {
  return `<ul class="boundary">
    <li>${icon('box')}<div><strong>Durable on Autonomi</strong><span>Repository history: signed manifests, Git-bundle segments and the recovery Pointer.</span></div></li>
    <li>${xicon('layers')}<div><strong>Disposable copies</strong><span>The archiver's hot caches and view repositories, and the forge's Git working copy: they can be rebuilt from Autonomi.</span></div></li>
    <li>${xicon('database')}<div><strong>Metadata (SQLite)</strong><span>Forge: users, tokens, permissions, repository names. Archiver: archive ids, versions, Autonomi addresses and SHA-256 hashes, job state.</span></div></li>
  </ul>`;
}

function homeView() {
  const s = ctx.state;
  const list = ctx.archives || [];
  const forge = ctx.info?.forge_origin || '';
  const stateLabel = (a) => (a.state === 'frozen' ? '<span class="Label attention" title="Archiving is stopped until an operator acts">frozen</span>' : a.state === 'tombstoned' ? '<span class="Label danger" title="The repository was deleted in the forge; its archive remains">deleted in the forge</span>' : '');
  const items = list.map((a) => `<div class="repo-item">${identicon(a.owner, 32)}<div class="grow"><h3><a href="${link({ owner: a.owner, name: a.name, view: 'tree' })}">${e(a.owner)} / ${e(a.name)}</a><span class="Label">${a.visibility === 'private' ? `${icon('lock')} Private` : 'Public'}</span>${stateLabel(a)}</h3>
        <div class="muted meta-line">${num(a.version) > 0
    ? `<span>${icon('box')} Signed manifest v${num(a.version)} on Autonomi</span><span>archived ${a.archived_at ? timeAgo(a.archived_at) : '—'}</span><span class="mono" title="Archive id ${e(a.archive_id)}">archive ${e(String(a.archive_id || '').slice(0, 12))}…</span>`
    : `<span class="Label" data-state="empty">${icon('box')} not archived yet</span><span>nothing pushed to the forge yet, or the first archive is on its way</span>`}</div></div></div>`).join('');
  let main;
  if (ctx.archivesError) {
    main = `<div class="flash err">${xicon('alert')}<span>Could not list the archives: ${e(ctx.archivesError)}.</span></div>`;
  } else if (list.length) {
    const partial = ctx.archivesPartial ? `<div class="flash info" id="home-partial">${icon('alert')}<span>Showing the first ${list.length} repositories the forge listed; it may have more (the list stops at 10,000).</span></div>` : '';
    main = `${partial}<div class="repo-list">${items}</div>`;
  } else {
    const push = forge ? `<div class="copy-field wide"><input readonly value="git push ${e(forge)}/&lt;owner&gt;/&lt;repo&gt;.git main"><button class="btn" data-action="copy" data-text="git push ${e(forge)}/OWNER/REPO.git main" title="Copy">${icon('copy')}</button></div>` : '';
    main = `<div class="Box"><div class="blankslate" id="home-empty">${icon('repo')}<h3>${s.login ? 'No repositories yet' : 'No public repositories yet'}</h3>
      <p>${s.login ? 'Create one with <strong>New repository</strong>, then push to it. ' : ''}After each push, the archiver stores the snapshot it observes on Autonomi as a signed manifest and Git-bundle segments.</p>${push}
      ${s.login ? '' : '<p class="muted"><a href="#/login">Sign in</a> to also see the private archives you can read.</p>'}</div></div>`;
  }
  const newBtn = s.login ? `<a class="btn primary small new-repo" href="${e(forgeWeb())}/repo/create">${icon('repo')} New repository</a>` : '';
  return `<div class="layout"><div><div class="section-head"><h2>Repositories</h2>${list.length ? `<span class="counter">${list.length}</span>` : ''}${newBtn}</div>${main}</div>
    <aside class="sidebar"><section><h2>${logo(20)} Gittonomi</h2><p class="muted">Git history, signed and stored on Autonomi. Browsers fetch it from each other over WebRTC and check every byte against the signed manifest; the archiver is the fallback.</p></section>
    <section><h2>Where things are stored</h2>${boundaryList()}</section>
    <section><h2>${icon('robot')} For agents</h2><p class="muted">Read the archived state at <a href="/api/agent">/api/agent</a>; write through the forge's Gitea-compatible content API. Changes appear here live.</p>
    <div class="copy-field"><input readonly value="${e(location.origin)}/api/agent"><button class="btn" data-action="copy" data-text="${e(location.origin)}/api/agent">${icon('copy')}</button></div></section></aside></div>`;
}

// ---------------------------------------------------------------- account

/**
 * Load (or reload) the account page's data for the signed-in session. A
 * refresh keeps the shown data until the new data arrives.
 */
async function loadAccount(keep = {}) {
  const session = ctx.state.session;
  const shown = keep.refresh && ui.account?.session === session ? ui.account.data : undefined;
  // Each read replaces the state object: an older answer arriving after a
  // newer read (or after a key operation) finds another object and is dropped.
  const mine = { session, loading: true, flash: keep.flash || null, data: shown };
  ui.account = mine;
  try {
    const data = await ctx.accountApi.get(ui.accountAbort?.signal);
    if (ui.account !== mine) return;
    Object.assign(mine, { loading: false, data, error: null });
  } catch (err) {
    if (ui.account !== mine) return;
    Object.assign(mine, { loading: false, error: err.message });
  }
  if (parseRoute(location.hash).view === 'account') render();
}

/** Forget the account page (sign-out, another user): cancel its requests. */
function dropAccount() {
  ui.accountAbort?.abort();
  ui.accountAbort = new AbortController();
  ui.account = null;
}

/**
 * The signed-in user's archiving payments: who pays (the sponsored budget:
 * the archiver's own wallet), what each repository cost, and every recent
 * payment with its measured cost. Read from the archiver; nothing here is
 * estimated.
 */
function accountView() {
  const s = ctx.state;
  if (!s.login) {
    dropAccount();
    return `<div class="Box" id="account-page" data-state="signed-out"><div class="blankslate">${icon('lock')}<h3>Sign in to see your account</h3><p>Who pays for archiving your repositories, and what it cost.</p><a class="btn primary" href="#/login">Sign in</a></div></div>`;
  }
  if (ui.account && ui.account.session !== s.session) dropAccount();
  if (!ui.account) {
    loadAccount();
    return `<div class="Box" id="account-page" data-state="loading"><div class="Box-body muted"><span class="spinner small"></span> Reading your account…</div></div>`;
  }
  const st = ui.account;
  if (st.loading && !st.data) return `<div class="Box" id="account-page" data-state="loading"><div class="Box-body muted"><span class="spinner small"></span> Reading your account…</div></div>`;
  if (st.error && !st.data) return `<div class="Box" id="account-page" data-state="error"><div class="Box-body"><div class="flash err">${xicon('alert')}<span>Could not read your account: ${e(st.error)}</span></div><button class="btn" data-action="account-reload">Retry</button></div></div>`;
  const d = st.data;
  const flash = st.flash ? `<div class="flash ${st.flash.kind}" id="account-flash">${st.flash.kind === 'err' ? xicon('alert') : icon('check')}<span>${e(st.flash.text)}</span></div>` : '';
  // A refresh that failed leaves the last figures shown: say they may be old.
  const stale = st.error ? `<div class="flash err" id="account-stale">${xicon('alert')}<span>Could not refresh your account (${e(st.error)}): the figures below may be out of date.</span><button class="btn" data-action="account-reload">Retry</button></div>` : '';
  const ant = (x) => e(fmtUnits(x, 'ANT'));
  const eth = (x) => e(fmtUnits(x, 'ETH'));
  let pct = 0;
  try {
    const b = BigInt(d.budget_atto);
    pct = b > 0n ? Number((BigInt(d.sponsored.storage_atto) * 1000n) / b) / 10 : 100;
  } catch {
    pct = 0;
  }
  const unlimited = d.budget_unlimited === true;
  const payer = unlimited
    ? `<p id="account-payer"><strong>The archiver's wallet pays</strong> for archiving your repositories, with no budget limit: only its balance and your upload limits below bound what a push may cost.</p>`
    : `<p id="account-payer"><strong>The sponsored budget pays</strong> for archiving your repositories: the archiver's own wallet pays, up to your budget. When it runs out, the forge refuses your pushes (every push must be archived) until an admin raises the budget. The archiver never holds or pays with a wallet of yours.</p>`;
  const budget = unlimited ? `<div class="budget" id="account-budget" data-unlimited="yes"><div class="row"><strong>Spent so far</strong><span>${ant(d.sponsored.storage_atto)} and ${eth(d.sponsored.gas_wei)}</span></div></div>` : `<div class="budget" id="account-budget"><div class="row"><strong>Sponsored budget</strong><span class="muted">${d.budget_is_default ? "the archiver's default" : 'set by an admin'}</span></div>
    <div class="meter" role="img" aria-label="${pct}% used"><span style="width:${Math.min(100, pct)}%"></span></div>
    <div class="row"><span>${ant(d.sponsored.storage_atto)} used of ${ant(d.budget_atto)}${num(d.sponsored.estimated_writes) > 0 ? ` <span class="Label" title="Includes ${e(fmtUnits(d.sponsored.estimated_atto, 'ANT'))} estimated, not measured">incl. estimates</span>` : ''}</span><strong>${ant(d.remaining_atto)} left</strong></div></div>`;
  const repoRows = (d.repos || []).map((x) => `<tr><td data-label="Repository">${x.full_name ? `<a href="#/${e(x.full_name)}">${e(x.full_name)}</a>` : `<span class="mono">${e(shortHex(x.archive_id, 12, 4))}</span>`}</td><td data-label="Writes">${num(x.writes)}</td><td data-label="Bytes">${fmtSize(num(x.bytes))}</td><td data-label="Storage">${ant(x.storage_atto)}${num(x.estimated_writes) > 0 ? ' <span class="Label">incl. estimates</span>' : ''}</td><td data-label="Gas">${eth(x.gas_wei)}</td></tr>`).join('');
  const mainnet = d.network === 'mainnet';
  const retry = mainnet
    ? 'On the public network every payment then halts until the operator has checked the wallet and lifted the halt; only then is it retried.'
    : 'The archiver retries it.';
  const statusNote = {
    failed: `The write failed after paying for some of its chunks; what it paid is counted. ${retry}`,
    withdrawn: 'Not uploaded: just before it, the public zip was no longer wanted (the repository stopped being public, its default branch moved on, or its automatic zips were turned off). Nothing was paid.',
    interrupted: `The archiver stopped during this write; its cost was not measured (its estimate is counted). ${retry}`,
    started: 'Under way.',
  };
  const payRows = (d.payments || []).map((p) => {
    const st = p.status && p.status !== 'done' ? p.status : '';
    const est = p.measured === false;
    // Failed with no debit measured (which does not prove nothing was sent).
    const unpaid = st === 'failed' && !est && String(p.storage_atto) === '0' && String(p.gas_wei) === '0';
    return `<tr data-what="${e(p.what)}" data-archive="${e(p.archive_id)}" data-status="${e(p.status || 'done')}" data-measured="${est ? 'no' : 'yes'}"><td data-label="When">${e(new Date(num(p.at) * 1000).toLocaleString())}</td><td data-label="Repository">${e(p.full_name || shortHex(p.archive_id, 12, 4))}${p.version ? ` v${num(p.version)}` : ''}</td><td data-label="What">${e(p.what)}${st ? ` <span class="Label" title="${e(unpaid ? 'The write failed; no debit was measured for it. The archiver tries it again (if spending was halted meanwhile, only once the operator has checked the wallet and lifted the halt).' : statusNote[st] || '')}">${e(st)}</span>` : ''}</td><td data-label="Bytes">${fmtSize(num(p.bytes))}</td><td data-label="Storage">${ant(p.storage_atto)}${est ? ' <span class="Label" title="The wallet could not be read after this write, or the archiver stopped during it: this is the estimate made when it started, counted against the budget, not a measurement">estimated</span>' : ''}${!st && !est && String(p.storage_atto) === '0' ? ' <span class="muted" title="Its chunks were already on the network: Autonomi stores existing content for free">(already stored)</span>' : ''}</td><td data-label="Gas">${eth(p.gas_wei)}</td></tr>`;
  }).join('');
  return `<div class="settings" id="account-page" data-state="${st.error ? 'stale' : 'ok'}">${stale}${flash}
    <div class="Box"><div class="Box-header"><strong>${icon('shield')} Who pays for archiving</strong><span class="meta">kept by the archiver · ${e(d.login)}</span></div><div class="Box-body">
      ${payer}${budget}${limitsBox(d)}
      <p class="note-text">Every push to your repositories is archived on Autonomi: a segment with what it brings, a signed manifest, a sealed recovery record and a Pointer update (so the archive can be found again from Autonomi alone). Autonomi charges per chunk (at least 3 per write) in payment tokens, plus gas for the transactions. Each cost is measured: the paying wallet's balances before and after the write. When they cannot be read after a write, or the archiver stopped during it, the estimate made when it started is counted instead and marked <em>estimated</em>${num(d.sponsored.estimated_writes) > 0 ? ` (here ${plural(num(d.sponsored.estimated_writes), 'write')}, ${ant(d.sponsored.estimated_atto || '0')})` : ''}. ${mainnet ? "This archive is on Autonomi's public network: the tokens are real, paid from the operator's own wallet, and a write that does not finish cleanly halts all spending until the operator has checked the wallet." : 'On this local devnet the tokens are test tokens.'}</p></div></div>
    <div class="Box"><div class="Box-header"><strong>Spending per repository</strong><span class="meta">every write charged to you</span></div><div class="table-scroll"><table class="grid compact stack" id="account-repos"><thead><tr><th>Repository</th><th>Writes</th><th>Bytes</th><th>Storage</th><th>Gas</th></tr></thead><tbody>${repoRows || '<tr><td colspan="5" class="muted">Nothing paid yet: push to one of your repositories.</td></tr>'}</tbody></table></div>${num(d.repos_total) > (d.repos || []).length ? `<div class="Box-row muted" id="account-repos-more">${(num(d.repos_total) - (d.repos || []).length).toLocaleString('en')} more repositories, with older payments, are not listed (the ${(d.repos || []).length} with the newest are). Your totals above count them all.</div>` : ''}</div>
    <div class="Box"><div class="Box-header"><strong>Recent payments</strong><span class="meta">newest first</span></div><div class="table-scroll"><table class="grid compact stack" id="account-payments"><thead><tr><th>When</th><th>Repository</th><th>What</th><th>Bytes</th><th>Storage</th><th>Gas</th></tr></thead><tbody>${payRows || '<tr><td colspan="6" class="muted">No payments yet.</td></tr>'}</tbody></table></div></div>
  </div>`;
}

/**
 * The account's upload limits: the most one push may be estimated to cost.
 * A push over one is refused, and `git push` names this page.
 */
function limitsBox(d) {
  const l = d.limits;
  if (!l) return '';
  const def = `${exactUnits(l.default_atto)} ANT and ${exactUnits(l.default_gas_wei)} ETH`;
  const both = l.atto_is_default && l.gas_is_default;
  return `<form class="limits" id="account-limits" autocomplete="off"><div class="row"><strong>Upload limits</strong><span class="muted">${both ? 'the defaults' : 'set by you'}</span></div>
    <p class="note-text">The most one push may be estimated to cost. A push over a limit is refused before it is accepted, and <code>git push</code> says why: raise a limit here for a very large push, or while prices on the network are high.</p>
    <div class="row"><label for="limit-ant">Tokens per push</label><span><input id="limit-ant" name="ant" inputmode="decimal" size="12" value="${e(exactUnits(l.max_push_atto))}" required> ANT</span></div>
    <div class="row"><label for="limit-eth">Gas per push</label><span><input id="limit-eth" name="eth" inputmode="decimal" size="12" value="${e(exactUnits(l.max_push_gas_wei))}" required> ETH</span></div>
    <div class="row"><span class="muted">Defaults: ${e(def)}</span><span><button class="btn" type="button" data-action="account-limits-default"${both ? ' disabled' : ''}>Use the defaults</button> <button class="btn primary" type="submit" id="limit-save">Save</button></span></div></form>`;
}

/** Save the account's upload limits (`null`s: the defaults) and show them. */
async function saveLimits(body) {
  const st = ui.account;
  if (!st?.data) return;
  const flash = (kind, text) => {
    if (ui.account !== st) return;
    st.flash = { kind, text };
    render();
  };
  try {
    const res = await ctx.accountApi.setLimits(body, ui.accountAbort?.signal);
    if (ui.account !== st) return;
    st.data.limits = { ...st.data.limits, ...res };
    flash('ok', `Saved: a push may cost at most ${exactUnits(res.max_push_atto)} ANT and ${exactUnits(res.max_push_gas_wei)} ETH.`);
  } catch (err) {
    flash('err', `Could not save the upload limits: ${err.message}`);
  }
}

// ---------------------------------------------------------------- settings

/** A worker pass busy for longer is reported as stuck (the longest walk is 15 minutes). */
const BUSY_STALL_SECS = 30 * 60;

const SETTINGS_UNLOCK_MS = 10 * 60 * 1000;

/** The forge's web UI (Gitea), where repositories, accounts and settings live. */
const forgeWeb = () => ctx.info?.forge_web || ctx.info?.forge_origin || '';
/**
 * Sign in with the forge, coming back to this page: from the sign-in page,
 * back to the repository page it was opened from (if any).
 */
function signInHref() {
  const here = location.hash && !location.hash.startsWith('#/login') ? location.hash : ui.returnTo;
  return `/auth/login?return=${encodeURIComponent(here ? `/${here}` : '/')}`;
}

/**
 * Forget the settings unlock everywhere: on expiry (a timer, not a render),
 * leaving the repository, signing out or a lost session. The epoch makes any
 * unlock or save still in flight discard its result instead of restoring it.
 */
function lockSettings() {
  ui.settingsEpoch = (ui.settingsEpoch || 0) + 1;
  // Cancel every settings request still in flight.
  ui.settingsAbort?.abort();
  ui.settingsAbort = new AbortController();
  const st = ui.settings;
  if (!st) return;
  clearTimeout(st.timer);
  st.timer = null;
  st.unlocked = false;
  st.until = 0;
}

/** Keep this repository's settings unlocked (Gitea said `admin`) for at most 10 minutes. */
function holdUnlock(st, admin, until = Date.now() + SETTINGS_UNLOCK_MS) {
  clearTimeout(st.timer);
  Object.assign(st, { unlocked: true, admin, until });
  // The timer locks whatever settings state is unlocked when it fires.
  st.timer = setTimeout(() => {
    if (ui.settings?.unlocked && Date.now() >= ui.settings.until - 50) {
      lockSettings();
      if (parseRoute(location.hash).view === 'settings') render();
    }
  }, Math.max(0, until - Date.now()));
}

/** Whether this tab may change the settings now (admin confirmed, unlock still held). */
function settingsEditable(st) {
  if (st?.unlocked && Date.now() >= st.until) lockSettings();
  return !!(st?.unlocked && st.admin);
}

/** The abort signal settings requests carry (replaced, and the old one fired, on every lock). */
function settingsSignal() {
  if (!ui.settingsAbort) ui.settingsAbort = new AbortController();
  return ui.settingsAbort.signal;
}

async function loadSettings(r) {
  const key = repoKey(r);
  const prev = ui.settings;
  // Settings are cached per repository *and* session: another user (or a new
  // session) in this tab reads them again, with its own rights.
  ui.settings = { key, session: ctx.state.session, loading: true, flash: null };
  if (prev) {
    clearTimeout(prev.timer);
    prev.unlocked = false;
  }
  try {
    const data = await ctx.settingsApi.get(r.owner, r.name, settingsSignal());
    if (ui.settings?.key !== key || ui.settings.session !== ctx.state.session) return;
    Object.assign(ui.settings, { loading: false, data, error: null });
    ctx.settingsApi.granularity(r.owner, r.name, settingsSignal()).then((g) => {
      if (ui.settings?.key !== key) return;
      ui.settings.granularity = g;
      ui.settings.granularityError = null;
      if (parseRoute(location.hash).view === 'settings') render();
    }, (err) => {
      if (ui.settings?.key !== key) return;
      ui.settings.granularityError = err.message;
      if (parseRoute(location.hash).view === 'settings') render();
    });
  } catch (err) {
    if (ui.settings?.key !== key) return;
    Object.assign(ui.settings, { loading: false, error: err.message });
  }
  if (parseRoute(location.hash).view === 'settings') render();
}

/**
 * Re-read the read-only facts of Settings (who pays, what it cost, the
 * archive's numbers) when the page is shown again, keeping what the user is
 * editing and any unlock: they change with pushes and account changes made
 * elsewhere.
 */
async function refreshSettingsFacts(r) {
  const st = ui.settings;
  if (!st || st.key !== repoKey(r) || st.loading || !st.data) return;
  // Refreshes can overlap (tabs switched, Retry clicked twice): only the
  // latest one's answer counts, success or failure.
  st.refreshSeq = (st.refreshSeq || 0) + 1;
  const seq = st.refreshSeq;
  try {
    const data = await ctx.settingsApi.get(r.owner, r.name, settingsSignal());
    if (ui.settings !== st || st.refreshSeq !== seq) return;
    // Another repository under this name now (deleted, re-created): nothing
    // of the one shown, its unlock included, may stay.
    const was = st.data?.repository?.id;
    const now = data?.repository?.id;
    if (was !== undefined && now !== undefined && was !== now) {
      lockSettings();
      ui.settings = null;
      if (parseRoute(location.hash).view === 'settings') render();
      return;
    }
    // In place: the same data object, so a re-render keeps what is typed.
    Object.assign(st.data, { payment: data.payment, measured: data.measured, retained: data.retained, head_version: data.head_version, refs: data.refs, refs_error: data.refs_error });
    st.refreshError = null;
  } catch (err) {
    if (ui.settings !== st || st.refreshSeq !== seq || err?.name === 'AbortError') return;
    // The figures shown are the last ones read: say so.
    st.refreshError = String(err?.message || err);
  }
  if (parseRoute(location.hash).view === 'settings') render();
}

/**
 * Archiving and payment of this repository, read-only: every push is archived
 * (there is nothing to choose), who pays and with what, and the measured
 * numbers (what this archive stored, what a restore downloads).
 */
function archivingBoxHtml(st) {
  const m = st.data?.measured || {};
  const pay = st.data?.payment || null;
  const known = (x) => x !== null && x !== undefined;
  const retained = st.data?.retained;
  const who = !pay ? '<span class="muted">unknown (the archiver did not say)</span>'
    : known(pay.budget_atto)
      ? `<strong>${e(pay.owner)}</strong>'s sponsored budget (${e(fmtUnits(pay.remaining_atto, 'ANT'))} left of ${e(fmtUnits(pay.budget_atto, 'ANT'))})`
      : `<strong>${e(pay.owner)}</strong>'s sponsored budget <span class="muted">(its amount is shown to ${e(pay.owner)} only, or, for an organization, to the admins of its repositories)</span>`;
  const mine = pay && ctx.state.login === pay.owner ? ` · <a href="#/account">your payments</a>` : '';
  return `<div class="Box" id="settings-archiving"><div class="Box-header"><strong>${icon('shield')} Archiving and payment</strong><span class="meta">kept by the archiver · no settings</span></div><div class="Box-body">
    <div class="callout" id="archiving-invariant">${icon('shield')}<span><strong>Every push is archived on Autonomi, with the complete history.</strong> Every branch, every tag and every commit a push rewinds or deletes (the forge keeps those under <span class="mono">refs/retained/</span>) is stored, seconds after the push. The forge only holds a disposable copy. A push the archive cannot store or pay for is refused by the forge, so nothing is accepted that would stay unarchived.</span></div>
    <dl class="kv tradeoff" id="archiving-facts">
      <dt>Paid by</dt><dd class="plain" id="archiving-payer">${who}${mine}</dd>
      <dt>This repository so far</dt><dd class="plain" id="archiving-repo-cost">${pay && known(pay.repo_storage_atto) ? `${plural(num(pay.repo_uploads), 'upload')}, ${e(fmtUnits(pay.repo_storage_atto, 'ANT'))} for storage, ${e(fmtUnits(pay.repo_gas_wei, 'ETH'))} gas${num(pay.repo_estimated_writes) > 0 ? ` <span class="Label" title="${e(fmtUnits(pay.repo_estimated_atto, 'ANT'))} of it estimated, not measured">incl. estimates</span>` : ''}` : '<span class="muted">nothing paid yet</span>'}</dd>
      <dt>Versions on Autonomi</dt><dd class="plain">${num(st.data?.head_version)}</dd>
      <dt>A restore downloads</dt><dd class="plain">${known(m.restore_segments) ? `${plural(num(m.restore_segments), 'segment')}, ${fmtSize(num(m.restore_bytes))}` : 'unknown (the head manifest could not be read just now)'}</dd>
      <dt>Stored on Autonomi so far</dt><dd class="plain">${storedLine(m)}</dd>
      <dt>Kept by the forge</dt><dd class="plain">${known(retained) ? `${plural(num(retained), 'rewound or deleted tip')} under <span class="mono">refs/retained/</span>, archived like any push` : 'unknown (the forge could not be read)'}</dd>
    </dl></div></div>`;
}

/**
 * What an archive stored so far (`m`: its storage counters): segments and
 * bytes, and how many of them merged earlier ones (checkpoints and
 * compactions, wherever the archive's segment target set them off). Settings
 * and the Archive tab both show it.
 */
export function storedLine(m) {
  if (m.stored_segments === null || m.stored_segments === undefined) return 'not counted (this archive has versions from before the counters existed)';
  const merged = num(m.checkpoints);
  return `${plural(num(m.stored_segments), 'segment')}, ${fmtSize(num(m.stored_bytes))} over all versions${merged ? `, of which ${plural(merged, 'checkpoint or compaction', 'checkpoints or compactions')} (merging earlier segments)` : ''}`;
}

/** Presets of the archive granularity (the most segments a version lists). */
const GRANULARITY_PRESETS = [
  [256, 'Fine', 'one small segment per push, a checkpoint only after 256: the least storage per push, the most downloads to restore'],
  [16, 'Balanced', 'a checkpoint (one bundle of the whole history) every 16 segments'],
  [1, 'Coarse', 'every version is one checkpoint: the fewest downloads to restore, the most storage'],
];

function granularityBoxHtml(st, editable) {
  const g = st.granularity;
  if (!g) return `<div class="Box" id="settings-granularity"><div class="Box-header"><strong>${icon('box')} Archive granularity</strong></div><div class="Box-body muted">${st.granularityError ? e(`Could not read it: ${st.granularityError}`) : 'Reading…'}</div></div>`;
  const dis = editable ? '' : ' disabled';
  const presets = GRANULARITY_PRESETS.map(([n, label, text]) => `<label class="radio"><input type="radio" name="preset" value="${n}"${g.max_segments === n ? ' checked' : ''}${dis}><span><strong>${label} (${n})</strong><span class="muted">${e(text)}</span></span></label>`).join('');
  return `<form class="Box" id="settings-granularity" autocomplete="off"><div class="Box-header"><strong>${icon('box')} Archive granularity</strong><span class="meta">now ${g.max_segments} · the head version lists ${plural(num(g.segments_listed), 'segment')}</span></div><div class="Box-body form-grid">
    <fieldset class="vis span"><legend>How versions are cut into Git-bundle segments on Autonomi</legend>${presets}</fieldset>
    <label for="set-max-segments">Most segments per version (${g.min} to ${g.max})</label><input id="set-max-segments" name="max_segments" type="number" min="${g.min}" max="${g.max}" step="1" value="${g.max_segments}" required${dis}>
    <p class="note-text span">This never selects history: every push, branch, tag and rewound or deleted commit is archived whatever you choose. It applies ${e(g.applies)}.${editable ? '' : ' Unlock above to change it (repository admins).'}</p>
    <div class="span"><button class="btn primary" id="settings-save-granularity"${dis}>Save granularity</button></div></div></form>`;
}

function settingsView(r) {
  const s = ctx.state;
  const key = repoKey(r);
  if (!s.login) {
    lockSettings();
    return `${repoTitle(r)}<div class="Box" id="settings"><div class="blankslate">${icon('gear')}<h3>Sign in to see the settings</h3><p>Settings are changed by this repository's admins.</p><a class="btn primary" href="#/login">Sign in</a></div></div>`;
  }
  if (ui.settings && ui.settings.session !== s.session) {
    // Signed in as someone else (or a new session): forget what the last one saw.
    lockSettings();
    ui.settings = null;
  }
  if (!ui.settings || ui.settings.key !== key) {
    loadSettings(r);
    return `${repoTitle(r)}<div class="Box" id="settings" data-state="loading"><div class="Box-body muted"><span class="spinner small"></span> Reading the settings…</div></div>`;
  }
  const st = ui.settings;
  if (st.loading) return `${repoTitle(r)}<div class="Box" id="settings" data-state="loading"><div class="Box-body muted"><span class="spinner small"></span> Reading the settings…</div></div>`;
  if (st.error) return `${repoTitle(r)}<div class="Box" id="settings" data-state="error"><div class="Box-body"><div class="flash err">${xicon('alert')}<span>Could not read the settings: ${e(st.error)}</span></div><button class="btn" data-action="settings-reload">Retry</button></div></div>`;
  const editable = settingsEditable(st);
  const repo = st.data.repository || {};
  const flash = st.flash ? `<div class="flash ${st.flash.kind}" id="settings-flash">${st.flash.kind === 'err' ? xicon('alert') : icon('check')}<span>${e(st.flash.text)}</span></div>` : '';
  const left = editable ? Math.max(1, Math.ceil((st.until - Date.now()) / 60000)) : 0;
  const access = st.unlocked && !st.admin
    ? `<p>You can read these settings, but the forge says you do not administer <strong>${e(repo.full_name)}</strong>: only its admins can change them.</p>`
    : editable
      ? `<p>${icon('check')} Editing unlocked in this tab for ${left} more minute${left === 1 ? '' : 's'}.</p><button class="btn small" data-action="settings-lock">Lock now</button>`
      : `<form id="settings-unlock" class="inline-form" autocomplete="off"><p>Only this repository's admins (as the forge says) change its archive settings.</p>
          <div class="row"><button class="btn primary" id="settings-unlock-btn">Check my rights and unlock</button></div></form>`;
  const stale = st.refreshError ? `<div class="flash err" id="settings-stale">${xicon('alert')}<span>Could not refresh these settings (${e(st.refreshError)}): who pays, the costs and the counts below may be out of date.</span><button class="btn" data-action="settings-refresh">Retry</button></div>` : '';
  return `${repoTitle(r)}<div class="settings" id="settings" data-state="${st.refreshError ? 'stale' : 'ok'}">${stale}${flash}
    <div class="Box" id="settings-access"><div class="Box-header"><strong>${icon('lock')} Access</strong></div><div class="Box-body">${access}</div></div>
    ${granularityBoxHtml(st, editable)}
    <div class="Box" id="settings-general"><div class="Box-header"><strong>General</strong><span class="meta">kept by the forge</span></div><div class="Box-body"><p>The name, description, visibility, collaborators and default branch are the forge's: <a class="btn small" href="${e(forgeWeb())}/${encodeURIComponent(r.owner)}/${encodeURIComponent(r.name)}/settings">Open the repository's settings in the forge</a></p><p class="note-text">A rename keeps the archive (it follows the forge's repository id); a visibility change keeps archiving, encrypted as always.</p></div></div>
    ${archivingBoxHtml(st)}</div>`;
}

async function onSettingsSubmit(form) {
  const r = parseRoute(location.hash);
  const st = ui.settings;
  if (!st || st.key !== repoKey(r)) return;
  const done = (kind, text) => {
    st.flash = { kind, text };
    render();
  };
  const epoch = ui.settingsEpoch || 0;
  const current = () => ui.settings === st && (ui.settingsEpoch || 0) === epoch;
  try {
    if (form.id === 'settings-unlock') {
      // Signed in with the forge: its permission decides.
      const until = Date.now() + SETTINGS_UNLOCK_MS;
      const res = await ctx.settingsApi.unlock(r.owner, r.name, AbortSignal.any([settingsSignal(), AbortSignal.timeout(20_000)]));
      if (!current()) return;
      holdUnlock(st, !!res.admin, until);
      st.flash = null;
      render();
    } else if (form.id === 'settings-granularity') {
      if (!settingsEditable(st)) return done('err', 'Unlock editing first.');
      const n = Number(form.elements.max_segments.value);
      const g = st.granularity;
      if (!Number.isInteger(n) || !g || n < g.min || n > g.max) return done('err', `Choose a whole number from ${g?.min ?? 1} to ${g?.max ?? 256}.`);
      done('info', 'Saving…');
      const res = await ctx.settingsApi.setGranularity(r.owner, r.name, { max_segments: n }, settingsSignal());
      if (!current()) return;
      st.granularity = res;
      done('ok', `Saved: at most ${res.max_segments} segment${res.max_segments === 1 ? '' : 's'} per version, ${res.applies}.`);
    }
  } catch (err) {
    if (!current()) return;
    done('err', err.message);
  }
}

/** Push instructions for a repository that exists in the forge but has no archived version. */
function quickSetup(r) {
  const forge = ctx.info?.forge_origin;
  if (!forge) return '';
  const url = `${forge}/${encodeURIComponent(r.owner)}/${encodeURIComponent(r.name)}.git`;
  const lines = [`git remote add forge ${url}`, 'git push -u forge main'];
  const all = 'git push forge --all && git push forge --tags';
  const row = (t) => `<div class="copy-field"><input readonly value="${e(t)}"><button class="btn" data-action="copy" data-text="${e(t)}" title="Copy">${icon('copy')}</button></div>`;
  return `<div class="Box quick-setup" id="quick-setup"><div class="Box-header"><strong>Quick setup: push an existing repository</strong></div><div class="Box-body">
    <p class="muted">From your repository's directory (Git may ask for your forge username and password):</p>
    ${lines.map(row).join('')}
    <p class="muted">All branches and tags:</p>${row(all)}
    <p class="muted">A shallow clone is refused (the archive keeps the whole history): run <span class="mono">git fetch --unshallow</span> first.</p>
    <p class="muted">The archiver stores the first snapshot on Autonomi a few seconds after the push, and this page then shows it by itself.</p></div></div>`;
}

function loginView() {
  const s = ctx.state;
  if (s.login) {
    return `<div class="auth">${logo(48)}<h1>Signed in as ${e(s.login)}</h1><div class="card">
      <p>This browser exchanges verified pieces with other signed-in browsers over WebRTC and can read the private archives you have access to.</p>
      <a class="btn primary" href="#/">Repositories</a><button class="btn" data-action="logout">${icon('signout')} Sign out</button></div></div>`;
  }
  const why = s.signinError ? `<div class="flash err">${xicon('alert')}<span>${e(s.signinError)}</span></div>` : '';
  return `<div class="auth">${logo(48)}<h1>Sign in to the archive</h1><div class="card" id="oauth-login">${why}
    <p>Sign in with your forge account: the forge asks you to authorize the archive, then sends you back here. The archive never sees your password.</p>
    <a class="btn primary" id="oauth-signin" href="${e(signInHref())}">Sign in with the forge</a></div>
    <div class="note">Signed-in browsers can fetch from and seed to other browsers over WebRTC and read the private archives they have access to; anyone can read public archives over HTTP. Accounts, repositories, issues and pull requests are in <a href="${e(forgeWeb())}">the forge</a>.</div></div>`;
}

/** Pieces of a manifest (default: the newest verified one), and how many this page holds (verified). */
function pieceCounts(m = ctx.state.manifest) {
  const s = ctx.state;
  if (!m) return { total: 0, have: 0, segs: 0, whole: 0 };
  const total = m.segments.reduce((n, x) => n + x.pieces.length, 0);
  const have = m.segments.reduce((n, d) => n + (s.segments.get(d.sha256)?.pieces.filter(Boolean).length || 0), 0);
  const whole = m.segments.filter((d) => s.segments.get(d.sha256)?.whole).length;
  // Provenance of this version's pieces (a checkpoint fetched over HTTP after
  // an earlier version came over WebRTC is counted as HTTP).
  const from = (src) => m.segments.reduce((n, d) => n + (s.segments.get(d.sha256)?.sources?.filter((x) => x === src).length || 0), 0);
  return { total, have, segs: m.segments.length, whole, peer: from('peer'), http: from('http') };
}

/** The newest manifest of r this page verified (it may be ahead of the one shown). */
function manifestOf(r) {
  const s = ctx.state;
  if (s.verifiedFor === repoKey(r) && s.manifest) return s.manifest;
  return loaded(r) ? s.view.manifest : null;
}

/** Progress bar of the shown version's verified pieces, split by where they came from. */
function sourceBar(total, have, c) {
  const p = Math.min(num(c?.peer), total);
  const h = Math.min(num(c?.http), total - p);
  const o = Math.max(0, Math.min(have, total) - p - h);
  const pct = (n) => (total ? ((n / total) * 100).toFixed(2) : 0);
  return `<div class="xbar" role="img" aria-label="${have} of ${total} pieces verified: ${p} over WebRTC from peers, ${h} from the archiver over HTTP"><span class="peer" style="width:${pct(p)}%"></span><span class="http" style="width:${pct(h)}%"></span>${o ? `<span class="other" style="width:${pct(o)}%"></span>` : ''}</div>`;
}

function sourceLegend(x, { compact = false } = {}) {
  const peers = x?.peerIds ? x.peerIds.size : 0;
  const peer = `<span class="src"><span class="sw peer"></span>WebRTC from peers: <strong>${plural(num(x?.peerPieces), 'piece')}</strong>${compact ? '' : ` · ${fmtSize(num(x?.peerBytes))} · ${plural(peers, 'peer')}`}</span>`;
  const http = `<span class="src"><span class="sw http"></span>Archiver over HTTP: <strong>${plural(num(x?.httpPieces), 'piece')}</strong>${compact ? '' : ` · ${fmtSize(num(x?.httpBytes))}`}</span>`;
  return `<div class="xlegend" title="Totals since this page opened, all versions of this archive (the bar shows the version on screen)">${peer}${http}${compact ? '' : '<span class="muted">(totals since this page opened)</span>'}</div>`;
}

/** Why a load failed, in words, from the error this page saw. */
function explainFailure(r, msg) {
  const polled = ui.status.get(repoKey(r));
  if (AUTONOMI_DOWN.test(msg)) {
    return { title: 'Autonomi unavailable', text: 'The archiver could not read this archive from the Autonomi network, and there is no local fallback copy of the history. Retry when the network is reachable again.' };
  }
  if (/^manifest rejected|manifest rejected:/.test(msg)) {
    return { title: 'Manifest rejected', text: 'The signed manifest failed verification in this browser (signature, archive id or freshness), so nothing from this archive is shown.' };
  }
  if (/HTTP 404/.test(msg)) {
    if (polled?.ok && num(polled.data?.head_version) === 0) {
      return { title: 'Not archived yet', notArchived: true, text: 'This repository has no archived version yet. Push to it on the forge; the archiver stores the snapshot it observes on Autonomi, and this page loads it as soon as the first version is archived.' };
    }
    return { title: 'No archive found', text: `There is no archive of this repository that ${ctx.state.login ? 'you can read' : 'is public (sign in to read private ones)'}: it does not exist, it was never pushed, or it is private.` };
  }
  if (/piece \d+: HTTP|segment|failed verification/.test(msg)) {
    return { title: 'Transfer failed', text: 'Some pieces could not be fetched or did not match the signed manifest. Pieces already verified are kept; Retry fetches only the missing ones.' };
  }
  if (/HTTP 5\d\d|HTTP 4\d\d|unreachable|Failed to fetch|NetworkError/.test(msg)) {
    return { title: 'Archiver or forge error', text: 'The archiver (or the forge it asks for permissions) did not answer as expected.' };
  }
  return { title: 'Error', text: '' };
}

function loadingView(r) {
  const s = ctx.state;
  // Stages are those of this repository only once its manifest verified.
  const verified = s.verifiedFor === repoKey(r) && !!s.verified && !!s.manifest;
  const here = verified;
  const counts = here ? pieceCounts() : { total: 0, have: 0 };
  const { total, have } = counts;
  const x = here && s.archiveId ? ctx.xfer(s.archiveId) : null;
  const step = (done, active, text) => `<li class="${done ? 'done' : active ? 'active' : ''}">${done ? icon('check') : active ? '<span class="spinner"></span>' : icon('dot')}<span>${text}</span></li>`;
  const err = !!ui.loading?.failed;
  const swarmDone = !s.session || x?.swarm === 'joined' || x?.swarm === 'failed';
  const fetched = total > 0 && have === total;
  let stage = 'Verifying the signed manifest…';
  if (verified && !swarmDone) stage = 'Joining the peer swarm…';
  else if (verified && !fetched) stage = `Fetching pieces: ${have}/${total} verified`;
  else if (fetched && !loaded(r)) stage = 'Unpacking Git objects and checking every object id…';
  const msg = err ? loadError(r) || 'error' : '';
  const why = err ? explainFailure(r, msg) : null;
  if (why && ui.loading) ui.loading.notArchived = !!why.notArchived;
  const joined = x?.swarm === 'joined' && s.peerId && s.node?.archiveId === s.archiveId;
  const swarmText = s.session
    ? `Join the peer swarm${joined ? ` as <span class="mono">${e(s.peerId)}</span>` : ''}${x?.swarm === 'failed' ? ` (unavailable: ${e(x.swarmError || 'error')}; using the archiver)` : ''}`
    : 'Signed out: pieces come from the archiver over HTTP (<a href="#/login">sign in</a> to use peers)';
  const head = err
    ? `<div class="flash ${why.notArchived ? 'info' : 'err'}" id="load-error">${xicon('alert')}<div><strong>${e(why.title)}</strong>${why.text ? `<div>${e(why.text)}</div>` : ''}<div class="mono reason">${e(msg)}</div></div></div>`
    : `<div class="stage" id="load-stage"><span class="spinner"></span><span>${e(stage)}</span></div>`;
  // After a failure, the steps are shown only if some of them were done.
  const showSteps = !err || verified;
  return `${repoTitle(r)}<div class="Box"><div class="Box-header"><strong>${err ? (why.notArchived ? 'Waiting for the first push' : 'Could not load this archive') : 'Loading the verified archive'}</strong><span class="meta">nothing is shown until it is verified</span></div><div class="Box-body">
    ${head}
    <ul class="steps${showSteps ? '' : ' hidden'}">
      ${step(verified, !verified && !err, `Verify the signed manifest${verified ? ` (v${s.manifest.version}, Ed25519 key <span class="mono">${e(s.verified.keyId)}</span>)` : ''}`)}
      ${step(verified && swarmDone, verified && !swarmDone && !err, swarmText)}
      ${step(fetched, verified && swarmDone && !fetched && !err, `Fetch and verify ${total || '…'} pieces against their SHA-256 in the manifest`)}
      ${step(loaded(r), fetched && !loaded(r) && !err, 'Unpack Git objects and re-hash every object')}
    </ul>
    ${here && total ? `<div class="progress-wrap">${sourceBar(total, have, counts)}<div class="xrow"><span class="muted">${have}/${total} pieces verified</span>${sourceLegend(x, { compact: true })}</div></div>` : ''}
    ${err && !why.notArchived ? `<div class="actions-row">${s.login ? '' : '<a class="btn" href="#/login">Sign in</a>'}<button class="btn" data-action="retry">Retry</button></div>` : ''}
    ${err && why.notArchived ? '<div class="muted waiting"><span class="spinner small"></span>Waiting for the first archived version…</div>' : ''}
  </div></div>${err && why.notArchived ? quickSetup(r) : ''}`;
}

/** The branch picker's items for `kind` ('branch' | 'tag') matching
 * `f` (lowercase), within [`LIST_HTML_MAX`], with how many more there are. */
export function branchItems(r, md, rr, kind, f) {
  const list = kind === 'tag' ? md.tags : md.branches;
  const view = r.view === 'blob' || r.view === 'tree' ? r.view : 'tree';
  // Switching keeps the path shown, unless it is long: every item's link
  // would repeat it (then the switch opens the ref's root).
  const keep = (r.path || '').length <= BRANCH_PATH_MAX ? r.path || '' : '';
  const matching = list.filter((x) => x.name.toLowerCase().includes(f));
  const { html: built, shown } = boundedItems(matching, (x) => `<a class="item" href="${link({ ...r, view: keep ? view : 'tree', ref: refLinkName(md, kind, x.name), path: keep })}"><span class="check">${x.name === rr.label && rr.kind === kind ? icon('check') : ''}</span><span>${e(clip(x.name, NAME_LABEL_MAX))}</span>${x.name === md.defaultBranch && kind === md.defaultKind ? '<span class="Label">default</span>' : ''}</a>`);
  const more = matching.length - shown;
  const items = (built || '<div class="item muted">Nothing to show</div>') + (more > 0 ? `<div class="item muted" id="branch-more">${more.toLocaleString('en')} more: type to narrow the list</div>` : '');
  return items;
}

/** Characters of the current path the branch picker's links keep. */
const BRANCH_PATH_MAX = 1_024;

function branchMenu(r, md, rr) {
  const kind = ui.branchTab === 'tags' ? 'tag' : 'branch';
  const f = ui.branchFilter.toLowerCase();
  const items = branchItems(r, md, rr, kind, f);
  return `<div class="dropdown-menu"><div class="menu-title">Switch branches/tags</div>
    <div class="menu-filter"><input data-input="branch-filter" placeholder="Find a branch…" value="${e(ui.branchFilter)}"></div>
    <div class="tabs"><button class="${ui.branchTab === 'branches' ? 'on' : ''}" data-action="branch-tab" data-tab="branches">Branches</button><button class="${ui.branchTab === 'tags' ? 'on' : ''}" data-action="branch-tab" data-tab="tags">Tags</button></div>
    <div id="branch-items">${items}</div></div>`;
}

function codeMenu(r) {
  const s = ctx.state;
  const clone = ctx.info?.forge_origin ? `${ctx.info.forge_origin}/${r.owner}/${r.name}.git` : '';
  const agent = `${location.origin}/api/repos/${enc(r.owner)}/${enc(r.name)}/tree?${new URLSearchParams({ ref: s.view.manifest.head })}`;
  const segs = s.view.manifest.segments
    .map((d, i) => `<a class="item" href="#" data-action="download-seg" data-sha="${d.sha256}">${icon('download')} segment ${i} · ${fmtSize(d.size)}</a>`)
    .join('');
  return `<div class="dropdown-menu right" style="min-width:380px">
    ${clone ? `<div class="section"><strong>Clone from the forge</strong><div class="copy-field"><input readonly value="${e(clone)}"><button class="btn" data-action="copy" data-text="${e(clone)}">${icon('copy')}</button></div></div>` : ''}
    <div class="section"><strong>${icon('shield')} Verified archive · v${s.view.manifest.version}</strong><div class="muted" style="font-size:12px;margin-top:4px">Each segment is a Git bundle whose SHA-256 is in the signed manifest. <span class="mono">git bundle unbundle</span> rebuilds history.</div></div>
    ${segs}
    <div class="section"><strong>${icon('robot')} Agent API (archived state)</strong><div class="copy-field"><input readonly value="${e(agent)}"><button class="btn" data-action="copy" data-text="${e(agent)}">${icon('copy')}</button></div></div>
  </div>`;
}

function fileNav(r, md, rr, { root }) {
  const branchBtn = `<div class="dropdown"><button class="btn" data-action="dd" data-dd="branch">${icon(rr.kind === 'tag' ? 'tag' : 'branch')}<strong>${e(rr.label.length > 24 ? `${rr.label.slice(0, 21)}…` : rr.label)}</strong>${icon('caret')}</button>${ui.dd === 'branch' ? branchMenu(r, md, rr) : ''}</div>`;
  const stats = root
    ? `<span class="stat">${icon('branch')}<strong>${md.branches.length}</strong> ${md.branches.length === 1 ? 'Branch' : 'Branches'}</span><span class="stat">${icon('tag')}<strong>${md.tags.length}</strong> ${md.tags.length === 1 ? 'Tag' : 'Tags'}</span>`
    : '';
  const go = `<div class="go-to-file dropdown">${icon('search')}<input id="goto" data-input="goto" placeholder="Go to file" value="${e(ui.goto)}" autocomplete="off"><span class="kbd">t</span><div id="goto-results"></div></div>`;
  const code = root
    ? `<div class="dropdown"><button class="btn primary" data-action="dd" data-dd="code">${icon('code')} Code ${icon('caret')}</button>${ui.dd === 'code' ? codeMenu(r) : ''}</div>`
    : '';
  return `<div class="file-nav">${branchBtn}${stats}<span class="spacer"></span>${go}${code}</div>`;
}

/** "Go to file" results (`found`: [`GitStore.findPaths`]'s) as a menu: the
 * matches within the list budget, and what was not searched or not listed. */
export function gotoListing(r, rr, found) {
  const hits = found.paths;
  const { html: built, shown: listed } = boundedItems(hits, (p) => (linkable(p) ? `<a class="item" href="${link({ ...r, view: 'blob', ref: rr.ref, path: p })}">${icon('file')} ${e(clip(p, 1_024))}</a>` : `<div class="item muted">${icon('file')} ${e(shownName(p, 1_024))} (not valid UTF-8: open it with Git)</div>`));
  const rows = built || `<div class="item muted">No matching files${found.complete ? '' : ' in the part searched'}</div>`;
  const cut = hits.length - listed;
  const note = [searchNote(found), cut > 0 ? `${cut} more matching file${cut === 1 ? '' : 's'} not listed (long paths): type more of the name to narrow the search.` : ''].filter(Boolean).join(' ');
  return `<div class="dropdown-menu" style="left:0;right:0">${rows}${note ? `<div class="item muted" id="goto-partial">${note}</div>` : ''}</div>`;
}

function gotoResults(r, md, rr) {
  if (!ui.goto) return '';
  const q = ui.goto.toLowerCase();
  // Matched while walking the tree (bounded): a file anywhere is found, and
  // a walk that stopped early says so, with or without matches.
  let found;
  try {
    found = md.store.findPaths(rr.commit, q);
  } catch (err) {
    return `<div class="dropdown-menu" style="left:0;right:0"><div class="item muted">Search failed: ${e(String(err?.message || err))}</div></div>`;
  }
  return gotoListing(r, rr, found);
}

/** What a "Go to file" result must add (`found`: [`GitStore.findPaths`]'s):
 * a search that stopped early says so, whether it found matches or not. */
export function searchNote(found) {
  return found.complete ? '' : 'Only part of this tree was searched (it is too large or too deep to search whole): a file may be missing from these results.';
}

/** Breadcrumbs shown of a deep path: the first, then the last ones. */
const CRUMBS_HEAD = 2;
const CRUMBS_TAIL = 6;
/** Characters of one breadcrumb's label. */
const CRUMB_MAX = 128;

export function crumbsPath(r, rr, path, leafIsFile) {
  const parts = path.split('/').filter(Boolean);
  let acc = '';
  const links = [];
  parts.forEach((p, i) => {
    acc = acc ? `${acc}/${p}` : p;
    const last = i === parts.length - 1;
    // A deep path: its middle ancestors collapse into one mark.
    if (i >= CRUMBS_HEAD && i < parts.length - CRUMBS_TAIL) {
      if (i === CRUMBS_HEAD) links.push('<span class="muted" title="more folders">…</span>');
      return;
    }
    if (last) links.push(`<span class="leaf">${e(clip(p, CRUMB_MAX))}</span>`);
    else links.push(`<a href="${link({ ...r, view: 'tree', ref: rr.ref, path: acc })}">${e(clip(p, CRUMB_MAX))}</a>`);
  });
  const repoLink = `<a href="${link({ ...r, view: 'tree', ref: rr.ref, path: '' })}">${e(r.name)}</a>`;
  return `<div class="path-crumbs">${[repoLink, ...links].join('<span class="sep">/</span>')}${leafIsFile ? '' : '<span class="sep">/</span>'}</div>`;
}

function lastCommitBar(r, md, c) {
  if (!c) return '';
  const count = md.store.count(c.oid);
  return `<div class="Box-header">${identicon(who(c.author), 20)}<a class="author" href="${link({ ...r, view: 'commits', ref: c.oid })}">${e(who(c.author))}</a>
    <span class="msg"><a href="${link({ ...r, view: 'commit', oid: c.oid })}">${e(title(c.message))}</a></span>
    <span class="meta"><a class="sha" href="${link({ ...r, view: 'commit', oid: c.oid })}">${c.oid.slice(0, 7)}</a> · ${timeAgo(c.committer.time)}<a href="${link({ ...r, view: 'commits', ref: ctx.currentRef || refLinkName(md, md.defaultKind, md.defaultBranch) })}">${icon('history')} ${count} Commit${count === 1 ? '' : 's'}</a></span></div>`;
}

/**
 * Markdown link/image resolver for files in the archive. Images: only blobs
 * of this archive (object URLs of verified bytes), never remote URLs. Links:
 * http(s)/mailto/#anchors as is, relative paths to in-app views of the archive.
 */
export function archiveResolver(md, rr, r, dir) {
  // One resolution per distinct target, after its query and fragment are
  // dropped and its path normalized (`f`, `./f`, `f?q=1` are one target:
  // one route, one token), within a budget of path copies.
  const seen = new Map();
  let copied = 0;
  let base;
  // The folder's entry, found once.
  const folder = () => {
    if (base === undefined) base = md.store.lookup(rr.commit, dir) || null;
    return base;
  };
  const below = (node, parts) => {
    let n = node;
    for (const part of parts) {
      if (!n || n.kind !== 'dir') return null;
      n = md.store.entries ? md.store.entries(n.oid).get(part) : md.store.lookup(rr.commit, part);
    }
    return n || null;
  };
  return (url, kind) => {
    const safe = safeUrl(url);
    if (!safe) return null;
    if (/^[a-z][a-z0-9+.-]*:/i.test(safe) || safe.startsWith('#')) return kind === 'image' ? null : safe;
    // Components percent-decoded (`My%20File.md` is `My File.md`); one that
    // does not decode, or decodes to a slash or a NUL, links nowhere.
    let parts;
    try {
      parts = safe.split('#')[0].split('?')[0].split('/').map((p) => decodeURIComponent(p)).filter((p) => p && p !== '.');
    } catch {
      return null;
    }
    if (parts.some((p) => p.includes('/') || p.includes('\u0000'))) return null;
    const climbs = parts.includes('..');
    const key = `${kind}\u0000${climbs ? '' : 'below\u0000'}${parts.join('/')}`;
    if (seen.has(key)) return seen.get(key);
    let target;
    let entry;
    if (!climbs) {
      // Appended to the folder's path (not copied); walked from its entry.
      target = dir && parts.length ? `${dir}/${parts.join('/')}` : dir || parts.join('/');
      entry = parts.length ? below(folder(), parts) : folder();
    } else {
      // ".." rebuilds the folder's path: charged before it is built.
      copied += dir.length + safe.length;
      if (copied > RESOLVE_MAX_CHARS) return null;
      target = joinPath(dir, parts.join('/'));
      entry = md.store.lookup(rr.commit, target);
    }
    let out = null;
    if (kind === 'image') {
      const type = imageMime(parts.at(-1) || '');
      if (entry && entry.kind === 'file' && type) out = imageUrl(entry.oid, md.store.blob(entry.oid), type);
    } else if (entry) {
      out = link({ ...r, view: entry.kind === 'dir' ? 'tree' : 'blob', ref: rr.ref, path: target });
    }
    seen.set(key, out);
    return out;
  };
}

/** `renderMarkdown`, a failure contained in the preview (a notice in its
 * place: the rest of the page stays usable). */
function safeMarkdown(text, opts) {
  try {
    const html = renderMarkdown(text, opts);
    // Links to long paths are tokens, so the HTML stays within a few times
    // the source; past this, a notice instead of a page that big.
    if (html.length > MD_HTML_MAX) return `<div class="blankslate">This file renders to ${fmtSize(html.length)} of HTML: too large to preview. Choose Code, Raw or Download.</div>`;
    return html;
  } catch (err) {
    return `<div class="blankslate">This file could not be previewed (${e(String(err?.message || err))}). Choose Code, Raw or Download.</div>`;
  }
}

/** HTML a Markdown preview may produce (a notice past it). */
export const MD_HTML_MAX = 8 * 1024 * 1024;

/** Bytes past which a Markdown file is not rendered (shown as a notice; the
 * file itself stays available as code, Raw and Download). */
export const MD_PREVIEW_MAX_BYTES = 1024 * 1024;

function readmeHtml(r, md, rr, dir, entries) {
  const readme = entries.find((x) => x.kind === 'file' && /^readme(\.(md|markdown|txt))?$/i.test(x.name));
  if (!readme) return '';
  const bytes = md.store.blob(readme.oid);
  const isMd = /\.(md|markdown)$/i.test(readme.name);
  const tooLarge = bytes.length > MD_PREVIEW_MAX_BYTES;
  const body = tooLarge
    ? `<div class="blankslate">This README is ${fmtSize(bytes.length)}: too large to preview here. <a href="${link({ ...r, view: 'blob', ref: rr.ref, path: dir ? `${dir}/${readme.name}` : readme.name })}">Open the file</a> to read it.</div>`
    : isMd
      ? safeMarkdown(textDecoder.decode(bytes), { resolve: archiveResolver(md, rr, r, dir) })
      : `<pre>${e(textDecoder.decode(bytes))}</pre>`;
  return `<div class="Box" id="readme"><div class="readme-head"><span class="tab">${icon('book')} ${e(readme.name.toUpperCase().replace(/\.(MD|MARKDOWN|TXT)$/, '') || 'README')}</span></div><article class="markdown-body">${body}</article></div>`;
}

function about(md, rr, entries) {
  const readme = entries.find((x) => x.kind === 'file' && /^readme(\.(md|markdown))?$/i.test(x.name));
  if (!readme) return '';
  // The first paragraph of the README's start (a summary of 180 characters
  // needs no more), with patterns that scan each character once.
  const text = textDecoder.decode(md.store.blob(readme.oid).subarray(0, 64 * 1024));
  const para = text.split(/\n[ \t\r\f\v]*\n/).map((p) => p.trim()).find((p) => p && !p.startsWith('#') && !p.startsWith('```') && !p.startsWith('!['));
  return para ? para.slice(0, 4096).replace(/[*_`>[\]]/g, '').replace(/\([^()]*\)/g, '').replace(/\s+/g, ' ').slice(0, 180) : '';
}

function sidebar(r, md, rr, entries) {
  const s = ctx.state;
  const recent = md.store.log(rr.commit, { limit: HISTORY_SEARCH_MAX });
  const total = md.store.count(rr.commit);
  const desc = about(md, rr, entries);
  const contributors = [...new Map(recent.map((c) => [c.author.name, c.author])).values()];
  const tags = md.tags
    .map((t) => {
      try {
        const c = md.store.commit(md.store.peel(t.oid));
        return { ...t, time: md.store.tag(t.oid)?.tagger?.time || c.committer.time };
      } catch {
        return { ...t, time: 0 };
      }
    })
    .sort((a, b) => b.time - a.time);
  const totalBytes = s.view.manifest.segments.reduce((n, x) => n + x.size, 0);
  const priv = s.view.manifest.forge.visibility === 'private';
  const segs = s.view.manifest.segments.length;
  return `<aside class="sidebar">
    <section><h2>About</h2>${desc ? `<p class="about">${e(desc)}</p><p class="muted small" title="The first paragraph of the README in this archived version. The forge's description is metadata and is not archived.">from the README in v${s.view.version}</p>` : '<p class="muted">No README summary in this version.</p>'}
      <ul class="facts">
        ${entries.some((x) => /^readme/i.test(x.name)) ? `<li>${icon('book')}<a href="#readme">Readme</a></li>` : ''}
        <li>${icon('pulse')}<a href="${link({ ...r, view: 'commits', ref: rr.ref })}"><strong>${total.toLocaleString('en')}</strong> commits</a></li>
        <li>${icon('branch')}<span><strong>${md.branches.length}</strong> ${md.branches.length === 1 ? 'branch' : 'branches'}</span></li>
        <li>${icon('tag')}<span><strong>${md.tags.length}</strong> ${md.tags.length === 1 ? 'tag' : 'tags'}</span></li>
        <li>${icon(priv ? 'lock' : 'box')}<span>${priv ? 'Durable on Autonomi, sealed (XChaCha20) before upload' : 'Durable on Autonomi'}: ${plural(segs, 'segment')}, ${fmtSize(totalBytes).replace(' ', '&nbsp;')}</span></li>
      </ul></section>
    ${provenanceHtml(r, { compact: true })}
    ${tags.length ? `<section><h2>Tags <span class="counter">${tags.length}</span></h2><ul class="facts">${tags.slice(0, 6).map((t) => `<li>${icon('tag')}<a href="${link({ ...r, view: 'tree', ref: refLinkName(md, 'tag', t.name), path: '' })}"><strong>${e(t.name)}</strong></a>${t.time ? `<span class="muted">${timeAgo(t.time)}</span>` : ''}</li>`).join('')}</ul>${tags.length > 6 ? `<div class="muted">+ ${tags.length - 6} more</div>` : ''}</section>` : ''}
    <section><h2>Contributors <span class="counter">${contributors.length}</span>${total > recent.length ? ` <span class="muted small" title="authors of the latest ${HISTORY_SEARCH_MAX.toLocaleString('en')} commits">in the latest ${HISTORY_SEARCH_MAX.toLocaleString('en')} commits</span>` : ''}</h2><div class="contributors">${contributors.slice(0, 12).map((a) => `<span class="user-chip">${identicon(who(a), 32)}<strong>${e(who(a))}</strong></span>`).join('')}</div></section>
  </aside>`;
}

/**
 * What this browser checked for the snapshot it shows (state.view), and the
 * limits of that trust. Compact in the Code view sidebar, full on the Archive tab.
 */
function provenanceHtml(r, { compact = false } = {}) {
  const s = ctx.state;
  const v = s.view;
  const m = v.manifest;
  const pieces = m.segments.reduce((n, d) => n + d.pieces.length, 0);
  const piecesHere = m.segments.reduce((n, d) => n + (s.segments.get(d.sha256)?.pieces.filter(Boolean).length || 0), 0);
  const segsHere = m.segments.filter((d) => s.segments.get(d.sha256)?.whole).length;
  const objects = v.store.objects.size;
  const f = v.freshness;
  const fresh = !f
    ? 'Freshness checked against the last version this browser accepted'
    : f.kind === 'first'
      ? `First version of this archive seen by this browser: v${f.version} pinned (trust on first use)`
      : f.kind === 'same'
        ? `Same v${f.version} as last seen here: no rollback, no equivocation`
        : `Advanced from v${f.seen} to v${f.version}: the prev chain links back to the version seen before`;
  const ok = (text, extra = '') => `<li>${icon('check')}<span>${text}${extra}</span></li>`;
  const sig = `Manifest signature verified: Ed25519, key <span class="mono">${e(v.verified.keyId)}</span>, pinned on first use`;
  const counts = `${piecesHere}/${pieces} pieces and ${segsHere}/${m.segments.length} segments match the SHA-256 in the signed manifest`;
  const git = `${objects} Git objects re-hashed in this browser; every ref in the manifest resolves`;
  if (compact) {
    return `<section id="provenance" class="provenance compact" data-version="${v.version}"><h2>${icon('shield')} Verified in this browser</h2><ul class="checks">
      ${ok(`Signed manifest v${v.version} (Ed25519, key <span class="mono">${e(v.verified.keyId)}</span>)`)}
      ${ok(`${piecesHere}/${pieces} pieces · ${segsHere}/${m.segments.length} segments SHA-256-checked`)}
      ${ok(`${objects} Git objects re-hashed`)}
      </ul><a href="${link({ ...r, view: 'archive' })}">Storage and verification details</a></section>`;
  }
  return `<section id="provenance" class="provenance" data-version="${v.version}"><h2>${icon('shield')} Verified in this browser</h2><ul class="checks">
    ${ok(sig)}
    ${ok(`Payload SHA-256 <span class="mono" title="${e(v.verified.payloadSha256)}">${e(shortHex(v.verified.payloadSha256, 16, 6))}</span>`)}
    ${ok(e(fresh))}
    ${ok(counts)}
    ${ok(git)}
    </ul>
    <p class="trust"><strong>Trust limits.</strong> This page trusts the archiver's JavaScript and the archive key pinned on first use; it is not a defence against a hostile archiver origin. WebRTC peers can only deliver bytes whose SHA-256 is in the signed manifest: anything else is rejected and the peer banned.</p></section>`;
}

/** One page of a directory's rows (`page`: its entries, `last`: each one's
 * newest commit), within [`LIST_HTML_MAX`]: `{ html, shown }`. */
export function dirRowsHtml(r, rr, path, page, last) {
  return boundedItems(page, (x) => {
    const c = last.get(x.name);
    const p = path ? `${path}/${x.name}` : x.name;
    const target = x.kind === 'dir' ? link({ ...r, view: 'tree', ref: rr.ref, path: p }) : link({ ...r, view: 'blob', ref: rr.ref, path: p });
    const ic = x.kind === 'dir' ? icon('folder', 'dir') : x.kind === 'submodule' ? icon('repo') : icon('file');
    // A name that is not UTF-8 is listed (its bytes escaped), not linked.
    const label = x.invalidName
      ? `<span class="mono" title="This name is not valid UTF-8: open it with Git">${e(shownName(x.name, NAME_LABEL_MAX))}</span>`
      : `<a href="${target}" title="${e(clip(x.name, NAME_TITLE_MAX))}">${e(clip(x.name, NAME_LABEL_MAX))}</a>`;
    return `<div class="Box-row"><div class="name">${ic}${label}</div>
      <div class="last">${c ? `<a href="${link({ ...r, view: 'commit', oid: c.oid })}">${e(title(c.message))}</a>` : last.complete === false ? '<span class="muted" title="changed before the commits searched">…</span>' : ''}</div><div class="when">${c ? timeAgo(c.committer.time) : ''}</div></div>`;
    });
}

function treeView(r) {
  const md = model();
  const rr = resolveRef(md, r.ref);
  if (!rr) return `${repoTitle(r)}<div class="Box"><div class="blankslate">${icon('branch')}<h3>Nothing archived here</h3><p>${md.branches.length ? `There is no branch or tag named <span class="mono">${e(r.ref || md.defaultBranch)}</span> in the signed manifest.` : 'This archive has no branches yet.'}</p></div></div>`;
  if (rr.error) return `${repoTitle(r)}<div class="Box"><div class="flash err">${xicon('alert')}<span>The ${e(rr.kind)} <span class="mono">${e(rr.ref)}</span> is archived but cannot be shown: ${e(rr.error)}</span></div></div>`;
  ctx.currentRef = rr.ref;
  const path = r.path || '';
  const entries = md.store.list(rr.commit, path);
  if (!entries) {
    const f = md.store.lookup(rr.commit, path);
    if (f && f.kind !== 'dir') return blobView({ ...r, view: 'blob' });
    return `${repoTitle(r)}<div class="Box"><div class="blankslate"><h3>404: not in this archive</h3><p class="mono">${e(path)}</p></div></div>`;
  }
  const root = !path;
  const latest = md.store.log(rr.commit, { limit: 1, path, maxVisits: HISTORY_SEARCH_MAX })[0];
  const dirKey = `${repoKey(r)}#${rr.commit}#${path}`;
  const start = ui.dirShown?.key === dirKey ? Math.min(ui.dirShown.start, Math.max(entries.length - 1, 0)) : 0;
  const page = entries.slice(start, start + DIR_PAGE);
  const last = md.store.lastCommits(rr.commit, path, page.map((x) => x.name));
  const up = path ? `<div class="Box-row"><div class="name">${icon('folder', 'dir')}<a href="${link({ ...r, view: 'tree', ref: rr.ref, path: path.split('/').slice(0, -1).join('/') })}">..</a></div><div></div><div></div></div>` : '';
  const { html: rows, shown } = dirRowsHtml(r, rr, path, page, last);
  // Entries start+1 to start+shown of the directory: a page holds DIR_PAGE
  // entries or less (long names and paths fill its HTML budget sooner).
  const end = start + shown;
  const moreRow = start > 0 || end < entries.length
    ? `<div class="Box-row" id="dir-more"><span class="muted">Entries ${(start + 1).toLocaleString('en')}–${end.toLocaleString('en')} of ${entries.length.toLocaleString('en')}.</span>${start > 0 ? `<button class="btn small" data-action="dir-page" data-key="${e(dirKey)}" data-start="0">First entries</button>` : ''}${end < entries.length ? `<button class="btn small" data-action="dir-page" data-key="${e(dirKey)}" data-start="${end}">Next entries</button>` : ''}<span class="muted">or use Go to file.</span></div>`
    : '';
  const main = `${path ? crumbsPath(r, rr, path, false) : ''}${fileNav(r, md, rr, { root })}
    <div class="Box">${lastCommitBar(r, md, latest)}<div>${up}${rows || '<div class="blankslate">Empty directory</div>'}${moreRow}</div></div>
    ${readmeHtml(r, md, rr, path, entries)}`;
  const policyNote = !r.ref && !md.headArchived
    ? `<div class="flash info" id="head-not-archived">${icon('shield')}<span>The default branch <span class="mono">${e(md.headBranch)}</span> has no commits in this archived version (it does not exist in the forge); showing <span class="mono">${e(rr.ref)}</span>, the ${rr.kind === 'tag' ? 'highest archived tag' : 'first archived branch'}.</span></div>`
    : '';
  return `${repoTitle(r)}${policyNote}<div class="layout${root ? '' : ' single'}"><div>${main}</div>${root ? sidebar(r, md, rr, entries) : ''}</div>`;
}

/** Bytes of a file the code view decodes and shows (Raw and Download give
 * the whole file). */
export const CODE_VIEW_MAX_BYTES = 2 * 1024 * 1024;
/** Lines the code view shows, and characters of each. */
const CODE_VIEW_MAX_LINES = 20_000;
const CODE_LINE_MAX = 2_000;

/**
 * A text file as numbered lines: its lines counted over the whole file (a
 * byte scan, nothing allocated), at most [`CODE_VIEW_MAX_BYTES`] decoded,
 * [`CODE_VIEW_MAX_LINES`] lines of at most [`CODE_LINE_MAX`] characters
 * shown, every cut said: `{ html, lines }`.
 */
export function codeView(bytes) {
  let lines = 0;
  for (let i = 0; i < bytes.length; i++) if (bytes[i] === 10) lines += 1;
  if (bytes.length && bytes[bytes.length - 1] !== 10) lines += 1;
  const head = bytes.length > CODE_VIEW_MAX_BYTES ? bytes.subarray(0, CODE_VIEW_MAX_BYTES) : bytes;
  const text = textDecoder.decode(head);
  const rows = [];
  let start = 0;
  let cutLines = 0;
  while (start <= text.length && rows.length < CODE_VIEW_MAX_LINES) {
    let end = text.indexOf('\n', start);
    if (end < 0) end = text.length;
    if (end === text.length && start === end && rows.length) break;
    const line = text.slice(start, Math.min(end, start + CODE_LINE_MAX));
    const cut = end - start > CODE_LINE_MAX;
    if (cut) cutLines += 1;
    const n = rows.length + 1;
    rows.push(`<tr><td class="num" id="L${n}">${n}</td><td class="line">${e(line) || ' '}${cut ? ` <span class="muted">(line cut: ${(end - start).toLocaleString('en')} characters)</span>` : ''}</td></tr>`);
    start = end + 1;
    if (end === text.length) break;
  }
  const notes = [];
  if (head.length < bytes.length) notes.push(`showing the first ${fmtSize(head.length)} of ${fmtSize(bytes.length)}`);
  if (lines > rows.length) notes.push(`${rows.length.toLocaleString('en')} of ${lines.toLocaleString('en')} lines shown`);
  if (cutLines) notes.push(`${cutLines.toLocaleString('en')} long line${cutLines === 1 ? '' : 's'} cut`);
  const note = notes.length ? `<div class="blankslate">Truncated (${notes.join('; ')}): open Raw or Download for the whole file</div>` : '';
  return { html: `<div class="code-scroll"><table class="code"><tbody>${rows.join('')}</tbody></table>${note}</div>`, lines };
}

function blobView(r) {
  const md = model();
  const rr = resolveRef(md, r.ref);
  if (!rr || rr.error) return treeView({ ...r, view: 'tree' });
  ctx.currentRef = rr.ref;
  const entry = md.store.lookup(rr.commit, r.path);
  if (!entry) return `${repoTitle(r)}<div class="Box"><div class="blankslate"><h3>404: not in this archive</h3><p class="mono">${e(clip(r.path, NAME_TITLE_MAX))}</p></div></div>`;
  if (entry.kind === 'dir') return treeView({ ...r, view: 'tree' });
  // A submodule names a commit of another repository (not in this archive):
  // shown as such, never read as a file.
  if (entry.kind === 'submodule') return `${repoTitle(r)}${crumbsPath(r, rr, r.path, true)}<div class="Box"><div class="Box-header">${icon('repo')}<strong class="mono">${e(r.path)}</strong><span class="meta">submodule</span></div><div class="blankslate"><p>A submodule: this path names commit <span class="sha">${e(entry.oid)}</span> of another repository, which this archive does not hold.</p></div></div>`;
  const bytes = md.store.blob(entry.oid);
  const latest = md.store.log(rr.commit, { limit: 1, path: r.path, maxVisits: HISTORY_SEARCH_MAX })[0];
  const binary = isBinary(bytes);
  const isMd = /\.(md|markdown)$/i.test(r.path);
  const type = imageMime(r.path);
  let body;
  let info = fmtSize(bytes.length);
  if (type) {
    const src = imageUrl(entry.oid, bytes, type);
    body = src ? `<div class="Box-body" style="text-align:center"><img alt="${e(clip(r.path, NAME_TITLE_MAX))}" src="${src}" style="max-width:100%"></div>` : '<div class="blankslate">Image not shown (this page shows too many)</div>';
  } else if (binary) {
    body = `<div class="blankslate">Binary file not shown · ${fmtSize(bytes.length)}</div>`;
  } else if (isMd && ui.mdMode === 'preview' && bytes.length > MD_PREVIEW_MAX_BYTES) {
    // Refused before anything is decoded.
    body = `<div class="blankslate">This file is ${fmtSize(bytes.length)}: too large to preview. Choose Code, Raw or Download.</div>`;
  } else if (isMd && ui.mdMode === 'preview') {
    const dir = r.path.split('/').slice(0, -1).join('/');
    body = `<article class="markdown-body">${safeMarkdown(textDecoder.decode(bytes), { resolve: archiveResolver(md, rr, r, dir) })}</article>`;
  } else {
    const code = codeView(bytes);
    info = `${code.lines.toLocaleString('en')} lines · ${fmtSize(bytes.length)}`;
    body = code.html;
  }
  const toggle = isMd && !binary ? `<span class="seg"><button class="${ui.mdMode === 'preview' ? 'on' : ''}" data-action="md" data-mode="preview">Preview</button><button class="${ui.mdMode === 'code' ? 'on' : ''}" data-action="md" data-mode="code">Code</button></span>` : '';
  return `${repoTitle(r)}${crumbsPath(r, rr, r.path, true)}${fileNav(r, md, rr, { root: false })}
    <div class="Box">${lastCommitBar(r, md, latest)}</div>
    <div class="Box"><div class="file-head">${toggle}<span class="info">${info}</span><span class="tools">
      <button class="btn small" data-action="raw" data-oid="${entry.oid}">Raw</button>
      ${binary ? '' : `<button class="btn small" data-action="copy-blob" data-oid="${entry.oid}" title="Copy raw file">${icon('copy')}</button>`}
      <button class="btn small" data-action="download" data-oid="${entry.oid}" data-name="${e(clip(r.path.split('/').pop(), 255))}" title="Download raw file">${icon('download')}</button>
      <span class="sha" title="Git blob id (SHA-1, verified)">${entry.oid.slice(0, 7)}</span></span></div>${body}</div>`;
}

function commitsView(r) {
  const md = model();
  const rr = resolveRef(md, r.ref);
  if (!rr || rr.error) return treeView({ ...r, view: 'tree' });
  ctx.currentRef = rr.ref;
  const page = md.store.log(rr.commit, { limit: COMMITS_PAGE + 1 });
  const commits = page.slice(0, COMMITS_PAGE);
  const older = page[COMMITS_PAGE];
  let html = '';
  let lastDay = '';
  let open = false;
  for (const c of commits) {
    const d = day(c.committer.time);
    if (d !== lastDay) {
      if (open) html += '</div>';
      html += `<div class="timeline-day">${icon('commit')} Commits on ${d}</div><div class="Box">`;
      open = true;
      lastDay = d;
    }
    html += `<div class="commit-row" data-oid="${c.oid}"><div class="grow"><a class="title" href="${link({ ...r, view: 'commit', oid: c.oid })}">${e(title(c.message))}</a>
      <div class="sub">${identicon(who(c.author), 16)}<span class="author">${e(who(c.author))}</span> committed ${timeAgo(c.committer.time)}</div></div>
      <a class="btn small mono" href="${link({ ...r, view: 'commit', oid: c.oid })}">${c.oid.slice(0, 7)}</a>
      <button class="btn small" data-action="copy" data-text="${c.oid}" title="Copy full SHA">${icon('copy')}</button>
      <a class="btn small" href="${link({ ...r, view: 'tree', ref: c.oid, path: '' })}" title="Browse the repository at this point">${icon('code')}</a></div>`;
  }
  if (open) html += '</div>';
  if (older) html += `<div class="Box"><div class="Box-row" id="commits-more"><span class="muted">The newest ${COMMITS_PAGE} of ${md.store.count(rr.commit).toLocaleString('en')} commits.</span><a class="btn small" href="${link({ ...r, view: 'commits', ref: older.oid })}">Older: the history from ${older.oid.slice(0, 7)}</a></div></div>`;
  return `${repoTitle(r)}<div class="file-nav"><h2 style="margin:0;font-size:20px">Commits</h2><span class="spacer"></span>${fileNav(r, md, rr, { root: false }).replace('<div class="file-nav">', '<div class="file-nav" style="margin:0">')}</div>${html}`;
}

// --- diff ---

/** Trees a comparison of two commits reads at most (both sides together). */
export const TREE_MAX_VISITS = 20_000;
/** Tree entries a comparison reads at most (both sides, unchanged ones too). */
export const TREE_MAX_ENTRIES = 500_000;
/** Directory depth a comparison descends at most. */
const TREE_MAX_DEPTH = 256;
/** Characters of changed paths a comparison builds at most (each path, and
 * each prefix added to a reused comparison's paths, counted). */
export const TREE_MAX_PATH_CHARS = 4_000_000;

/**
 * What changed between trees `a` and `b` (either may be null), path by path,
 * in path order: `{ files, complete }`, each file `{ path, before, after,
 * status }`, each side `{ oid, mode, kind }` or null. The two trees are walked
 * together: an entry the same on both sides (a subtree with the same id
 * included) is skipped unread, and a pair of subtrees compared once is not
 * compared again where it recurs (its changes are reused under the other
 * path). The walk stops (`complete: false`) after `limit` changed files,
 * [`TREE_MAX_VISITS`] trees, [`TREE_MAX_ENTRIES`] entries read or
 * [`TREE_MAX_DEPTH`] levels: a few objects can name millions of paths
 * (subtrees shared many times, very wide ones). A change of mode alone (an
 * executable bit) is a change; a submodule's side names a commit of another
 * repository (`kind: 'submodule'`), never a blob.
 */
export function diffTrees(store, a, b, limit = Infinity) {
  const left = { visits: TREE_MAX_VISITS, entries: TREE_MAX_ENTRIES, paths: TREE_MAX_PATH_CHARS };
  const indexes = new Map();
  const memo = new Map();
  const side = (x) => (x ? { oid: x.oid, mode: x.mode, kind: x.kind } : null);
  const index = (oid) => {
    let m = indexes.get(oid);
    if (!m) {
      m = new Map(store.tree(oid).map((t) => [t.name, t]));
      indexes.set(oid, m);
    }
    return m;
  };
  const exhausted = () => left.visits < 0 || left.entries < 0 || left.paths < 0;
  // The changes under trees x and y, by path relative to them: at most
  // `limit`, `complete: false` when a limit stopped the walk. Every
  // comparison made is charged (one visit per tree, every entry of both),
  // a tree read before included; a comparison already made is reused: a
  // complete one wherever it recurs, one cut short (by the depth limit) where
  // it recurs at the same depth.
  const visit = (x, y, depth) => {
    if (x === y) return { files: [], complete: true };
    const key = `${x}:${y}`;
    const known = memo.get(key) || memo.get(`${key}@${depth}`);
    if (known) return known;
    if (depth > TREE_MAX_DEPTH || exhausted()) return { files: [], complete: false };
    const before = x ? index(x) : new Map();
    const after = y ? index(y) : new Map();
    left.visits -= (x ? 1 : 0) + (y ? 1 : 0);
    left.entries -= before.size + after.size;
    if (exhausted()) return { files: [], complete: false };
    const files = [];
    let complete = true;
    for (const name of [...new Set([...before.keys(), ...after.keys()])].sort()) {
      if (files.length >= limit) {
        complete = false;
        break;
      }
      const u = before.get(name);
      const v = after.get(name);
      if (u && v && u.oid === v.oid && u.mode === v.mode) continue;
      const du = u?.kind === 'dir' ? u : null;
      const dv = v?.kind === 'dir' ? v : null;
      if (du || dv) {
        const sub = visit(du?.oid || null, dv?.oid || null, depth + 1);
        for (const f of sub.files) {
          if (files.length >= limit || left.paths < 0) break;
          left.paths -= name.length + 1 + f.path.length;
          files.push({ ...f, path: `${name}/${f.path}` });
        }
        if (!sub.complete || files.length >= limit) complete = false;
        if (exhausted()) {
          complete = false;
          break;
        }
      }
      const fu = u && !du ? u : null;
      const fv = v && !dv ? v : null;
      if (!fu && !fv) continue;
      if (files.length >= limit) {
        complete = false;
        break;
      }
      left.paths -= name.length;
      if (left.paths < 0) {
        complete = false;
        break;
      }
      files.push({ path: name, before: side(fu), after: side(fv), status: !fu ? 'added' : !fv ? 'removed' : 'modified' });
    }
    const out = { files, complete };
    memo.set(complete ? key : `${key}@${depth}`, out);
    return out;
  };
  const { files, complete } = visit(a || null, b || null, 0);
  files.sort((f, g) => (f.path < g.path ? -1 : f.path > g.path ? 1 : 0));
  return { files, complete };
}

/** [`diffTrees`]'s files, without a limit on changed files. */
export function changedFiles(store, a, b) {
  return diffTrees(store, a, b).files;
}

/** Lines past which a diff is not computed (either side, both together). */
const DIFF_MAX_LINES = 20_000;
/** Bytes past which a file's diff is not computed (both sides together). */
export const DIFF_MAX_BYTES = 2 * 1024 * 1024;
/** File text for a diff: a byte-order mark kept, invalid UTF-8 an error. */
const DIFF_DECODER = new TextDecoder('utf-8', { ignoreBOM: true, fatal: true });

/**
 * A diff line as HTML, escaped, with characters that show nothing (a
 * byte-order mark, zero-width and other format characters) as visible
 * <U+XXXX> marks: a line changed only by one of them does not look
 * unchanged.
 */
export function visibleText(text, budget = { marks: Infinity }) {
  const hex = (c) => `U+${c.codePointAt(0).toString(16).toUpperCase().padStart(4, '0')}`;
  return e(text).replace(/\p{Cf}+/gu, (run) => {
    const chars = Array.from(run);
    const first = chars[0];
    const label = chars.every((c) => c === first)
      ? `${hex(first)}${chars.length > 1 ? ` ×${chars.length}` : ''}`
      : `${chars.slice(0, 4).map(hex).join(' ')}${chars.length > 4 ? ` … ${chars.length} in all` : ''}`;
    // One mark per run; past the budget, marks are text (no more elements).
    if (budget.marks > 0) {
      budget.marks -= 1;
      return `<span class="muted mono" title="invisible characters">&lt;${label}&gt;</span>`;
    }
    return `&lt;${label}&gt;`;
  });
}

/** Characters of one diff line shown (a longer line is cut, said). */
const DIFF_LINE_MAX = 20_000;
/** HTML one commit view's diffs may produce, all files together. */
export const COMMIT_HTML_MAX = 8 * 1024 * 1024;
/** Invisible-character marks shown as elements in one commit view. */
const DIFF_MAX_MARKS = 2_000;
/** A commit view's output budget (shared by its files' diff tables). */
export const diffBudget = () => ({ bytes: COMMIT_HTML_MAX, marks: DIFF_MAX_MARKS });

/** Comparisons (lines before × lines after) past which a diff is not computed. */
const DIFF_MAX_CELLS = 4_000_000;
/** Changed files the commit view lists; any past it are counted, not listed. */
export const COMMIT_MAX_FILES = 1_000;
/** Marks the last line of a file without a final newline: a lone surrogate,
 * which text decoded exactly (`DIFF_DECODER`) never contains, so no file's
 * content can be taken for it. */
const NO_EOL = '\uDFFF';

/**
 * The lines of file `text` as a diff compares them: the last one of a file
 * without a final newline carries a marker, so adding or removing that
 * newline is a change (shown as Git does: "\ No newline at end of file").
 */
export function fileLines(text) {
  if (!text.length) return [];
  const lines = text.replace(/\n$/, '').split('\n');
  if (!text.endsWith('\n') && lines.length) lines[lines.length - 1] += NO_EOL;
  return lines;
}

export function lineDiff(a, b) {
  const n = a.length;
  const m = b.length;
  // Either side alone counts (an added or deleted file has one side empty).
  if (n + m > DIFF_MAX_LINES || n * m > DIFF_MAX_CELLS) return null;
  const dp = Array.from({ length: n + 1 }, () => new Uint32Array(m + 1));
  for (let i = n - 1; i >= 0; i--) for (let j = m - 1; j >= 0; j--) dp[i][j] = a[i] === b[j] ? dp[i + 1][j + 1] + 1 : Math.max(dp[i + 1][j], dp[i][j + 1]);
  const ops = [];
  let i = 0;
  let j = 0;
  while (i < n || j < m) {
    // At a change, deletions come before additions (as GitHub shows them).
    if (i < n && j < m && a[i] === b[j]) ops.push({ t: ' ', a: ++i, b: ++j, s: a[i - 1] });
    else if (i < n && (j === m || dp[i + 1][j] >= dp[i][j + 1])) ops.push({ t: '-', a: ++i, s: a[i - 1] });
    else ops.push({ t: '+', b: ++j, s: b[j - 1] });
  }
  return ops;
}

/**
 * A file's diff as a table, within `budget` (shared by the commit view's
 * files: `{ bytes, marks }`, see [`diffBudget`]): lines past
 * [`DIFF_LINE_MAX`] characters are cut, and the table stops, saying so,
 * once the commit's HTML budget is spent.
 */
export function diffTable(ops, budget = diffBudget()) {
  const keep = new Set();
  ops.forEach((o, k) => {
    if (o.t !== ' ') for (let d = -3; d <= 3; d++) keep.add(k + d);
  });
  const rows = [];
  let gap = false;
  for (let k = 0; k < ops.length; k++) {
    const o = ops[k];
    if (!keep.has(k)) {
      gap = true;
      continue;
    }
    if (budget.bytes <= 0) {
      rows.push('<tr class="h"><td class="n"></td><td class="n"></td><td class="muted">Diff cut here: this commit\'s diffs fill what one page shows (open the file to read the rest)</td></tr>');
      break;
    }
    if (gap) rows.push('<tr class="h"><td class="n">…</td><td class="n">…</td><td></td></tr>');
    gap = false;
    const cls = o.t === '+' ? 'a' : o.t === '-' ? 'd' : '';
    const noEol = o.s.endsWith(NO_EOL);
    const whole = noEol ? o.s.slice(0, -NO_EOL.length) : o.s;
    const cut = whole.length > DIFF_LINE_MAX;
    const text = cut ? clip(whole, DIFF_LINE_MAX) : whole;
    let row = `<tr class="${cls}"><td class="n">${o.a && o.t !== '+' ? o.a : ''}</td><td class="n">${o.b && o.t !== '-' ? o.b : ''}</td><td>${o.t === ' ' ? ' ' : o.t} ${visibleText(text, budget)}${cut ? ` <span class="muted">(line cut: ${whole.length.toLocaleString('en')} characters)</span>` : ''}</td></tr>`;
    if (noEol) row += '<tr class="h"><td class="n"></td><td class="n"></td><td class="muted">\\ No newline at end of file</td></tr>';
    budget.bytes -= row.length;
    rows.push(row);
  }
  return `<table class="diff"><tbody>${rows.join('')}</tbody></table>`;
}

/**
 * The commit view's diffs between trees `a` and `b`, within one budget for
 * the whole commit (bytes decoded, lines split, comparisons made: what one
 * file may use), so many files sharing the same large change cost no more
 * than one: `{ files, listed, adds, dels, omitted }`. Each listed file has a
 * `kind`: `submodule`, `mode` (mode alone), `binary`, `large` (over the
 * limits), `budget` (the commit's budget spent before it) or `diff` (with
 * `ops`, `add`, `del`). `adds`/`dels` count the diffed files only; `omitted`
 * counts the text files whose diff is not shown (their lines are not in the
 * totals).
 */
export function commitDiffs(store, a, b) {
  const { files, complete } = diffTrees(store, a, b, COMMIT_MAX_FILES);
  const left = { bytes: DIFF_MAX_BYTES, lines: DIFF_MAX_LINES, cells: DIFF_MAX_CELLS };
  let adds = 0;
  let dels = 0;
  let omitted = 0;
  const listed = files.map((f) => {
    // Each side by its kind: a submodule names a commit of another
    // repository (shown, never loaded); a file on the other side of the same
    // path (a file replaced by a submodule, or the reverse) is diffed as
    // added or removed.
    const subOf = (x) => (x?.kind === 'submodule' ? x : null);
    const fileOf = (x) => (x && x.kind !== 'submodule' ? x : null);
    const [sb, sa, fb, fa] = [subOf(f.before), subOf(f.after), fileOf(f.before), fileOf(f.after)];
    const subNote = sb || sa ? `Subproject commit ${sb?.oid || '(none)'} → ${sa?.oid || '(none)'}` : '';
    const modeNote = fb && fa && fb.mode !== fa.mode ? `mode ${fb.mode} → ${fa.mode}` : '';
    const d = { ...f, subNote, modeNote, afterIsFile: !!fa };
    if (!fb && !fa) return { ...d, kind: 'submodule' };
    if (fb && fa && fb.oid === fa.oid) return { ...d, kind: 'mode' };
    const x = fb ? store.blob(fb.oid) : new Uint8Array();
    const y = fa ? store.blob(fa.oid) : new Uint8Array();
    if (isBinary(x) || isBinary(y)) return { ...d, kind: 'binary' };
    const bytes = x.length + y.length;
    // Bounded before anything is decoded or split (an added or deleted file
    // of millions of lines too).
    if (bytes > DIFF_MAX_BYTES) {
      omitted += 1;
      return { ...d, kind: 'large' };
    }
    if (bytes > left.bytes) {
      omitted += 1;
      return { ...d, kind: 'budget' };
    }
    left.bytes -= bytes;
    // Decoded exactly: a byte-order mark kept (it is a change), and text
    // that is not UTF-8 not compared as text (a replacement character
    // would hide the change).
    let la;
    let lb;
    try {
      la = fileLines(DIFF_DECODER.decode(x));
      lb = fileLines(DIFF_DECODER.decode(y));
    } catch {
      omitted += 1;
      return { ...d, kind: 'encoding' };
    }
    const lines = la.length + lb.length;
    const cells = la.length * lb.length;
    if (lines > DIFF_MAX_LINES || cells > DIFF_MAX_CELLS) {
      omitted += 1;
      return { ...d, kind: 'large' };
    }
    if (lines > left.lines || cells > left.cells) {
      omitted += 1;
      return { ...d, kind: 'budget' };
    }
    left.lines -= lines;
    left.cells -= cells;
    const ops = lineDiff(la, lb);
    if (!ops) {
      omitted += 1;
      return { ...d, kind: 'large' };
    }
    const add = ops.filter((o) => o.t === '+').length;
    const del = ops.filter((o) => o.t === '-').length;
    adds += add;
    dels += del;
    return { ...d, kind: 'diff', ops, add, del };
  });
  return { files: files.length, complete, listed, adds, dels, omitted };
}

/**
 * The commit page's list of changed files (`diff`: [`commitDiffs`] of commit
 * `commitOid`, shown in repository route `r`), as HTML within one budget for
 * the whole list: diff tables, labels and links (a long path is in both).
 * Once the page is full, the rest are counted, not listed.
 */
export function commitFilesHtml(r, commitOid, diff) {
  const c = { oid: commitOid };
  const budget = diffBudget();
  const blocks = [];
  let pageFull = false;
  for (const f of diff.listed) {
    // Every file's header counts against the page too (a long path is in its
    // label and its link): once the page is full, the rest are not listed.
    if (budget.bytes <= 0) {
      pageFull = true;
      break;
    }
    const modeNote = f.modeNote;
    const subNote = f.subNote ? `<div class="blankslate mono">${e(f.subNote)}</div>` : '';
    let body;
    if (f.kind === 'submodule') body = '';
    else if (f.kind === 'mode') body = `<div class="blankslate">File mode changed: ${e(modeNote)}</div>`;
    else if (f.kind === 'binary') body = '<div class="blankslate">Binary file</div>';
    else if (f.kind === 'encoding') body = '<div class="blankslate">Not valid UTF-8 text: its bytes changed (open the file, Raw or Download, to compare them)</div>';
    else if (f.kind === 'large') body = '<div class="blankslate">Large diff not shown</div>';
    else if (f.kind === 'budget') body = '<div class="blankslate">Diff not shown: this commit\'s other diffs fill what one page shows</div>';
    else if (budget.bytes <= 0) body = '<div class="blankslate">Diff not shown: this commit\'s other diffs fill what one page shows</div>';
    else body = diffTable(f.ops, budget);
    const stat = f.kind === 'diff' ? `<span class="add">+${f.add}</span> <span class="del">−${f.del}</span>` : '';
    const block = `<div class="Box diff-file"><div class="file-head"><span class="diff-stat">${stat}</span><strong class="mono" title="${e(shownName(f.path, 4096))}">${e(shownName(f.path, 1024))}</strong><span class="Label">${f.status}</span>${modeNote ? `<span class="muted mono">${e(modeNote)}</span>` : ''}<span class="tools">${f.afterIsFile && linkable(f.path) ? `<a class="btn small" href="${link({ ...r, view: 'blob', ref: c.oid, path: f.path })}">View file</a>` : ''}</span></div><div class="code-scroll">${subNote}${body}</div></div>`;
    // The diff table's rows are charged as they are built; the rest here.
    budget.bytes -= block.length - body.length;
    blocks.push(block);
  }
  if (pageFull) blocks.push('<div class="Box"><div class="blankslate" id="commit-page-full">More changed files not shown: this commit\'s page is full (its long paths and diffs fill what one page shows)</div></div>');
  if (!diff.complete) blocks.push(`<div class="Box"><div class="blankslate">More changed files not listed: the comparison stops at ${COMMIT_MAX_FILES.toLocaleString('en')} files or ${TREE_MAX_VISITS.toLocaleString('en')} directories</div></div>`);
  return blocks.join('');
}

function commitView(r) {
  const md = model();
  const oid = commitIdOf(r.oid);
  if (!oid || !md.store.has(oid)) return `${repoTitle(r)}<div class="Box"><div class="blankslate"><h3>Commit not in this archive</h3></div></div>`;
  const c = md.store.commit(oid);
  const parent = c.parents.find((p) => md.store.has(p));
  const diff = commitDiffs(md.store, parent ? md.store.commit(parent).tree : null, c.tree);
  const { adds, dels } = diff;
  const notDiffed = diff.omitted;
  const full = c.message.trim();
  const nl = full.indexOf('\n');
  const body = nl < 0 ? '' : full.slice(nl + 1).trim();
  const bodyShown = body.length > MESSAGE_MAX ? `${clip(body, MESSAGE_MAX)}\n\n(message cut here: ${fmtSize(body.length)} in all)` : body;
  return `${repoTitle(r)}<div class="Box"><div class="Box-body"><h2 style="margin:0 0 8px;font-size:20px">${e(title(full))}</h2>${body ? `<pre class="muted" style="white-space:pre-wrap;margin:0 0 8px">${e(bodyShown)}</pre>` : ''}
    <div class="sub" style="display:flex;gap:8px;align-items:center;flex-wrap:wrap">${identicon(who(c.author), 20)}<strong>${e(who(c.author))}</strong><span class="muted">committed ${timeAgo(c.committer.time)}</span><span class="spacer" style="flex:1"></span>
    ${parentsHtml(r, c.parents)}<span class="muted">commit <span class="sha">${c.oid}</span></span></div></div></div>
    <div class="file-nav" style="margin-top:16px"><span class="muted"><strong>${diff.complete ? '' : 'at least '}${diff.files} changed file${diff.files === 1 ? '' : 's'}</strong> with <span class="add">${adds} addition${adds === 1 ? '' : 's'}</span> and <span class="del">${dels} deletion${dels === 1 ? '' : 's'}</span>${notDiffed > 0 || !diff.complete ? ` <strong>in the diffs shown</strong>${notDiffed > 0 ? ` (${notDiffed} file${notDiffed === 1 ? '' : 's'} not diffed, not counted)` : ''}` : ''}.</span><span class="spacer"></span><a class="btn small" href="${link({ ...r, view: 'tree', ref: c.oid, path: '' })}">${icon('code')} Browse files</a></div>
    ${commitFilesHtml(r, c.oid, diff)}`;
}

/** An address (or hash) with its full value in the title and a copy button. */
function addr(hex, copyId = '') {
  const h = String(hex || '');
  return `<span class="addr"><span class="mono" title="${e(h)}">${e(shortHex(h))}</span><button class="icon-btn tiny"${copyId ? ` id="${e(copyId)}"` : ''} data-action="copy" data-text="${e(h)}" title="Copy">${icon('copy')}</button></span>`;
}

/** Fetch the storage details of r (once per shown version, or on Refresh). */
function loadStorage(r, { force = false } = {}) {
  // Keyed by archive id too: a repository deleted and re-created under the
  // same name is another archive, with other addresses, even at the same version.
  const aid = archiveIdOf(r);
  const key = `${repoKey(r)}#${aid || ''}`;
  const version = loaded(r) ? ctx.state.view.version : 0;
  const cur = ui.storage;
  if (!force && cur && cur.key === key && cur.version === version && (cur.loading || cur.res)) {
    // Back on the page while a zip is being stored, a private repository's
    // switch still reads on, or after a failed read (one may be under way
    // that this page has not seen): read again.
    const d = cur.res?.ok ? cur.res.data : null;
    const waiting = d ? !!d.public_zip_request || (d.repository_visibility !== 'public' && d.public_zip_auto === true) : true;
    if (!cur.loading && waiting && !ui.zipTimer) followZip(r, cur.res?.ok ? ZIP_POLL_MS : 0);
    return;
  }
  const token = {};
  const started = Date.now();
  ui.storage = { key, version, res: cur && cur.key === key ? cur.res : null, at: cur && cur.key === key ? cur.at : null, loading: true, token };
  ctx.storage(r.owner, r.name).then((res) => {
    if (ui.storage?.token !== token) return;
    // The details are fetched by name: an answer about another archive (the
    // name was re-used meanwhile) is not kept under this one.
    const other = res.ok && aid && res.data?.archive_id && res.data.archive_id !== aid;
    ui.storage = other ? null : { key, version, res, at: Date.now(), loading: false, token };
    const now = parseRoute(location.hash);
    const shown = !other && now.owner && repoKey(now) === repoKey(r) && now.view === 'archive';
    // A public zip being stored: read again until it is listed (or settled).
    // (`zipFollow`: a request was accepted, or seen waiting, and not yet
    // seen settled: a failed read does not end the following.)
    if (res.ok && res.data?.public_zip_request && !zipFollowed(r)) zipFollow(repoKey(r));
    // An error shown for a request the details now show done is settled:
    // a publish once the shown version has its zip, a change of the switch
    // once it reads as asked (an answer lost on the way).
    const flash = res.ok ? zipFlashOf(r) : null;
    const zipped = (res.data?.public_zips || [])[0]?.version === res.data?.version;
    if (flash && ((flash.op === 'publish' && zipped) || (flash.op === 'auto' && res.data?.public_zip_auto === flash.want))) ui.zipFlashes.delete(repoKey(r));
    if (shown && res.ok && res.data?.public_zip_request) followZip(r, ZIP_POLL_MS);
    // A private repository whose automatic switch still reads on: read
    // again until the archiver's next look turns it off.
    else if (shown && res.ok && res.data?.repository_visibility !== 'public' && res.data?.public_zip_auto === true) followZip(r, ZIP_POLL_MS * 2);
    // A failed read while the tab is shown is tried again, less and less
    // often (a zip may be under way that this page has not seen yet).
    else if (shown && !res.ok) followZip(r, Math.min(ZIP_POLL_MAX_MS, (ui.zipRetryMs || ZIP_POLL_MS) * 2));
    else {
      ui.zipRetryMs = 0;
      // Only an answer with nothing waiting, from a read begun after the
      // last change asked for, settles it (wherever the page is now).
      if (res.ok && !res.data?.public_zip_request && zipFollowed(r) && started >= ui.zipFollow.get(repoKey(r))) ui.zipFollow.delete(repoKey(r));
    }
    if (shown) render();
  });
}

/**
 * The error shown on the public download of `r`, if any: one per
 * repository, each from the request that set it (`op`: `publish`, or `auto`
 * with the state asked for).
 */
function zipFlashOf(r) {
  return ui.zipFlashes?.get(repoKey(r)) || null;
}

/** Show `flash` on the public download of the repository `key`. */
function setZipFlash(key, flash) {
  if (!ui.zipFlashes) ui.zipFlashes = new Map();
  ui.zipFlashes.set(key, flash);
}

/**
 * Follow the public zip of the repository `key` (per repository, from now):
 * its storage details are read again until an answer begun after this says
 * nothing waits.
 */
function zipFollow(key) {
  if (!ui.zipFollow) ui.zipFollow = new Map();
  ui.zipFollow.set(key, Date.now());
}

/** Whether the public zip of `r` is being followed ([`zipFollow`]). */
function zipFollowed(r) {
  return !!ui.zipFollow?.has(repoKey(r));
}

/** Read the storage details of `r` again in `ms`, while its Archive tab is shown. */
function followZip(r, ms) {
  clearTimeout(ui.zipTimer);
  ui.zipRetryMs = ms > ZIP_POLL_MS ? ms : 0;
  ui.zipTimer = setTimeout(() => {
    ui.zipTimer = null;
    const later = parseRoute(location.hash);
    if (later.owner && repoKey(later) === repoKey(r) && later.view === 'archive') loadStorage(r, { force: true });
  }, ms);
}

/** The release attachments stored on Autonomi for this archive, counted. */
function attachmentsLine(a) {
  if (!a) return '<span class="muted">unknown (the archiver could not read them)</span>';
  if (!num(a.stored)) return 'none stored (a release attachment is stored within a minute or so of its upload; many take several passes of 30 seconds)';
  return `${plural(num(a.stored), 'file')} stored, sealed, each checked by its SHA-256 on restore`;
}

/** Each stored attachment: its release (marked when a draft, which only writers see), name, size and SHA-256 (newest first). */
function attachmentsTable(a) {
  const files = Array.isArray(a?.files) ? a.files : [];
  if (!files.length) return '';
  const rows = files.map((f) => `<tr><td data-label="Release"><span class="mono">${e(f.tag)}</span>${f.draft === true ? ' <span class="Label" title="A draft release: listed only for those who can write to the repository">draft</span>' : ''}</td><td data-label="File">${e(f.name)}</td><td data-label="Size">${fmtSize(num(f.size))}</td><td class="mono" data-label="SHA-256" title="${e(f.sha256)}">${e(shortHex(f.sha256, 10, 4))}</td><td data-label="Stored">${new Date(num(f.archived_at) * 1000).toLocaleString()}</td></tr>`).join('');
  const more = num(a.stored) > files.length ? `<p class="note-text">The newest ${files.length} of ${num(a.stored)} are listed.</p>` : '';
  return `<details class="attachments" id="release-attachments-list"><summary>Stored release attachments</summary><div class="table-scroll"><table class="grid compact stack"><thead><tr><th>Release</th><th>File</th><th>Size</th><th>SHA-256</th><th>Stored</th></tr></thead><tbody>${rows}</tbody></table></div>${more}</details>`;
}

function storagePanel(r) {
  const s = ctx.state;
  const cur = ui.storage && ui.storage.key === `${repoKey(r)}#${archiveIdOf(r) || ''}` ? ui.storage : null;
  const res = cur?.res;
  const head = `<div class="Box-header">${icon('box')}<strong>Where this archive is stored</strong><span class="meta">${cur?.at ? `<span title="GET /api/repos/${e(r.owner)}/${e(r.name)}/storage">read ${new Date(cur.at).toLocaleTimeString()}</span>` : ''}<button class="btn small" data-action="storage-refresh"${cur?.loading ? ' disabled' : ''}>${cur?.loading ? '<span class="spinner small"></span>' : icon('history')} Refresh</button></span></div>`;
  if (!res) return `<div class="Box" id="storage-panel" data-state="loading">${head}<div class="Box-body muted"><span class="spinner small"></span> Reading the storage details from the archiver…</div></div>`;
  if (!res.ok) {
    const text = res.status === 404
      ? 'Nothing of this repository is stored on Autonomi yet (no archived version).'
      : `Could not read the storage details: ${res.error}`;
    return `<div class="Box" id="storage-panel" data-state="${res.status === 404 ? 'empty' : 'error'}">${head}<div class="Box-body"><div class="flash ${res.status === 404 ? 'info' : 'err'}">${xicon('alert')}<span>${e(text)}</span></div></div></div>`;
  }
  const d = res.data || {};
  const dur = d.durable || {};
  const man = dur.manifest || {};
  // null (not []): the manifest could not be read, so the list is unknown.
  const segsKnown = Array.isArray(dur.segments);
  const segs = segsKnown ? dur.segments : [];
  const hot = d.hot_cache || {};
  const meta = d.metadata || {};
  const reads = d.reads_since_start || {};
  const ops = d.autonomi_ops_since_start || {};
  const op = (k) => num(ops[k] ?? ops[`autonomi_${k}`]);
  // The Autonomi address of each segment is also in the signed manifest this page verified.
  const signed = new Map((s.view?.manifest.segments || []).map((x) => [x.sha256, x.autonomi || null]));
  const sealedText = 'sealed: encrypted before upload; no public address';
  const segRows = segs.map((x, i) => {
    const inManifest = signed.get(x.sha256);
    const check = x.autonomi_address && inManifest !== undefined
      ? (inManifest === x.autonomi_address ? `<span class="ok" title="The signed manifest names the same address">${icon('check')} in the signed manifest</span>` : '<span class="del">differs from the signed manifest</span>')
      : '';
    return `<tr><td data-label="#">${i}</td><td class="mono" data-label="SHA-256" title="${e(x.sha256)}">${e(shortHex(x.sha256, 10, 4))}</td><td data-label="Size">${fmtSize(num(x.size))}</td><td data-label="Pieces">${num(x.pieces)}</td><td data-label="Autonomi"${x.autonomi_address ? '' : ' class="wrap"'}>${x.autonomi_address ? addr(x.autonomi_address) : `<span class="muted">${x.sealed ? sealedText : 'no address recorded'}</span>`}</td><td data-label="">${check}</td></tr>`;
  }).join('');
  const manifestAddr = man.autonomi_address ? addr(man.autonomi_address) : `<span class="muted">${man.sealed ? sealedText : 'no address recorded'}</span>`;
  const pointer = dur.pointer
    ? `${addr(dur.pointer.address)}<span class="muted"> → v${num(dur.pointer.targets_version)}</span>`
    : '<span class="muted">none recorded yet (it is published with an archived version, and lags it by seconds)</span>';
  const durable = `<div class="sgroup" data-kind="durable"><div class="sgroup-head"><span class="Label success">${icon('box')} Durable on Autonomi</span><span class="muted">${e(dur.backend || 'Autonomi')} · immutable content plus one mutable recovery Pointer</span></div>
    <dl class="kv wide">
      <dt>Signed manifest v${num(man.version)}</dt><dd>${manifestAddr}</dd>
      <dt>Manifest versions</dt><dd class="plain">${plural(num(man.versions_on_autonomi), 'version')} on Autonomi</dd>
      <dt>Recovery Pointer</dt><dd>${pointer}</dd>
      <dt>Archiving</dt><dd class="plain" id="archive-policy">every push, with every branch, tag and rewound or deleted commit${ctx.state.login ? ` · <a href="${link({ ...r, view: 'settings' })}">who pays</a>` : ''}</dd>
      <dt>A restore downloads</dt><dd class="plain" id="restore-scope">${(() => {
        const g = d.counters || {};
        return g.restore_segments === null || g.restore_segments === undefined ? '<span class="muted">unknown (manifest unavailable)</span>' : `${plural(num(g.restore_segments), 'segment')}, ${fmtSize(num(g.restore_bytes))}: the complete history`;
      })()}</dd>
      <dt>Stored so far</dt><dd class="plain" id="stored-total">${storedLine(d.counters || {})}</dd>
      <dt>Release attachments</dt><dd class="plain" id="release-attachments">${attachmentsLine(d.release_attachments)}</dd>
    </dl>${attachmentsTable(d.release_attachments)}
    <div class="table-scroll"><table class="grid compact stack"><thead><tr><th>#</th><th>Segment SHA-256</th><th>Size</th><th>Pieces</th><th>Autonomi address</th><th></th></tr></thead><tbody>${segRows || `<tr><td colspan="6" class="muted">${segsKnown ? 'No segments.' : 'Unavailable: the manifest could not be read from Autonomi just now (unknown, not empty).'}</td></tr>`}</tbody></table></div></div>`;
  const total = num(hot.segments_total);
  const cache = `<div class="sgroup" data-kind="cache"><div class="sgroup-head"><span class="Label attention">${xicon('layers')} Disposable cache</span><span class="muted">on the archiver</span></div>
    <ul class="facts plain">
      <li>${hot.manifest_cached ? icon('check') : icon('x')}<span>Manifest v${num(man.version)} cached: <strong>${hot.manifest_cached ? 'yes' : 'no'}</strong></span></li>
      <li>${num(hot.segments_cached) === total && total > 0 ? icon('check') : xicon('layers')}<span>Segments cached: <strong>${hot.segments_total === null ? 'unknown (manifest unavailable)' : `${num(hot.segments_cached)}/${total}`}</strong></span></li>
    </ul>
    <p class="note-text">Deleting this cache loses nothing: on a miss the archiver reads the bytes from Autonomi again and checks them against the signed manifest. The archiver's view repositories and the forge's Git working copy are disposable in the same way: they can be rebuilt from Autonomi.</p></div>`;
  const list = (xs) => (Array.isArray(xs) && xs.length ? `<ul class="plain-list">${xs.map((t) => `<li>${e(t)}</li>`).join('')}</ul>` : '<p class="muted">—</p>');
  const metadata = `<div class="sgroup" data-kind="metadata"><div class="sgroup-head"><span class="Label accent">${xicon('database')} Metadata (SQLite)</span><span class="muted">mutable, not repository history</span></div>
    <div class="meta-cols"><div><h4>Archiver</h4>${list(meta.archiver_sqlite)}</div><div><h4>Forge</h4>${list(meta.forge_sqlite)}</div></div></div>`;
  const started = num(d.archiver_started_at);
  const readsLine = `<div id="reads-source" class="reads"><strong>Reads since this archiver started${started ? ` (${timeAgo(started)})` : ''}, all archives:</strong>
    <span>manifests from Autonomi <b>${num(reads.manifests_from_autonomi)}</b>, from cache <b>${num(reads.manifests_from_cache)}</b>;</span>
    <span>segments from Autonomi <b>${num(reads.segments_from_autonomi)}</b>; segment reads from the hot cache <b>${num(reads.segments_from_cache)}</b> (piece requests and view rebuilds).</span>
    <span class="ops">Autonomi operations: ${plural(op('gets'), 'get')} (${fmtSize(op('bytes_got'))}), ${plural(op('puts'), 'put')} (${fmtSize(op('bytes_put'))}), ${plural(op('pointer_puts'), 'Pointer update')}.</span></div>`;
  const alerts = [
    d.head_error ? `<div class="flash err">${xicon('alert')}<span>Autonomi unavailable: ${e(d.head_error)}</span></div>` : '',
    d.last_error && FORGE_COPY_MISSING.test(String(d.last_error))
      ? `<div class="flash warn" id="forge-copy-missing">${xicon('alert')}<span>${e(forgeCopyNote(num(d.version) > 0))} <span class="muted">(archiver: ${e(d.last_error)})</span></span></div>`
      : d.last_error ? `<div class="flash err">${xicon('alert')}<span>${AUTONOMI_DOWN.test(String(d.last_error)) ? 'Autonomi unavailable' : 'Archiver error'}: ${e(d.last_error)}</span></div>` : '',
  ].join('');
  return `<div class="Box" id="storage-panel" data-state="ok">${head}${alerts ? `<div class="Box-body alerts">${alerts}</div>` : ''}
    <div class="storage-groups">${durable}${publicZipGroup(r, d)}${cache}${metadata}</div>${readsLine}</div>`;
}

/**
 * A repository's public zips (`d`: its storage details). For a public one:
 * the newest zip, with its address and a browser download link, one being
 * stored, why the last one asked for was not, the button that asks for one
 * of the archived version (who can push) and the automatic switch (admins).
 * For a private one: only what was published while it was public (it stays
 * public) and, while it is still on, the switch to turn automatic zips off.
 */
function publicZipGroup(r, d) {
  const isPublic = d.repository_visibility === 'public';
  const zips = Array.isArray(d.public_zips) ? d.public_zips : [];
  const latest = zips[0];
  const auto = d.public_zip_auto === true;
  const req = d.public_zip_request;
  const ownFlash = !!zipFlashOf(r);
  // A private repository: only what is still worth saying (what was
  // published, a request settling, why one was not, a switch to turn off).
  if (!isPublic && !latest && !auto && !req && !d.public_zip_problem && !ownFlash) return '';
  const version = num(d.durable?.manifest?.version);
  const shownFlash = zipFlashOf(r);
  const flash = shownFlash
    ? `<div class="flash ${shownFlash.kind}" role="alert">${xicon('alert')}<span>${e(shownFlash.text)}</span></div>`
    : '';
  const shown = latest ? `<dl class="kv wide">
      <dt>Zip of v${num(latest.version)}</dt><dd id="public-zip-address">${addr(latest.address, 'public-zip-copy')}</dd>
      <dt>It holds</dt><dd class="plain">the files of commit <span class="sha">${e(String(latest.commit || '').slice(0, 12))}</span> in a folder <span class="mono">${e(latest.name)}/</span> (${fmtSize(num(latest.bytes))})</dd>
      <dt>Download it</dt><dd class="plain">${latest.download_url
        ? `<a id="public-zip-link" href="${e(latest.download_url)}" target="_blank" rel="noopener noreferrer">${icon('download')} try.autonomi.com</a>: in any browser, with no account or app`
        : '<span class="muted">from this local test network only, by its address (<code>forge-cli download</code>)</span>'}</dd>
      ${zips.length > 1 ? `<dt>Earlier zips</dt><dd class="plain">${zips.slice(1, 6).map((z) => `v${num(z.version)} ${addr(z.address)}`).join('<br>')}${zips.length > 6 ? `<br><span class="muted">and ${zips.length - 6} more</span>` : ''}</dd>` : ''}
    </dl>` : '';
  const pendingVersion = req ? num(req.version) || version : 0;
  const pending = req
    ? `<p class="muted" id="public-zip-pending" tabindex="-1"><span class="spinner small"></span> Storing the zip of v${pendingVersion} on Autonomi…${req.last_error ? ` Last try: ${e(req.last_error)}` : ''}</p>`
    : '';
  const problem = d.public_zip_problem && !req && !(latest && num(latest.version) >= num(d.public_zip_problem.version))
    ? `<div class="flash warn" id="public-zip-problem" tabindex="-1">${xicon('alert')}<span>No zip of v${num(d.public_zip_problem.version)}: ${e(d.public_zip_problem.reason)}.</span></div>`
    : '';
  const live = `<div aria-live="polite">${pending}${problem}${flash}</div>`;
  if (!isPublic) {
    const off = auto && d.can_set_zip_auto === true
      ? `<label class="zip-auto"><input type="checkbox" id="public-zip-auto" data-action="public-zip-auto" checked${ui.zipToggling === repoKey(r) ? ' disabled' : ''}> Publish a new zip automatically (off from the next version: the repository is private)</label>`
      : '';
    return `<div class="sgroup" data-kind="public" id="public-zip"><div class="sgroup-head"><span class="Label">${icon('download')} Public download</span><span class="muted">published while the repository was public</span></div>
    ${shown}${live}<p class="note-text">The repository is private now: nothing more is published, and what was stays public on Autonomi.</p>${off}</div>`;
  }
  const current = latest && num(latest.version) === version;
  const eligible = d.public_zip_head_eligible !== false;
  // Refused for good (too large, no default branch): a new version is needed.
  const refused = d.public_zip_problem?.permanent === true && num(d.public_zip_problem.version) === version;
  const askable = !req && !current && version > 0 && eligible && !refused;
  const canPublish = d.can_publish_zip === true;
  // Signed out (a restarted archiver forgets sessions too): say how to get the button.
  const button = !askable
    ? ''
    : canPublish
      ? `<button class="btn small" id="public-zip-button" data-action="public-zip" data-version="${version}">${icon('download')} Publish a zip of v${version}</button>`
      : !ctx.state.login
        ? `<a class="btn small" id="public-zip-signin" href="${e(signInHref())}">${icon('download')} Sign in to publish a zip of v${version}</a>`
        : '<p class="note-text">Someone who can push to the repository can publish a zip of it here.</p>';
  const notEligible = !eligible && !current && version > 0 && !req
    ? `<p class="note-text">v${version} cannot be published (it was archived while the repository was not public, before this forge recorded that, or as part of a large change archived in steps): the next push makes a version that can be.</p>`
    : '';
  const why = current ? '' : '<p class="note-text">Stores the files of the archived default branch as one public zip on Autonomi, which anyone can download by its address. One upload, paid like a push; it stays public even if the repository is made private later.</p>';
  // A change under way: the switch stays disabled until it is answered.
  const toggling = ui.zipToggling === repoKey(r) ? ' disabled' : '';
  const autoBox = d.can_set_zip_auto === true
    ? `<label class="zip-auto"><input type="checkbox" id="public-zip-auto" data-action="public-zip-auto"${auto ? ' checked' : ''}${toggling}> Publish a new zip automatically after every push, tag or release</label>
      <p class="note-text">Each new version is then one more paid upload, from the owner's budget (pushes close together share one), while the repository is public; ticking it also publishes the current version at once if it has no zip yet. Making the repository private turns this off.</p>`
    : auto ? '<p class="note-text" id="public-zip-auto-on">A new zip is published automatically after every push, tag or release.</p>' : '';
  return `<div class="sgroup" data-kind="public" id="public-zip"><div class="sgroup-head"><span class="Label success">${icon('download')} Public download</span><span class="muted">the files as a zip, for anyone with its address</span></div>
    ${shown}${live}${notEligible}${why}${button}${autoBox}</div>`;
}

/** Transfer and verification of the shown archive, from this page's counters. */
function transferPanelHtml(r) {
  const s = ctx.state;
  const st = ctx.stats();
  const aid = archiveIdOf(r);
  const x = aid ? ctx.xfer(aid) : null;
  const m = manifestOf(r);
  const counts = pieceCounts(m);
  const { total, have, segs, whole } = counts;
  const label = m ? `v${m.version} · ` : '';
  const cell = (label, value, tone = '') => `<div class="stat-cell ${tone}"><span class="v">${value}</span><span class="l">${label}</span></div>`;
  return `<div class="xhead"><strong>${have}/${total} pieces verified</strong><span class="muted">${label}${whole}/${segs} segments verified whole · counted by this page</span></div>
    ${sourceBar(total, have, counts)}${sourceLegend(x)}
    <div class="stat-cells">
      ${cell('pieces served to peers', num(st.servedPieces))}
      ${cell('rejected pieces', num(st.rejectedPieces), num(st.rejectedPieces) ? 'danger' : '')}
      ${cell('banned peers', num(st.bannedPeers), num(st.bannedPeers) ? 'danger' : '')}
      ${cell('rejected tickets', num(st.rejectedTickets), num(st.rejectedTickets) ? 'danger' : '')}
      ${cell('peer ticket renewals', num(st.renewedTickets))}
      ${cell('own ticket renewals', num(st.ownRenewals))}
    </div>`;
}

function paintTransfer(r) {
  const el = document.getElementById('transfer-panel');
  if (el && r.owner) el.innerHTML = transferPanelHtml(r);
}

/**
 * History the archive holds that no ref in the manifest reaches: the tips of
 * its segments that no branch, tag, note or pull-request head leads to (a
 * commit a force-push rewound, a deleted branch, the tag object a moved tag
 * replaced). The forge keeps each under `refs/retained/<oid>`. Computed once
 * per verified version.
 */
function retainedHtml(r, m) {
  const v = ctx.state.view;
  if (v.retained?.version !== m.version) {
    const tips = [...new Set(m.segments.flatMap((sg) => sg.tips))].sort();
    let list = null;
    let failed = '';
    try {
      list = model().store.unreachable(m.refs.map((x) => x.oid), tips);
    } catch (err) {
      failed = err?.message || String(err);
    }
    v.retained = { version: m.version, list, failed };
  }
  const { list, failed } = v.retained;
  const head = `<div class="Box-header"><strong>Retained history</strong><span class="meta">${list ? list.length : '?'} no branch or tag reaches · kept under <span class="mono">refs/retained/</span></span></div>`;
  if (failed) return `<div class="Box" id="retained-history">${head}<div class="Box-body muted">This browser could not list it (${e(failed)}). The archive holds this history either way.</div></div>`;
  if (!list) return `<div class="Box" id="retained-history">${head}<div class="Box-body muted">Too much history to walk in this browser. The archive holds it either way.</div></div>`;
  if (!list.length) return `<div class="Box" id="retained-history">${head}<div class="Box-body muted">None: every archived commit is on a branch, tag, note or pull-request head.</div></div>`;
  const store = model().store;
  const rows = list.map((oid) => {
    let kind = 'object';
    let target = null;
    try {
      const t = store.get(oid).type;
      kind = t;
      target = t === 'commit' ? oid : t === 'tag' ? store.peel(oid) : null;
    } catch {
      target = null;
    }
    const name = `refs/retained/${oid}`;
    const cell = target ? `<a class="mono" href="${link({ ...r, view: 'commit', oid: target })}">${e(name)}</a>` : `<span class="mono">${e(name)}</span>`;
    return `<tr><td>${cell}</td><td class="muted">${e(kind)}</td></tr>`;
  }).join('');
  return `<div class="Box" id="retained-history">${head}<div class="Box-body muted">Commits and tags a force-push, a deletion or a moved tag dropped, and that no branch, tag, note or pull-request head still reaches: archived with the rest, and recreated by a restore. The forge may hold more <span class="mono">refs/retained/*</span> (a deleted branch whose commits are merged): their history is on a branch already.</div><div class="table-scroll"><table class="grid"><tbody>${rows}</tbody></table></div></div>`;
}

function archiveView(r) {
  const s = ctx.state;
  const m = s.view.manifest;
  loadStorage(r);
  // The first segment of a version applies to an empty repository (the first
  // push, a checkpoint, or a compaction that starts at it); every later one
  // adds to the segments above it, in order.
  const kind = (i) => (i > 0 ? '<span class="muted">incremental</span>' : '<span class="Label accent" title="The first segment of this version: it applies to an empty repository (the first push, a checkpoint or a compaction)">base</span>');
  const segRows = m.segments
    .map((d, i) => `<tr><td data-label="#">${i}</td><td data-label="Kind">${kind(i)}</td><td class="mono" data-label="SHA-256" title="${e(d.sha256)}">${e(shortHex(d.sha256, 16, 6))}</td><td data-label="Size">${fmtSize(d.size)}</td><td data-label="Pieces">${d.pieces.length}</td><td data-label="Here">${s.segments.get(d.sha256)?.whole ? `<span class="ok">${icon('check')} verified</span>` : '<span class="muted">pending</span>'}</td></tr>`)
    .join('');
  const refRows = m.refs.map((x) => `<tr><td class="mono">${e(x.name)}</td><td class="mono">${x.oid.slice(0, 12)}</td></tr>`).join('');
  const x = ctx.xfer(s.view.archiveId);
  const retainedBox = retainedHtml(r, m);
  return `${repoTitle(r)}<div class="layout archive-layout"><div>
    ${storagePanel(r)}
    <div class="Box"><div class="Box-header">${icon('shield')}<strong>Signed manifest v${m.version}</strong><span class="meta">${m.prev ? `prev ${m.prev.sha256.slice(0, 12)}…` : 'first version'}</span></div><div class="Box-body"><dl class="kv">
      <dt>Archive id</dt><dd>${m.archive_id}</dd><dt>Payload SHA-256</dt><dd>${s.view.verified.payloadSha256}</dd><dt>Signing key</dt><dd>${e(s.view.verified.keyId)} (Ed25519, pinned on first use)</dd>
      <dt>Forge</dt><dd>${e(m.forge.instance)} · repo ${m.forge.repo_id} · ${e(m.forge.full_name)}</dd><dt>HEAD</dt><dd>${e(m.head)}</dd><dt>Created</dt><dd>${new Date(m.created_at * 1000).toISOString()}</dd></dl></div></div>
    <div class="Box"><div class="Box-header"><strong>Segments in the signed manifest</strong><span class="meta">Git bundles, checked piece by piece (SHA-256) and whole</span></div><div class="table-scroll"><table class="grid stack" id="manifest-segments"><thead><tr><th>#</th><th>Kind</th><th>SHA-256</th><th>Size</th><th>Pieces</th><th>This browser</th></tr></thead><tbody>${segRows}</tbody></table></div></div>
    <div class="Box"><div class="Box-header"><strong>Refs in the manifest</strong><span class="meta">${m.refs.length}</span></div><div class="table-scroll"><table class="grid"><tbody>${refRows}</tbody></table></div></div>
    ${retainedBox}
  </div><aside class="sidebar">${provenanceHtml(r)}
    <section><h2>${icon('peers')} Swarm</h2><ul class="facts">
      <li>${icon('robot')}<span class="trunc">${s.peerId && s.node?.archiveId === s.view.archiveId ? `This page: peer <strong class="mono">${e(s.peerId)}</strong>` : s.session ? 'This page is not in the swarm of this archive' : 'Signed out: not in the swarm'}</span></li>
      <li>${icon('peers')}<span>${x && x.peersAvailable !== null ? `${plural(num(x.peersAvailable), 'other peer')} offered by the tracker at the last fetch` : s.session ? 'No fetch through the tracker yet (loaded before signing in)' : 'The tracker was not asked (signed out)'}</span></li>
    </ul></section></aside></div>`;
}

// ---------------------------------------------------------------- render

let renderQueued = false;

/** Values of the editable form fields under `root` (radios/checkboxes by state), and the focus. */
function captureFields(root) {
  const fields = [];
  for (const el of root.querySelectorAll('form input:not([readonly]), form textarea, form select')) {
    const key = el.type === 'radio' || el.type === 'checkbox' ? `${el.name}=${el.value}` : el.id || el.name;
    if (!key) continue;
    fields.push({ key, check: el.type === 'radio' || el.type === 'checkbox', value: el.type === 'radio' || el.type === 'checkbox' ? el.checked : el.value });
  }
  const a = document.activeElement;
  const focus = a && root.contains(a) && a.id ? { id: a.id, start: a.selectionStart, end: a.selectionEnd } : null;
  return { fields, focus };
}

function restoreFields(root, { fields, focus }) {
  for (const f of fields) {
    for (const el of root.querySelectorAll('form input:not([readonly]), form textarea, form select')) {
      const key = el.type === 'radio' || el.type === 'checkbox' ? `${el.name}=${el.value}` : el.id || el.name;
      if (key !== f.key) continue;
      if (f.check) el.checked = f.value;
      else el.value = f.value;
    }
  }
  if (focus) {
    const el = document.getElementById(focus.id);
    el?.focus();
    if (el && typeof focus.start === 'number' && typeof el.setSelectionRange === 'function') {
      try {
        el.setSelectionRange(focus.start, focus.end);
      } catch {
        /* not a text field */
      }
    }
  }
}

export function render() {
  // Signed out (or the session ended): no settings unlock survives.
  if (ui.settings?.unlocked && (!ctx?.state.login || Date.now() >= ui.settings.until)) lockSettings();
  if (!ctx) return;
  const r = parseRoute(location.hash);
  ctx.route = r;
  const head = document.getElementById('app-header');
  const nav = document.getElementById('repo-nav');
  const app = document.getElementById('app');
  const diag = document.getElementById('diagnostics');
  nav.classList.toggle('hidden', !r.owner);
  if (r.owner) nav.innerHTML = repoNav(r);
  diag.classList.toggle('hidden', r.view !== 'archive');
  let html;
  beginPage();
  try {
    if (r.view === 'home') html = homeView();
    else if (r.view === 'login') html = loginView();
    else if (r.view === 'account') html = accountView();
    else if (r.view === 'settings') html = settingsView(r);
    else if (!loaded(r)) html = loadingView(r);
    else if (r.view === 'tree') html = treeView(r);
    else if (r.view === 'blob') html = blobView(r);
    else if (r.view === 'commits') html = commitsView(r);
    else if (r.view === 'commit') html = commitView(r);
    else if (r.view === 'archive') html = archiveView(r);
    else html = homeView();
  } catch (err) {
    html = `<div class="flash err">${icon('x')}<span>${e(err.message || String(err))}</span></div>`;
  }
  // The header after the page body: the body decides whether a failed load is
  // only "not archived yet", which the badge then shows as such.
  head.innerHTML = header(r.owner ? r : null);
  const wrapped = r.view === 'login' ? html : `<div class="container">${html}</div>`;
  // A control of the public download that had the focus when it was
  // disabled (a click under way) still counts as focused.
  const focused = document.activeElement?.id || ui.zipFocus || '';
  // A re-render of the same page (progress, polling) keeps what the user typed
  // in forms (Settings, the account's limits) and where the cursor was;
  // only new data for the page (e.g. settings just saved) replaces it.
  const samePage = ui.renderedHash === location.hash && ui.renderedSettings === ui.settings?.data;
  const typed = samePage ? captureFields(app) : null;
  app.innerHTML = wrapped + flashHtml();
  swapPageUrls();
  if (typed) restoreFields(app, typed);
  ui.renderedHash = location.hash;
  ui.renderedSettings = ui.settings?.data;
  if (focused === 'goto') {
    const g = document.getElementById('goto');
    g?.focus();
    g?.setSelectionRange(g.value.length, g.value.length);
  } else if (focused?.startsWith('public-zip-')) {
    // The public download's controls keep the keyboard focus through a
    // re-render; the publish button, gone once a zip is under way, hands it
    // to what replaced it (the progress line, then the new address).
    const next = document.getElementById(focused)
      || (focused === 'public-zip-button' || focused === 'public-zip-pending'
        ? document.getElementById('public-zip-pending') || document.getElementById('public-zip-copy') || document.getElementById('public-zip-problem')
        : null);
    next?.focus();
    // Kept until it lands (a disabled control takes no focus yet).
    if (next && document.activeElement === next) ui.zipFocus = null;
  }
  if (ui.goto) updateGoto();
  if (r.view === 'archive') paintTransfer(r);
  if (r.owner) noteShownVersion(r);
}

/** Re-render soon (coalesces progress updates). */
export function update() {
  if (!ctx || renderQueued) return;
  renderQueued = true;
  requestAnimationFrame(() => {
    renderQueued = false;
    const r = parseRoute(location.hash);
    // Only the loading screen and the archive tab change while bytes arrive;
    // elsewhere the status line and the tabs are refreshed in place.
    if (r.owner && (!loaded(r) || r.view === 'archive')) render();
    else if (r.owner) {
      document.getElementById('repo-nav').innerHTML = repoNav(r);
      paintStatus(r);
      noteShownVersion(r);
    }
  });
}

function updateGoto() {
  const box = document.getElementById('goto-results');
  const r = ctx.route;
  if (!box || !r?.owner || !loaded(r)) return;
  const md = model();
  const rr = resolveRef(md, r.ref);
  // The results own their tokens: the previous results' go with them.
  ui.gotoLinks = new Map();
  ui.linkOwner = ui.gotoLinks;
  try {
    box.innerHTML = rr && !rr.error ? gotoResults(r, md, rr) : '';
  } finally {
    ui.linkOwner = null;
  }
}

/** Only for tests: results rendered while typing, with their own tokens. */
export function gotoRendering(fn) {
  ui.gotoLinks = new Map();
  ui.linkOwner = ui.gotoLinks;
  try {
    return fn();
  } finally {
    ui.linkOwner = null;
  }
}

/** Only for tests: how many link tokens the page holds. */
export function heldLinkTokens() {
  return ui.pageLinks.size + (ui.nextLinks?.size || 0) + ui.gotoLinks.size;
}

export function notify(text, kind = 'ok') {
  ui.flash = { text, kind };
  render();
  clearTimeout(ui.flashTimer);
  ui.flashTimer = setTimeout(() => {
    ui.flash = null;
    render();
  }, 6000);
}

async function route() {
  const r = parseRoute(location.hash);
  ui.dd = null;
  ui.zipFocus = null;
  ui.goto = '';
  ui.gotoLinks = new Map();
  // Sign-in from a repository page returns to it.
  if (r.view === 'login') ui.returnTo = ui.lastHash && parseRoute(ui.lastHash).owner ? ui.lastHash : null;
  // Entering the account page reads it afresh (payments arrive after pushes);
  // entering Settings again re-reads its read-only facts.
  const prevView = ui.lastHash ? parseRoute(ui.lastHash).view : null;
  if (r.view === 'account' && prevView !== 'account') dropAccount();
  if (r.view === 'settings' && prevView !== 'settings') refreshSettingsFacts(r);
  ui.lastHash = location.hash;
  // A settings unlock lives only while pages of its repository are shown (and
  // at most 10 minutes); another repository, home or sign-in forgets it.
  if (ui.settings && (!r.owner || ui.settings.key !== repoKey(r))) lockSettings();
  // The archive status is polled only while a repository page is shown.
  watchStatus(r.owner ? r : null);
  const sameRepo = ui.current && ui.current.owner === r.owner && ui.current.name === r.name;
  ui.current = r.owner ? { owner: r.owner, name: r.name } : ui.current;
  if (r.owner && loaded(r) && !sameRepo) {
    // Back to a repository already shown: newer navigations (e.g. a load of
    // another repository still running) are superseded; follow this one again.
    ui.loading = null;
    ctx.focusRepo(r.owner, r.name);
  }
  if (r.owner && !loaded(r) && !(ui.loading && ui.loading.owner === r.owner && ui.loading.name === r.name && !ui.loading.failed)) {
    ui.loading = { owner: r.owner, name: r.name, failed: false };
    render();
    try {
      await ctx.loadRepo(r.owner, r.name, { live: true });
    } catch (err) {
      // A load superseded by a newer navigation is not a failure.
      if (err?.message !== 'navigation moved on' && ui.loading && ui.loading.owner === r.owner && ui.loading.name === r.name) {
        ui.loading.failed = true;
        ui.loading.error = String(err.message || err);
        ctx.state.errors.push(ui.loading.error);
      }
    }
  } else if (r.view === 'home') {
    ctx.refreshArchives?.().then(() => parseRoute(location.hash).view === 'home' && render());
  }
  render();
  window.scrollTo(0, 0);
}

// ---------------------------------------------------------------- events

/** Scroll to the element of an in-page anchor (`#readme`, a README heading). */
function scrollToAnchor(hash) {
  let id = hash.slice(1);
  try {
    id = decodeURIComponent(id);
  } catch {
    // Not encoded: as written.
  }
  document.getElementById(id)?.scrollIntoView();
}

async function onClick(ev) {
  // An in-page anchor is not a route: scroll, and stay on this page.
  const anchor = ev.target.closest?.('a[href^="#"]');
  const href = anchor?.getAttribute('href') || '';
  // A long-path link: its full route, now that it is followed.
  const expanded = anchor ? expandLink(href) : null;
  if (expanded) {
    ev.preventDefault();
    location.hash = expanded;
    return;
  }
  if (anchor && href.length > 1 && !href.startsWith('#/')) {
    ev.preventDefault();
    scrollToAnchor(href);
    return;
  }
  // The account link while the account page is shown: no navigation happens,
  // so read the account again (new payments since it was shown).
  if (ev.target.closest('#account-link') && parseRoute(location.hash).view === 'account') {
    ev.preventDefault();
    loadAccount({ refresh: true });
    return;
  }
  const a = ev.target.closest('[data-action]');
  if (!a) {
    if (ui.dd && !ev.target.closest('.dropdown-menu')) {
      ui.dd = null;
      render();
    }
    if (!ev.target.closest('.go-to-file') && ui.goto) {
      ui.goto = '';
      ui.gotoLinks = new Map();
      updateGoto();
    }
    return;
  }
  const act = a.dataset.action;
  if (act !== 'download-seg') ev.preventDefault();
  if (act === 'account-reload') {
    dropAccount();
    render();
    return;
  }
  if (act === 'account-limits-default') {
    await saveLimits({ max_push_atto: null, max_push_gas_wei: null });
    return;
  }
  if (act === 'settings-refresh') {
    refreshSettingsFacts(parseRoute(location.hash));
    return;
  }
  if (act === 'settings-lock' || act === 'settings-reload') {
    lockSettings();
    if (act === 'settings-reload') ui.settings = null;
    render();
    return;
  }
  if (act === 'dd') {
    ui.dd = ui.dd === a.dataset.dd ? null : a.dataset.dd;
    ui.branchFilter = '';
    render();
  } else if (act === 'branch-tab') {
    ui.branchTab = a.dataset.tab;
    render();
    ev.stopPropagation();
  } else if (act === 'copy') {
    await navigator.clipboard?.writeText(a.dataset.text).catch(() => {});
    notify('Copied to the clipboard');
  } else if (act === 'logout') {
    dropAccount();
    ctx.logout();
    location.hash = '#/';
    render();
  } else if (act === 'md') {
    ui.mdMode = a.dataset.mode;
    render();
  } else if (act === 'raw' || act === 'download' || act === 'copy-blob') {
    const bytes = ctx.state.view.store.blob(a.dataset.oid);
    if (act === 'copy-blob') {
      await navigator.clipboard?.writeText(textDecoder.decode(bytes)).catch(() => {});
      notify('File copied');
      return;
    }
    const url = objectUrl(bytes, act === 'raw' ? 'text/plain;charset=utf-8' : 'application/octet-stream');
    if (act === 'raw') window.open(url, '_blank', 'noopener');
    else {
      const dl = document.createElement('a');
      dl.href = url;
      dl.download = a.dataset.name || 'file';
      dl.click();
    }
  } else if (act === 'download-seg') {
    ev.preventDefault();
    const seg = ctx.state.segments.get(a.dataset.sha);
    if (seg?.whole) {
      const dl = document.createElement('a');
      dl.href = objectUrl(seg.whole);
      dl.download = `${a.dataset.sha.slice(0, 16)}.bundle`;
      dl.click();
    }
  } else if (act === 'retry') {
    ui.loading = null;
    route();
  } else if (act === 'dir-page') {
    ui.dirShown = { key: a.dataset.key, start: Math.max(0, Number(a.dataset.start) || 0) };
    render();
  } else if (act === 'storage-refresh') {
    const r = parseRoute(location.hash);
    if (r.owner && loaded(r)) {
      loadStorage(r, { force: true });
      render();
    }
  } else if (act === 'public-zip-auto') {
    const r = parseRoute(location.hash);
    if (!r.owner) return;
    const key = repoKey(r);
    // One change at a time: another click waits for this one's answer.
    if (ui.zipToggling === key) return;
    // What was asked: the box's own state once clicked (it is put back as
    // the details say once they are read again), never another
    // repository's details.
    const want = a.checked === true;
    // Disabling drops the focus: keep where it was, for the next render.
    if (document.activeElement === a) ui.zipFocus = a.id;
    a.disabled = true;
    // Followed until a read of the details begun after the answer confirms
    // the switch's state (and any zip it queued), whatever the answer was.
    const follow = () => zipFollow(key);
    // The answer touches this repository's details only, and they are read
    // again only while its page is shown (else when it is next shown).
    const settle = (answer) => {
      if (ui.zipToggling === key) ui.zipToggling = null;
      const mine = ui.storage?.key?.startsWith(`${key}#`) && ui.storage.res?.ok ? ui.storage.res.data : null;
      if (mine && typeof answer?.enabled === 'boolean') mine.public_zip_auto = answer.enabled;
      follow();
      const here = parseRoute(location.hash);
      if (here.owner && repoKey(here) === key) loadStorage(here, { force: true });
      else if (ui.storage?.key?.startsWith(`${key}#`)) ui.storage = null;
    };
    follow();
    ui.zipToggling = key;
    ctx.publishZipAuto(r.owner, r.name, want).then(
      (answer) => {
        // Its own earlier error about the switch, if any: settled.
        if (zipFlashOf(r)?.op === 'auto') ui.zipFlashes.delete(key);
        settle(answer);
      },
      (err) => {
        setZipFlash(key, { kind: 'err', text: String(err?.message || err), op: 'auto', want });
        settle(null);
      },
    );
  } else if (act === 'public-zip') {
    const r = parseRoute(location.hash);
    if (!r.owner) return;
    const key = repoKey(r);
    if (document.activeElement === a) ui.zipFocus = a.id;
    a.disabled = true;
    // Followed until the details say (the answer may be lost while the
    // request was taken); read again only while this repository is shown,
    // else its cached details are dropped, to be read when next shown.
    const settle = () => {
      zipFollow(key);
      const here = parseRoute(location.hash);
      if (here.owner && repoKey(here) === key) loadStorage(here, { force: true });
      else if (ui.storage?.key?.startsWith(`${key}#`)) ui.storage = null;
      render();
    };
    ctx.publishZip(r.owner, r.name, num(a.dataset.version) || undefined).then(
      () => {
        if (zipFlashOf(r)?.op === 'publish') ui.zipFlashes.delete(key);
        settle();
      },
      (err) => {
        setZipFlash(key, { kind: 'err', text: String(err?.message || err), op: 'publish' });
        settle();
      },
    );
  }
}

function onInput(ev) {
  const t = ev.target;
  // A granularity preset fills in its number.
  if (t.name === 'preset' && t.closest?.('#settings-granularity')) {
    const n = document.getElementById('set-max-segments');
    if (n) n.value = t.value;
  }
  if (t.dataset.input === 'branch-filter') {
    ui.branchFilter = t.value;
    const r = ctx.route;
    const md = model();
    const rr = resolveRef(md, r.ref);
    const holder = document.querySelector('.dropdown .dropdown-menu #branch-items');
    if (holder && rr && !rr.error) {
      const tmp = document.createElement('div');
      tmp.innerHTML = branchMenu(r, md, rr);
      holder.innerHTML = tmp.querySelector('#branch-items').innerHTML;
    }
  } else if (t.dataset.input === 'goto') {
    ui.goto = t.value;
    updateGoto();
  }
}

function onKey(ev) {
  const typing = /^(INPUT|TEXTAREA)$/.test(document.activeElement?.tagName || '');
  if (ev.key === 'Escape' && (ui.dd || ui.goto)) {
    ui.dd = null;
    ui.goto = '';
    ui.gotoLinks = new Map();
    render();
  } else if (ev.key === 't' && !typing && !ev.metaKey && !ev.ctrlKey) {
    const g = document.getElementById('goto');
    if (g) {
      ev.preventDefault();
      g.focus();
    }
  }
}

async function onSubmit(ev) {
  if (ev.target.id === 'account-limits') {
    ev.preventDefault();
    const f = ev.target;
    const atto = parseUnits(f.elements.ant.value);
    const wei = parseUnits(f.elements.eth.value);
    if (!atto || !wei) {
      if (ui.account) {
        ui.account.flash = { kind: 'err', text: 'Give each limit as an amount above 0, such as 10 or 0.01.' };
        render();
      }
      return;
    }
    await saveLimits({ max_push_atto: atto, max_push_gas_wei: wei });
    return;
  }
  if (['settings-unlock', 'settings-granularity'].includes(ev.target.id)) {
    ev.preventDefault();
    await onSettingsSubmit(ev.target);
    return;
  }
}

/** Counters that change without a render from app.js (serving peers, tickets). */
function counterSignature() {
  const st = ctx.stats();
  return [st.servedPieces, st.rejectedPieces, st.bannedPeers, st.rejectedTickets, st.renewedTickets, st.ownRenewals, ctx.state.session ? 1 : 0].join(',');
}

export function initUI(context) {
  ctx = context;
  // The app dropped the shown (private) repository after a session change:
  // load the current page again, with the new session's rights.
  // After every session change (sign-out, session ended, another user): no
  // object URL of earlier bytes (a private image, a raw file, a bundle) stays
  // valid, every settings request in flight is cancelled and no unlock is
  // kept, whatever page is shown; then the route reloads with the new rights.
  ctx.onViewDropped = () => {
    dropAccount();
    for (const u of ui.objectUrls.splice(0)) URL.revokeObjectURL(u);
    for (const u of ui.pageUrls.values()) URL.revokeObjectURL(u);
    ui.pageUrls = new Map();
    // The storage details of the dropped archive (pending or answered) go too.
    ui.storage = null;
    lockSettings();
    ui.loading = null;
    route();
  };
  // Pieces served to other browsers are counted inside the peer node: repaint the
  // status line (and the Archive tab) when this page's counters change.
  setInterval(() => {
    // Backstop for the expiry timer (timers in background tabs can be late).
    if (ui.settings?.unlocked && Date.now() >= ui.settings.until) {
      lockSettings();
      if (parseRoute(location.hash).view === 'settings') render();
    }
    const r = parseRoute(location.hash);
    if (r.view === 'home') {
      // The list of archives follows new archives (a first push appears here).
      if (ui.archivesBusy || Date.now() - (ui.archivesAt || 0) < 5000) return;
      ui.archivesBusy = true;
      ui.archivesAt = Date.now();
      const before = JSON.stringify([ctx.archives, ctx.archivesError, ctx.archivesPartial]);
      ctx.refreshArchives().then(() => {
        ui.archivesBusy = false;
        if (parseRoute(location.hash).view === 'home' && JSON.stringify([ctx.archives, ctx.archivesError, ctx.archivesPartial]) !== before) render();
      }, () => {
        ui.archivesBusy = false;
      });
      return;
    }
    if (!r.owner) return;
    const sig = counterSignature();
    if (sig !== ui.counterSig) {
      ui.counterSig = sig;
      update();
    }
  }, 1000);
  // Routes are `#/…`; any other hash (typed, or followed outside the click
  // handler) is an anchor: scroll to it and put the route back.
  let routeHash = location.hash;
  window.addEventListener('hashchange', () => {
    const expanded = expandLink(location.hash);
    if (expanded) history.replaceState(null, '', expanded);
    if (location.hash.length > 1 && !location.hash.startsWith('#/')) {
      const anchor = location.hash;
      history.replaceState(null, '', routeHash || '#/');
      scrollToAnchor(anchor);
      return;
    }
    routeHash = location.hash;
    route();
  });
  document.addEventListener('click', onClick);
  document.addEventListener('input', onInput);
  document.addEventListener('keydown', onKey);
  document.addEventListener('submit', onSubmit);
  route();
}
