// Myriad Hub shell: state, rendering and event wiring.
// No framework — plain ES modules, DOM diffing by hand where it matters.

import { api, streamTurn } from './api.js';
import { renderMarkdown } from './markdown.js';
import { diffStat, renderDiff } from './diff.js';

const $ = (selector, root = document) => root.querySelector(selector);
const $$ = (selector, root = document) => Array.from(root.querySelectorAll(selector));

/** Tiny hyperscript helper: `h('div', {class:'x'}, [child, 'text'])`. */
function h(tag, attrs = {}, children = []) {
  const node = document.createElement(tag);
  for (const [key, value] of Object.entries(attrs)) {
    if (value === null || value === undefined || value === false) continue;
    if (key === 'class') node.className = value;
    else if (key === 'text') node.textContent = value;
    else if (key === 'html') node.innerHTML = value;
    else if (key.startsWith('on') && typeof value === 'function') {
      node.addEventListener(key.slice(2).toLowerCase(), value);
    } else node.setAttribute(key, value === true ? '' : value);
  }
  for (const child of [].concat(children)) {
    if (child === null || child === undefined || child === false) continue;
    node.append(child.nodeType ? child : document.createTextNode(String(child)));
  }
  return node;
}

const svg = (body) => `<svg viewBox="0 0 16 16" aria-hidden="true">${body}</svg>`;
const ICON = {
  rail: svg('<rect x="1.5" y="2.5" width="13" height="11" rx="2"/><path d="M6 2.5v11"/>'),
  inspector: svg('<rect x="1.5" y="2.5" width="13" height="11" rx="2"/><path d="M10 2.5v11"/>'),
  plus: svg('<path d="M8 3.5v9M3.5 8h9"/>'),
  refresh: svg('<path d="M13.5 8a5.5 5.5 0 1 1-1.7-4"/><path d="M13.5 2.5v3.2h-3.2"/>'),
  trash: svg('<path d="M3 4.5h10M6.5 4.5V3h3v1.5M4.5 4.5l.6 8h5.8l.6-8"/>'),
  edit: svg('<path d="M11.5 2.5l2 2L5.5 12.5H3.5v-2z"/>'),
  copy: svg('<rect x="5.5" y="5.5" width="8" height="8" rx="1.5"/><path d="M10.5 5.5v-2a1 1 0 0 0-1-1h-6a1 1 0 0 0-1 1v6a1 1 0 0 0 1 1h2"/>'),
  play: svg('<path d="M5 3.5l7 4.5-7 4.5z"/>'),
  pause: svg('<path d="M5.5 3.5v9M10.5 3.5v9"/>'),
  stop: svg('<rect x="4" y="4" width="8" height="8" rx="1.5"/>'),
  sun: svg('<circle cx="8" cy="8" r="3"/><path d="M8 1.5v1.5M8 13v1.5M1.5 8H3M13 8h1.5M3.4 3.4l1.1 1.1M11.5 11.5l1.1 1.1M12.6 3.4l-1.1 1.1M4.5 11.5l-1.1 1.1"/>'),
  moon: svg('<path d="M13 9.5A5.5 5.5 0 0 1 6.5 3a5.5 5.5 0 1 0 6.5 6.5z"/>'),
  close: svg('<path d="M4 4l8 8M12 4l-8 8"/>'),
};

const SLASH_COMMANDS = [
  { cmd: '/new', desc: 'Start a fresh session', run: () => newSession() },
  { cmd: '/fork', desc: 'Clone conversation into a new independent session', run: () => forkCloneSession(null) },
  { cmd: '/revert', desc: 'Undo last turn and restore workspace files', run: () => revertToTurn({ steps: 1 }) },
  { cmd: '/unrevert', desc: 'Restore the most recent /revert', run: () => unrevertLast() },
  { cmd: '/rename', desc: 'Rename the active session: /rename <title>', fill: '/rename ' },
  { cmd: '/orch', desc: 'Dual-model orchestrator: /orch on|off|planner|executor|<goal>', fill: '/orch ' },
  { cmd: '/swarm', desc: 'Launch parallel worktree swarm: /swarm <goal>', fill: '/swarm ' },
  { cmd: '/swarm-audit', desc: 'Security Hunt → Refute → Verify swarm', fill: '/swarm-audit ' },
  { cmd: '/agent', desc: 'Switch primary agent: /agent <name>', fill: '/agent ' },
  { cmd: '/plan', desc: 'Investigate read-only, then propose a plan', fill: '/plan ' },
  { cmd: '/execute', desc: 'Approve the plan and switch to execute mode', run: () => setMode('execute') },
  { cmd: '/model', desc: 'Hot-swap the active model', fill: '/model ' },
  { cmd: '/models', desc: 'Open the live model catalog', run: () => openModelPicker(true) },
  { cmd: '/compact', desc: 'Fold the oldest half of the conversation', run: () => compactOldest() },
  { cmd: '/refine-prompt', desc: 'Open Prompt Optimize & telemetry', run: () => showOptimize() },
  { cmd: '/clear', desc: 'Clear current conversation branch', run: () => clearSession() },
];

const KIND_BADGE = {
  'task.added': '',
  'worker.spawned': 'run',
  'worker.killed': 'err',
  'verify.failed': 'err',
  'verify.merged': 'ok',
};

const state = {
  status: null,
  models: [],
  modelsError: null,
  modelFilter: '',
  pickerTarget: 'active',
  effort: 'default',
  swarm: { connected: false, source: 'daemon', socket: '', error: null, tasks: [], counts: {}, ready: [], events: [], cursor: 0 },
  workerLogs: {},
  selectedWorker: null,
  workerDiff: '',
  workerDiffError: null,
  sessions: { configured: false, session_id: null, title: '', cursor: null, nodes: [], branches: [], sessions: [], transcript: [] },
  hydratedSessionId: null,
  optimize: null,
  tab: 'swarm',
  busy: false,
  abortController: null,
  paneKey: '',
  slashIndex: 0,
  slashMatches: [],
};

const HERO_CHIPS = [
  ['/plan Map this workspace and propose the three highest-leverage changes', '/plan architecture review'],
  ['/swarm Audit error handling across crates in parallel', '/swarm parallel audit'],
  ['Read Cargo.toml and explain the crate layering', 'Explain crate layering'],
];

/** Fresh empty-state hero (chips re-wired on every rebuild). */
function buildHero() {
  const offline = h('div', { class: 'hero-offline', id: 'hero-offline' }, [
    h('span', { text: 'No provider is configured yet.' }),
    h('button', {
      class: 'btn small',
      type: 'button',
      text: 'Add a key in the Vault',
      onclick: () => openVaultModal(true),
    }),
  ]);
  return h('div', { class: 'hero', id: 'hero' }, [
    h('div', { class: 'hero-mark', text: '\u25c6' }),
    h('h1', { text: 'What should we build or audit?' }),
    h('p', {
      text: 'Plan \u2194 Execute orchestrator with hard guardrails, swarm workers in isolated worktrees, and persistent branching sessions.',
    }),
    h('div', { class: 'chips' }, HERO_CHIPS.map(([prompt, label]) =>
      h('button', {
        class: 'chip',
        type: 'button',
        text: label,
        onclick: () => {
          input.value = prompt;
          autosize();
          input.focus();
        },
      }),
    )),
    offline,
  ]);
}

function showHero() {
  $('#transcript').replaceChildren(buildHero());
  const offline = $('#hero-offline');
  if (offline) offline.hidden = Boolean(state.status?.configured);
}

// ---------------------------------------------------------------- utilities

