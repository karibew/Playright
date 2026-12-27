#!/usr/bin/env node
/**
 * Zero-dependency static documentation site generator for PlayRight.
 *
 * Reads `docs/site/*.md` and renders responsive, XSS-safe static HTML,
 * syntax-highlighted code blocks, copy buttons, dark/light theme support,
 * and a client-side search index into `docs/site/dist/`.
 *
 * Usage:
 *   node scripts/build-docs.mjs
 */

import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
const REPO_ROOT = path.resolve(__dirname, '..');
const SOURCE_DIR = path.join(REPO_ROOT, 'docs', 'site');
const DIST_DIR = path.join(SOURCE_DIR, 'dist');
const ASSETS_DIR = path.join(DIST_DIR, 'assets');

const pkgJson = JSON.parse(
  fs.readFileSync(path.join(REPO_ROOT, 'packages', 'test', 'package.json'), 'utf8')
);
const SITE_VERSION = `v${pkgJson.version}`;
const REPO_URL = 'https://github.com/karibew/Playright';

// ---------------------------------------------------------------------------
// Strict HTML & URL escaping (zero XSS)
// ---------------------------------------------------------------------------

function escapeHtml(str) {
  return String(str)
    .replace(/&/g, '&amp;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;')
    .replace(/"/g, '&quot;')
    .replace(/'/g, '&#39;');
}

function escapeJsonForScript(value) {
  return JSON.stringify(value)
    .replace(/&/g, '\\u0026')
    .replace(/</g, '\\u003c')
    .replace(/>/g, '\\u003e')
    .replace(/\u2028/g, '\\u2028')
    .replace(/\u2029/g, '\\u2029');
}

function sanitizeUrl(rawUrl) {
  const trimmed = String(rawUrl || '').trim();
  if (!trimmed) return '#';

  // Strip control chars & whitespace when inspecting scheme
  const normalized = trimmed.replace(/[\u0000-\u001f\u007f\s]+/g, '');
  const schemeMatch = normalized.match(/^([a-zA-Z][a-zA-Z0-9+.-]*):/);
  if (schemeMatch) {
    const scheme = schemeMatch[1].toLowerCase();
    if (scheme !== 'http' && scheme !== 'https' && scheme !== 'mailto') {
      return '#';
    }
    return trimmed;
  }

  // Block protocol-relative URLs (//evil.example)
  if (normalized.startsWith('//')) {
    return '#';
  }

  // Rewrite relative .md links to .html while preserving hash/query
  return trimmed.replace(/^([^?#]+)\.md([?#].*)?$/i, '$1.html$2');
}

function slugify(text) {
  return String(text)
    .toLowerCase()
    .replace(/`([^`]*)`/g, '$1')
    .replace(/[^a-z0-9\s-]/g, '')
    .trim()
    .replace(/\s+/g, '-')
    .replace(/-+/g, '-') || 'section';
}

// ---------------------------------------------------------------------------
// Frontmatter parser
// ---------------------------------------------------------------------------

function parseFrontmatter(raw) {
  const normalized = raw.replace(/\r\n/g, '\n');
  if (!normalized.startsWith('---\n')) {
    return { meta: {}, body: normalized };
  }
  const endIdx = normalized.indexOf('\n---\n', 4);
  if (endIdx === -1) {
    return { meta: {}, body: normalized };
  }
  const fmBlock = normalized.slice(4, endIdx);
  const body = normalized.slice(endIdx + 5);
  const meta = {};
  for (const line of fmBlock.split('\n')) {
    const m = line.match(/^([A-Za-z0-9_-]+):\s*(.*)$/);
    if (!m) continue;
    let val = m[2].trim();
    if ((val.startsWith('"') && val.endsWith('"')) || (val.startsWith("'") && val.endsWith("'"))) {
      val = val.slice(1, -1);
    }
    meta[m[1]] = val;
  }
  return { meta, body };
}

// ---------------------------------------------------------------------------
// Pure-JS syntax highlighter (strictly HTML-escaped)
// ---------------------------------------------------------------------------

function highlightCode(code, langRaw) {
  const lang = (langRaw || '').toLowerCase().trim();
  const escaped = escapeHtml(code);

  if (!lang || lang === 'text' || lang === 'txt' || lang === 'plaintext') {
    return escaped;
  }

  if (lang === 'diff') {
    return escaped
      .split('\n')
      .map((line) => {
        if (line.startsWith('+')) return `<span class="tok-add">${line}</span>`;
        if (line.startsWith('-')) return `<span class="tok-del">${line}</span>`;
        if (line.startsWith('@@')) return `<span class="tok-kw">${line}</span>`;
        return line;
      })
      .join('\n');
  }

  // Tokenize raw (unescaped) code so regexes never match HTML entities,
  // escaping each emitted token individually.
  const patterns = getLanguagePatterns(lang);
  if (!patterns) return escaped;

  let out = '';
  let i = 0;
  const len = code.length;

  while (i < len) {
    let matched = false;
    for (const [cls, regex] of patterns) {
      regex.lastIndex = i;
      const m = regex.exec(code);
      if (m && m.index === i && m[0].length > 0) {
        if (cls) {
          out += `<span class="${cls}">${escapeHtml(m[0])}</span>`;
        } else {
          out += escapeHtml(m[0]);
        }
        i += m[0].length;
        matched = true;
        break;
      }
    }
    if (!matched) {
      out += escapeHtml(code[i]);
      i += 1;
    }
  }
  return out;
}

function getLanguagePatterns(lang) {
  if (lang === 'ts' || lang === 'tsx' || lang === 'js' || lang === 'jsx' || lang === 'typescript' || lang === 'javascript') {
    return [
      ['tok-com', /\/\/[^\n]*/y],
      ['tok-com', /\/\*[\s\S]*?\*\//y],
      ['tok-str', /`(?:\\[\s\S]|[^`\\])*`/y],
      ['tok-str', /'(?:\\.|[^'\\\n])*'/y],
      ['tok-str', /"(?:\\.|[^"\\\n])*"/y],
      ['tok-kw', /\b(?:import|export|from|default|const|let|var|async|await|function|return|if|else|for|of|in|while|try|catch|finally|throw|new|typeof|interface|type|as|true|false|null|undefined)\b/y],
      ['tok-num', /\b\d[\d_]*(?:\.\d+)?\b/y],
      ['tok-fn', /\b[A-Za-z_$][A-Za-z0-9_$]*(?=\s*\()/y],
      [null, /[A-Za-z0-9_$]+|\s+|[^\sA-Za-z0-9_$]/y],
    ];
  }
  if (lang === 'bash' || lang === 'sh' || lang === 'shell' || lang === 'zsh') {
    return [
      ['tok-com', /#[^\n]*/y],
      ['tok-str', /'(?:[^'])*'/y],
      ['tok-str', /"(?:\\.|[^"\\])*"/y],
      ['tok-kw', /(?:^|\s)(?:playright|npx|bun|bunx|npm|brew|make|export|node)\b/y],
      ['tok-fn', /--?[a-zA-Z0-9][a-zA-Z0-9_-]*/y],
      ['tok-num', /\b\d+(?:ms|s)?\b/y],
      [null, /[A-Za-z0-9_./:@-]+|\s+|[^\sA-Za-z0-9_./:@-]/y],
    ];
  }
  if (lang === 'json') {
    return [
      ['tok-fn', /"(?:\\.|[^"\\])*"(?=\s*:)/y],
      ['tok-str', /"(?:\\.|[^"\\])*"/y],
      ['tok-kw', /\b(?:true|false|null)\b/y],
      ['tok-num', /-?\b\d+(?:\.\d+)?(?:[eE][+-]?\d+)?\b/y],
      [null, /\s+|[^\s]/y],
    ];
  }
  if (lang === 'toml' || lang === 'yaml' || lang === 'yml') {
    return [
      ['tok-com', /#[^\n]*/y],
      ['tok-kw', /^\[[^\]]+\]/my],
      ['tok-str', /"(?:\\.|[^"\\])*"/y],
      ['tok-str', /'(?:[^'])*'/y],
      ['tok-fn', /^[ \t]*[A-Za-z0-9_.-]+(?=\s*[:=])/my],
      ['tok-kw', /\b(?:true|false|null)\b/y],
      ['tok-num', /\b\d+(?:\.\d+)?\b/y],
      [null, /[A-Za-z0-9_.-]+|\s+|[^\sA-Za-z0-9_.-]/y],
    ];
  }
  return null;
}

