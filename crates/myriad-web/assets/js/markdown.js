// Minimal, dependency-free markdown for assistant text.
// Everything is HTML-escaped first; only the produced tags are trusted.

const ESCAPES = { '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' };

export function escapeHtml(value) {
  return String(value ?? '').replace(/[&<>"']/g, (char) => ESCAPES[char]);
}

function safeUrl(url) {
  const trimmed = url.trim();
  if (/^(https?:|mailto:|\/|#)/i.test(trimmed)) return trimmed;
  return '#';
}

/** Inline spans: code, links, bold, italic, strikethrough. */
export function renderInline(text) {
  let out = escapeHtml(text);
  const codes = [];
  out = out.replace(/`([^`]+)`/g, (_, code) => {
    codes.push(code);
    return `\u0000${codes.length - 1}\u0000`;
  });
  out = out.replace(
    /\[([^\]]+)\]\(([^)\s]+)\)/g,
    (_, label, href) => `<a href="${safeUrl(href)}" target="_blank" rel="noreferrer noopener">${label}</a>`,
  );
  out = out.replace(/\*\*([^*]+)\*\*/g, '<strong>$1</strong>');
  out = out.replace(/__([^_]+)__/g, '<strong>$1</strong>');
  out = out.replace(/(^|[^*])\*([^*\n]+)\*/g, '$1<em>$2</em>');
  out = out.replace(/~~([^~]+)~~/g, '<del>$1</del>');
  out = out.replace(/\u0000(\d+)\u0000/g, (_, index) => `<code>${codes[Number(index)]}</code>`);
  return out;
}

const FENCE = /^\s*(```+|~~~+)\s*([\w+-]*)\s*$/;
const HEADING = /^(#{1,6})\s+(.*)$/;
const RULE = /^\s*(?:-\s*){3,}$|^\s*(?:\*\s*){3,}$|^\s*(?:_\s*){3,}$/;
const BULLET = /^(\s*)[-*+]\s+(.*)$/;
const ORDERED = /^(\s*)(\d+)[.)]\s+(.*)$/;
const QUOTE = /^\s*>\s?(.*)$/;
const TABLE_SEP = /^\s*\|?\s*:?-{3,}:?\s*(\|\s*:?-{3,}:?\s*)*\|?\s*$/;

function splitTableCells(row) {
  let s = String(row ?? '').trim();
  if (s.startsWith('|')) s = s.slice(1);
  if (s.endsWith('|') && !s.endsWith('\\|')) s = s.slice(0, -1);
  const cells = [];
  let cur = '';
  let inCode = false;
  for (let i = 0; i < s.length; i += 1) {
    const ch = s[i];
    if (ch === '\\' && i + 1 < s.length && s[i + 1] === '|') {
      cur += '|';
      i += 1;
      continue;
    }
    if (ch === '`') {
      inCode = !inCode;
      cur += ch;
      continue;
    }
    if (ch === '|' && !inCode) {
      cells.push(cur.trim());
      cur = '';
      continue;
    }
    cur += ch;
  }
  cells.push(cur.trim());
  return cells;
}

function parseTableAlignments(sepRow) {
  return splitTableCells(sepRow).map((cell) => {
    const t = cell.trim();
    const left = t.startsWith(':');
    const right = t.endsWith(':');
    if (left && right) return 'center';
    if (right) return 'right';
    if (left) return 'left';
    return '';
  });
}

function isTableStart(lines, index) {
  if (index + 1 >= lines.length) return false;
  if (!lines[index].includes('|')) return false;
  if (!TABLE_SEP.test(lines[index + 1])) return false;
  return splitTableCells(lines[index]).length >= 1;
}

function isBlockStart(lines, index) {
  const line = lines[index];
  return (
    FENCE.test(line) ||
    HEADING.test(line) ||
    RULE.test(line) ||
    BULLET.test(line) ||
    ORDERED.test(line) ||
    QUOTE.test(line) ||
    isTableStart(lines, index)
  );
}

/** Block-level markdown: headings, tables, lists, quotes, fenced code, paragraphs. */
export function renderMarkdown(source) {
  const lines = String(source ?? '').replace(/\r\n?/g, '\n').split('\n');
  const out = [];
  let index = 0;

  while (index < lines.length) {
    const line = lines[index];

    if (!line.trim()) {
      index += 1;
      continue;
    }

    const fence = line.match(FENCE);
    if (fence) {
      const marker = fence[1][0];
      const language = fence[2] || '';
      const body = [];
      index += 1;
      while (index < lines.length && !new RegExp(`^\\s*${marker}{3,}\\s*$`).test(lines[index])) {
        body.push(lines[index]);
        index += 1;
      }
      index += 1;
      const code = escapeHtml(body.join('\n'));
      const label = language ? escapeHtml(language) : 'text';
      out.push(
        `<div class="code-block"><div class="code-head"><span>${label}</span><span>${body.length} ${body.length === 1 ? 'line' : 'lines'}</span><button type="button" class="copy-code" aria-label="Copy code">Copy</button></div><pre><code>${code}</code></pre></div>`,
      );
      continue;
    }

    if (isTableStart(lines, index)) {
      const headers = splitTableCells(lines[index]);
      const aligns = parseTableAlignments(lines[index + 1]);
      const cols = Math.max(headers.length, aligns.length);
      index += 2;
      const rows = [];
      while (index < lines.length && lines[index].trim() && lines[index].includes('|')) {
        if (FENCE.test(lines[index]) || HEADING.test(lines[index])) break;
        rows.push(splitTableCells(lines[index]));
        index += 1;
      }
      const alignAttr = (c) => (aligns[c] ? ` style="text-align:${aligns[c]}"` : '');
      const ths = Array.from({ length: cols }, (_, c) =>
        `<th${alignAttr(c)}>${renderInline(headers[c] ?? '')}</th>`,
      ).join('');
      const trs = rows
        .map((row) => {
          const tds = Array.from({ length: cols }, (_, c) =>
            `<td${alignAttr(c)}>${renderInline(row[c] ?? '')}</td>`,
          ).join('');
          return `<tr>${tds}</tr>`;
        })
        .join('');
      out.push(
        `<div class="md-table-wrap"><table class="md-table"><thead><tr>${ths}</tr></thead>${trs ? `<tbody>${trs}</tbody>` : ''}</table></div>`,
      );
      continue;
    }

    const heading = line.match(HEADING);
    if (heading) {
      const level = Math.min(heading[1].length, 4);
      out.push(`<h${level}>${renderInline(heading[2])}</h${level}>`);
      index += 1;
      continue;
    }

    if (RULE.test(line)) {
      out.push('<hr>');
      index += 1;
      continue;
    }

    if (QUOTE.test(line)) {
      const body = [];
      while (index < lines.length && QUOTE.test(lines[index])) {
        body.push(lines[index].match(QUOTE)[1]);
        index += 1;
      }
      out.push(`<blockquote>${renderMarkdown(body.join('\n'))}</blockquote>`);
      continue;
    }

    if (BULLET.test(line) || ORDERED.test(line)) {
      const ordered = !BULLET.test(line);
      const items = [];
      while (index < lines.length) {
        const match = lines[index].match(ordered ? ORDERED : BULLET);
        if (!match) break;
        const indent = match[1].length;
        const text = ordered ? match[3] : match[2];
        items.push({ indent, text });
        index += 1;
      }
      const tag = ordered ? 'ol' : 'ul';
      const body = items
        .map((item) => {
          if (!ordered) {
            const task = item.text.match(/^\[([ xX])\]\s+(.*)$/);
            if (task) {
              const checked = task[1].toLowerCase() === 'x' ? ' checked' : '';
              return `<li class="task-item" data-indent="${item.indent}"><input type="checkbox" disabled${checked}><span>${renderInline(task[2])}</span></li>`;
            }
          }
          return `<li data-indent="${item.indent}">${renderInline(item.text)}</li>`;
        })
        .join('');
      out.push(`<${tag}>${body}</${tag}>`);
      continue;
    }

    const paragraph = [];
    while (index < lines.length && lines[index].trim() && !isBlockStart(lines, index)) {
      paragraph.push(lines[index]);
      index += 1;
    }
    if (paragraph.length) {
      out.push(`<p>${renderInline(paragraph.join('\n')).replace(/\n/g, '<br>')}</p>`);
    } else {
      index += 1;
    }
  }

  return out.join('');
}
