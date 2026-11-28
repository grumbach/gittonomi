// A small, safe Markdown renderer for READMEs (GitHub-flavoured subset):
// headings, paragraphs, emphasis, inline code, fenced code, lists (nested,
// ordered, task lists), blockquotes, rules, tables, links, images, autolinks.
//
// Safety: all text is HTML-escaped before any markup is added; raw HTML in the
// source is shown as text; generated elements are never re-processed. Links only
// keep http(s), mailto and in-page or relative targets; anything else
// (javascript:, data:, ...) becomes plain text. Images are shown only when
// `resolve(url, 'image')` returns a URL (the UI returns object URLs of verified
// archive blobs, never remote URLs); without a resolver only their alt text is.

export function escapeHtml(s) {
  return String(s).replace(/[&<>"']/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));
}

export function safeUrl(url) {
  const u = String(url).trim();
  // Browsers drop control characters before reading a scheme, and read a
  // backslash as a slash (`/\host` is `//host`): such links are refused.
  if (/[\u0000-\u001F\u007F]/.test(u) || u.startsWith('\\') || u.startsWith('/\\')) return null;
  if (/^(https?:|mailto:)/i.test(u)) return u;
  if (/^[a-z][a-z0-9+.-]*:/i.test(u)) return null; // other schemes: refused
  if (u.startsWith('//')) return null;
  return u; // relative or #anchor
}

export function slug(text) {
  return text.toLowerCase().replace(/<[^<>]*>/g, '').replace(/[^\p{L}\p{N}\s-]/gu, '').trim().replace(/\s+/g, '-');
}

// Inline scanners. Each runs once over the text, left to right, and finds
// what the GitHub-flavoured patterns would, without a backtracking regular
// expression: unmatched brackets or backticks (any number) cost one pass,
// never a scan from each of them.

/** Code spans: a run of backticks, its text, the next run of the same
 * length. `fn(code)` gives what replaces the span. */
function codeSpans(s, fn) {
  const runs = [];
  for (let i = s.indexOf('`'); i >= 0; ) {
    let k = 1;
    while (s[i + k] === '`') k += 1;
    runs.push([i, k]);
    i = s.indexOf('`', i + k);
  }
  const byLength = new Map();
  runs.forEach(([, k], idx) => {
    if (!byLength.has(k)) byLength.set(k, []);
    byLength.get(k).push(idx);
  });
  const next = new Map();
  let out = '';
  let from = 0;
  for (let r = 0; r < runs.length; r++) {
    const [p, k] = runs[r];
    if (p < from) continue;
    const same = byLength.get(k);
    let j = next.get(k) || 0;
    while (j < same.length && same[j] <= r) j += 1;
    next.set(k, j);
    if (j >= same.length) continue;
    const close = same[j];
    const [cp] = runs[close];
    out += s.slice(from, p) + fn(s.slice(p + k, cp));
    from = cp + k;
    r = close;
  }
  return out + s.slice(from);
}

/** The next index of what `re` (global) matches at or after `p`, -1 if none;
 * a search is never repeated over text already searched (positions asked
 * for only grow). */
function nextFinder(s, re) {
  let at = -2;
  return (p) => {
    if (at === -1 || at >= p) return at;
    re.lastIndex = p;
    const m = re.exec(s);
    at = m ? m.index : -1;
    return at;
  };
}

/** Links (`[text](url "title")`) or, with `bang`, images (`![alt](url)`):
 * `fn(text, url)` gives what replaces each. The text holds no `]` (an
 * image's may be empty); the url no `)` or whitespace. */
function bracketLinks(s, bang, fn) {
  const close = nextFinder(s, /\]/g);
  const stop = nextFinder(s, /[)\s]/g);
  const quote = nextFinder(s, /"/g);
  const space = nextFinder(s, /\S/g);
  const opener = bang ? '![' : '[';
  let out = '';
  let from = 0;
  let failed = -1;
  for (let i = s.indexOf(opener); i >= 0; i = s.indexOf(opener, i + 1)) {
    if (i < from) continue;
    const open = bang ? i + 1 : i;
    const c = close(open + 1);
    if (c < 0) break;
    // Every opener before this `]` ends there: one failure fails them all.
    if (c === failed) continue;
    if (!bang && c === open + 1) continue;
    let end = -1;
    let url = '';
    if (s[c + 1] === '(') {
      const u = stop(c + 2);
      if (u > c + 2) {
        url = s.slice(c + 2, u);
        if (s[u] === ')') end = u + 1;
        else {
          // Whitespace, then an optional "title", then `)`.
          const t = space(u);
          if (t >= 0 && s[t] === '"') {
            const q = quote(t + 1);
            if (q >= 0 && s[q + 1] === ')') end = q + 2;
          }
        }
      }
    }
    if (end < 0) {
      failed = c;
      continue;
    }
    out += s.slice(from, i) + fn(s.slice(open + 1, c), url);
    from = end;
    i = end - 1;
  }
  return out + s.slice(from);
}

/** `s` without its trailing newlines (a backward scan: a pattern anchored
 * at the end would be tried from every newline). */
function trimNewlines(s) {
  let end = s.length;
  while (end > 0 && s.charCodeAt(end - 1) === 10) end -= 1;
  return s.slice(0, end);
}

/** `s` with a line break where a line ends in two spaces or more (counted
 * from the end of each line, not searched for). */
function hardBreaks(s) {
  const lines = s.split('\n');
  return lines
    .map((l, k) => {
      if (k === lines.length - 1) return l;
      let n = 0;
      while (l[l.length - 1 - n] === ' ') n += 1;
      return n >= 2 ? `${l.slice(0, l.length - n)}<br>` : l;
    })
    .join('\n');
}

// Inline markup. Every generated element (code span, image, link, autolink) is
// stored in `slots` and replaced by an opaque placeholder as soon as it is
// built, so no later pass (autolinks, emphasis) ever runs over generated HTML.
// Placeholders are restored once, at the outermost level.
function inline(src, opts, slots = null, depth = 0) {
  const top = slots === null;
  const table = slots || [];
  const hold = (html) => {
    table.push(html);
    return `\u0000${table.length - 1}\u0000`;
  };
  let s = top ? String(src).replace(/\u0000/g, '') : String(src);
  if (!opts.noLinks) {
    s = codeSpans(s, (code) => hold(`<code>${escapeHtml(code.trim())}</code>`));
    // Images: only what the resolver turns into an archive-backed URL.
    s = bracketLinks(s, true, (alt, url) => {
      const target = opts.resolve ? opts.resolve(url, 'image') : null;
      return hold(target ? `<img src="${escapeHtml(target)}" alt="${escapeHtml(alt)}" loading="lazy">` : escapeHtml(alt));
    });
    s = bracketLinks(s, false, (text, url) => {
      const target = opts.resolve ? opts.resolve(url, 'link') : safeUrl(url);
      const inner = inline(text, { ...opts, noLinks: true }, table, depth + 1);
      if (!target) return hold(inner);
      const ext = /^https?:/i.test(target) ? ' target="_blank" rel="noopener noreferrer"' : '';
      return hold(`<a href="${escapeHtml(target)}"${ext}>${inner}</a>`);
    });
    s = s.replace(/<(https?:\/\/[^\s<>"'`\u0000]+)>/g, (_, url) => hold(`<a href="${escapeHtml(url)}" target="_blank" rel="noopener noreferrer">${escapeHtml(url)}</a>`));
  }
  s = escapeHtml(s);
  // Entity references (&nbsp;, &copy;, &#169;, &#xA9;) stand for their
  // character, as in CommonMark: an entity cannot make a tag, so it is
  // passed through (code spans, held above, keep them literal).
  s = s.replace(/&amp;(#[0-9]{1,7}|#[xX][0-9a-fA-F]{1,6}|[A-Za-z][A-Za-z0-9]{1,31});/g, '&$1;');
  s = s.replace(/\*\*([^*]+)\*\*|__([^_]+)__/g, (_, a, b) => `<strong>${a ?? b}</strong>`);
  s = s.replace(/(^|[^*\w])\*([^*\s][^*]*?)\*(?!\*)|(^|[^_\w])_([^_\s][^_]*?)_(?![_\w])/g, (_, p1, a, p2, b) => `${p1 ?? p2}<em>${a ?? b}</em>`);
  s = s.replace(/~~([^~]+)~~/g, '<del>$1</del>');
  s = hardBreaks(s);
  if (!top) return s;
  let prev;
  do {
    prev = s;
    s = s.replace(/\u0000(\d+)\u0000/g, (_, i) => table[Number(i)] ?? '');
  } while (s !== prev);
  return s;
}

function table(lines, opts) {
  const cells = (l) => l.trim().replace(/^\|/, '').replace(/\|$/, '').split('|').map((c) => c.trim());
  const head = cells(lines[0]);
  const align = cells(lines[1]).map((c) => (c.startsWith(':') && c.endsWith(':') ? 'center' : c.endsWith(':') ? 'right' : c.startsWith(':') ? 'left' : ''));
  const td = (tag, c, i) => `<${tag}${align[i] ? ` align="${align[i]}"` : ''}>${inline(c, opts)}</${tag}>`;
  const rows = lines.slice(2).map((l) => `<tr>${cells(l).map((c, i) => td('td', c, i)).join('')}</tr>`).join('');
  return `<table><thead><tr>${head.map((c, i) => td('th', c, i)).join('')}</tr></thead><tbody>${rows}</tbody></table>`;
}

function list(lines, opts, depth = 0) {
  // lines: raw lines of one list block (with indentation)
  const items = [];
  const re = /^(\s*)([-*+]|\d+[.)])\s+(.*)$/s;
  const first = re.exec(lines[0]);
  const ordered = /\d/.test(first[2]);
  const baseIndent = first[1].length;
  let cur = null;
  for (const l of lines) {
    const m = re.exec(l);
    if (m && m[1].length <= baseIndent + 1) {
      cur = { text: [m[3]], sub: [] };
      items.push(cur);
    } else if (cur) {
      (re.test(l) || cur.sub.length ? cur.sub : cur.text).push(re.test(l) ? l : l.trim());
    }
  }
  const lis = items
    .map((it) => {
      let text = it.text.join(' ');
      let task = '';
      const t = /^\[([ xX])\]\s+(.*)$/s.exec(text);
      if (t) {
        task = `<input type="checkbox" disabled${t[1] !== ' ' ? ' checked' : ''}> `;
        text = t[2];
      }
      const subLines = it.sub.map((l) => l.replace(new RegExp(`^\\s{0,${baseIndent + 4}}`), ''));
      const sub = !it.sub.length ? '' : depth + 1 >= MD_MAX_NESTING ? `<p>${inline(subLines.join('\n'), opts)}</p>` : list(subLines, opts, depth + 1);
      return `<li${task ? ' class="task-list-item"' : ''}>${task}${inline(text, opts)}${sub}</li>`;
    })
    .join('');
  const start = ordered && parseInt(first[2], 10) !== 1 ? ` start="${parseInt(first[2], 10)}"` : '';
  return ordered ? `<ol${start}>${lis}</ol>` : `<ul>${lis}</ul>`;
}

/** Blockquotes and lists nested deeper than this render their content as
 * text (each level re-reads its lines: bounded, and never a stack overflow). */
export const MD_MAX_NESTING = 16;

/** Whether `line` separates a table's header from its rows: cells of
 * dashes, each optionally with a colon at either end (`:--`, `--:`, `:-:`),
 * between pipes (split and checked cell by cell, not by one pattern). */
function tableSeparator(line) {
  let t = line.trim();
  if (t.startsWith('|')) t = t.slice(1);
  if (t.endsWith('|')) t = t.slice(0, -1);
  if (!t.trim()) return false;
  return t.split('|').every((c) => /^:?-+:?$/.test(c.trim()));
}

/** Whether `line` is a rule: three or more of one of `-`, `*`, `_`, with any
 * spaces between (counted, not matched by a nested pattern). */
function rule(line) {
  const t = line.replace(/\s/g, '');
  if (t.length < 3) return false;
  const c = t[0];
  return (c === '-' || c === '*' || c === '_') && t === c.repeat(t.length);
}

/** Render Markdown `src` to safe HTML. */
export function renderMarkdown(src, opts = {}) {
  const lines = String(src).replace(/\r\n?/g, '\n').split('\n');
  const out = [];
  let i = 0;
  const depth = opts.nesting || 0;
  const isList = (l) => /^\s*([-*+]|\d+[.)])\s+/.test(l);
  const isTable = (a, b) => a && b && a.includes('|') && b.includes('-') && tableSeparator(b);
  while (i < lines.length) {
    const line = lines[i];
    if (!line.trim()) {
      i++;
      continue;
    }
    const fence = /^(\s*)(`{3,}|~{3,})\s*([\w+-]*)/.exec(line);
    if (fence) {
      const close = fence[2];
      const body = [];
      i++;
      while (i < lines.length && !lines[i].trim().startsWith(close)) body.push(lines[i++]);
      i++;
      const lang = fence[3] ? ` class="language-${escapeHtml(fence[3])}"` : '';
      out.push(`<pre><code${lang}>${escapeHtml(body.join('\n'))}</code></pre>`);
      continue;
    }
    // `s`: a heading's text may hold any character (U+2028 too), exactly the
    // lines the paragraph scanner below leaves to it.
    const h = /^(#{1,6})\s+(.*)$/s.exec(line);
    if (h) {
      const level = h[1].length;
      // The closing #s and spaces, trimmed from the end (not searched for).
      let text = h[2].trimEnd();
      let k = text.length;
      while (k > 0 && text[k - 1] === '#') k -= 1;
      if (k === 0 || /\s/.test(text[k - 1])) text = text.slice(0, k).trimEnd();
      const html = inline(text, opts);
      out.push(`<h${level} id="${escapeHtml(slug(text))}">${html}</h${level}>`);
      i++;
      continue;
    }
    if (rule(line)) {
      out.push('<hr>');
      i++;
      continue;
    }
    if (line.startsWith('>')) {
      const body = [];
      while (i < lines.length && lines[i].startsWith('>')) body.push(lines[i++].replace(/^>\s?/, ''));
      out.push(depth + 1 >= MD_MAX_NESTING
        ? `<blockquote><p>${inline(body.join('\n'), opts)}</p></blockquote>`
        : `<blockquote>${renderMarkdown(body.join('\n'), { ...opts, nesting: depth + 1 })}</blockquote>`);
      continue;
    }
    if (isTable(line, lines[i + 1])) {
      const body = [lines[i], lines[i + 1]];
      i += 2;
      while (i < lines.length && lines[i].includes('|') && lines[i].trim()) body.push(lines[i++]);
      out.push(table(body, opts));
      continue;
    }
    if (isList(line)) {
      const body = [];
      while (i < lines.length && (isList(lines[i]) || (/^\s{2,}\S/.test(lines[i]) && body.length))) body.push(lines[i++]);
      out.push(list(body, opts, depth));
      continue;
    }
    if (/^ {4}/.test(line)) {
      const body = [];
      while (i < lines.length && (/^ {4}/.test(lines[i]) || !lines[i].trim())) body.push(lines[i++].slice(4));
      out.push(`<pre><code>${escapeHtml(trimNewlines(body.join('\n')))}</code></pre>`);
      continue;
    }
    const para = [];
    while (i < lines.length && lines[i].trim() && !/^(#{1,6}\s|>|\s*(`{3,}|~{3,}))/.test(lines[i]) && !isList(lines[i]) && !isTable(lines[i], lines[i + 1])) {
      para.push(lines[i++]);
    }
    // Every pass consumes at least one line: a line no block above took and
    // the paragraph scanner would not either is a paragraph of its own.
    if (!para.length) para.push(lines[i++]);
    out.push(`<p>${inline(para.join('\n'), opts)}</p>`);
  }
  return out.join('\n');
}
