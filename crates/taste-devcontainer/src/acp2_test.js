// The bridge (acp2.js) driven message by message: what a v1 client sends,
// what a v2 agent answers, and what each side is given. Run by
// `channel::tests::the_v2_bridge_translates_both_ways`, after acp2.js.
const assert = require('assert');
const b = acp2.make({ resolve: (c) => (c.startsWith('/') ? c : '/usr/bin/' + c), key: () => 'k1' });
const up = (m) => b.up(m);
const down = (m) => b.down(m);
const upd = (sessionId, update) => ({ jsonrpc: '2.0', method: 'session/update', params: { sessionId, update } });
const only = (list) => { assert.strictEqual(list.length, 1, JSON.stringify(list)); return list[0]; };
const updates = (list) => list.map((m) => m.params.update);

// initialize: v1 out as v2, v2 back as v1.
let m = only(down({ jsonrpc: '2.0', id: 1, method: 'initialize', params: {
  protocolVersion: 1, clientInfo: { name: 'taste-ide', version: '1' },
  clientCapabilities: { fs: { readTextFile: true }, auth: { terminal: true },
    elicitation: { form: {} }, _meta: { terminal_output: true } } } }));
assert.deepStrictEqual(m.params, { protocolVersion: 2, info: { name: 'taste-ide', version: '1' },
  capabilities: { auth: { terminal: true }, elicitation: { form: {} }, _meta: { terminal_output: true } } });
m = only(up({ jsonrpc: '2.0', id: 1, result: { protocolVersion: 2, info: { name: 'claude', version: '0.115.0' },
  capabilities: { session: { prompt: { image: {}, embeddedContext: {} }, mcp: { stdio: {}, http: {} } } },
  authMethods: [{ type: 'terminal', methodId: 'claude-login', name: 'Log in', args: ['--login'],
    env: [{ name: 'A', value: '1' }] }, { type: 'agent', methodId: 'key', name: 'Key' }] } }));
assert.strictEqual(m.result.protocolVersion, 1);
assert.strictEqual(m.result.agentCapabilities.loadSession, true);
assert.deepStrictEqual(m.result.agentCapabilities.promptCapabilities, { image: true, audio: false, embeddedContext: true });
assert.deepStrictEqual(m.result.agentCapabilities.sessionCapabilities, { resume: {} });
assert.deepStrictEqual(m.result.authMethods, [
  { id: 'claude-login', name: 'Log in', args: ['--login'], type: 'terminal', env: { A: '1' } },
  { id: 'key', name: 'Key' }]);
assert.strictEqual(only(down({ jsonrpc: '2.0', id: 2, method: 'authenticate', params: { methodId: 'key' } })).method, 'auth/login');
only(up({ jsonrpc: '2.0', id: 2, result: {} }));

// session/new: the servers absolute and typed; the options, modes, and
// commands as v1 has them.
m = only(down({ jsonrpc: '2.0', id: 3, method: 'session/new', params: { cwd: '/w',
  mcpServers: [{ name: 'ide', command: 'node', args: ['b.js'], env: [] }] } }));
assert.deepStrictEqual(m.params.mcpServers, [{ name: 'ide', command: '/usr/bin/node', args: ['b.js'], env: [], type: 'stdio' }]);
const modeOpt = (current) => ({ configId: 'mode', name: 'Mode', category: 'mode', type: 'select', currentValue: current,
  options: [{ value: 'default', name: 'Default' }, { value: 'plan', name: 'Plan', description: 'Plans first' }] });
let list = up({ jsonrpc: '2.0', id: 3, result: { sessionId: 's1',
  configOptions: [modeOpt('default'), { configId: 'model', name: 'Model', type: 'select', currentValue: 'a',
    options: [{ groupId: 'g', name: 'G', options: [{ value: 'a', name: 'A' }] }] }],
  availableCommands: [{ type: 'command', name: 'review', description: 'Review', input: { type: 'text', hint: 'what' } }] } });
assert.strictEqual(list.length, 2);
assert.strictEqual(list[0].result.sessionId, 's1');
assert.strictEqual(list[0].result.configOptions[0].id, 'mode');
assert.deepStrictEqual(list[0].result.configOptions[1].options, [{ group: 'g', name: 'G', options: [{ value: 'a', name: 'A' }] }]);
assert.deepStrictEqual(list[0].result.modes, { currentModeId: 'default', availableModes: [
  { id: 'default', name: 'Default' }, { id: 'plan', name: 'Plan', description: 'Plans first' }] });
