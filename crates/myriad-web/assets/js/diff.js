// Unified-diff parser + renderer shared by tool cards and the inspector.
// Handles `git diff` output as well as the synthesised diffs carried by
// TurnEvent::ToolFinished (`--- a/x`, `+++ b/x`, `@@`, then +/-/context lines).

import { escapeHtml } from './markdown.js';

function stripPrefix(path) {
  return path.replace(/^[ab]\//, '').trim();
}

/** Git header noise that sits between `diff --git` and the first hunk. */
const GIT_META =
  /^(index |new file mode|deleted file mode|old mode|new mode|similarity index|rename from |rename to |copy from |copy to |Binary files |GIT binary patch)/;

function newFile() {
  return { path: '', hunks: [], added: 0, removed: 0 };
}

/** Parse a diff into `{ path, added, removed, hunks: [{ header, lines }] }`. */
export function parseDiff(text) {
  const files = [];
  let file = null;
  let hunk = null;

  const ensureFile = () => {
    if (!file) {
      file = newFile();
      files.push(file);
    }
    return file;
  };
  const ensureHunk = () => {
    const current = ensureFile();
    if (!hunk) {
      hunk = { header: '', lines: [] };
      current.hunks.push(hunk);
    }
    return hunk;
  };

  for (const raw of String(text ?? '').split('\n')) {
    if (raw.startsWith('diff --git')) {
      file = newFile();
      files.push(file);
      hunk = null;
      const parts = raw.split(' ');
      if (parts.length >= 4) file.path = stripPrefix(parts[3]);
      continue;
    }
    if (raw.startsWith('--- ')) {
      ensureFile();
      hunk = null;
      continue;
    }
    if (raw.startsWith('+++ ')) {
      const current = ensureFile();
      current.path = stripPrefix(raw.slice(4)) || current.path;
      hunk = null;
      continue;
    }
    if (raw.startsWith('@@')) {
      const current = ensureFile();
      hunk = { header: raw.trim(), lines: [] };
      current.hunks.push(hunk);
      continue;
    }
    if (!file && !raw.trim()) continue;
    if (!hunk && GIT_META.test(raw)) continue;

    const current = ensureHunk();
    const target = ensureFile();
    if (raw.startsWith('+')) {
      current.lines.push({ type: 'add', text: raw.slice(1) });
      target.added += 1;
    } else if (raw.startsWith('-')) {
      current.lines.push({ type: 'del', text: raw.slice(1) });
      target.removed += 1;
    } else if (raw.startsWith('\\')) {
      current.lines.push({ type: 'meta', text: raw.slice(1).trim() });
    } else if (raw.startsWith(' ')) {
      current.lines.push({ type: 'ctx', text: raw.slice(1) });
    } else if (raw.trim()) {
      current.lines.push({ type: 'meta', text: raw });
    }
  }

  return files.filter((entry) => entry.hunks.length || entry.path);
}

const SIGN = { add: '+', del: '−', ctx: ' ', meta: '' };

/** Render a diff as an HTML string (files, hunks, coloured lines). */
export function renderDiff(text) {
  const files = parseDiff(text);
  if (!files.length) return '';

  return files
    .map((file) => {
      const hunks = file.hunks
        .map((hunk) => {
          const header = hunk.header
            ? `<div class="hunk-head">${escapeHtml(hunk.header)}</div>`
            : '';
          const lines = hunk.lines
            .map(
              (line) =>
                `<div class="dl ${line.type}"><span class="sign">${SIGN[line.type]}</span><span class="code">${escapeHtml(line.text)}</span></div>`,
            )
            .join('');
          return `${header}<div class="lines">${lines}</div>`;
        })
        .join('');
      return `
        <div class="diff-file">
          <div class="diff-file-head">
            <span class="path">${escapeHtml(file.path || 'worktree')}</span>
            <span class="stat"><span class="add">+${file.added}</span><span class="del">−${file.removed}</span></span>
          </div>
          ${hunks}
        </div>`;
    })
    .join('');
}

/** Aggregate `+N −M` across a diff, or `null` when it is empty. */
export function diffStat(text) {
  const files = parseDiff(text);
  if (!files.length) return null;
  return files.reduce(
    (acc, file) => ({ added: acc.added + file.added, removed: acc.removed + file.removed }),
    { added: 0, removed: 0 },
  );
}