function formatBytes(bytes) {
  if (!bytes) return '0 B';
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / 1024 / 1024).toFixed(1)} MB`;
}

function formatCount(value) {
  const number = Number(value ?? 0);
  if (number < 1000) return String(number);
  if (number < 1_000_000) return `${(number / 1000).toFixed(number < 10_000 ? 1 : 0)}k`;
  return `${(number / 1_000_000).toFixed(1)}M`;
}

function formatAge(ms) {
  if (!ms) return '';
  const s = Math.max(0, Math.floor((Date.now() - ms) / 1000));
  if (s < 60) return 'now';
  if (s < 3600) return `${Math.floor(s / 60)}m`;
  if (s < 86400) return `${Math.floor(s / 3600)}h`;
  return `${Math.floor(s / 86400)}d`;
}

function formatArguments(value) {
  if (value === null || value === undefined) return '';
  try {
    return JSON.stringify(value, null, 2);
  } catch {
    return String(value);
  }
}

function shortModel(label) {
  if (!label || label === '-') return 'Select';
  return label.length > 22 ? `${label.slice(0, 21)}…` : label;
}

function toast(message, kind = 'info') {
  const node = h('div', { class: `toast ${kind}`, text: message });
  $('#toasts').append(node);
  setTimeout(() => node.classList.add('out'), 4200);
  setTimeout(() => node.remove(), 4500);
}

function reportError(error) {
  const message = error?.message || String(error);
  if (error?.status === 409) return;
  toast(message, 'error');
}

// ------------------------------------------------------------ theme & modals

const THEME_KEY = 'myriad-theme';

function applyTheme(theme) {
  document.documentElement.dataset.theme = theme;
  const btn = $('#btn-theme');
  if (btn) {
    btn.innerHTML = theme === 'light' ? ICON.moon : ICON.sun;
    btn.title = theme === 'light' ? 'Switch to dark theme' : 'Switch to light theme';
  }
}

function initTheme() {
  let saved = null;
  try {
    saved = localStorage.getItem(THEME_KEY);
  } catch {}
  const initial =
    saved === 'light' || saved === 'dark'
      ? saved
      : window.matchMedia('(prefers-color-scheme: light)').matches
        ? 'light'
        : 'dark';
  applyTheme(initial);
}

function toggleTheme() {
  const next = document.documentElement.dataset.theme === 'light' ? 'dark' : 'light';
  try {
    localStorage.setItem(THEME_KEY, next);
  } catch {}
  applyTheme(next);
}

function openVaultModal(focusKey = false) {
  const modal = $('#vault-modal');
  if (!modal) return;
  modal.hidden = false;
  renderVault();
  if (focusKey) setTimeout(() => $('#vault-key')?.focus(), 20);
}

function closeVaultModal() {
  const modal = $('#vault-modal');
  if (modal) modal.hidden = true;
}

function openOptimizeModal() {
  const modal = $('#optimize-modal');
  if (!modal) return;
  modal.hidden = false;
  refreshOptimize();
}

function closeOptimizeModal() {
  const modal = $('#optimize-modal');
  if (modal) modal.hidden = true;
}

// ------------------------------------------------------------------- layout

const app = $('#app');
const scrim = $('#scrim');
const narrowInspector = window.matchMedia('(max-width: 1240px)');
const narrowRail = window.matchMedia('(max-width: 920px)');

function isInspectorOpen() {
  return narrowInspector.matches
    ? app.classList.contains('inspector-open')
    : !app.classList.contains('hide-inspector');
}

function syncInspectorButton() {
  const btn = $('#btn-inspector');
  if (btn) btn.classList.toggle('active', isInspectorOpen());
}

function syncLayout() {
  if (narrowRail.matches) {
    app.classList.add('hide-rail');
  } else {
    app.classList.remove('rail-open');
    scrim.hidden = true;
  }
  if (narrowInspector.matches) {
    app.classList.add('hide-inspector');
  } else {
    app.classList.remove('inspector-open');
    if (!narrowRail.matches) scrim.hidden = true;
  }
  syncInspectorButton();
}

function toggleRail() {
  if (narrowRail.matches) {
    const open = app.classList.toggle('rail-open');
    app.classList.remove('inspector-open');
    scrim.hidden = !open;
  } else {
    app.classList.toggle('hide-rail');
  }
  syncInspectorButton();
}

function toggleInspector(force) {
  if (narrowInspector.matches) {
    const open =
      force === undefined
        ? app.classList.toggle('inspector-open')
        : app.classList.toggle('inspector-open', force);
    app.classList.remove('rail-open');
    scrim.hidden = !open;
  } else if (force === undefined) {
    app.classList.toggle('hide-inspector');
  } else {
    app.classList.toggle('hide-inspector', !force);
  }
  syncInspectorButton();
}

function openInspectorTab(tab) {
  state.tab = tab;
  for (const button of $$('.tabs button')) button.classList.toggle('active', button.dataset.tab === tab);
  for (const pane of $$('.pane')) pane.hidden = pane.dataset.pane !== tab;
  state.paneKey = '';
  renderInspector();
  toggleInspector(true);
}

// ----------------------------------------------------------------- titlebar

function workspaceLabel(path) {
  if (!path) return '—';
  const parts = String(path).split(/[\\/]/).filter(Boolean);
  return parts.length ? parts[parts.length - 1] : path;
}

function renderTitlebar() {
  const status = state.status;
  const ws = $('#ws-path');
  ws.textContent = workspaceLabel(status?.workspace);
  ws.title = status?.workspace || '';

  const daemonDot = $('#daemon-dot');
  if (daemonDot) {
    const daemonOnline = Boolean(status?.daemon?.connected);
    const active = daemonOnline || state.swarm.connected;
    daemonDot.className = `dot ${active ? 'on' : 'off'}`;
    daemonDot.title = daemonOnline
      ? `myriadd agent daemon online · ${status.daemon.socket}`
      : state.swarm.connected
        ? `In-process session swarm · ${state.swarm.socket}`
        : `In-process mode (myriadd offline · ${state.swarm.socket})`;
  }

  const vaultBtn = $('#btn-vault-open');
  const keys = status?.vault_providers?.length ?? 0;
  $('.dot', vaultBtn).className = `dot ${keys ? 'on' : 'warn'}`;
  $('.label', vaultBtn).textContent = keys ? `Vault · ${keys}` : 'Add key';

  const tokens = $('#pill-tokens');
  const ctxLimit = status?.context_limit;
  $('.label', tokens).textContent = ctxLimit
    ? `${formatCount(status?.total_tokens ?? 0)} / ${formatCount(ctxLimit)}`
    : `${formatCount(status?.total_tokens ?? 0)} tok`;

  $('#composer-hint').textContent = state.busy
    ? 'Streaming… Esc or Stop to interrupt'
    : 'Enter sends · Shift+Enter newline · / commands';

  $('#btn-send').hidden = state.busy;
  $('#btn-stop').hidden = !state.busy;

  const orchOn = Boolean(status?.orch_enabled);
  const orchBtn = $('#btn-orch');
  if (orchBtn) {
    orchBtn.classList.toggle('active', orchOn);
    orchBtn.setAttribute('aria-pressed', String(orchOn));
  }
  const modeSeg = $('#mode-seg');
  if (modeSeg) modeSeg.hidden = orchOn;

  const mode = status?.mode || 'offline';
  for (const button of $$('#mode-seg button')) {
    button.classList.toggle('active', button.dataset.mode === mode);
  }

  const singleBtn = $('#btn-model');
  const orchSlots = $('#orch-slots');
  if (singleBtn && orchSlots) {
    singleBtn.hidden = orchOn;
    orchSlots.hidden = !orchOn;
  }

  if (orchOn) {
    const phase = $('#orch-phase');
    if (phase) {
      phase.textContent = mode === 'plan' ? 'Plan' : 'Exec';
      phase.className = `orch-phase ${mode === 'plan' ? 'plan' : 'exec'}`;
    }
    const pEl = $('#planner-current');
    const eEl = $('#executor-current');
    if (pEl) {
      pEl.textContent = shortModel(status?.planner);
      pEl.title = `Planner: ${status?.planner || '-'}`;
    }
    if (eEl) {
      eEl.textContent = shortModel(status?.executor);
      eEl.title = `Executor: ${status?.executor || '-'}`;
    }
  } else {
    const model = status?.configured ? status.model : 'Select model';
    const currentEl = $('#model-current');
    currentEl.textContent = model.length > 28 ? `${model.slice(0, 27)}…` : model;
    currentEl.title = model;
  }

  const agentSel = $('#agent-select');
  if (agentSel && status?.agents?.length) {
    const names = status.agents.map((a) => a.name);
    const prevKey = Array.from(agentSel.options).map((o) => o.value).join(',');
    if (prevKey !== names.join(',')) {
      agentSel.replaceChildren(
        ...status.agents.map((a) =>
          h('option', { value: a.name, text: a.name, title: a.description || a.name }),
        ),
      );
    }
    if (status.agent) agentSel.value = status.agent;
  }

  const offline = $('#hero-offline');
  if (offline) offline.hidden = Boolean(status?.configured);
}

function toggleOrch() {
  const next = !Boolean(state.status?.orch_enabled);
  return api
    .orch({ enabled: next })
    .then(async (res) => {
      toast(res?.message || (next ? 'Orchestrator enabled' : 'Orchestrator disabled'), 'ok');
      await Promise.all([refreshStatus(), refreshSessions()]);
    })
    .catch(reportError);
}

function setAgent(name) {
  return api
    .orch({ agent: name })
    .then(async (res) => {
      toast(res?.message || `agent → ${name}`, 'ok');
      await Promise.all([refreshStatus(), refreshSessions()]);
    })
    .catch(reportError);
}

function setMode(mode) {
  return api
    .orch({ mode })
    .then(async () => {
      toast(mode === 'plan' ? 'Plan mode — read-only tools' : 'Execute mode — plan approved', 'ok');
      await refreshStatus();
    })
    .catch(reportError);
}

function setModel(spec) {
  const withEffort =
    state.effort && state.effort !== 'default' && !spec.includes(':')
      ? `${spec}:${state.effort}`
      : spec;
  const body =
    state.pickerTarget === 'planner'
      ? { planner: withEffort }
      : state.pickerTarget === 'executor'
        ? { executor: withEffort }
        : { model: withEffort };
  return api
    .orch(body)
    .then(async (result) => {
      toast(result?.message || `model → ${withEffort}`, 'ok');
      await Promise.all([refreshStatus(), refreshSessions()]);
    })
    .catch(reportError);
}

// -------------------------------------------------------------- model picker

function openModelPicker(refresh, target = null) {
  const pop = $('#model-pop');
  if (target) {
    state.pickerTarget = target;
    pop.hidden = false;
  } else {
    state.pickerTarget = state.status?.orch_enabled
      ? state.status?.mode === 'plan'
        ? 'planner'
        : 'executor'
      : 'active';
    pop.hidden = !pop.hidden;
  }
  const open = !pop.hidden;
  $('#btn-model')?.setAttribute('aria-expanded', String(open));
  if (open) {
    syncPickerMeta();
    renderModelList();
    $('#model-filter').focus();
    if (refresh || !state.models.length) loadModels();
  }
}

function syncPickerMeta() {
  const seg = $('#picker-target-seg');
  if (seg) {
    seg.hidden = !Boolean(state.status?.orch_enabled);
    for (const btn of $$('button', seg)) {
      btn.classList.toggle('active', btn.dataset.target === state.pickerTarget);
    }
  }
  for (const btn of $$('#effort-row button')) {
    btn.classList.toggle('active', btn.dataset.effort === state.effort);
  }
}

function renderModelList() {
  const list = $('#model-list');
  const filter = state.modelFilter.toLowerCase();
  const current =
    state.pickerTarget === 'planner'
      ? state.status?.planner
      : state.pickerTarget === 'executor'
        ? state.status?.executor
        : state.status?.model;
  const models = state.models.filter((model) =>
    !filter ||
    model.id.toLowerCase().includes(filter) ||
    (model.owned_by || '').toLowerCase().includes(filter),
  );

  if (!models.length) {
    list.replaceChildren(
      h('div', { class: 'empty' }, [
        h('strong', { text: state.models.length ? 'No model matches' : 'No catalog loaded' }),
        state.models.length
          ? 'Clear the filter to see every model.'
          : state.modelsError || 'Configure a provider in the Vault, then reload models.',
      ]),
    );
  } else {
    list.replaceChildren(
      ...models.map((model) =>
        h(
          'div',
          {
            class: `model-row ${current && current.startsWith(model.id) ? 'current' : ''}`,
            role: 'option',
            onclick: () => {
              $('#model-pop').hidden = true;
              $('#btn-model')?.setAttribute('aria-expanded', 'false');
              setModel(model.id);
            },
          },
          [
            h('span', { class: 'id', text: model.id }),
            h('span', { class: 'meta' }, [
              model.recommended_api ? h('span', { class: 'badge', text: model.recommended_api }) : null,
              model.context_limit
                ? h('span', { text: `${formatCount(model.context_limit)} ctx` })
                : null,
            ]),
            model.name || model.owned_by
              ? h('span', { class: 'sub', text: [model.name, model.owned_by].filter(Boolean).join(' · ') })
              : null,
          ],
        ),
      ),
    );
  }
  $('#model-foot').textContent = state.modelsError
    ? state.modelsError
    : `${models.length} of ${state.models.length} models`;
}

async function loadModels() {
  try {
    const data = await api.models();
    state.models = data.models || [];
    state.modelsError = data.error || null;
  } catch (error) {
    state.models = [];
    state.modelsError = error.message;
  }
  renderModelList();
}

// --------------------------------------------------------------------- rail

function renderSessions() {
  const list = $('#session-list');
  const { configured, session_id: activeId, sessions = [] } = state.sessions;
  if (!configured) {
    list.replaceChildren(
      h('div', { class: 'empty' }, [
        h('strong', { text: 'No session yet' }),
        'Add a provider key in the Vault to start.',
      ]),
    );
    return;
  }
  if (!sessions.length) {
    list.replaceChildren(
      h('div', { class: 'empty' }, [
        h('strong', { text: 'Fresh session' }),
        'Send a message — saved sessions appear here automatically.',
      ]),
    );
    return;
  }
  list.replaceChildren(
    ...sessions.map((s) => {
      const isActive = s.id === activeId;
      const tags = [];
      if (s.orch_enabled) tags.push('ORCH');
      if (s.swarm_active) tags.push('SWARM');
      const subParts = [
        `${s.message_count} msg`,
        formatAge(s.updated_at_ms),
        ...tags,
      ].filter(Boolean);
      return h(
        'div',
        {
          class: `item session-row ${isActive ? 'selected' : ''}`,
          role: 'button',
          tabindex: '0',
          title: s.preview || s.title,
          onclick: () => resumeSession(s.id),
        },
        [
          h('i', { class: `dot-status ${isActive ? 'active' : ''}` }),
          h('div', { class: 'stack' }, [
            h('span', { class: 'title', text: s.title || s.id }),
            h('span', { class: 'sub', text: subParts.join(' · ') }),
          ]),
          h('div', { class: 'session-actions' }, [
            h('button', {
              class: 'icon-btn tiny',
              type: 'button',
              title: 'Rename session',
              html: ICON.edit,
              onclick: (e) => {
                e.stopPropagation();
                promptRenameSession(s);
              },
            }),
            h('button', {
              class: 'icon-btn tiny',
              type: 'button',
              title: 'Delete session',
              html: ICON.trash,
              onclick: (e) => {
                e.stopPropagation();
                deleteSession(s.id);
              },
            }),
          ]),
        ],
      );
    }),
  );
}

function selectedTask() {
  return state.swarm.tasks.find((task) => task.id === state.selectedWorker) || null;
}

function renderAgents() {
  const banner = $('#daemon-banner');
  const list = $('#agent-list');
  if (!state.swarm.connected) {
    banner.hidden = false;
    banner.replaceChildren(
      h('span', {}, ['No active swarm. Run ', h('code', { text: '/swarm <goal>' }), ' or start ', h('code', { text: 'myriadd' }), '.']),
    );
  } else {
    banner.hidden = true;
  }

  if (!state.swarm.tasks.length) {
    list.replaceChildren(
      h('div', { class: 'empty' }, [
        h('strong', { text: state.swarm.connected ? 'No workers yet' : 'No swarm data' }),
        state.swarm.connected
          ? 'Add a task or run /swarm <goal> to spawn parallel workers.'
          : 'Swarm workers for the active session appear here.',
      ]),
    );
    return;
  }

  list.replaceChildren(
    ...state.swarm.tasks.map((task) => {
      const log = state.workerLogs[task.id];
      const modelLabel = task.model || log?.model;
      const paused = Boolean(task.paused ?? log?.paused);
      const meta = modelLabel
        ? modelLabel
        : task.worker
          ? 'worker'
          : task.deps?.length
            ? `deps ${task.deps.length}`
            : '';
      return h(
        'button',
        {
          class: `item ${task.id === state.selectedWorker ? 'selected' : ''}`,
          type: 'button',
          title: task.title,
          onclick: () => selectWorker(task.id),
        },
        [
          h('i', { class: `dot-status ${paused ? 'paused' : task.status}` }),
          h('div', { class: 'stack' }, [
            h('span', { class: 'title', text: task.id }),
            h('span', { class: 'sub', text: task.title || task.status }),
          ]),
          h('span', { class: 'meta', text: meta }),
        ],
      );
    }),
  );
}

function renderVault() {
  const list = $('#vault-list');
  const providers = state.status?.vault_providers || [];
  if (!providers.length) {
    list.replaceChildren(h('div', { class: 'empty', text: 'No keys stored yet.' }));
    return;
  }
  list.replaceChildren(
    ...providers.map((provider) =>
      h('div', { class: 'item' }, [
        h('i', { class: 'dot-status merged' }),
        h('div', { class: 'stack' }, [h('span', { class: 'title', text: provider })]),
        h('button', {
          class: 'icon-btn small',
          type: 'button',
          title: `Remove ${provider} from the vault`,
          html: ICON.trash,
          onclick: () => removeKey(provider),
        }),
      ]),
    ),
  );
}

function renderRailFoot() {
  const status = state.status;
  $('#rail-foot').replaceChildren(
    h('span', { text: `v${status?.version || '—'}` }),
    h('span', { text: `${state.sessions.sessions?.length ?? 0} sessions · ${state.sessions.nodes.length} nodes` }),
  );
}

// ---------------------------------------------------------------- inspector

function card(title, body, actions = []) {
  return h('div', { class: 'card' }, [
    h('div', { class: 'card-head' }, [h('h3', { text: title }), ...actions]),
    ...[].concat(body),
  ]);
}

function stat(value, label) {
  return h('div', { class: 'stat' }, [
    h('div', { class: 'value', text: value }),
    h('div', { class: 'label', text: label }),
  ]);
}

function emptyCard(title, detail) {
  return h('div', { class: 'card' }, [
    h('div', { class: 'empty' }, [h('strong', { text: title }), detail]),
  ]);
}

function renderInspector() {
  const task = selectedTask();
  const key = `${state.tab}:${state.swarm.connected}:${state.swarm.source}:${task?.id || '-'}`;
  const rebuilt = key !== state.paneKey;
  state.paneKey = key;
  if (state.tab === 'swarm') renderSwarmPane(task, rebuilt);
  else if (state.tab === 'board') renderBoardPane();
  else if (state.tab === 'context') renderContextPane();
}

function workerHeader(task) {
  return h('div', { class: 'card' }, [
    h('div', { class: 'card-head' }, [
      h('h3', { text: task.id }),
      h('span', { class: 'badge', id: 'worker-badge' }),
    ]),
    h('div', { class: 'sub', text: task.title || '' }),
    h('dl', { class: 'kv' }, [
      h('dt', { text: 'model' }),
      h('dd', { id: 'worker-model' }),
      h('dt', { text: 'source' }),
      h('dd', { text: state.swarm.source === 'session' ? 'in-process session' : 'myriadd daemon' }),
      h('dt', { text: 'worktree' }),
      h('dd', { text: task.worktree ? task.worktree.split('/').slice(-2).join('/') : '—' }),
    ]),
  ]);
}

function syncWorkerHeader(task) {
  const log = state.workerLogs[task.id];
  const badge = $('#worker-badge');
  const model = $('#worker-model');
  if (!badge || !model) return;
  const paused = Boolean(task.paused ?? log?.paused);
  const kind = paused
    ? 'warn'
    : task.status === 'failed'
      ? 'err'
      : task.status === 'merged'
        ? 'ok'
        : 'run';
  badge.className = `badge ${kind}`;
  badge.textContent = paused ? 'paused' : task.status;
  model.textContent = task.model || log?.model || '—';
}

function workerActions(task) {
  const isDaemon = state.swarm.source !== 'session';
  const hasWorker = Boolean(task.worker) && isDaemon;
  const log = state.workerLogs[task.id];
  if (!isDaemon) {
    return h('div', { class: 'card' }, [
      h('div', { class: 'card-head' }, [
        h('h3', { text: 'Session Worker' }),
        h('span', { class: 'meta', text: 'managed by Lead' }),
      ]),
    ]);
  }
  return h('div', { class: 'card' }, [
    h('div', { class: 'card-head' }, [h('h3', { text: 'Actions' })]),
    h('div', { class: 'actions-row' }, [
      h('button', {
        class: 'btn small primary',
        type: 'button',
        text: 'Verify & merge',
        disabled: !hasWorker,
        onclick: () => workerAction(task.id, 'verify', { target: 'main' }),
      }),
      h('button', {
        class: 'btn small',
        type: 'button',
        html: `${ICON.pause}<span>Pause</span>`,
        disabled: !hasWorker || log?.paused,
        onclick: () => workerAction(task.id, 'pause'),
      }),
      h('button', {
        class: 'btn small',
        type: 'button',
        html: `${ICON.play}<span>Resume</span>`,
        disabled: !hasWorker || !log?.paused,
        onclick: () => workerAction(task.id, 'resume'),
      }),
      h('button', {
        class: 'btn small danger',
        type: 'button',
        html: `${ICON.stop}<span>Kill</span>`,
        disabled: !hasWorker,
        onclick: () => workerAction(task.id, 'kill'),
      }),
    ]),
    h('form', {
      class: 'field-row',
      onsubmit: (event) => {
        event.preventDefault();
        const inputEl = $('input', event.currentTarget);
        if (!inputEl.value.trim()) return;
        workerAction(task.id, 'steer', { instruction: inputEl.value.trim() });
        inputEl.value = '';
      },
    }, [
      h('input', { type: 'text', placeholder: 'Steer this worker…', spellcheck: 'false' }),
      h('button', { class: 'btn small', type: 'submit', text: 'Steer' }),
    ]),
    h('form', {
      class: 'field-row',
      onsubmit: (event) => {
        event.preventDefault();
        const inputEl = $('input', event.currentTarget);
        if (!inputEl.value.trim()) return;
        workerAction(task.id, 'model', { model: inputEl.value.trim() });
        inputEl.value = '';
      },
    }, [
      h('input', { type: 'text', placeholder: 'Hot-swap worker model…', spellcheck: 'false' }),
      h('button', { class: 'btn small', type: 'submit', text: 'Set' }),
    ]),
  ]);
}

function renderSwarmPane(task, rebuilt) {
  const pane = $('#pane-swarm');
  if (!state.swarm.tasks.length && !state.swarm.connected) {
    return pane.replaceChildren(
      emptyCard(
        'No active swarm',
        'Run /swarm <goal> in the composer to spawn parallel workers, or start myriadd for persistent worktree tasks.',
      ),
    );
  }
  if (!task) {
    return pane.replaceChildren(
      card('Session Swarm Workers', [
        h('div', { class: 'list' }, state.swarm.tasks.map((t) =>
          h('button', {
            class: 'item',
            type: 'button',
            onclick: () => selectWorker(t.id),
          }, [
            h('i', { class: `dot-status ${t.paused ? 'paused' : t.status}` }),
            h('div', { class: 'stack' }, [
              h('span', { class: 'title', text: t.id }),
              h('span', { class: 'sub', text: t.title || t.status }),
            ]),
            h('span', { class: 'meta', text: t.model || t.status }),
          ]),
        )),
      ]),
    );
  }

  if (rebuilt) {
    pane.replaceChildren(
      workerHeader(task),
      workerActions(task),
      h('div', { class: 'card' }, [
        h('div', { class: 'card-head' }, [
          h('h3', { text: 'Worktree Diff' }),
          h('span', { class: 'meta', id: 'diff-stat' }),
        ]),
        h('div', { id: 'diff-body' }),
      ]),
      h('div', { class: 'card' }, [
        h('div', { class: 'card-head' }, [
          h('h3', { text: 'Worker Session History' }),
          h('span', { class: 'meta', id: 'log-meta' }),
        ]),
        h('pre', { class: 'log-view', id: 'log-view' }),
      ]),
    );
  }
  syncWorkerHeader(task);

  const body = $('#diff-body', pane);
  const diffSummary = diffStat(state.workerDiff);
  $('#diff-stat', pane).textContent = diffSummary ? `+${diffSummary.added} −${diffSummary.removed}` : '';
  if (state.workerDiffError) {
    body.replaceChildren(h('div', { class: 'diff-empty', text: state.workerDiffError }));
  } else if (!state.workerDiff.trim()) {
    body.replaceChildren(h('div', { class: 'diff-empty', text: 'No uncommitted changes in this worktree.' }));
  } else {
    body.innerHTML = renderDiff(state.workerDiff);
  }

  const log = state.workerLogs[task.id] || { lines: [] };
  const view = $('#log-view', pane);
  const pinnedLog = view.scrollTop + view.clientHeight >= view.scrollHeight - 24;
  view.textContent = log.lines.length ? log.lines.join('\n') : 'No output yet.';
  if (pinnedLog) view.scrollTop = view.scrollHeight;
  $('#log-meta', pane).textContent = `${log.lines.length} lines`;
}

function renderBoardPane() {
  const pane = $('#pane-board');
  const scroll = pane.scrollTop;
  if (!state.swarm.connected && !state.swarm.events.length) {
    pane.replaceChildren(
      emptyCard('Board is quiet', 'Member-to-member swarm events appear here in real time.'),
    );
    return;
  }
  const counts = state.swarm.counts || {};
  const head = card('Board', [
    h('div', { class: 'stat-grid' }, [
      stat(String(state.swarm.tasks.length), 'tasks'),
      stat(String(counts.running ?? 0), 'running'),
      stat(String(counts.merged ?? 0), 'merged'),
      stat(String(counts.failed ?? 0), 'failed'),
    ]),
  ]);
  const feed = h('div', { class: 'card' }, [
    h('div', { class: 'card-head' }, [
      h('h3', { text: 'Member Timeline' }),
      h('span', { class: 'meta', text: `cursor ${state.swarm.cursor}` }),
    ]),
    state.swarm.events.length
      ? h('div', {}, state.swarm.events.slice(-200).map((event) =>
          h('div', { class: 'board-row' }, [
            h('span', { class: 'seq', text: `#${event.seq}` }),
            h('span', { class: `badge ${KIND_BADGE[event.kind] ?? ''}`, text: event.kind }),
            h('span', { class: 'text', title: event.message }, [
              event.task_id ? h('span', { class: 'task', text: `${event.task_id} ` }) : null,
              event.message,
            ]),
          ]),
        ))
      : h('div', { class: 'empty', text: 'No board events yet.' }),
  ]);
  pane.replaceChildren(head, feed);
  pane.scrollTop = scroll;
}