assert.deepStrictEqual(list[1].params.update, { sessionUpdate: 'available_commands_update',
  availableCommands: [{ name: 'review', description: 'Review', input: { hint: 'what' } }] });

// A mode is set through its option, and the change said as v1 says it.
m = only(down({ jsonrpc: '2.0', id: 4, method: 'session/set_mode', params: { sessionId: 's1', modeId: 'plan' } }));
assert.deepStrictEqual(m, { jsonrpc: '2.0', id: 4, method: 'session/set_config_option',
  params: { sessionId: 's1', configId: 'mode', type: 'id', value: 'plan' } });
list = up({ jsonrpc: '2.0', id: 4, result: { configOptions: [modeOpt('plan')] } });
assert.deepStrictEqual(list[0], { jsonrpc: '2.0', id: 4, result: {} });
assert.deepStrictEqual(updates(list.slice(1)).map((u) => u.sessionUpdate), ['config_option_update', 'current_mode_update']);
assert.strictEqual(list[2].params.update.currentModeId, 'plan');
m = only(down({ jsonrpc: '2.0', id: 5, method: 'session/set_config_option', params: { sessionId: 's1', configId: 'fast', value: true } }));
assert.strictEqual(m.params.type, 'boolean');

// A turn: the answer comes at once and is kept; the idle is the v1 answer.
m = only(down({ jsonrpc: '2.0', id: 6, method: 'session/prompt', params: { sessionId: 's1', prompt: [{ type: 'text', text: 'hi' }] } }));
assert.strictEqual(m.params.idempotencyKey, 'k1');
// The prompt said back, as the turn takes it, is the host's already.
assert.deepStrictEqual(up(upd('s1', { sessionUpdate: 'user_message', messageId: 'u1', content: [{ type: 'text', text: 'hi' }] })), []);
assert.deepStrictEqual(up({ jsonrpc: '2.0', id: 6, result: { messageId: 'u1' } }), []);
assert.deepStrictEqual(up(upd('s1', { sessionUpdate: 'state_update', state: 'running', background: [] })), []);
assert.deepStrictEqual(updates(up(upd('s1', { sessionUpdate: 'agent_message_chunk', messageId: 'a1', content: { type: 'text', text: 'yo' } }))),
  [{ sessionUpdate: 'agent_message_chunk', messageId: 'a1', content: { type: 'text', text: 'yo' } }]);
m = only(up(upd('s1', { sessionUpdate: 'state_update', state: 'idle', stopReason: 'end_turn', usage: { totalTokens: 9 },
  background: [{ type: 'terminal', terminalId: 't9' }] })));
assert.deepStrictEqual(m, { jsonrpc: '2.0', id: 6, result: { stopReason: 'end_turn', usage: { totalTokens: 9 } } });
assert.deepStrictEqual(b.state.background.get('s1'), [{ type: 'terminal', terminalId: 't9' }]);
// The idle ahead of the prompt's own answer, and a turn that failed.
down({ jsonrpc: '2.0', id: 7, method: 'session/prompt', params: { sessionId: 's1', prompt: [{ type: 'text', text: 'again' }] } });
assert.strictEqual(only(up(upd('s1', { sessionUpdate: 'state_update', state: 'idle', stopReason: 'cancelled' }))).result.stopReason, 'cancelled');
assert.deepStrictEqual(up({ jsonrpc: '2.0', id: 7, result: { messageId: 'u2' } }), []);
down({ jsonrpc: '2.0', id: 8, method: 'session/prompt', params: { sessionId: 's1', prompt: [{ type: 'text', text: 'fail' }] } });
up({ jsonrpc: '2.0', id: 8, result: { messageId: 'u3' } });
m = only(up(upd('s1', { sessionUpdate: 'state_update', state: 'idle', stopReason: 'error', error: { code: -32000, message: 'auth required' } })));
assert.deepStrictEqual(m, { jsonrpc: '2.0', id: 8, error: { code: -32000, message: 'auth required' } });
// An idle with no prompt waiting (a turn the agent began itself) says nothing.
assert.deepStrictEqual(up(upd('s1', { sessionUpdate: 'state_update', state: 'idle', stopReason: 'end_turn' })), []);

