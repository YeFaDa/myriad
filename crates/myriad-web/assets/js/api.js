// Thin fetch layer over the Myriad web API plus the SSE turn client.

const JSON_HEADERS = { 'Content-Type': 'application/json' };

async function request(path, options = {}) {
  const response = await fetch(path, options);
  const text = await response.text();
  let data = null;
  if (text) {
    try {
      data = JSON.parse(text);
    } catch {
      data = { raw: text };
    }
  }
  if (!response.ok) {
    const message =
      (data && (data.error || data.message)) || `${response.status} ${response.statusText}`;
    const error = new Error(message);
    error.status = response.status;
    error.data = data;
    throw error;
  }
  return data;
}

const post = (path, body) =>
  request(path, {
    method: 'POST',
    headers: JSON_HEADERS,
    body: JSON.stringify(body ?? {}),
  });

export const api = {
  routes: () => request('/api/routes'),
  status: () => request('/api/status'),
  models: () => request('/api/models'),
  orch: (body) => post('/api/orch', body),
  auth: (provider, apiKey) => post('/api/auth', { provider, api_key: apiKey }),
  vaultRemove: (provider) => post('/api/vault/remove', { provider }),

  sessions: () => request('/api/sessions'),
  fork: (nodeId) => post('/api/session/fork', { node_id: nodeId }),
  retryInFork: (before_node) => post('/api/session/fork-clone', { before_node }),
  forkClone: (nodeId = null, title = null) =>
    post('/api/session/fork-clone', { node_id: nodeId, title }),
  revertSession: (body = {}) => post('/api/session/revert', body),
  unrevertSession: () => post('/api/session/unrevert', {}),
  clearSession: () => post('/api/session/clear', {}),
  sessionNew: (workspace = undefined) =>
    post('/api/session/new', workspace === undefined ? {} : { workspace }),
  sessionResume: (sessionId) => post('/api/session/resume', { session_id: sessionId }),
  sessionRename: (sessionId, title) => post('/api/session/rename', { session_id: sessionId, title }),
  sessionDelete: (sessionId) => post('/api/session/delete', { session_id: sessionId }),
  sessionDiff: () => request('/api/session/diff'),
  subagents: () => request('/api/subagents'),
  subagentDetail: (id) => request(`/api/subagents/${encodeURIComponent(id)}`),
  subagentSteer: (id, instruction) =>
    post(`/api/subagents/${encodeURIComponent(id)}/steer`, { instruction }),
  subagentCancel: (id) => post(`/api/subagents/${encodeURIComponent(id)}/cancel`, {}),
  projects: () => request('/api/projects'),
  projectAdd: (path, name = '') => post('/api/projects', name ? { path, name } : { path }),
  projectRename: (id, name) => post('/api/projects/rename', { id, name }),
  projectDelete: (id) => post('/api/projects/delete', { id }),
  fsDirs: (path = '', q = '') => {
    const params = new URLSearchParams();
    if (path) params.set('path', path);
    if (q) params.set('q', q);
    const qs = params.toString();
    return request(`/api/fs/dirs${qs ? `?${qs}` : ''}`);
  },
  chatCancel: () => post('/api/chat/cancel', {}),
  subagentContinue: (id, task) => post('/api/subagent/continue', { id, task }),

  swarmSnapshot: (since = 0) => request(`/api/swarm/snapshot?since=${since}`),
  taskAdd: (id, title, deps = []) => post('/api/swarm/task', { id, title, deps }),
  taskTransition: (id, status) => post(`/api/swarm/task/${encodeURIComponent(id)}/transition`, { status }),
  workerLog: (id, since = 0) =>
    request(`/api/swarm/worker/${encodeURIComponent(id)}/log?since=${since}`),
  workerDiff: (id) => request(`/api/swarm/worker/${encodeURIComponent(id)}/diff`),
  workerAction: (id, action, body = {}) =>
    post(`/api/swarm/worker/${encodeURIComponent(id)}/${action}`, body),

  optimize: () => request('/api/optimize'),
  pin: (index, enabled) => post('/api/compaction/pin', { index, enabled }),
  fold: (start, end, summary) => post('/api/compaction/fold', { start, end, summary }),
  unfold: (foldId) => post('/api/compaction/unfold', { fold_id: foldId }),
};

function dispatchFrame(frame, onEvent) {
  const payload = frame
    .split('\n')
    .filter((line) => line.startsWith('data:'))
    .map((line) => line.slice(5).trim())
    .join('\n');
  if (!payload) return;
  try {
    onEvent(JSON.parse(payload));
  } catch (error) {
    console.warn('skipping malformed SSE frame', payload, error);
  }
}

/**
 * Stream one orchestrator turn.
 *
 * `POST /api/chat/stream` answers with `text/event-stream`; every frame is a
 * single `data: {json TurnEvent}` line. Frames are decoded incrementally so
 * partial TCP reads never split an event, and CRLF boundaries are normalized.
 */
export async function streamTurn(message, onEvent, signal, interrupt = false, images = []) {
  const payload = { message, interrupt };
  if (Array.isArray(images) && images.length) {
    payload.images = images.map((img) => ({ media_type: img.media_type, data: img.data }));
  }
  const response = await fetch('/api/chat/stream', {
    method: 'POST',
    headers: JSON_HEADERS,
    body: JSON.stringify(payload),
    signal,
  });

  if (!response.ok) {
    const text = await response.text();
    let errorMessage = `${response.status} ${response.statusText}`;
    try {
      const data = JSON.parse(text);
      if (data && data.error) errorMessage = data.error;
    } catch {
      /* keep the status line */
    }
    throw new Error(errorMessage);
  }
  if (!response.body) throw new Error('streaming is not supported by this browser');

  const reader = response.body.getReader();
  const decoder = new TextDecoder();
  let buffer = '';
  let pendingCR = false;

  const pushChunk = (rawChunk) => {
    if (!rawChunk) return;
    let chunk = pendingCR ? `\r${rawChunk}` : rawChunk;
    pendingCR = chunk.endsWith('\r');
    if (pendingCR) chunk = chunk.slice(0, -1);
    buffer += chunk.replace(/\r\n/g, '\n').replace(/\r/g, '\n');

    let boundary = buffer.indexOf('\n\n');
    while (boundary >= 0) {
      dispatchFrame(buffer.slice(0, boundary), onEvent);
      buffer = buffer.slice(boundary + 2);
      boundary = buffer.indexOf('\n\n');
    }
  };

  for (;;) {
    const { value, done } = await reader.read();
    if (done) break;
    pushChunk(decoder.decode(value, { stream: true }));
  }

  const flushed = decoder.decode() + (pendingCR ? '\n' : '');
  pendingCR = false;
  pushChunk(flushed);
  if (buffer.trim()) {
    dispatchFrame(buffer, onEvent);
  }
}