function renderContextPane() {
  const pane = $('#pane-context');
  const scroll = pane.scrollTop;
  const data = state.optimize;
  const compaction = data?.compaction || {};
  const folds = data?.folds || [];
  const branches = state.sessions.branches || [];
  const lastPlan = state.status?.last_plan;
  const saved = compaction.raw_bytes
    ? Math.round((1 - (compaction.projected_bytes || 0) / compaction.raw_bytes) * 100)
    : 0;

  const nodes = [];

  if (lastPlan) {
    nodes.push(
      card('Active Orchestrator Plan', [
        h('div', { class: 'md', html: renderMarkdown(lastPlan) }),
      ]),
    );
  }

  nodes.push(
    card('Session Branches', [
      state.sessions.can_unrevert
        ? h('div', { class: 'actions-row', style: 'margin-bottom:8px' }, [
            h('button', {
              class: 'btn small primary',
              type: 'button',
              text: 'Unrevert last rollback',
              onclick: () => unrevertLast(),
            }),
          ])
        : null,
      branches.length
        ? h('div', { class: 'list' }, branches.map((branch) =>
            h('button', {
              class: `item ${branch.active ? 'selected' : ''}`,
              type: 'button',
              title: 'Click to rewind/switch to this branch',
              onclick: () => resumeBranch(branch.leaf),
            }, [
              h('i', { class: `dot-status ${branch.active ? 'active' : ''}` }),
              h('div', { class: 'stack' }, [
                h('span', { class: 'title', text: branch.label || 'untitled branch' }),
                h('span', { class: 'sub', text: `${branch.length} msg · ${branch.leaf.slice(0, 8)}` }),
              ]),
              h('span', { class: 'meta', text: branch.active ? 'active' : 'fork' }),
            ]),
          ))
        : h('div', { class: 'empty', text: 'Send a message to create the first branch.' }),
    ]),
  );

  nodes.push(
    card('Context Folding', [
      h('div', { class: 'stat-grid' }, [
        stat(String(compaction.total_messages ?? state.status?.messages ?? 0), 'messages'),
        stat(String(compaction.visible_messages ?? state.status?.messages ?? 0), 'visible'),
        stat(String(compaction.active_folds ?? 0), 'folds'),
        stat(`${Math.max(saved, 0)}%`, 'saved'),
      ]),
      h('form', {
        class: 'stack',
        onsubmit: (event) => {
          event.preventDefault();
          const form = event.currentTarget;
          const start = Number($('[name=start]', form).value || 0);
          const end = Number($('[name=end]', form).value || 0);
          const summary = $('[name=summary]', form).value.trim();
          foldRange(start, end, summary || `messages ${start}..=${end} folded from the hub`);
        },
      }, [
        h('div', { class: 'field-row' }, [
          h('input', { type: 'number', name: 'start', min: '0', value: '0', 'aria-label': 'start index' }),
          h('input', { type: 'number', name: 'end', min: '0', value: String(Math.max((compaction.total_messages ?? 1) - 1, 0)), 'aria-label': 'end index' }),
        ]),
        h('input', { type: 'text', name: 'summary', placeholder: 'Summary shown in place of the range' }),
        h('button', { class: 'btn small primary', type: 'submit', text: 'Fold messages' }),
      ]),
      folds.length
        ? h('div', { class: 'list' }, folds.map((fold) =>
            h('div', { class: 'item' }, [
              h('i', { class: `dot-status ${fold.active ? 'waiting' : ''}` }),
              h('div', { class: 'stack' }, [
                h('span', { class: 'title', text: `${fold.id} · L${fold.level} · ${fold.start}..=${fold.end}` }),
                h('span', { class: 'sub', text: fold.summary }),
              ]),
              fold.active
                ? h('button', {
                    class: 'btn small ghost',
                    type: 'button',
                    text: 'Unfold',
                    onclick: () => unfold(fold.id),
                  })
                : h('span', { class: 'meta', text: 'inactive' }),
            ]),
          ))
        : null,
    ]),
  );

  pane.replaceChildren(...nodes);
  pane.scrollTop = scroll;
}