// A Bash call: its terminal speaks before the call does, and is held; the
// call comes as a v1 tool_call with the tool's name in `_meta`; output is
// appended, a snapshot giving only what it adds.
assert.deepStrictEqual(up(upd('s1', { sessionUpdate: 'terminal_update', terminalId: 'c1', command: 'make' })), []);
list = up(upd('s1', { sessionUpdate: 'tool_call_update', toolCallId: 'c1', name: 'Bash', title: 'make', kind: 'execute',
  status: 'in_progress', rawInput: { command: 'make' }, content: [{ type: 'terminal', terminalId: 'c1' }],
  _meta: { claudeCode: { parentToolUseId: null } } }));
let u = updates(list);
assert.strictEqual(u.length, 2);
assert.strictEqual(u[0].sessionUpdate, 'tool_call');
assert.deepStrictEqual(u[0]._meta, { claudeCode: { parentToolUseId: null, toolName: 'Bash' } });
assert.deepStrictEqual(u[1]._meta.terminal_info, { terminal_id: 'c1' });
const b64 = (s) => Buffer.from(s).toString('base64');
u = updates(up(upd('s1', { sessionUpdate: 'terminal_output_chunk', terminalId: 'c1', data: b64('one\r\n') })));
assert.deepStrictEqual(u[0]._meta.terminal_output, { terminal_id: 'c1', data: 'one\n' });
assert.strictEqual(u[0]._meta.terminal_info, undefined);
u = updates(up(upd('s1', { sessionUpdate: 'terminal_update', terminalId: 'c1', output: { data: b64('one\r\ntwo\r\n') },
  exitStatus: { exitCode: 2 } })));
assert.deepStrictEqual(u[0]._meta.terminal_output, { terminal_id: 'c1', data: 'two\n' });
assert.deepStrictEqual(u[0]._meta.terminal_exit, { terminal_id: 'c1', exit_code: 2, signal: null });
// A later update's `_meta` is only what changed; v1 gets all of it.
u = updates(up(upd('s1', { sessionUpdate: 'tool_call_update', toolCallId: 'c1', status: 'failed', _meta: { extra: 1 } })));
assert.deepStrictEqual(u[0], { sessionUpdate: 'tool_call_update', toolCallId: 'c1', status: 'failed',
  _meta: { claudeCode: { parentToolUseId: null, toolName: 'Bash' }, extra: 1 } });
// A command that runs and ends in one report: held, then all of it.
up(upd('s1', { sessionUpdate: 'terminal_update', terminalId: 'c2', output: { data: b64('done\r\n') }, exitStatus: { exitCode: 0 } }));
u = updates(up(upd('s1', { sessionUpdate: 'tool_call_update', toolCallId: 'c2', name: 'Bash', title: 'ls', status: 'completed',
  content: [{ type: 'terminal', terminalId: 'c2' }] })));
assert.strictEqual(u.length, 2);
assert.deepStrictEqual(u[1]._meta.terminal_output, { terminal_id: 'c2', data: 'done\n' });
assert.deepStrictEqual(u[1]._meta.terminal_exit, { terminal_id: 'c2', exit_code: 0, signal: null });
// A command in the background: the agent says it can be stopped, which is
// told once, and the IDE's stop goes down as terminal/cancel.
up(upd('s1', { sessionUpdate: 'tool_call_update', toolCallId: 'c3', name: 'Bash', title: 'sleep 9', status: 'completed',
  content: [{ type: 'terminal', terminalId: 'c3' }] }));
u = updates(up(upd('s1', { sessionUpdate: 'terminal_update', terminalId: 'c3', command: 'sleep 9', capabilities: { cancel: {} } })));
assert.deepStrictEqual(u[0]._meta.tasteTerminalCancel, { terminal_id: 'c3' });
assert.deepStrictEqual(up(upd('s1', { sessionUpdate: 'terminal_update', terminalId: 'c3', capabilities: { cancel: {} } })), []);
u = updates(up(upd('s1', { sessionUpdate: 'terminal_output_chunk', terminalId: 'c3', data: b64('z\r\n') })));
assert.strictEqual(u[0]._meta.tasteTerminalCancel, undefined);
m = only(down({ jsonrpc: '2.0', id: 'k1', method: '_taste/terminal_cancel', params: { sessionId: 's1', terminalId: 'c3' } }));
assert.deepStrictEqual(m, { jsonrpc: '2.0', id: 'k1', method: 'terminal/cancel', params: { sessionId: 's1', terminalId: 'c3' } });
assert.deepStrictEqual(up({ jsonrpc: '2.0', id: 'k1', result: {} }), [{ jsonrpc: '2.0', id: 'k1', result: {} }]);
// One that says so before its call does, and ends before anyone stops it.
up(upd('s1', { sessionUpdate: 'terminal_update', terminalId: 'c4', capabilities: { cancel: {} } }));
u = updates(up(upd('s1', { sessionUpdate: 'tool_call_update', toolCallId: 'c4', name: 'Bash', title: 'x', status: 'completed',
  content: [{ type: 'terminal', terminalId: 'c4' }] })));
