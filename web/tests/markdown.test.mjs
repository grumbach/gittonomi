// README rendering is safe and covers the GitHub-flavoured basics.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { renderMarkdown, safeUrl } from '../markdown.js';
import { lineDiff, parseRoute, link, timeAgo } from '../ui.js';

test('basic blocks and inline markup', () => {
  const html = renderMarkdown('# Title\n\nSome *em* and **strong** and `code`.\n\n- a\n- [x] done\n\n1. one\n2. two\n\n```js\nlet x = 1 < 2;\n```\n\n> quote\n\n| a | b |\n|---|--:|\n| 1 | 2 |\n\n---\n');
  assert.match(html, /<h1 id="title">Title<\/h1>/);
  assert.match(html, /<em>em<\/em>/);
  assert.match(html, /<strong>strong<\/strong>/);
  assert.match(html, /<code>code<\/code>/);
  assert.match(html, /<ul><li>a<\/li><li class="task-list-item"><input type="checkbox" disabled checked> done<\/li><\/ul>/);
  assert.match(html, /<ol><li>one<\/li><li>two<\/li><\/ol>/);
  assert.match(html, /<pre><code class="language-js">let x = 1 &lt; 2;<\/code><\/pre>/);
  assert.match(html, /<blockquote><p>quote<\/p><\/blockquote>/);
  assert.match(html, /<td align="right">2<\/td>/);
  assert.match(html, /<hr>/);
});

test('raw HTML and dangerous links never become markup', () => {
  const evil = [
    '<script>alert(1)</script>',
    '<img src=x onerror=alert(1)>',
    '[click](javascript:alert(1))',
    '[click](JaVaScRiPt:alert(1))',
    '![x](data:text/html;base64,PHNjcmlwdD4=)',
    '[t](http://a.example/" onmouseover="alert(1))',
    '<http://a.example/"onmouseover="x>',
    '`<b>code</b>`',
  ].join('\n\n');
  const html = renderMarkdown(evil);
  // No real tag, link or image came out of any of it (escaped text is fine).
  assert.doesNotMatch(html, /<(script|img|a)\b/i);
  assert.doesNotMatch(html, /<[a-z][^>]*\s(href|src)=/i);
  assert.doesNotMatch(html, /<[a-z][^>]*\son[a-z]+=/i);
  assert.match(html, /&lt;script&gt;/);
  assert.match(html, /<code>&lt;b&gt;code&lt;\/b&gt;<\/code>/);
  assert.equal(safeUrl('javascript:alert(1)'), null);
  assert.equal(safeUrl('//evil.example/x'), null);
  assert.equal(safeUrl('\u0001javascript:alert(1)'), null);
  assert.equal(safeUrl('java\tscript:alert(1)'), null);
  assert.equal(safeUrl('/\\evil.example'), null);
  assert.equal(safeUrl('\\\\evil.example'), null);
  assert.equal(safeUrl('docs/guide.md'), 'docs/guide.md');
  assert.equal(safeUrl('https://autonomi.com'), 'https://autonomi.com');
});

test('links and images go through the resolver', () => {
  const seen = [];
  const html = renderMarkdown('[guide](docs/guide.md) ![logo](img/logo.png) [ext](https://example.com)', {
    resolve: (url, kind) => {
      seen.push([url, kind]);
      return url.startsWith('https:') ? url : `#/o/r/blob/main/${url}`;
    },
  });
  assert.deepEqual(seen, [['img/logo.png', 'image'], ['docs/guide.md', 'link'], ['https://example.com', 'link']]);
  assert.match(html, /<a href="#\/o\/r\/blob\/main\/docs\/guide.md">guide<\/a>/);
  assert.match(html, /<a href="https:\/\/example.com" target="_blank" rel="noopener noreferrer">ext<\/a>/);
});

test('line diff: minimal, deletions before additions at a change', () => {
  const ops = lineDiff(['a', 'old', 'c'], ['a', 'new1', 'new2', 'c']);
  assert.deepEqual(ops.map((o) => `${o.t}${o.s}`), [' a', '-old', '+new1', '+new2', ' c']);
  assert.equal(lineDiff(new Array(3000).fill('x'), new Array(3000).fill('y')), null, 'too large: not computed');
});