function renderOptimizeModal() {
  const body = $('#optimize-modal-body');
  if (!body) return;
  const data = state.optimize;
  if (!data) {
    body.replaceChildren(emptyCard('Loading…', 'Collecting orchestrator telemetry.'));
    return;
  }
  const metrics = data.metrics || {};
  const tuning = data.tuning || {};
  const guardrails = data.guardrails || {};

  body.replaceChildren(
    card('Orchestrator Telemetry', [
      h('div', { class: 'stat-grid' }, [
        stat(String(metrics.turns ?? 0), 'turns'),
        stat(String(metrics.mode_switches ?? 0), 'switches'),
        stat(String(metrics.step_rollbacks ?? 0), 'step rollbacks'),
        stat(String(metrics.failure_rollbacks ?? 0), 'failure rollbacks'),
      ]),
      h('dl', { class: 'kv' }, [
        h('dt', { text: 'tokens' }),
        h('dd', { text: formatCount(metrics.total_tokens ?? 0) }),
        h('dt', { text: 'max steps' }),
        h('dd', { text: String(guardrails.max_steps ?? '—') }),
        h('dt', { text: 'failure threshold' }),
        h('dd', { text: String(guardrails.max_consecutive_failures ?? '—') }),
        h('dt', { text: 'suggested steps' }),
        h('dd', { text: String(tuning.suggested_max_steps ?? '—') }),
      ]),
    ]),
    card(
      '/refine-prompt patch',
      data.refine_prompt_patch
        ? h('pre', { class: 'pre', text: data.refine_prompt_patch })
        : h('div', { class: 'empty', text: 'No evidence-backed rules to add yet.' }),
      [
        data.refine_prompt_patch
          ? h('button', {
              class: 'icon-btn small',
              type: 'button',
              title: 'Copy patch',
              html: ICON.copy,
              onclick: () => {
                navigator.clipboard?.writeText(data.refine_prompt_patch);
                toast('Patch copied', 'ok');
              },
            })
          : null,
      ],
    ),
    card(
      'Playbook',
      data.playbook?.active
        ? h('div', { class: 'stack' }, [
            h('div', { class: 'sub', text: `v${data.playbook.active.version} · ${data.playbook.active.summary}` }),
            ...(data.playbook.active.lessons || []).map((lesson) => h('div', { class: 'reason', text: lesson })),
          ])
        : h('div', { class: 'empty', text: 'No playbook version recorded yet.' }),
      [h('span', { class: 'meta', text: `${data.playbook?.versions ?? 0} versions` })],
    ),
  );
}