assert.deepStrictEqual(u[1]._meta.tasteTerminalCancel, { terminal_id: 'c4' });
u = updates(up(upd('s1', { sessionUpdate: 'terminal_update', terminalId: 'c4', exitStatus: { exitCode: 0 } })));
assert.deepStrictEqual(u[0]._meta.terminal_exit, { terminal_id: 'c4', exit_code: 0, signal: null });

// An edit's diff: v2's change and git patch, as v1's before and after.
u = updates(up(upd('s1', { sessionUpdate: 'tool_call_update', toolCallId: 'e1', name: 'Edit', title: 'Edit a.rs', kind: 'edit',
  status: 'completed', content: [{ type: 'diff', changes: [{ operation: 'modify', path: '/w/a.rs', fileType: 'text' }],
    patch: { format: 'git_patch', text: 'diff --git a/w/a.rs b/w/a.rs\n--- /w/a.rs\n+++ /w/a.rs\n@@ -1,3 +1,3 @@\n fn a() {\n-    1\n+    2\n }\n' } },
  { type: 'session', sessionId: 'x' }] })));
assert.deepStrictEqual(u[0].content, [{ type: 'diff', path: '/w/a.rs', oldText: 'fn a() {\n    1\n}\n', newText: 'fn a() {\n    2\n}\n' }]);

// A permission: v2's subject, as v1's tool call.
m = only(up({ jsonrpc: '2.0', id: 'p1', method: 'session/request_permission', params: { sessionId: 's1', title: 'Run make?',
  subject: { type: 'tool_call', toolCall: { toolCallId: 'c1', rawInput: { command: 'make' } } },
  options: [{ optionId: 'allow', name: 'Allow', kind: 'allow_once' }] } }));
assert.deepStrictEqual(m.params.toolCall, { toolCallId: 'c1', title: 'make', rawInput: { command: 'make' },
  _meta: { claudeCode: { parentToolUseId: null, toolName: 'Bash' }, extra: 1 } });
assert.deepStrictEqual(m.params.options, [{ optionId: 'allow', name: 'Allow', kind: 'allow_once' }]);
// Its answer goes back as it is.
assert.deepStrictEqual(down({ jsonrpc: '2.0', id: 'p1', result: { outcome: { outcome: 'selected', optionId: 'allow' } } }),
  [{ jsonrpc: '2.0', id: 'p1', result: { outcome: { outcome: 'selected', optionId: 'allow' } } }]);

// A load is a resume that replays; the replay's messages come as chunks,
// its markers go unsaid, and the answer has no session id.
m = only(down({ jsonrpc: '2.0', id: 9, method: 'session/load', params: { sessionId: 's1', cwd: '/w', mcpServers: [] } }));
assert.deepStrictEqual(m, { jsonrpc: '2.0', id: 9, method: 'session/resume', params: { sessionId: 's1', cwd: '/w', mcpServers: [], replayFrom: { type: 'start' } } });
assert.deepStrictEqual(up(upd('s1', { sessionUpdate: 'user_message', messageId: 'u1', content: [] })), []);
u = updates(up(upd('s1', { sessionUpdate: 'user_message', messageId: 'u1', content: [{ type: 'text', text: 'hi' }] })));
assert.deepStrictEqual(u, [{ sessionUpdate: 'user_message_chunk', messageId: 'u1', content: { type: 'text', text: 'hi' } }]);
assert.deepStrictEqual(up(upd('s1', { sessionUpdate: 'replay_complete' })), []);
m = only(up({ jsonrpc: '2.0', id: 9, result: { configOptions: [modeOpt('plan')] } }));
assert.strictEqual(m.result.sessionId, undefined);
assert.strictEqual(m.result.modes.currentModeId, 'plan');
m = only(down({ jsonrpc: '2.0', id: 10, method: 'session/resume', params: { sessionId: 's1', cwd: '/w' } }));
assert.strictEqual(m.params.replayFrom, undefined);

// Compaction, as the tool call v1 draws it as.
u = updates(up(upd('s1', { sessionUpdate: 'compaction_update', compactionId: 'k9', status: 'in_progress' })));
assert.deepStrictEqual(u[0], { sessionUpdate: 'tool_call', toolCallId: 'k9', title: 'Compact conversation', kind: 'think',
  status: 'in_progress', _meta: { claudeCode: { toolName: 'compact' } } });