// ---------------------------------------------------------------------------
// Inline Markdown Renderer (strictly escaped)
// ---------------------------------------------------------------------------

function renderInline(text) {
  // Split out inline code spans first so inner markdown is never parsed
  const parts = [];
  let idx = 0;
  while (idx < text.length) {
    const tick = text.indexOf('`', idx);
    if (tick === -1) {
      parts.push({ type: 'text', value: text.slice(idx) });
      break;
    }
    if (tick > idx) {
      parts.push({ type: 'text', value: text.slice(idx, tick) });
    }
    const end = text.indexOf('`', tick + 1);
    if (end === -1) {
      parts.push({ type: 'text', value: text.slice(tick) });
      break;
    }
    parts.push({ type: 'code', value: text.slice(tick + 1, end) });
    idx = end + 1;
  }

  return parts
    .map((part) => {
      if (part.type === 'code') {
        return `<code>${escapeHtml(part.value)}</code>`;
      }
      return renderInlineText(part.value);
    })
    .join('');
}

function renderInlineText(text) {
  // Parse bold-wrapped links (**[label](href)**) and plain links ([label](href)) first
  // so URLs aren't mangled by bold/italic formatting.
  let result = '';
  let i = 0;
  const linkRe = /(\*\*)?\[([^\]]+)\]\(([^)]+)\)(\*\*)?/g;
  let m;
  while ((m = linkRe.exec(text)) !== null) {
    const isBoldWrapped = Boolean(m[1] && m[4]);
    const matchStart = isBoldWrapped ? m.index : m.index + (m[1] ? 2 : 0);
    const matchEnd = isBoldWrapped ? m.index + m[0].length : m.index + m[0].length - (m[4] ? 2 : 0);
    if (matchStart > i) {
      result += formatEmphasis(text.slice(i, matchStart));
    }
    const labelHtml = formatEmphasis(m[2]);
    const safeHref = sanitizeUrl(m[3]);
    const isExternal = /^https?:\/\//i.test(safeHref);
    const extra = isExternal ? ' target="_blank" rel="noopener noreferrer"' : '';
    const linkHtml = `<a href="${escapeHtml(safeHref)}"${extra}>${labelHtml}</a>`;
    result += isBoldWrapped ? `<strong>${linkHtml}</strong>` : linkHtml;
    i = matchEnd;
  }
  if (i < text.length) {
    result += formatEmphasis(text.slice(i));
  }
  return result;
}