// --------------------------------------------------------------------- chat

const canvas = $('#canvas');

function stickToBottom() {
  return canvas.scrollHeight - canvas.scrollTop - canvas.clientHeight < 48;
}

function scrollToBottom() {
  canvas.scrollTop = canvas.scrollHeight;
}

let pinned = true;

function pinToBottom() {
  if (pinned) scrollToBottom();
}

canvas.addEventListener(
  'scroll',
  () => {
    pinned = stickToBottom();
  },
  { passive: true },
);

new ResizeObserver(() => pinToBottom()).observe($('#transcript'));

function appendUserMessage(text) {
  $('#hero')?.remove();
  const msgEl = h('div', { class: 'msg user' }, [h('div', { class: 'bubble', text })]);
  $('#transcript').append(msgEl);
  scrollToBottom();
  return msgEl;
}

function attachRevertButton(msgEl, nodeId) {
  if (!msgEl || !nodeId || $('.msg-actions', msgEl)) return;
  msgEl.append(
    h('div', { class: 'msg-actions' }, [
      h('button', {
        class: 'msg-act-btn danger',
        type: 'button',
        title: 'Revert conversation and workspace files back before this turn',
        text: 'Revert',
        onclick: () => revertToTurn({ node_id: nodeId }),
      }),
    ]),
  );
}

function attachForkButton(turnEl, targetNodeId) {
  if (!turnEl || !targetNodeId || $('.turn-actions', turnEl)) return;
  turnEl.append(
    h('div', { class: 'turn-actions' }, [
      h('button', {
        class: 'msg-act-btn',
        type: 'button',
        title: 'Fork from this answer into a new independent session',
        text: 'Fork',
        onclick: () => forkCloneSession(targetNodeId),
      }),
    ]),
  );
}

function createTurn() {
  const el = h('div', { class: 'turn' });
  $('#transcript').append(el);
  return { el, thinking: null, text: null, tools: new Map(), usage: null };
}

function scheduleMarkdown(block) {
  block.dirty = true;
  if (block.frame) return;
  block.frame = requestAnimationFrame(() => {
    block.frame = 0;
    if (!block.dirty) return;
    block.dirty = false;
    block.el.innerHTML = renderMarkdown(block.raw);
    pinToBottom();
  });
}

function appendThinking(turn, delta) {
  let block = turn.thinking;
  if (!block || block.el !== turn.el.lastElementChild) {
    const pre = h('pre');
    const meta = h('span', { class: 'meta' });
    const details = h('details', { class: 'thinking', open: true }, [
      h('summary', {}, [h('span', { text: 'Thinking' }), meta]),
      pre,
    ]);
    details.addEventListener('toggle', () => {
      block.touched = true;
    });
    turn.el.append(details);
    block = { el: details, pre, meta, raw: '', touched: false };
    turn.thinking = block;
  }
  block.raw += delta;
  block.pre.textContent = block.raw;
  block.meta.textContent = `${block.raw.length} chars`;
  pinToBottom();
}

function appendText(turn, delta) {
  let block = turn.text;
  if (!block || block.el !== turn.el.lastElementChild) {
    const el = h('div', { class: 'turn-block md caret-blink' });
    turn.el.append(el);
    block = { el, raw: '', dirty: false, frame: 0 };
    turn.text = block;
  }
  block.raw += delta;
  scheduleMarkdown(block);
}

function appendToolStart(turn, event) {
  const meta = h('span', { class: 'meta' });
  const summary = h('span', { class: 'summary', text: event.summary || event.name });
  const body = h('div', { class: 'tool-body', hidden: true }, [
    h('div', { class: 'tool-section' }, [
      h('div', { class: 'label', text: 'arguments' }),
      h('pre', { text: formatArguments(event.arguments) }),
    ]),
  ]);
  const head = h('button', { class: 'tool-head', type: 'button' }, [
    h('i', { class: 'status' }),
    h('span', { class: 'name', text: event.name }),
    summary,
    meta,
  ]);
  head.addEventListener('click', () => {
    body.hidden = !body.hidden;
  });
  const cardEl = h('div', { class: 'tool', 'data-state': 'running' }, [head, body]);
  turn.el.append(cardEl);
  turn.tools.set(event.id, { card: cardEl, body, meta, summary });

  if (event.name === 'exit_plan_mode') appendPlanCard(turn, event);
  pinToBottom();
}

function appendToolFinished(turn, event) {
  let entry = turn.tools.get(event.id);
  if (!entry) {
    appendToolStart(turn, { ...event, arguments: {} });
    entry = turn.tools.get(event.id);
  }
  entry.card.dataset.state = event.is_error ? 'error' : 'ok';
  entry.summary.textContent = event.summary || event.name;
  entry.meta.textContent = formatBytes(event.bytes);
  if (event.preview) {
    entry.body.append(
      h('div', { class: 'tool-section' }, [
        h('div', { class: 'label', text: event.is_error ? 'error' : 'result' }),
        h('pre', { text: event.preview }),
      ]),
    );
  }
  if (event.diff) {
    entry.body.append(
      h('div', { class: 'tool-section' }, [
        h('div', { class: 'label', text: 'diff' }),
        h('div', { html: renderDiff(event.diff) }),
      ]),
    );
    entry.body.hidden = false;
  } else if (event.is_error) {
    entry.body.hidden = false;
  }
  pinToBottom();
}

