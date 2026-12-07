'use strict';
// A deterministic ACP v2 agent, for the agent host's bridge (`acp2.js`):
// it speaks v2 only, as the Claude Code adapter does when started with
// CLAUDE_AGENT_ACP_PROTOCOL=v2, so a host test that lives a turn through it
// sees what the host makes of v2, in v1, end to end. Run with
// `node -e "$(cat this)"`.
//
// Prompts it understands (anything else is echoed back as one message):
//   /slow N MS   N chunks, MS apart ("part 0 ", "part 1 ", …)
//   /servers     a message naming each stdio MCP server's command
//   /subagent    a subagent, as v2 runs one: a session of its own,
//                announced, prompted, one tool call and a message on its
//                session, then idle and its reply
// A `session/prompt` is said back as a `user_message`, then answered at once
// with a message id; the turn ends with `state_update` `idle`, as v2 has it.
const readline = require('readline');
let sessions = 0, messages = 0, cancelled = false;
const servers = new Map(); // session id -> its mcpServers
const out = (m) => process.stdout.write(JSON.stringify(Object.assign({ jsonrpc: '2.0' }, m)) + '\n');
const update = (sessionId, u) => out({ method: 'session/update', params: { sessionId, update: u } });
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
const modes = new Map(); // session id -> its current mode
const options = (sid) => [{
  type: 'select', configId: 'mode', name: 'Mode', category: 'mode', currentValue: modes.get(sid) || 'default',
  options: [{ value: 'default', name: 'Default' }, { value: 'plan', name: 'Plan' }],
}];
const say = (sid, text) => update(sid, { sessionUpdate: 'agent_message', messageId: 'a' + (++messages),
  content: [{ type: 'text', text }] });

const turn = async (sid, text) => {
  cancelled = false;
  update(sid, { sessionUpdate: 'state_update', state: 'running' });
  const slow = /^\/slow (\d+) (\d+)$/.exec(text);
  if (slow) {
    const id = 'a' + (++messages);
    for (let i = 0; i < Number(slow[1]) && !cancelled; i++) {
      update(sid, { sessionUpdate: 'agent_message_chunk', messageId: id, content: { type: 'text', text: 'part ' + i + ' ' } });
      await sleep(Number(slow[2]));
    }
  } else if (text === '/subagent') {
    const kid = 'kid-' + (++messages);
    update(sid, { sessionUpdate: 'subagent_update', sessionId: kid, title: 'Count files',
      description: 'general-purpose', capabilities: { cancel: {} }, state: { state: 'running', background: [] } });
    const message = { sessionUpdate: 'session_message', messageId: 'launch-1', senderSessionId: sid,
      recipientSessionId: kid, content: [{ type: 'text', text: 'Count them.' }] };
    update(sid, message);
    update(kid, message);
    update(kid, { sessionUpdate: 'state_update', state: 'running', background: [] });
    update(kid, { sessionUpdate: 'tool_call_update', toolCallId: 'kid-call', name: 'Bash', title: 'ls',
      kind: 'execute', status: 'pending', rawInput: { command: 'ls' }, _meta: { claudeCode: { parentToolUseId: 'launch-1' } } });
    update(kid, { sessionUpdate: 'tool_call_update', toolCallId: 'kid-call', status: 'completed' });
    update(kid, { sessionUpdate: 'agent_message_chunk', messageId: 'kid-said', content: { type: 'text', text: 'Three.' } });
    update(sid, { sessionUpdate: 'subagent_update', sessionId: kid, state: { state: 'idle', stopReason: 'end_turn', background: [] } });
    update(kid, { sessionUpdate: 'state_update', state: 'idle', stopReason: 'end_turn', background: [] });
    update(sid, { sessionUpdate: 'session_message', messageId: 'launch-1:reply', senderSessionId: kid,
      recipientSessionId: sid, content: [{ type: 'text', text: 'Three.' }] });
  } else if (text === '/servers') {
    say(sid, (servers.get(sid) || []).map((s) => s.type + ' ' + s.command).join(', '));
  } else {
    say(sid, 'echo: ' + text);
  }
  update(sid, { sessionUpdate: 'state_update', state: 'idle', stopReason: cancelled ? 'cancelled' : 'end_turn',
    usage: { inputTokens: 1, outputTokens: 2, totalTokens: 3 } });
};

readline.createInterface({ input: process.stdin }).on('line', (l) => {
  let m;
  try { m = JSON.parse(l); } catch (e) { return; }
  const p = m.params || {};
  switch (m.method) {
    case 'initialize':
      if (p.protocolVersion !== 2) {
        out({ id: m.id, error: { code: -32022, message: 'v2 only' } });
        return;
      }
      out({ id: m.id, result: { protocolVersion: 2, info: { name: 'fake2', version: '1' },
        capabilities: { session: { prompt: { image: true } } }, authMethods: [] } });
      return;
    case 'session/new': {
      const sid = 'v2-' + (++sessions);
      servers.set(sid, p.mcpServers || []);
      out({ id: m.id, result: { sessionId: sid, configOptions: options(sid) } });
      return;
    }
    case 'session/resume':
      servers.set(p.sessionId, p.mcpServers || []);
      if (p.replayFrom && p.replayFrom.type === 'start') {
        update(p.sessionId, { sessionUpdate: 'user_message', messageId: 'u0', content: [{ type: 'text', text: 'before' }] });
        say(p.sessionId, 'remembered');
        update(p.sessionId, { sessionUpdate: 'replay_complete' });
      }
      out({ id: m.id, result: { configOptions: options(p.sessionId) } });
      return;
    case 'session/prompt': {
      // Said back before the answer, as the adapter does.
      const mid = 'u' + (++messages);
      update(p.sessionId, { sessionUpdate: 'user_message', messageId: mid, content: p.prompt || [] });
      out({ id: m.id, result: { messageId: mid } });
      const text = ((p.prompt || [])[0] || {}).text || '';
      turn(p.sessionId, text);
      return;
    }
    case 'session/set_config_option':
      if (p.configId === 'mode') modes.set(p.sessionId, p.value);
      out({ id: m.id, result: { configOptions: options(p.sessionId) } });
      return;
    case 'session/cancel':
      cancelled = true;
      return;
    default:
      if (m.id !== undefined && m.method !== undefined) {
        out({ id: m.id, error: { code: -32601, message: 'no ' + m.method } });
      }
  }
});