function formatEmphasis(text) {
  // Escape HTML first, then apply bold & italic on safe text
  let s = escapeHtml(text);
  s = s.replace(/\*\*([^*]+)\*\*/g, '<strong>$1</strong>');
  s = s.replace(/(^|[^*])\*([^*\n]+)\*/g, '$1<em>$2</em>');
  return s;
}

// ---------------------------------------------------------------------------
// Block Markdown Renderer
// ---------------------------------------------------------------------------

function splitTableRow(line) {
  let trimmed = line.trim();
  if (trimmed.startsWith('|')) trimmed = trimmed.slice(1);
  if (trimmed.endsWith('|')) trimmed = trimmed.slice(0, -1);
  // Split on unescaped pipes
  const cells = [];
  let cur = '';
  for (let i = 0; i < trimmed.length; i++) {
    if (trimmed[i] === '\\' && trimmed[i + 1] === '|') {
      cur += '|';
      i += 1;
    } else if (trimmed[i] === '|') {
      cells.push(cur.trim());
      cur = '';
    } else {
      cur += trimmed[i];
    }
  }
  cells.push(cur.trim());
  return cells;
}

function isTableSeparator(line) {
  const trimmed = line.trim();
  if (!trimmed.includes('|')) return false;
  const cells = splitTableRow(trimmed);
  return cells.length > 0 && cells.every((c) => /^:?-{3,}:?$/.test(c));
}