function appendPlanCard(turn, event) {
  const plan = event.arguments?.plan ?? '';
  const cardEl = h('div', { class: 'plan-card' }, [
    h('div', { class: 'plan-head' }, [
      h('span', { class: 'badge warn', text: 'plan' }),
      h('span', { class: 'spacer' }),
      h('button', {
        class: 'btn small primary',
        type: 'button',
        text: 'Approve & execute',
        onclick: () => approvePlan(),
      }),
    ]),
    h('div', { class: 'plan-body' }, [h('div', { class: 'md', html: renderMarkdown(plan) })]),
  ]);
  turn.el.append(cardEl);
  pinToBottom();
}

function appendTurnError(turn, message) {
  turn.el.append(h('div', { class: 'msg error' }, [h('div', { class: 'bubble', text: message })]));
  pinToBottom();
}

function finalizeTurn(turn, event) {
  for (const block of [turn.text, turn.thinking]) {
    if (!block) continue;
    block.el.classList.remove('caret-blink');
    if (block.el.tagName === 'DETAILS' && !block.touched) block.el.open = false;
  }
  const usage = turn.usage;
  turn.el.append(
    h('div', { class: 'turn-foot' }, [
      h('span', { text: `stop: ${event.stop_reason}` }),
      usage
        ? h('span', { text: `${formatCount(usage.input_tokens)} in · ${formatCount(usage.output_tokens)} out` })
        : null,
    ]),
  );
  pinToBottom();
}

function renderTranscript(items) {
  if (!items || !items.length) {
    showHero();
    return;
  }
  const nodes = [];
  const turns = state.sessions.turns || [];
  let userTurnIdx = 0;
  let currentTurnMeta = null;
  let turn = null;
  for (const item of items) {
    if (item.type === 'user') {
      if (turn && currentTurnMeta) {
        attachForkButton(turn, currentTurnMeta.reply_node_id || currentTurnMeta.node_id);
      }
      turn = null;
      currentTurnMeta = turns[userTurnIdx] || null;
      userTurnIdx += 1;
      const msgEl = h('div', { class: 'msg user' }, [h('div', { class: 'bubble', text: item.text })]);
      if (currentTurnMeta?.node_id) {
        attachRevertButton(msgEl, currentTurnMeta.node_id);
      }
      nodes.push(msgEl);
      continue;
    }
    if (!turn) {
      turn = h('div', { class: 'turn' });
      nodes.push(turn);
    }
    if (item.type === 'thinking') {
      const details = h('details', { class: 'thinking' }, [
        h('summary', {}, [h('span', { text: 'Thinking' }), h('span', { class: 'meta', text: `${item.text.length} chars` })]),
        h('pre', { text: item.text }),
      ]);
      turn.append(details);
    } else if (item.type === 'assistant') {
      turn.append(h('div', { class: 'turn-block md', html: renderMarkdown(item.text) }));
    } else if (item.type === 'tool') {
      const bodyChildren = [
        h('div', { class: 'tool-section' }, [
          h('div', { class: 'label', text: 'arguments' }),
          h('pre', { text: formatArguments(item.arguments) }),
        ]),
      ];
      if (item.preview) {
        bodyChildren.push(
          h('div', { class: 'tool-section' }, [
            h('div', { class: 'label', text: item.is_error ? 'error' : 'result' }),
            h('pre', { text: item.preview }),
          ]),
        );
      }
      if (item.diff) {
        bodyChildren.push(
          h('div', { class: 'tool-section' }, [
            h('div', { class: 'label', text: 'diff' }),
            h('div', { html: renderDiff(item.diff) }),
          ]),
        );
      }
      const body = h('div', { class: 'tool-body', hidden: !item.diff && !item.is_error }, bodyChildren);
      const head = h('button', { class: 'tool-head', type: 'button' }, [
        h('i', { class: 'status' }),
        h('span', { class: 'name', text: item.name }),
        h('span', { class: 'summary', text: item.summary || item.name }),
        h('span', { class: 'meta', text: formatBytes(item.bytes) }),
      ]);
      head.addEventListener('click', () => {
        body.hidden = !body.hidden;
      });
      turn.append(h('div', { class: 'tool', 'data-state': item.is_error ? 'error' : 'ok' }, [head, body]));
    }
  }
  if (turn && currentTurnMeta) {
    attachForkButton(turn, currentTurnMeta.reply_node_id || currentTurnMeta.node_id);
  }
  $('#transcript').replaceChildren(...nodes);
  scrollToBottom();
}

function handleTurnEvent(turn, event) {
  switch (event.type) {
    case 'thinking':
      appendThinking(turn, event.text);
      break;
    case 'text':
      appendText(turn, event.text);
      break;
    case 'tool_started':
      appendToolStart(turn, event);
      break;
    case 'tool_finished':
      appendToolFinished(turn, event);
      break;
    case 'mode':
      if (state.status) state.status.mode = event.mode;
      renderTitlebar();
      break;
    case 'usage':
      turn.usage = event;
      if (state.status) {
        state.status.total_tokens = (state.status.total_tokens || 0) + event.input_tokens + event.output_tokens;
      }
      renderTitlebar();
      break;
    case 'done':
      finalizeTurn(turn, event);
      break;
    case 'error':
      appendTurnError(turn, event.message);
      toast(event.message, 'error');
      break;
    default:
      break;
  }
}

async function sendMessage(text) {
  if (state.busy) return;
  state.busy = true;
  const controller = new AbortController();
  state.abortController = controller;
  renderTitlebar();
  $('#btn-send').disabled = true;
  const msgEl = appendUserMessage(text);
  const turn = createTurn();
  try {
    await streamTurn(text, (event) => handleTurnEvent(turn, event), controller.signal);
  } catch (error) {
    if (error?.name !== 'AbortError') {
      appendTurnError(turn, error.message || String(error));
      toast(error.message || String(error), 'error');
    }
  } finally {
    state.busy = false;
    state.abortController = null;
    $('#btn-send').disabled = false;
    await Promise.all([refreshStatus(), refreshSessions(), refreshSwarm()]);
    const latestTurn = (state.sessions.turns || []).at(-1);
    if (latestTurn?.node_id) {
      attachRevertButton(msgEl, latestTurn.node_id);
      attachForkButton(turn.el, latestTurn.reply_node_id || latestTurn.node_id);
    }
    if (state.tab === 'context') refreshOptimize();
    renderTitlebar();
  }
}

async function cancelTurn() {
  if (!state.busy) return;
  try {
    await api.chatCancel();
  } catch {}
  state.abortController?.abort();
  toast('Turn interrupted', 'info');
}

function approvePlan() {
  return api
    .orch({ mode: 'execute' })
    .then(() => {
      toast('Plan approved — executing', 'ok');
      return refreshStatus();
    })
    .then(() => sendMessage('Execute the approved plan.'))
    .catch(reportError);
}

// ----------------------------------------------------------------- composer

const input = $('#input');
const slashMenu = $('#slash-menu');

function autosize() {
  input.style.height = 'auto';
  input.style.height = `${Math.min(input.scrollHeight, 200)}px`;
}

function updateSlashMenu() {
  const value = input.value;
  const open = value.startsWith('/') && !value.includes('\n') && !value.includes(' ');
  if (!open) {
    slashMenu.hidden = true;
    state.slashMatches = [];
    return;
  }
  const query = value.toLowerCase();
  state.slashMatches = SLASH_COMMANDS.filter((entry) => entry.cmd.startsWith(query));
  if (!state.slashMatches.length) {
    slashMenu.hidden = true;
    return;
  }
  state.slashIndex = Math.min(state.slashIndex, state.slashMatches.length - 1);
  slashMenu.hidden = false;
  slashMenu.replaceChildren(
    ...state.slashMatches.map((entry, index) =>
      h('div', {
        class: `slash-item ${index === state.slashIndex ? 'active' : ''}`,
        role: 'option',
        onmousedown: (event) => {
          event.preventDefault();
          applySlash(entry);
        },
      }, [
        h('span', { class: 'cmd', text: entry.cmd }),
        h('span', { class: 'desc', text: entry.desc }),
      ]),
    ),
  );
}

function applySlash(entry) {
  slashMenu.hidden = true;
  state.slashMatches = [];
  if (entry.fill) {
    input.value = entry.fill;
    input.focus();
    autosize();
    return;
  }
  input.value = '';
  autosize();
  entry.run();
}