u = updates(up(upd('s1', { sessionUpdate: 'compaction_update', compactionId: 'k9', status: 'completed' })));
assert.strictEqual(u[0].sessionUpdate, 'tool_call_update');
assert.strictEqual(u[0].status, 'completed');

// The checklist, and its removal.
u = updates(up(upd('s1', { sessionUpdate: 'plan_update', plan: { type: 'items', planId: 'todo',
  entries: [{ content: 'a', priority: 'high', status: 'pending' }] } })));
assert.deepStrictEqual(u, [{ sessionUpdate: 'plan', entries: [{ content: 'a', priority: 'high', status: 'pending' }] }]);
assert.deepStrictEqual(updates(up(upd('s1', { sessionUpdate: 'plan_removed', planId: 'todo' }))), [{ sessionUpdate: 'plan', entries: [] }]);
// What v1 has no word for is not sent.
assert.deepStrictEqual(up(upd('s1', { sessionUpdate: 'notice', text: 'x' })), []);

// A subagent, a session of its own on v2, as v1's one session has it: its
// prompt the launching call, its own calls under it, and what only v2 says
// on the launch as tasteSubagent. The shapes are the pinned adapter's own,
// as a live turn with a foreground and a background subagent sent them.
assert.deepStrictEqual(up(upd('s1', { sessionUpdate: 'subagent_update', sessionId: 'c1', title: 'Count files',
  description: 'general-purpose', capabilities: { cancel: {} }, state: { state: 'running', background: [] } })), []);
assert.deepStrictEqual(up(upd('c1', { sessionUpdate: 'state_update', state: 'running', background: [] })), []);
const prompt = (session, to, id, text) => upd(session, { sessionUpdate: 'session_message', messageId: id,
  senderSessionId: 's1', recipientSessionId: to, content: [{ type: 'text', text }] });
u = updates(up(prompt('s1', 'c1', 'L1', 'Count them.')));
assert.deepStrictEqual(u, [{ sessionUpdate: 'tool_call', toolCallId: 'L1', title: 'Count files', kind: 'think',
  status: 'in_progress', rawInput: { description: 'Count files', subagent_type: 'general-purpose', prompt: 'Count them.' },
  content: [], _meta: { claudeCode: { toolName: 'Agent' }, tasteSubagent: { session: 'c1', state: 'running' } } }]);
// The subagent's own view of its prompt is not the client's.
assert.deepStrictEqual(up(prompt('c1', 'c1', 'L1', 'Count them.')), []);
u = updates(up(upd('c1', { sessionUpdate: 'config_option_update', configOptions: [{ configId: 'model', name: 'Model',
  category: 'model', type: 'select', currentValue: 'haiku', options: [{ value: 'haiku', name: 'Haiku 5.5' }] }] })));
assert.strictEqual(u[0].toolCallId, 'L1');
assert.strictEqual(u[0]._meta.tasteSubagent.model, 'Haiku 5.5');
// Its calls are the root session's, stamped with the launch, on every
// update, though v2 names the parent only on the first.
list = up(upd('c1', { sessionUpdate: 'tool_call_update', toolCallId: 'T1', name: 'Bash', status: 'pending',
  title: 'ls', kind: 'execute', rawInput: { command: 'ls' }, _meta: { claudeCode: { parentToolUseId: 'L1' } } }));
assert.strictEqual(only(list).params.sessionId, 's1');
assert.strictEqual(list[0].params.update._meta.claudeCode.parentToolUseId, 'L1');
list = up(upd('c1', { sessionUpdate: 'tool_call_update', toolCallId: 'T1', status: 'completed',
  _meta: { claudeCode: { toolName: 'Bash' } } }));
assert.strictEqual(only(list).params.sessionId, 's1');
assert.strictEqual(list[0].params.update._meta.claudeCode.parentToolUseId, 'L1');
// Its prose is not v1's, but its last message is kept for its end.
assert.deepStrictEqual(up(upd('c1', { sessionUpdate: 'agent_message_chunk', messageId: 'w1',
  content: { type: 'text', text: 'There are 3' } })), []);
up(upd('c1', { sessionUpdate: 'agent_message_chunk', messageId: 'w1', content: { type: 'text', text: ' files.' } }));
u = updates(up(upd('s1', { sessionUpdate: 'subagent_update', sessionId: 'c1',
  state: { state: 'idle', stopReason: 'end_turn', background: [] } })));
