'use strict';
// A deterministic ACP agent, for the tests of the agent host and of the
// sessions that attach to it: the same prompt always streams the same
// updates, so a turn lived across a detach can be compared with the same
// turn lived attached. Run with `node -e "$(cat this)"`, or as a file.
//
// Prompts it understands (anything else is echoed back as one chunk):
//   /slow N MS     N chunks, MS apart ("part 0 ", "part 1 ", …)
//   /ask [TITLE]   a permission request (its call titled TITLE, else
//                  "rm -rf build"), then a chunk with the outcome
//   /question      a form elicitation, then a chunk with the answer
//   /read PATH     fs/read_text_file, then a chunk with the result
const readline = require('readline');
let nextId = 1000, sessions = 0, cancelled = false;
const waits = new Map();
const out = (m) => process.stdout.write(JSON.stringify(Object.assign({ jsonrpc: '2.0' }, m)) + '\n');
const update = (sessionId, u) => out({ method: 'session/update', params: { sessionId, update: u } });
const chunk = (sid, text) => update(sid, { sessionUpdate: 'agent_message_chunk', content: { type: 'text', text } });
const ask = (method, params) => new Promise((resolve) => {
  const id = nextId++;
  waits.set(id, resolve);
  out({ id, method, params });
});
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
const said = (r) => JSON.stringify(r.result !== undefined ? r.result : r.error);
const modes = (current) => ({ currentModeId: current, availableModes: [
  { id: 'default', name: 'Default' }, { id: 'plan', name: 'Plan' }] });
const turn = async (id, p) => {
  const sid = p.sessionId;
  const text = (p.prompt || []).filter((b) => b.type === 'text').map((b) => b.text).join(' ').trim();
  const words = text.split(/\s+/);
  cancelled = false;
  if (words[0] === '/slow') {
    const n = Number(words[1]) || 5, ms = Number(words[2]) || 200;
    for (let i = 0; i < n && !cancelled; i++) {
      chunk(sid, 'part ' + i + ' ');
      await sleep(ms);
    }
  } else if (words[0] === '/ask') {
    const title = words.slice(1).join(' ') || 'rm -rf build';
    update(sid, { sessionUpdate: 'tool_call', toolCallId: 't1', title, kind: 'execute', status: 'pending' });
    const r = await ask('session/request_permission', {
      sessionId: sid,
      toolCall: { toolCallId: 't1', title },
      options: [
        { optionId: 'allow', name: 'Allow', kind: 'allow_once' },
        { optionId: 'always', name: 'Always', kind: 'allow_always' },
        { optionId: 'reject', name: 'Reject', kind: 'reject_once' },
      ],
    });
    chunk(sid, 'permission: ' + said(r));
  } else if (words[0] === '/question') {
    const r = await ask('elicitation/create', {
      sessionId: sid, mode: 'form', message: 'Which parser?',
      requestedSchema: { type: 'object', properties: { parser: { type: 'string' } } },
    });
    chunk(sid, 'answer: ' + said(r));
  } else if (words[0] === '/read') {
    const r = await ask('fs/read_text_file', { sessionId: sid, path: words[1] || '/x' });
    chunk(sid, 'read: ' + said(r));
  } else {
    chunk(sid, 'echo: ' + text);
  }
  out({ id, result: { stopReason: cancelled ? 'cancelled' : 'end_turn' } });
};
const rl = readline.createInterface({ input: process.stdin });
rl.on('line', (l) => {
  let m;
  try { m = JSON.parse(l); } catch (e) { return; }
  if (m.method === undefined && m.id !== undefined) {
    const w = waits.get(m.id);
    if (w) { waits.delete(m.id); w(m); }
    return;
  }
  const p = m.params || {};
  switch (m.method) {
    case 'initialize':
      out({ id: m.id, result: { protocolVersion: 1, authMethods: [],
        agentCapabilities: { loadSession: true, sessionCapabilities: { resume: {} } } } });
      break;
    case 'session/new':
      out({ id: m.id, result: { sessionId: 'fake-' + process.pid + '-' + (++sessions), modes: modes('default') } });
      break;
    case 'session/load':
    case 'session/resume':
      out({ id: m.id, result: { modes: modes('default') } });
      break;
    case 'session/set_mode':
      out({ id: m.id, result: {} });
      update(p.sessionId, { sessionUpdate: 'current_mode_update', currentModeId: p.modeId });
      break;
    case 'session/prompt':
      turn(m.id, p);
      break;
    case 'session/cancel':
      cancelled = true;
      break;
    default:
      if (m.id !== undefined) out({ id: m.id, error: { code: -32601, message: 'no ' + m.method } });
  }
});
rl.on('close', () => process.exit(0));