async function submit() {
  const text = input.value.trim();
  if (!text) return;
  if (state.busy) {
    toast('A turn is still streaming — stop or wait for it to finish', 'info');
    return;
  }
  const [head, ...rest] = text.split(/\s+/);
  const argument = rest.join(' ').trim();
  const entry = SLASH_COMMANDS.find((command) => command.cmd === head);

  input.value = '';
  autosize();
  slashMenu.hidden = true;

  if (entry?.run) return entry.run();
  if (head === '/fork') {
    const step = argument && /^\d+$/.test(argument) ? Number(argument) : null;
    const nodeId = step ? state.sessions.turns?.[step - 1]?.node_id : (argument || null);
    return forkCloneSession(nodeId);
  }
  if (head === '/revert') {
    if (!argument) return revertToTurn({ steps: 1 });
    if (/^\d+$/.test(argument)) return revertToTurn({ steps: Number(argument) });
    return revertToTurn({ node_id: argument });
  }
  if (head === '/unrevert' || head === '/redo') return unrevertLast();
  if (head === '/model') return argument ? setModel(argument) : openModelPicker(false);
  if (head === '/rename') {
    if (!argument) return toast('Usage: /rename <title>', 'error');
    return renameSession(state.sessions.session_id, argument);
  }
  if (head === '/agent') {
    if (!argument) return toast(`Active agent: ${state.status?.agent || 'build'}`, 'info');
    return setAgent(argument);
  }
  if (head === '/orch') {
    if (!argument || argument === 'status') {
      const s = state.status;
      return toast(
        s?.orch_enabled
          ? `Orch ON (${s.mode}) · P:${s.planner} · E:${s.executor}`
          : 'Orch OFF (single-model mode)',
        'info',
      );
    }
    if (argument === 'on') return api.orch({ enabled: true }).then(() => refreshStatus());
    if (argument === 'off') return api.orch({ enabled: false }).then(() => refreshStatus());
    if (argument.startsWith('planner ')) {
      const spec = argument.slice(8).trim();
      return spec ? api.orch({ planner: spec }).then(() => refreshStatus()) : openModelPicker(false, 'planner');
    }
    if (argument.startsWith('executor ')) {
      const spec = argument.slice(9).trim();
      return spec ? api.orch({ executor: spec }).then(() => refreshStatus()) : openModelPicker(false, 'executor');
    }
  }
  return sendMessage(text);
}

// ------------------------------------------------------------------ actions

async function selectWorker(id) {
  state.selectedWorker = id;
  state.workerDiff = '';
  state.workerDiffError = null;
  state.paneKey = '';
  renderAgents();
  openInspectorTab('swarm');
  await Promise.all([refreshWorkerLog(id, true), refreshWorkerDiff(id)]);
  renderInspector();
}

async function workerAction(id, action, body = {}) {
  try {
    const result = await api.workerAction(id, action, body);
    const detail = result?.result || {};
    if (action === 'verify') {
      toast(
        detail.passed ? `Verified & merged (${detail.diff_stat || 'no diff'})` : 'Verification failed',
        detail.passed ? 'ok' : 'error',
      );
    } else {
      toast(`${action} → ${id}`, 'ok');
    }
  } catch (error) {
    reportError(error);
  }
  await Promise.all([refreshSwarm(), refreshWorkerLog(id, true), refreshWorkerDiff(id)]);
  renderInspector();
}

function newSession() {
  return api
    .sessionNew()
    .then(async (data) => {
      state.sessions = data;
      state.hydratedSessionId = data.session_id;
      state.selectedWorker = null;
      state.workerLogs = {};
      state.workerDiff = '';
      showHero();
      await Promise.all([refreshStatus(), refreshSwarm()]);
      renderSessions();
      renderRailFoot();
      toast('Started new session', 'ok');
    })
    .catch(reportError);
}

function resumeSession(sessionId) {
  if (!sessionId || sessionId === state.sessions.session_id) return;
  return api
    .sessionResume(sessionId)
    .then(async (data) => {
      state.sessions = data;
      state.hydratedSessionId = data.session_id;
      state.selectedWorker = null;
      state.workerLogs = {};
      state.workerDiff = '';
      renderTranscript(data.transcript || []);
      await Promise.all([refreshStatus(), refreshSwarm()]);
      renderSessions();
      renderRailFoot();
      toast(`Resumed: ${data.title || sessionId}`, 'ok');
    })
    .catch(reportError);
}

function promptRenameSession(session) {
  const next = window.prompt('Rename session:', session.title || session.id);
  if (next && next.trim()) {
    renameSession(session.id, next.trim());
  }
}

function renameSession(sessionId, title) {
  return api
    .sessionRename(sessionId, title)
    .then(async (data) => {
      if (data.sessions) state.sessions.sessions = data.sessions;
      renderSessions();
      await refreshStatus();
      toast(`Renamed → ${title}`, 'ok');
    })
    .catch(reportError);
}

function deleteSession(sessionId) {
  return api
    .sessionDelete(sessionId)
    .then(async (data) => {
      if (data.sessions) state.sessions.sessions = data.sessions;
      if (data.session_id && data.session_id !== state.hydratedSessionId) {
        state.sessions.session_id = data.session_id;
        state.hydratedSessionId = data.session_id;
        renderTranscript(data.transcript || []);
      }
      await refreshStatus();
      renderSessions();
      renderRailFoot();
      toast('Session deleted', 'ok');
    })
    .catch(reportError);
}

function resumeBranch(nodeId) {
  return api
    .fork(nodeId)
    .then(async (data) => {
      state.sessions = data;
      renderTranscript(data.transcript || []);
      await refreshStatus();
      renderSessions();
      renderInspector();
      toast('Branch resumed', 'ok');
    })
    .catch(reportError);
}

function forkCloneSession(nodeId = null) {
  return api
    .forkClone(nodeId)
    .then(async (data) => {
      state.sessions = data;
      state.hydratedSessionId = data.session_id;
      state.selectedWorker = null;
      state.workerLogs = {};
      state.workerDiff = '';
      renderTranscript(data.transcript || []);
      await Promise.all([refreshStatus(), refreshSwarm()]);
      renderSessions();
      renderRailFoot();
      renderInspector();
      toast(`Forked into new session: ${data.title || data.session_id}`, 'ok');
    })
    .catch(reportError);
}

function revertToTurn(body = { steps: 1 }) {
  return api
    .revertSession(body)
    .then(async (data) => {
      state.sessions = data;
      renderTranscript(data.transcript || []);
      if (data.prefill_prompt) {
        input.value = data.prefill_prompt;
        autosize();
        input.focus();
      }
      await refreshStatus();
      renderSessions();
      renderRailFoot();
      renderInspector();
      const restored = (data.restored_files || []).length;
      const deleted = (data.deleted_files || []).length;
      toast(`Reverted (${restored} restored, ${deleted} deleted) · Unrevert available in Plan & Context`, 'ok');
    })
    .catch(reportError);
}

function unrevertLast() {
  return api
    .unrevertSession()
    .then(async (data) => {
      state.sessions = data;
      renderTranscript(data.transcript || []);
      await refreshStatus();
      renderSessions();
      renderRailFoot();
      renderInspector();
      toast('Unreverted last rollback', 'ok');
    })
    .catch(reportError);
}

function clearSession() {
  return api
    .clearSession()
    .then(async () => {
      showHero();
      await refreshSessions();
      renderTitlebar();
      toast('Session cleared', 'ok');
    })
    .catch(reportError);
}

function removeKey(provider) {
  return api
    .vaultRemove(provider)
    .then(async (result) => {
      toast(result.message, 'ok');
      await refreshStatus();
    })
    .catch(reportError);
}

async function compactOldest() {
  const total = state.sessions.nodes.length;
  if (total < 2) return toast('Nothing to fold yet', 'info');
  const end = Math.max(Math.floor(total / 2) - 1, 0);
  return foldRange(0, end, `Folded the first ${end + 1} messages from the hub`);
}

function foldRange(start, end, summary) {
  return api
    .fold(start, end, summary)
    .then(async () => {
      toast(`Folded messages ${start}..=${end}`, 'ok');
      await refreshOptimize();
      openInspectorTab('context');
    })
    .catch(reportError);
}

function unfold(foldId) {
  return api
    .unfold(foldId)
    .then(async () => {
      toast(`Unfolded ${foldId}`, 'ok');
      await refreshOptimize();
    })
    .catch(reportError);
}

function showOptimize() {
  openOptimizeModal();
}

// ------------------------------------------------------------------ refresh

let statusInFlight = false;
let swarmInFlight = false;

async function refreshStatus() {
  if (statusInFlight) return;
  statusInFlight = true;
  try {
    state.status = await api.status();
    renderTitlebar();
    renderVault();
    renderRailFoot();
  } catch (error) {
    reportError(error);
  } finally {
    statusInFlight = false;
  }
}

async function refreshSessions() {
  try {
    const data = await api.sessions();
    state.sessions = data;
    if (
      data.configured &&
      data.session_id &&
      state.hydratedSessionId !== data.session_id
    ) {
      state.hydratedSessionId = data.session_id;
      if (data.transcript && data.transcript.length) {
        renderTranscript(data.transcript);
      }
    }
  } catch (error) {
    if (error.status !== 409) reportError(error);
  }
  renderSessions();
  renderRailFoot();
  renderTitlebar();
}

async function refreshSwarm() {
  if (swarmInFlight) return;
  swarmInFlight = true;
  try {
    const snapshot = await api.swarmSnapshot(state.swarm.cursor);
    const seen = new Set(state.swarm.events.map((event) => event.seq));
    const events = state.swarm.events.concat(
      (snapshot.events || []).filter((event) => !seen.has(event.seq)),
    );
    state.swarm = { ...state.swarm, ...snapshot, events: events.slice(-400) };
    if (
      state.selectedWorker &&
      !state.swarm.tasks.some((task) => task.id === state.selectedWorker)
    ) {
      state.selectedWorker = null;
      state.workerDiff = '';
    }
    const workers = state.swarm.tasks.filter((task) => task.worker).slice(0, 8);
    await Promise.all(workers.map((task) => refreshWorkerLog(task.id, false)));
  } catch (error) {
    reportError(error);
  } finally {
    swarmInFlight = false;
  }
  renderAgents();
  renderInspector();
  renderTitlebar();
}

