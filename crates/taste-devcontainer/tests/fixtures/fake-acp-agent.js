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
//   /subagent      a background subagent launched, then its beginning and
//                  its end as Claude Code's adapter passes them on
//   /model         a request to the model API at $ANTHROPIC_BASE_URL with
//                  $ANTHROPIC_AUTH_TOKEN, then a chunk with what came back
//   /mcp TOOL      a call of TOOL on the session's MCP server, then a chunk
//                  with its result
//   /script A; B   each of the above in turn, in one turn ("slow 3 100;
//                  model; ask rm -rf build")
const readline = require('readline');
let nextId = 1000, sessions = 0, cancelled = false;
const waits = new Map();
const servers = new Map(); // session id -> its mcpServers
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
const model = () => new Promise((resolve) => {
  const http = require('http');
  const base = process.env.ANTHROPIC_BASE_URL || 'http://127.0.0.1:9';
  const body = JSON.stringify({ model: 'test', max_tokens: 1, messages: [{ role: 'user', content: 'hi' }] });
  const req = http.request(base + '/v1/messages', { method: 'POST', headers: {
    'content-type': 'application/json', 'content-length': Buffer.byteLength(body),
    authorization: 'Bearer ' + (process.env.ANTHROPIC_AUTH_TOKEN || '') } }, (res) => {
    let got = '';
    res.on('data', (d) => { got += d; });
    res.on('end', () => resolve(res.statusCode + ' ' + got));
  });
  req.on('error', (e) => resolve('error ' + e.message));
  req.end(body);
});
const mcp = (sid, tool) => new Promise((resolve) => {
  const server = (servers.get(sid) || [])[0];
  if (!server) { resolve('no MCP server'); return; }
  const cp = require('child_process');
  const env = Object.assign({}, process.env);
  for (const e of server.env || []) env[e.name] = e.value;
  const child = cp.spawn(server.command, server.args || [], { env, stdio: ['pipe', 'pipe', 'inherit'] });
  const lines = readline.createInterface({ input: child.stdout });
  const send = (m) => child.stdin.write(JSON.stringify(Object.assign({ jsonrpc: '2.0' }, m)) + '\n');
  lines.on('line', (l) => {
    let m;
    try { m = JSON.parse(l); } catch (e) { return; }
    if (m.id === 1) {
      send({ method: 'notifications/initialized' });
      send({ id: 2, method: 'tools/call', params: { name: tool, arguments: {} } });
    } else if (m.id === 2) {
      resolve(JSON.stringify(m.result !== undefined ? m.result : m.error));
      child.kill();
    }
  });
  child.on('error', (e) => resolve('error ' + e.message));
  send({ id: 1, method: 'initialize', params: { protocolVersion: '2025-06-18', capabilities: {},
    clientInfo: { name: 'fake', version: '1' } } });
});
const step = async (sid, text) => {
  const words = text.trim().split(/\s+/);
  if (words[0] === 'model' || words[0] === '/model') {
    chunk(sid, 'model: ' + await model());
    return true;
  }
  if (words[0] === 'mcp' || words[0] === '/mcp') {
    chunk(sid, 'mcp: ' + await mcp(sid, words[1] || 'tools/list'));
    return true;
  }
  return false;
};
const turn = async (id, p) => {
  const sid = p.sessionId;
  const text = (p.prompt || []).filter((b) => b.type === 'text').map((b) => b.text).join(' ').trim();
  cancelled = false;
  if (text.startsWith('/script ')) {
    for (const one of text.slice(8).split(';')) {
      if (cancelled) break;
      await act(sid, '/' + one.trim());
    }
  } else {
    await act(sid, text);
  }
  out({ id, result: { stopReason: cancelled ? 'cancelled' : 'end_turn' } });
};
const act = async (sid, text) => {
  const words = text.split(/\s+/);
  if (await step(sid, text)) {
    return;
  } else if (words[0] === '/slow') {
    const n = Number(words[1]) || 5, ms = Number(words[2]) || 200;
    for (let i = 0; i < n && !cancelled; i++) {
      chunk(sid, 'part ' + i + ' ');
      await sleep(ms);
    }
  } else if (words[0] === '/subagent') {
    const said = (message) => out({ method: '_claude/sdkMessage', params: { sessionId: sid,
      message: Object.assign({ type: 'system', task_id: 'a1', run_id: 'r1', tool_use_id: 'L1' }, message) } });
    update(sid, { sessionUpdate: 'tool_call', toolCallId: 'L1', name: 'Agent', title: 'Slow check',
      kind: 'think', status: 'completed', rawInput: { description: 'Slow check', run_in_background: true } });
    said({ subtype: 'task_started', task_type: 'local_agent', is_backgrounded: true });
    said({ subtype: 'task_notification', status: 'completed', summary: 'Done.', summary_is_report: true,
      usage: { duration_ms: 1500, total_tokens: 120, tool_uses: 2 } });
    chunk(sid, 'launched');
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
    case 'session/new': {
      const sessionId = 'fake-' + process.pid + '-' + (++sessions);
      servers.set(sessionId, p.mcpServers || []);
      out({ id: m.id, result: { sessionId, modes: modes('default') } });
      break;
    }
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