test('routes round-trip, including branch names with slashes', () => {
  for (const r of [
    { owner: 'alice', name: 'demo', view: 'tree', ref: 'agent/work', path: 'docs/a b' },
    { owner: 'alice', name: 'demo', view: 'blob', ref: 'v1.0', path: 'src/lib.txt' },
    { owner: 'alice', name: 'demo', view: 'commits', ref: 'main' },
    { owner: 'alice', name: 'demo', view: 'commit', oid: 'a'.repeat(40) },
    { owner: 'alice', name: 'demo', view: 'archive' },
  ]) {
    const back = parseRoute(link(r));
    for (const k of Object.keys(r)) assert.equal(back[k], r[k], `${k} of ${link(r)}`);
  }
  assert.equal(parseRoute('#/').view, 'home');
  // A user may be called `login` (or `new`, `account`): their repositories route.
  assert.deepEqual([parseRoute('#/login').view], ['login']);
  const owned = parseRoute('#/login/demo');
  assert.deepEqual([owned.view, owned.owner, owned.name], ['tree', 'login', 'demo']);
  assert.equal(timeAgo(1000, 1000 + 3 * 86400), '3 days ago');
  assert.equal(timeAgo(1000, 1000 + 2 * 31536000), '2 years ago');
});

test('generated markup is never re-processed (alt text, nested links, autolinks)', () => {
  const resolve = (u, kind) => (kind === 'image' ? (u === 'bad.png' ? 'blob:archive/1' : null) : u.startsWith('http') ? u : `#${u}`);
  const payloads = [
    '![<https://x/onerror=alert(1)//>](bad.png)',
    '![x" onerror="alert(1)](bad.png)',
    '[<https://x/" onmouseover="y>](https://z/)',
    '[![a <https://q/onerror=1>](bad.png)](https://z/)',
    '**![<https://x/onload=alert(1)//>](bad.png)**',
    '`![x](bad.png)` <https://ok.example/path?a=1&b=2>',
  ];
  for (const p of payloads) {
    const html = renderMarkdown(p, { resolve });
    // Parse every generated tag exactly: values are escaped (no raw quotes), so
    // a tag must be `<name` + `attr="value"` pairs + `>`, with expected names only.
    for (const tag of html.match(/<[a-z][^>]*>/gi) || []) {
      const m = /^<([a-z0-9]+)((?:\s+[a-z-]+="[^"<>]*")*)\s*>$/i.exec(tag);
      assert.ok(m, `unexpected tag shape ${tag} from ${p}`);
      const attrs = [...m[2].matchAll(/([a-z-]+)="/gi)].map((x) => x[1].toLowerCase());
      for (const a of attrs) assert.ok(['src', 'alt', 'loading', 'href', 'target', 'rel'].includes(a), `${a} in ${tag} from ${p}`);
    }
  }
});

test('images come only from the archive resolver', () => {
  assert.equal(renderMarkdown('![logo](https://cdn.example/logo.png)'), '<p>logo</p>', 'no resolver: alt text only');
  const html = renderMarkdown('![a](https://cdn.example/a.png) ![b](img/b.png)', { resolve: (u, k) => (k === 'image' && !u.startsWith('http') ? 'blob:archive/b' : null) });
  assert.match(html, /<img src="blob:archive\/b" alt="b"/);
  assert.doesNotMatch(html, /cdn\.example/);
});

test('adversarial Markdown renders in linear time (unmatched brackets, backticks, link tails, long space runs)', () => {
  const n = 256_000;
  const tick = String.fromCharCode(96);
  const cases = {
    brackets: '['.repeat(n),
    images: '!['.repeat(n / 2),
    tails: '[a]('.repeat(n / 4),
    closes: '](x'.repeat(n / 3),
    titles: '[a](u "'.repeat(Math.floor(n / 7)),
    ticks: Array.from({ length: 700 }, (_, k) => tick.repeat(k + 1)).join('a'),
    lt: `# ${'<'.repeat(n)}`,
    heading: `# ${' '.repeat(n)}x`,
    spaces: `a${' '.repeat(n)}b\nc`,
    stars: '*a'.repeat(n / 2),
    unders: '_a'.repeat(n / 2),
  };
  for (const [name, src] of Object.entries(cases)) {
    const started = Date.now();
    renderMarkdown(src);
    assert.ok(Date.now() - started < 1_500, `${name}: ${Date.now() - started} ms`);
  }
});

test('links, images and code spans as before', () => {
  const tick = String.fromCharCode(96);
  const src = `See [the *docs*](https://a.example/d "Docs") and ${tick}a${tick}, ${tick}${tick}b${tick}c${tick}${tick}, [x [y](z) and ![alt](i.png).\nline  \nnext`;
  const html = renderMarkdown(src);
  assert.match(html, /<a href="https:\/\/a.example\/d" target="_blank" rel="noopener noreferrer">the <em>docs<\/em><\/a>/);
  assert.match(html, /<code>a<\/code>/);
  assert.ok(html.includes(`<code>b${tick}c</code>`), html);
  assert.match(html, /<a href="z">x \[y<\/a>/);
  assert.match(html, /alt/);
  assert.doesNotMatch(html, /<img/, 'no resolver: alt text only');
  assert.match(html, /line<br>\nnext/);
  assert.match(renderMarkdown('# C#'), /<h1 id="c">C#<\/h1>/);
  assert.match(renderMarkdown('# Title ##'), /<h1 id="title">Title<\/h1>/);
});

test('a long table separator that fails, and deep nesting: quick, and never a stack overflow', () => {
  const n = 256_000;
  const cases = {
    separator: `a|b\n---${' '.repeat(n)}x`,
    separatorPipes: `a|b\n${'|- '.repeat(n / 3)}x`,
    rule: `${'- '.repeat(n / 2)}x`,
    quotes: `${'>'.repeat(5_000)} x`,
    lists: Array.from({ length: 2_000 }, (_, k) => `${' '.repeat(2 * k)}- item ${k}`).join('\n'),
  };
  for (const [name, src] of Object.entries(cases)) {
    const started = Date.now();
    const html = renderMarkdown(src);
    assert.ok(typeof html === 'string', name);
    assert.ok(Date.now() - started < 1_500, `${name}: ${Date.now() - started} ms`);
  }
  assert.match(renderMarkdown('| a | b |\n|:--|--:|\n| 1 | 2 |'), /<td align="right">2<\/td>/, 'tables as before');
  assert.match(renderMarkdown('- - -'), /<hr>/, 'rules as before');
  assert.match(renderMarkdown('> > nested'), /<blockquote><blockquote><p>nested<\/p><\/blockquote><\/blockquote>/);
});

test('names shown with their escaped bytes, emoji and other characters as they are', async () => {
  const { shownName } = await import('../ui.js');
  assert.equal(shownName('\u{1F480}.txt'), '\u{1F480}.txt');
  assert.equal(shownName('b\uDCFF\u{1F600}'), 'b\\xFF\u{1F600}');
  assert.equal(shownName('﻿a.txt'), '﻿a.txt');
});

test('headings and list items holding U+2028 or U+2029 render and the parser always advances (in a child process, with a deadline)', async () => {
  const { spawnSync } = await import('node:child_process');
  const { fileURLToPath } = await import('node:url');
  const md = fileURLToPath(new URL('../markdown.js', import.meta.url));
  const code = `import { renderMarkdown } from ${JSON.stringify(md)};
for (const t of ['# x\\u2028y', '# x\\u2029y', '- a\\u2028b', '- [x] a\\u2029b', 'p\\n# x\\u2028y\\nq']) {
  const html = renderMarkdown(t);
  if (typeof html !== 'string' || !html.length) process.exit(3);
}
console.log('done');`;
  const run = spawnSync(process.execPath, ['--input-type=module', '-e', code], { timeout: 10_000, encoding: 'utf8' });
  assert.equal(run.signal, null, 'finished before the deadline');
  assert.equal(run.status, 0, run.stderr);
  assert.match(run.stdout, /done/);
  assert.match(renderMarkdown('# x y'), /<h1 id="x-y">/);
});

test('an indented code block followed by 128,000 blank lines renders quickly (in a child process, with a deadline)', async () => {
  const { spawnSync } = await import('node:child_process');
  const { fileURLToPath } = await import('node:url');
  const mdPath = fileURLToPath(new URL('../markdown.js', import.meta.url));
  const code = `import { renderMarkdown } from ${JSON.stringify(mdPath)};
const src = '    first\\n' + '\\n'.repeat(128000) + '    last';
const t = Date.now();
const html = renderMarkdown(src);
if (!html.includes('first') || !html.includes('last')) process.exit(3);
console.log(Date.now() - t);`;
  const run = spawnSync(process.execPath, ['--input-type=module', '-e', code], { timeout: 10_000, encoding: 'utf8' });
  assert.equal(run.signal, null, 'finished before the deadline');
  assert.equal(run.status, 0, run.stderr);
  assert.ok(Number(run.stdout) < 1_500, `${run.stdout.trim()} ms`);
});

test('entity references stand for their character (and stay literal in code); they never make a tag', () => {
  const html = renderMarkdown('a&nbsp;b &copy; &#169; &#xA9; &lt;script&gt; `&nbsp;` & plain &unknown');
  assert.match(html, /a&nbsp;b &copy; &#169; &#xA9; &lt;script&gt; <code>&amp;nbsp;<\/code> &amp; plain &amp;unknown/);
  assert.doesNotMatch(html, /<script/);
});