async function refreshWorkerLog(id, reset) {
  const current = state.workerLogs[id] || { lines: [], next: 0, model: null, paused: false };
  try {
    const data = await api.workerLog(id, reset ? 0 : current.next);
    const lines = reset ? data.lines : [...current.lines, ...data.lines];
    state.workerLogs[id] = {
      lines: lines.slice(-2000),
      next: data.next,
      model: data.model || current.model,
      paused: data.paused,
    };
  } catch (error) {
    if (error.status === 503 || error.status === 502) {
      state.workerLogs[id] = current;
    } else if (error.status !== 409) {
      reportError(error);
    }
  }
}

async function refreshWorkerDiff(id) {
  if (!id) return;
  try {
    const data = await api.workerDiff(id);
    state.workerDiff = data.diff || '';
    state.workerDiffError = null;
  } catch (error) {
    state.workerDiff = '';
    state.workerDiffError = error.status === 503 ? 'Daemon offline.' : error.message;
  }
}

async function refreshOptimize() {
  try {
    state.optimize = await api.optimize();
  } catch (error) {
    reportError(error);
  }
  renderInspector();
  if (!$('#optimize-modal')?.hidden) renderOptimizeModal();
}

async function refreshAll() {
  await Promise.all([refreshStatus(), refreshSessions(), refreshSwarm(), refreshOptimize()]);
}

// ------------------------------------------------------------------- wiring

function wire() {
  $('#btn-rail').innerHTML = ICON.rail;
  $('#btn-inspector').innerHTML = ICON.inspector;
  $('#btn-inspector-close').innerHTML = ICON.close;
  $('#btn-vault-close').innerHTML = ICON.close;
  $('#btn-optimize-close').innerHTML = ICON.close;
  $('#btn-sessions-refresh').innerHTML = ICON.refresh;
  $('#btn-session-new').innerHTML = `${ICON.plus}<span>New session</span>`;
  $('#btn-swarm-refresh').innerHTML = ICON.refresh;
  $('#btn-task-new').innerHTML = ICON.plus;
  $('#btn-models-refresh').innerHTML = ICON.refresh;

  $('#btn-rail').addEventListener('click', toggleRail);
  $('#btn-theme').addEventListener('click', toggleTheme);
  $('#btn-vault-open').addEventListener('click', () => openVaultModal(false));
  $('#btn-vault-close').addEventListener('click', closeVaultModal);
  $('#vault-modal').addEventListener('click', (event) => {
    if (event.target === $('#vault-modal')) closeVaultModal();
  });
  $('#btn-optimize-close').addEventListener('click', closeOptimizeModal);
  $('#optimize-modal').addEventListener('click', (event) => {
    if (event.target === $('#optimize-modal')) closeOptimizeModal();
  });
  $('#btn-inspector').addEventListener('click', () => toggleInspector());
  $('#btn-inspector-close').addEventListener('click', () => toggleInspector(false));
  scrim.addEventListener('click', () => {
    app.classList.remove('rail-open', 'inspector-open');
    scrim.hidden = true;
    syncInspectorButton();
  });

  $('#btn-orch').addEventListener('click', toggleOrch);
  $('#agent-select').addEventListener('change', (e) => setAgent(e.target.value));
  $('#btn-stop').addEventListener('click', cancelTurn);

  for (const button of $$('#mode-seg button')) {
    button.addEventListener('click', () => setMode(button.dataset.mode));
  }
  $('#btn-model').addEventListener('click', () => openModelPicker(false));
  $('#btn-model-planner').addEventListener('click', () => openModelPicker(false, 'planner'));
  $('#btn-model-executor').addEventListener('click', () => openModelPicker(false, 'executor'));
  for (const button of $$('#picker-target-seg button')) {
    button.addEventListener('click', () => {
      state.pickerTarget = button.dataset.target;
      syncPickerMeta();
      renderModelList();
    });
  }
  for (const button of $$('#effort-row button')) {
    button.addEventListener('click', () => {
      state.effort = button.dataset.effort;
      syncPickerMeta();
    });
  }
  $('#btn-models-refresh').addEventListener('click', () => loadModels());
  $('#model-filter').addEventListener('input', (event) => {
    state.modelFilter = event.target.value;
    renderModelList();
  });
  document.addEventListener('click', (event) => {
    if (!$('#model-picker').contains(event.target)) {
      $('#model-pop').hidden = true;
      $('#btn-model')?.setAttribute('aria-expanded', 'false');
    }
  });

  for (const button of $$('.tabs button')) {
    button.addEventListener('click', () => {
      if (button.dataset.tab === 'context') refreshOptimize();
      openInspectorTab(button.dataset.tab);
    });
  }

  $('#btn-sessions-refresh').addEventListener('click', refreshSessions);
  $('#btn-session-new').addEventListener('click', newSession);
  $('#btn-swarm-refresh').addEventListener('click', () => {
    refreshSwarm();
    if (state.selectedWorker) refreshWorkerDiff(state.selectedWorker).then(renderInspector);
  });
  $('#btn-task-new').addEventListener('click', () => {
    const form = $('#task-form');
    form.hidden = !form.hidden;
    if (!form.hidden) $('#task-id').focus();
  });
  $('#btn-task-cancel').addEventListener('click', () => {
    $('#task-form').hidden = true;
  });
  $('#task-form').addEventListener('submit', (event) => {
    event.preventDefault();
    const id = $('#task-id').value.trim();
    const title = $('#task-title').value.trim();
    if (!id || !title) return toast('Task id and title are required', 'error');
    api
      .taskAdd(id, title)
      .then(async () => {
        $('#task-id').value = '';
        $('#task-title').value = '';
        $('#task-form').hidden = true;
        toast(`Task ${id} added`, 'ok');
        await refreshSwarm();
      })
      .catch(reportError);
  });

  $('#vault-form').addEventListener('submit', (event) => {
    event.preventDefault();
    const provider = $('#vault-provider').value;
    const key = $('#vault-key').value.trim();
    if (!key) return toast('Paste an API key first', 'error');
    $('#btn-vault-save').disabled = true;
    api
      .auth(provider, key)
      .then(async (result) => {
        $('#vault-key').value = '';
        toast(result.message, 'ok');
        await Promise.all([refreshStatus(), loadModels(), refreshSessions()]);
      })
      .catch(reportError)
      .finally(() => {
        $('#btn-vault-save').disabled = false;
      });
  });

  $('#qa-refresh').addEventListener('click', refreshAll);
  $('#qa-optimize').addEventListener('click', () => {
    closeVaultModal();
    showOptimize();
  });
  $('#qa-models').addEventListener('click', () => {
    closeVaultModal();
    openModelPicker(true);
  });
  $('#composer').addEventListener('submit', (event) => {
    event.preventDefault();
    submit();
  });
  input.addEventListener('input', () => {
    autosize();
    updateSlashMenu();
  });
  input.addEventListener('keydown', (event) => {
    if (event.isComposing) return;
    if (!slashMenu.hidden && state.slashMatches.length) {
      if (event.key === 'ArrowDown') {
        event.preventDefault();
        state.slashIndex = (state.slashIndex + 1) % state.slashMatches.length;
        updateSlashMenu();
        return;
      }
      if (event.key === 'ArrowUp') {
        event.preventDefault();
        state.slashIndex = (state.slashIndex - 1 + state.slashMatches.length) % state.slashMatches.length;
        updateSlashMenu();
        return;
      }
      if (event.key === 'Tab' || (event.key === 'Enter' && !event.shiftKey)) {
        event.preventDefault();
        applySlash(state.slashMatches[state.slashIndex]);
        return;
      }
      if (event.key === 'Escape') {
        event.preventDefault();
        slashMenu.hidden = true;
        return;
      }
    }
    if (event.key === 'Enter' && !event.shiftKey) {
      event.preventDefault();
      submit();
    }
  });

  document.addEventListener('keydown', (event) => {
    const meta = event.metaKey || event.ctrlKey;
    if (meta && event.key.toLowerCase() === 'k') {
      event.preventDefault();
      input.focus();
    } else if (meta && event.key.toLowerCase() === 'b') {
      event.preventDefault();
      toggleRail();
    } else if (meta && event.key.toLowerCase() === 'i') {
      event.preventDefault();
      toggleInspector();
    } else if (event.key === 'Escape') {
      if (state.busy) cancelTurn();
      closeVaultModal();
      closeOptimizeModal();
      $('#model-pop').hidden = true;
      slashMenu.hidden = true;
    }
  });

  narrowRail.addEventListener('change', syncLayout);
  narrowInspector.addEventListener('change', syncLayout);
}

// --------------------------------------------------------------------- boot

async function boot() {
  initTheme();
  wire();
  syncLayout();
  showHero();
  renderTitlebar();
  renderSessions();
  renderAgents();
  renderVault();
  renderInspector();
  await refreshStatus();
  await Promise.all([refreshSessions(), refreshSwarm(), loadModels(), refreshOptimize()]);
  setInterval(refreshStatus, 4000);
  setInterval(() => {
    refreshSwarm();
    if (state.selectedWorker && state.tab === 'swarm') {
      refreshWorkerDiff(state.selectedWorker).then(renderInspector);
    }
  }, 2500);
  setInterval(() => {
    if (state.tab === 'context' || !$('#optimize-modal')?.hidden) refreshOptimize();
  }, 12000);
}

boot();