function renderMarkdown(markdown) {
  const lines = markdown.replace(/\r\n/g, '\n').split('\n');
  const html = [];
  const headings = [];
  const slugCounts = new Map();
  let i = 0;

  function nextSlug(rawText) {
    const base = slugify(rawText);
    const count = slugCounts.get(base) || 0;
    slugCounts.set(base, count + 1);
    return count === 0 ? base : `${base}-${count}`;
  }

  while (i < lines.length) {
    const line = lines[i];

    // Blank line
    if (/^\s*$/.test(line)) {
      i += 1;
      continue;
    }

    // Fenced code block
    const fenceMatch = line.match(/^```([A-Za-z0-9_-]*)\s*$/);
    if (fenceMatch) {
      const lang = fenceMatch[1] || '';
      const codeLines = [];
      i += 1;
      while (i < lines.length && !/^```\s*$/.test(lines[i])) {
        codeLines.push(lines[i]);
        i += 1;
      }
      if (i < lines.length) i += 1; // consume closing ```
      const rawCode = codeLines.join('\n');
      const highlighted = highlightCode(rawCode, lang);
      const langLabel = lang ? `<span class="code-lang">${escapeHtml(lang)}</span>` : '<span class="code-lang">text</span>';
      html.push(
        `<div class="code-block">` +
          `<div class="code-header">${langLabel}<button type="button" class="copy-btn" aria-label="Copy code">Copy</button></div>` +
          `<pre><code>${highlighted}</code></pre>` +
        `</div>`
      );
      continue;
    }

    // Heading (# .. ####)
    const headingMatch = line.match(/^(#{1,4})\s+(.+?)\s*$/);
    if (headingMatch) {
      const level = headingMatch[1].length;
      const rawText = headingMatch[2];
      const id = nextSlug(rawText);
      const plainText = rawText.replace(/`([^`]*)`/g, '$1').replace(/\*\*([^*]+)\*\*/g, '$1');
      if (level === 2 || level === 3) {
        headings.push({ level, id, text: plainText });
      }
      const anchor = level >= 2 ? ` <a class="heading-anchor" href="#${escapeHtml(id)}" aria-label="Link to ${escapeHtml(plainText)}">#</a>` : '';
      html.push(`<h${level} id="${escapeHtml(id)}">${renderInline(rawText)}${anchor}</h${level}>`);
      i += 1;
      continue;
    }

    // Horizontal rule
    if (/^---+\s*$/.test(line)) {
      html.push('<hr />');
      i += 1;
      continue;
    }

    // GFM Table
    if (line.includes('|') && i + 1 < lines.length && isTableSeparator(lines[i + 1])) {
      const headers = splitTableRow(line);
      i += 2; // skip header and separator
      const rows = [];
      while (i < lines.length && lines[i].trim() !== '' && lines[i].includes('|')) {
        rows.push(splitTableRow(lines[i]));
        i += 1;
      }
      const thHtml = headers.map((h) => `<th>${renderInline(h)}</th>`).join('');
      const bodyHtml = rows
        .map((r) => `<tr>${r.map((c) => `<td>${renderInline(c)}</td>`).join('')}</tr>`)
        .join('\n');
      html.push(
        `<div class="table-wrap"><table><thead><tr>${thHtml}</tr></thead><tbody>${bodyHtml}</tbody></table></div>`
      );
      continue;
    }

    // Blockquote
    if (line.startsWith('> ')) {
      const quoteLines = [];
      while (i < lines.length && (lines[i].startsWith('> ') || lines[i] === '>')) {
        quoteLines.push(lines[i].replace(/^>\s?/, ''));
        i += 1;
      }
      html.push(`<blockquote><p>${renderInline(quoteLines.join(' '))}</p></blockquote>`);
      continue;
    }

    // Unordered list
    if (/^\s*[-*]\s+/.test(line)) {
      const items = [];
      while (i < lines.length && /^\s*[-*]\s+/.test(lines[i])) {
        let itemText = lines[i].replace(/^\s*[-*]\s+/, '');
        i += 1;
        while (i < lines.length && /^\s{2,}[^\s-*]/.test(lines[i]) && !/^\s*\d+\.\s+/.test(lines[i])) {
          itemText += ' ' + lines[i].trim();
          i += 1;
        }
        items.push(`<li>${renderInline(itemText)}</li>`);
      }
      html.push(`<ul>${items.join('\n')}</ul>`);
      continue;
    }

    // Ordered list
    if (/^\s*\d+\.\s+/.test(line)) {
      const items = [];
      while (i < lines.length && /^\s*\d+\.\s+/.test(lines[i])) {
        let itemText = lines[i].replace(/^\s*\d+\.\s+/, '');
        i += 1;
        while (i < lines.length && /^\s{2,}[^\s]/.test(lines[i]) && !/^\s*\d+\.\s+/.test(lines[i]) && !/^\s*[-*]\s+/.test(lines[i])) {
          itemText += ' ' + lines[i].trim();
          i += 1;
        }
        items.push(`<li>${renderInline(itemText)}</li>`);
      }
      html.push(`<ol>${items.join('\n')}</ol>`);
      continue;
    }

    // Paragraph
    const paraLines = [];
    while (
      i < lines.length &&
      !/^\s*$/.test(lines[i]) &&
      !/^```/.test(lines[i]) &&
      !/^#{1,4}\s+/.test(lines[i]) &&
      !/^---+\s*$/.test(lines[i]) &&
      !/^>\s/.test(lines[i]) &&
      !/^\s*[-*]\s+/.test(lines[i]) &&
      !/^\s*\d+\.\s+/.test(lines[i]) &&
      !(lines[i].includes('|') && i + 1 < lines.length && isTableSeparator(lines[i + 1]))
    ) {
      paraLines.push(lines[i].trim());
      i += 1;
    }
    html.push(`<p>${renderInline(paraLines.join(' '))}</p>`);
  }

  return { html: html.join('\n'), headings };
}

function stripMarkdownToPlainText(md) {
  return md
    .replace(/```[\s\S]*?```/g, ' ')
    .replace(/`([^`]*)`/g, '$1')
    .replace(/\[([^\]]+)\]\([^)]+\)/g, '$1')
    .replace(/^#{1,6}\s+/gm, '')
    .replace(/[*_>|]/g, ' ')
    .replace(/\s+/g, ' ')
    .trim();
}

// ---------------------------------------------------------------------------
// HTML Page Template
// ---------------------------------------------------------------------------

function renderPageHtml(page, pages, pageIndex) {
  const navLinks = pages
    .map((p) => {
      const active = p.slug === page.slug ? ' class="active" aria-current="page"' : '';
      return `<li><a href="./${escapeHtml(p.htmlFile)}"${active}>${escapeHtml(p.title)}</a></li>`;
    })
    .join('\n');

  const tocLinks = page.headings
    .map((h) => {
      const cls = h.level === 3 ? 'toc-sub' : 'toc-top';
      return `<li class="${cls}"><a href="#${escapeHtml(h.id)}">${escapeHtml(h.text)}</a></li>`;
    })
    .join('\n');

  const prev = pageIndex > 0 ? pages[pageIndex - 1] : null;
  const next = pageIndex < pages.length - 1 ? pages[pageIndex + 1] : null;
  const pagerHtml = `<nav class="pager" aria-label="Pagination">
    ${prev ? `<a class="pager-link prev" href="./${escapeHtml(prev.htmlFile)}"><span class="pager-label">Previous</span><span class="pager-title">${escapeHtml(prev.title)}</span></a>` : '<span></span>'}
    ${next ? `<a class="pager-link next" href="./${escapeHtml(next.htmlFile)}"><span class="pager-label">Next</span><span class="pager-title">${escapeHtml(next.title)}</span></a>` : '<span></span>'}
  </nav>`;

  const fullTitle = page.slug === 'index' ? 'PlayRight Documentation' : `${page.title} — PlayRight Docs`;

  return `<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1" />
  <title>${escapeHtml(fullTitle)}</title>
  <meta name="description" content="${escapeHtml(page.description)}" />
  <link rel="stylesheet" href="./assets/style.css" />
  <script>
    (function(){
      try {
        var saved = localStorage.getItem('playright-docs-theme');
        var prefersDark = window.matchMedia && window.matchMedia('(prefers-color-scheme: dark)').matches;
        var theme = saved || (prefersDark ? 'dark' : 'light');
        document.documentElement.setAttribute('data-theme', theme);
      } catch (e) {}
    })();
  </script>
</head>
<body>
  <header class="topbar">
    <div class="topbar-left">
      <button type="button" class="menu-btn" id="menu-toggle" aria-label="Toggle navigation" aria-expanded="false">&#9776;</button>
      <a class="brand" href="./index.html">
        <span class="brand-dot" aria-hidden="true"></span>
        <span class="brand-name">PlayRight</span>
        <span class="brand-ver">${escapeHtml(SITE_VERSION)}</span>
      </a>
    </div>
    <div class="topbar-right">
      <div class="search-wrap">
        <input type="search" id="doc-search" class="search-input" placeholder="Search docs… ( / )" autocomplete="off" aria-label="Search documentation" />
        <div id="search-results" class="search-results" role="listbox" hidden></div>
      </div>
      <a class="gh-link" href="${escapeHtml(REPO_URL)}" target="_blank" rel="noopener noreferrer">GitHub</a>
      <button type="button" id="theme-toggle" class="theme-btn" aria-label="Toggle dark or light theme">Theme</button>
    </div>
  </header>

  <div class="layout">
    <aside class="sidebar" id="sidebar" aria-label="Documentation navigation">
      <div class="sidebar-section">Documentation</div>
      <ul class="nav-list">
        ${navLinks}
      </ul>
    </aside>

    <main class="content">
      <article class="doc-article">
        ${page.html}
      </article>
      ${pagerHtml}
      <footer class="doc-footer">
        PlayRight ${escapeHtml(SITE_VERSION)} · <a href="${escapeHtml(REPO_URL)}" target="_blank" rel="noopener noreferrer">Source on GitHub</a>
      </footer>
    </main>

    ${tocLinks ? `<aside class="toc" aria-label="On this page"><div class="toc-title">On this page</div><ul>${tocLinks}</ul></aside>` : ''}
  </div>

  <script src="./assets/app.js" defer></script>
</body>
</html>
`;
}

// ---------------------------------------------------------------------------
// Static CSS & Client JS
// ---------------------------------------------------------------------------

const STYLE_CSS = `:root {
  --bg: #ffffff;
  --bg-subtle: #f8fafc;
  --bg-code: #0f172a;
  --text: #0f172a;
  --text-muted: #475569;
  --border: #e2e8f0;
  --accent: #059669;
  --accent-soft: rgba(5, 150, 105, 0.12);
  --code-text: #e2e8f0;
  --inline-code-bg: #f1f5f9;
  --inline-code-text: #0f172a;
  --shadow: 0 10px 30px rgba(15, 23, 42, 0.12);
  --tok-kw: #93c5fd;
  --tok-str: #86efac;
  --tok-com: #94a3b8;
  --tok-num: #fcd34d;
  --tok-fn: #c4b5fd;
  --tok-add: #86efac;
  --tok-del: #fca5a5;
}

[data-theme="dark"] {
  --bg: #0b1020;
  --bg-subtle: #11182c;
  --bg-code: #060914;
  --text: #e2e8f0;
  --text-muted: #94a3b8;
  --border: #1e293b;
  --accent: #10b981;
  --accent-soft: rgba(16, 185, 129, 0.16);
  --code-text: #e2e8f0;
  --inline-code-bg: #1e293b;
  --inline-code-text: #f1f5f9;
  --shadow: 0 12px 32px rgba(0, 0, 0, 0.45);
}

* { box-sizing: border-box; }
html { scroll-behavior: smooth; }
body {
  margin: 0;
  font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Inter, Roboto, Helvetica, Arial, sans-serif;
  background: var(--bg);
  color: var(--text);
  line-height: 1.65;
  -webkit-font-smoothing: antialiased;
}

.topbar {
  position: sticky;
  top: 0;
  z-index: 40;
  height: 58px;
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
  padding: 0 20px;
  background: var(--bg);
  border-bottom: 1px solid var(--border);
}

.topbar-left, .topbar-right {
  display: flex;
  align-items: center;
  gap: 12px;
}

.menu-btn {
  display: none;
  background: transparent;
  border: 1px solid var(--border);
  color: var(--text);
  border-radius: 6px;
  padding: 4px 10px;
  font-size: 16px;
  cursor: pointer;
}

.brand {
  display: inline-flex;
  align-items: center;
  gap: 8px;
  text-decoration: none;
  color: var(--text);
  font-weight: 700;
  font-size: 16px;
}

.brand-dot {
  width: 10px;
  height: 10px;
  border-radius: 999px;
  background: var(--accent);
}

.brand-ver {
  font-size: 12px;
  font-weight: 600;
  padding: 2px 7px;
  border-radius: 999px;
  background: var(--accent-soft);
  color: var(--accent);
}

.search-wrap { position: relative; }
.search-input {
  width: 240px;
  padding: 6px 12px;
  border-radius: 8px;
  border: 1px solid var(--border);
  background: var(--bg-subtle);
  color: var(--text);
  font-size: 13.5px;
}
.search-input:focus {
  outline: 2px solid var(--accent);
  outline-offset: 1px;
}

.search-results {
  position: absolute;
  top: calc(100% + 6px);
  right: 0;
  width: 360px;
  max-height: 420px;
  overflow-y: auto;
  background: var(--bg);
  border: 1px solid var(--border);
  border-radius: 10px;
  box-shadow: var(--shadow);
  padding: 6px;
  z-index: 60;
}

.search-item {
  display: block;
  padding: 8px 10px;
  border-radius: 7px;
  text-decoration: none;
  color: var(--text);
}
.search-item:hover, .search-item:focus { background: var(--bg-subtle); }
.search-item-title { font-weight: 600; font-size: 13.5px; color: var(--accent); }
.search-item-snippet { font-size: 12px; color: var(--text-muted); margin-top: 2px; }
.search-empty { padding: 10px; font-size: 13px; color: var(--text-muted); }

.gh-link {
  text-decoration: none;
  color: var(--text-muted);
  font-size: 13.5px;
  font-weight: 500;
}
.gh-link:hover { color: var(--text); }

.theme-btn {
  border: 1px solid var(--border);
  background: var(--bg-subtle);
  color: var(--text);
  border-radius: 8px;
  padding: 5px 10px;
  font-size: 12.5px;
  font-weight: 500;
  cursor: pointer;
}
.theme-btn:hover { border-color: var(--accent); }

.layout {
  display: grid;
  grid-template-columns: 248px minmax(0, 1fr) 220px;
  max-width: 1380px;
  margin: 0 auto;
}

.sidebar {
  position: sticky;
  top: 58px;
  height: calc(100vh - 58px);
  overflow-y: auto;
  padding: 24px 16px;
  border-right: 1px solid var(--border);
}

.sidebar-section {
  font-size: 11px;
  font-weight: 700;
  text-transform: uppercase;
  letter-spacing: 0.08em;
  color: var(--text-muted);
  margin: 0 0 10px 10px;
}

.nav-list { list-style: none; padding: 0; margin: 0; }
.nav-list li { margin-bottom: 3px; }
.nav-list a {
  display: block;
  padding: 7px 10px;
  border-radius: 7px;
  text-decoration: none;
  font-size: 14px;
  color: var(--text-muted);
  font-weight: 500;
}
.nav-list a:hover { background: var(--bg-subtle); color: var(--text); }
.nav-list a.active { background: var(--accent-soft); color: var(--accent); font-weight: 600; }

.content {
  padding: 32px 44px 56px;
  min-width: 0;
}

.doc-article h1 { font-size: 2rem; line-height: 1.25; margin: 0 0 16px; letter-spacing: -0.02em; }
.doc-article h2 { font-size: 1.4rem; margin: 36px 0 12px; padding-bottom: 6px; border-bottom: 1px solid var(--border); scroll-margin-top: 74px; }
.doc-article h3 { font-size: 1.12rem; margin: 24px 0 8px; scroll-margin-top: 74px; }
.doc-article h4 { font-size: 1rem; margin: 18px 0 6px; scroll-margin-top: 74px; }

.heading-anchor {
  opacity: 0;
  text-decoration: none;
  color: var(--accent);
  font-weight: 400;
  margin-left: 6px;
}
.doc-article h2:hover .heading-anchor,
.doc-article h3:hover .heading-anchor,
.heading-anchor:focus { opacity: 1; }

.doc-article p { margin: 0 0 14px; }
.doc-article ul, .doc-article ol { margin: 0 0 16px; padding-left: 22px; }
.doc-article li { margin-bottom: 6px; }
.doc-article a { color: var(--accent); text-decoration: none; }
.doc-article a:hover { text-decoration: underline; }
.doc-article hr { border: 0; border-top: 1px solid var(--border); margin: 28px 0; }
.doc-article blockquote {
  margin: 16px 0;
  padding: 10px 16px;
  border-left: 3px solid var(--accent);
  background: var(--bg-subtle);
  border-radius: 0 8px 8px 0;
  color: var(--text-muted);
}

.doc-article :not(pre) > code {
  font-family: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace;
  font-size: 0.86em;
  background: var(--inline-code-bg);
  color: var(--inline-code-text);
  padding: 2px 5px;
  border-radius: 5px;
}

.code-block {
  margin: 16px 0 20px;
  border-radius: 10px;
  overflow: hidden;
  border: 1px solid var(--border);
  background: var(--bg-code);
}
.code-header {
  display: flex;
  align-items: center;
  justify-content: space-between;
  padding: 6px 12px;
  background: rgba(255, 255, 255, 0.04);
  border-bottom: 1px solid rgba(255, 255, 255, 0.08);
}
.code-lang {
  font-family: ui-monospace, SFMono-Regular, Menlo, monospace;
  font-size: 11px;
  text-transform: uppercase;
  letter-spacing: 0.06em;
  color: #94a3b8;
}
.copy-btn {
  border: 1px solid rgba(255, 255, 255, 0.16);
  background: transparent;
  color: #cbd5e1;
  border-radius: 5px;
  padding: 2px 9px;
  font-size: 11.5px;
  cursor: pointer;
}
.copy-btn:hover { background: rgba(255, 255, 255, 0.1); color: #ffffff; }
.code-block pre {
  margin: 0;
  padding: 14px 16px;
  overflow-x: auto;
  color: var(--code-text);
  font-family: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace;
  font-size: 13px;
  line-height: 1.55;
}

.tok-kw { color: var(--tok-kw); }
.tok-str { color: var(--tok-str); }
.tok-com { color: var(--tok-com); font-style: italic; }
.tok-num { color: var(--tok-num); }
.tok-fn { color: var(--tok-fn); }
.tok-add { color: var(--tok-add); }
.tok-del { color: var(--tok-del); }

.table-wrap { overflow-x: auto; margin: 16px 0 22px; }
table {
  width: 100%;
  border-collapse: collapse;
  font-size: 14px;
}
th, td {
  text-align: left;
  padding: 9px 12px;
  border-bottom: 1px solid var(--border);
  vertical-align: top;
}
th {
  background: var(--bg-subtle);
  font-weight: 600;
  white-space: nowrap;
}

.toc {
  position: sticky;
  top: 58px;
  height: calc(100vh - 58px);
  overflow-y: auto;
  padding: 28px 16px;
}
.toc-title {
  font-size: 11px;
  font-weight: 700;
  text-transform: uppercase;
  letter-spacing: 0.08em;
  color: var(--text-muted);
  margin-bottom: 10px;
}
.toc ul { list-style: none; padding: 0; margin: 0; }
.toc li { margin-bottom: 6px; }
.toc a {
  text-decoration: none;
  font-size: 12.5px;
  color: var(--text-muted);
  display: block;
}
.toc a:hover { color: var(--accent); }
.toc-sub { padding-left: 12px; }

.pager {
  display: grid;
  grid-template-columns: 1fr 1fr;
  gap: 14px;
  margin-top: 40px;
  padding-top: 24px;
  border-top: 1px solid var(--border);
}
.pager-link {
  display: flex;
  flex-direction: column;
  padding: 12px 16px;
  border: 1px solid var(--border);
  border-radius: 10px;
  text-decoration: none;
  color: var(--text);
}
.pager-link:hover { border-color: var(--accent); }
.pager-link.next { text-align: right; }
.pager-label { font-size: 11.5px; color: var(--text-muted); }
.pager-title { font-size: 14.5px; font-weight: 600; color: var(--accent); margin-top: 2px; }

.doc-footer {
  margin-top: 32px;
  font-size: 12.5px;
  color: var(--text-muted);
}
.doc-footer a { color: var(--text-muted); }

@media (max-width: 1120px) {
  .layout { grid-template-columns: 230px minmax(0, 1fr); }
  .toc { display: none; }
}

@media (max-width: 820px) {
  .menu-btn { display: inline-flex; }
  .layout { grid-template-columns: minmax(0, 1fr); }
  .sidebar {
    position: fixed;
    top: 58px;
    left: 0;
    width: 260px;
    background: var(--bg);
    z-index: 50;
    transform: translateX(-100%);
    transition: transform 0.18s ease;
    box-shadow: var(--shadow);
  }
  .sidebar.open { transform: translateX(0); }
  .content { padding: 24px 18px 44px; }
  .search-input { width: 150px; }
  .search-results { width: min(320px, 90vw); }
}
`;

const APP_JS = `(function () {
  // Theme toggle
  var themeBtn = document.getElementById('theme-toggle');
  function updateThemeLabel() {
    if (!themeBtn) return;
    var cur = document.documentElement.getAttribute('data-theme') || 'light';
    themeBtn.textContent = cur === 'dark' ? 'Light' : 'Dark';
  }
  updateThemeLabel();
  if (themeBtn) {
    themeBtn.addEventListener('click', function () {
      var cur = document.documentElement.getAttribute('data-theme') || 'light';
      var next = cur === 'dark' ? 'light' : 'dark';
      document.documentElement.setAttribute('data-theme', next);
      try { localStorage.setItem('playright-docs-theme', next); } catch (e) {}
      updateThemeLabel();
    });
  }

  // Mobile sidebar drawer
  var menuBtn = document.getElementById('menu-toggle');
  var sidebar = document.getElementById('sidebar');
  if (menuBtn && sidebar) {
    menuBtn.addEventListener('click', function () {
      var open = sidebar.classList.toggle('open');
      menuBtn.setAttribute('aria-expanded', String(open));
    });
  }

  // Copy buttons for code blocks
  var copyButtons = document.querySelectorAll('.copy-btn');
  copyButtons.forEach(function (btn) {
    btn.addEventListener('click', function () {
      var block = btn.closest('.code-block');
      var codeEl = block && block.querySelector('pre code');
      if (!codeEl) return;
      var text = codeEl.textContent || '';
      if (navigator.clipboard && navigator.clipboard.writeText) {
        navigator.clipboard.writeText(text).then(function () {
          btn.textContent = 'Copied';
          setTimeout(function () { btn.textContent = 'Copy'; }, 1500);
        }).catch(function () {});
      }
    });
  });

  // Client-side search
  var searchInput = document.getElementById('doc-search');
  var searchResults = document.getElementById('search-results');
  var searchIndex = null;

  function loadIndex() {
    if (searchIndex) return Promise.resolve(searchIndex);
    return fetch('./search-index.json')
      .then(function (r) { return r.json(); })
      .then(function (data) { searchIndex = data; return data; })
      .catch(function () { return []; });
  }

  function renderResults(query, items) {
    if (!searchResults) return;
    searchResults.textContent = '';
    if (!query) {
      searchResults.hidden = true;
      return;
    }
    var q = query.toLowerCase();
    var matches = [];
    for (var i = 0; i < items.length; i++) {
      var item = items[i];
      var titleHit = item.title.toLowerCase().indexOf(q) !== -1;
      var headingHit = item.headings.find(function (h) { return h.text.toLowerCase().indexOf(q) !== -1; });
      var bodyIdx = item.text.toLowerCase().indexOf(q);
      if (titleHit || headingHit || bodyIdx !== -1) {
        var score = (titleHit ? 3 : 0) + (headingHit ? 2 : 0) + (bodyIdx !== -1 ? 1 : 0);
        var snippet = item.description;
        if (bodyIdx !== -1) {
          var start = Math.max(0, bodyIdx - 40);
          var end = Math.min(item.text.length, bodyIdx + 90);
          snippet = (start > 0 ? '…' : '') + item.text.slice(start, end) + (end < item.text.length ? '…' : '');
        }
        matches.push({
          score: score,
          href: './' + item.url + (headingHit ? '#' + headingHit.id : ''),
          title: headingHit ? item.title + ' › ' + headingHit.text : item.title,
          snippet: snippet,
        });
      }
    }
    matches.sort(function (a, b) { return b.score - a.score; });
    matches = matches.slice(0, 8);

    if (matches.length === 0) {
      var empty = document.createElement('div');
      empty.className = 'search-empty';
      empty.textContent = 'No results for "' + query + '"';
      searchResults.appendChild(empty);
    } else {
      matches.forEach(function (m) {
        var a = document.createElement('a');
        a.className = 'search-item';
        a.href = m.href;
        var t = document.createElement('div');
        t.className = 'search-item-title';
        t.textContent = m.title;
        var s = document.createElement('div');
        s.className = 'search-item-snippet';
        s.textContent = m.snippet;
        a.appendChild(t);
        a.appendChild(s);
        searchResults.appendChild(a);
      });
    }
    searchResults.hidden = false;
  }

  if (searchInput && searchResults) {
    searchInput.addEventListener('input', function () {
      var q = searchInput.value.trim();
      if (!q) {
        searchResults.hidden = true;
        return;
      }
      loadIndex().then(function (items) { renderResults(q, items); });
    });

    document.addEventListener('keydown', function (e) {
      if (e.key === '/' && document.activeElement !== searchInput && !/INPUT|TEXTAREA/.test((document.activeElement && document.activeElement.tagName) || '')) {
        e.preventDefault();
        searchInput.focus();
      } else if (e.key === 'Escape') {
        searchResults.hidden = true;
        searchInput.blur();
      }
    });

    document.addEventListener('click', function (e) {
      if (!searchResults.contains(e.target) && e.target !== searchInput) {
        searchResults.hidden = true;
      }
    });
  }
})();
`;

// ---------------------------------------------------------------------------
// Build Pipeline
// ---------------------------------------------------------------------------

function build() {
  const mdFiles = fs
    .readdirSync(SOURCE_DIR)
    .filter((f) => f.endsWith('.md'))
    .sort();

  if (mdFiles.length === 0) {
    throw new Error(`No markdown files found in ${SOURCE_DIR}`);
  }

  const pages = mdFiles.map((file) => {
    const fullPath = path.join(SOURCE_DIR, file);
    const raw = fs.readFileSync(fullPath, 'utf8');
    const { meta, body } = parseFrontmatter(raw);
    const slug = file.replace(/\.md$/, '');
    const { html, headings } = renderMarkdown(body);
    return {
      slug,
      htmlFile: `${slug}.html`,
      title: meta.title || slug,
      description: meta.description || '',
      navOrder: Number.isFinite(Number(meta.navOrder)) ? Number(meta.navOrder) : 999,
      html,
      headings,
      plainText: stripMarkdownToPlainText(body),
    };
  });

  pages.sort((a, b) => a.navOrder - b.navOrder || a.slug.localeCompare(b.slug));

  fs.rmSync(DIST_DIR, { recursive: true, force: true });
  fs.mkdirSync(ASSETS_DIR, { recursive: true });

  fs.writeFileSync(path.join(ASSETS_DIR, 'style.css'), STYLE_CSS, 'utf8');
  fs.writeFileSync(path.join(ASSETS_DIR, 'app.js'), APP_JS, 'utf8');
  fs.writeFileSync(path.join(DIST_DIR, '.nojekyll'), '', 'utf8');

  const searchIndex = pages.map((p) => ({
    title: p.title,
    description: p.description,
    url: p.htmlFile,
    headings: p.headings,
    text: p.plainText.slice(0, 6000),
  }));
  fs.writeFileSync(
    path.join(DIST_DIR, 'search-index.json'),
    JSON.stringify(searchIndex),
    'utf8'
  );

  for (let idx = 0; idx < pages.length; idx++) {
    const page = pages[idx];
    const html = renderPageHtml(page, pages, idx);
    fs.writeFileSync(path.join(DIST_DIR, page.htmlFile), html, 'utf8');
  }

  console.log(
    `Built ${pages.length} PlayRight docs pages into ${path.relative(REPO_ROOT, DIST_DIR)}/`
  );
}

build();