assert.strictEqual(u[0].status, 'completed');
assert.deepStrictEqual(u[0]._meta.tasteSubagent, { session: 'c1', state: 'idle', stopReason: 'end_turn',
  model: 'Haiku 5.5', lastMessage: 'There are 3 files.' });
u = updates(up(upd('s1', { sessionUpdate: 'session_message', messageId: 'L1:reply', senderSessionId: 'c1',
  recipientSessionId: 's1', content: [{ type: 'text', text: 'There are 3 files.' }] })));
assert.deepStrictEqual(u[0].content, [{ type: 'content', content: { type: 'text', text: 'There are 3 files.' } }]);

// A background one: its launch done once the parent lists it, its end
// said all the same, and a command of its stopped in its own session.
up(upd('s1', { sessionUpdate: 'subagent_update', sessionId: 'c2', title: 'Read notes', description: 'general-purpose',
  state: { state: 'running', background: [] } }));
up(prompt('s1', 'c2', 'L2', 'Read it.'));
u = updates(up(upd('s1', { sessionUpdate: 'state_update', state: 'running', background: [{ type: 'subagent', sessionId: 'c2' }] })));
assert.strictEqual(u[0].toolCallId, 'L2');
assert.strictEqual(u[0].status, 'completed');
assert.strictEqual(u[0].rawInput.run_in_background, true);
up(upd('c2', { sessionUpdate: 'terminal_update', terminalId: 'T2', command: 'sleep 9' }));
assert.deepStrictEqual(only(down({ jsonrpc: '2.0', id: 40, method: '_taste/terminal_cancel',
  params: { sessionId: 's1', terminalId: 'T2' } })).params, { sessionId: 'c2', terminalId: 'T2' });
// A permission it asks for is asked in the root session.
m = only(up({ jsonrpc: '2.0', id: 41, method: 'session/request_permission', params: { sessionId: 'c2',
  subject: { type: 'tool_call', toolCall: { toolCallId: 'T2', title: 'sleep 9' } }, options: [] } }));
assert.strictEqual(m.params.sessionId, 's1');
u = updates(up(upd('s1', { sessionUpdate: 'subagent_update', sessionId: 'c2',
  state: { state: 'idle', stopReason: 'error', error: { code: -32603, message: 'it broke' }, background: [] } })));
assert.strictEqual(u[0].status, 'completed');
assert.strictEqual(u[0]._meta.tasteSubagent.stopReason, 'error');
assert.strictEqual(u[0]._meta.tasteSubagent.error, 'it broke');
// A report handed back, and a later message to it, as v1's SendMessage.
u = updates(up(upd('s1', { sessionUpdate: 'session_message', messageId: 'H1', senderSessionId: 'c2',
  recipientSessionId: 's1', content: [{ type: 'text', text: 'Partial findings.' }] })));
assert.strictEqual(u[0]._meta.tasteSubagent.report, 'Partial findings.');
u = updates(up(prompt('s1', 'c2', 'M1', 'Try again.')));
assert.strictEqual(u[0].toolCallId, 'M1');
assert.strictEqual(u[0]._meta.claudeCode.toolName, 'SendMessage');
// A foreground one stopped ends as a failed launch, said as stopped.
up(upd('s1', { sessionUpdate: 'subagent_update', sessionId: 'c3', title: 'Slow', state: { state: 'running' } }));
up(prompt('s1', 'c3', 'L3', 'Wait.'));
u = updates(up(upd('s1', { sessionUpdate: 'subagent_update', sessionId: 'c3', state: { state: 'idle', stopReason: 'cancelled' } })));
assert.strictEqual(u[0].status, 'failed');
assert.strictEqual(u[0]._meta.tasteSubagent.stopReason, 'cancelled');

// An agent that answers initialize in v1 is passed through from then on.
const v1 = acp2.make();
v1.down({ jsonrpc: '2.0', id: 1, method: 'initialize', params: { protocolVersion: 1, clientCapabilities: {} } });
const r1 = { jsonrpc: '2.0', id: 1, result: { protocolVersion: 1, agentCapabilities: { loadSession: true } } };
assert.deepStrictEqual(v1.up(r1), [r1]);
const n1 = { jsonrpc: '2.0', id: 2, method: 'session/load', params: { sessionId: 's', cwd: '/w', mcpServers: [] } };
assert.deepStrictEqual(v1.down(n1), [n1]);
console.log('ok');
