// ACP v2 behind a v1 face: the agent host's bridge for an agent started
// with CLAUDE_AGENT_ACP_PROTOCOL=v2 (docs/spikes/acp-v2.md).
//
// The host speaks v2 to the agent and v1 to everything else — its journal,
// the IDE that attaches, the keeper — so nothing downstream of it learns a
// second protocol. `down` turns what a v1 client sends into what a v2 agent
// takes; `up` turns what the agent sends into what a v1 client takes, as
// zero or more messages. Both keep the state a translation needs: which
// request an answer belongs to, each tool call's fields and `_meta`, each
// terminal's tool call and the output already given, each session's mode
// option, and the prompts waiting on their turn's end.
//
// The adapter's own v2 core is the other half of this and the reference for
// it: `dist/v2/{update-translator,session-update,tool-call,tool-call-meta,
// terminal,permissions,session-requests,initialize}.js` in
// @agentclientprotocol/claude-agent-acp, which build v2 from v1. Here is
// the inverse.
//
// A turn ends when the agent says `state_update` `idle`, not when its
// `session/prompt` is answered, which v2 does at once with a message id: the
// v1 answer, `{stopReason, usage, _meta}`, is made from the idle, so the
// host's own turn tracking, which waits on the answer, holds as it is.
const acp2 = (() => {
  const own = (o, k) => o != null && Object.prototype.hasOwnProperty.call(o, k);
  const obj = (o) => o !== null && typeof o === 'object' && !Array.isArray(o);
  const idOf = (id) => typeof id + ':' + String(id);
  // A message's words, which is how its echo is known (`user_message`).
  const words = (content) => (Array.isArray(content) ? content : [])
    .filter((c) => obj(c) && c.type === 'text').map((c) => c.text).join('');
  const note = (sessionId, update) => ({ jsonrpc: '2.0', method: 'session/update', params: { sessionId, update } });
  // The adapter turned each lone \n into \r\n for a terminal; v1 text is
  // what the command printed.
  const text = (data) => Buffer.from(String(data || ''), 'base64').toString('utf8').replace(/\r\n/g, '\n');
  const TOOL_FIELDS = ['name', 'title', 'kind', 'status', 'content', 'locations', 'rawInput', 'rawOutput'];
  const V1_STATUS = { pending: 'pending', in_progress: 'in_progress', completed: 'completed', failed: 'failed', cancelled: 'failed' };
  // What the IDE's v1 client draws or keeps, passed as they are; anything
  // else v2 says that v1 has no word for is not sent.
  const SAME = new Set(['user_message_chunk', 'agent_message_chunk', 'agent_thought_chunk',
    'session_info_update', 'usage_update']);

  const v1Commands = (commands) => (commands || []).map((c) => {
    const { type, input, ...rest } = c;
    if (!obj(input)) return rest;
    const { type: inputType, ...hint } = input;
    return { ...rest, input: hint };
  });
  const v1Options = (options) => (options || []).map((o) => {
    const { configId, ...rest } = o;
    const out = { id: configId, ...rest };
    if (Array.isArray(rest.options) && rest.options.some((x) => own(x, 'groupId'))) {
      out.options = rest.options.map(({ groupId, ...g }) => ({ ...g, group: groupId }));
    }
    return out;
  });
  // A session's modes, as v1 has them, from the option v2 keeps them in.
  const modeOption = (options) => (options || []).find((o) => o.category === 'mode' && o.type === 'select');
  const v1Modes = (option) => {
    if (!option) return undefined;
    const flat = [];
    for (const o of option.options || []) {
      if (Array.isArray(o.options)) flat.push(...o.options); else flat.push(o);
    }
    return {
      currentModeId: option.currentValue,
      availableModes: flat.map((o) => ({ id: o.value, name: o.name,
        ...(o.description != null ? { description: o.description } : {}) })),
    };
  };
  const v1AuthMethods = (methods) => (methods || []).map((m) => {
    const { methodId, type, env, ...rest } = m;
    const out = { id: methodId, ...rest };
    if (type === 'terminal') {
      out.type = 'terminal';
      if (Array.isArray(env)) out.env = Object.fromEntries(env.map((e) => [e.name, e.value]));
    }
    return out;
  });
  // A git patch's files, each as the text its hunks had before and after:
  // context and removed lines, context and added lines. Not the whole file,
  // which v2 does not send, but the same change drawn the same way.
  const patchFiles = (patch) => {
    const files = [];
    let cur = null;
    for (const line of String(patch || '').split('\n')) {
      if (line.startsWith('diff --git ')) { cur = null; continue; }
      if (line.startsWith('--- ')) { cur = { from: line.slice(4), to: '', old: [], neu: [], hunk: false }; files.push(cur); continue; }
      if (!cur) continue;
      if (line.startsWith('+++ ') && !cur.hunk) { cur.to = line.slice(4); continue; }
      if (line.startsWith('@@')) { cur.hunk = true; continue; }
      if (!cur.hunk) continue;
      // Each line keeps its newline, unless git says the file has none.
      if (line.startsWith(' ')) { cur.old.push(line.slice(1) + '\n'); cur.neu.push(line.slice(1) + '\n'); cur.last = 'both'; }
      else if (line.startsWith('-')) { cur.old.push(line.slice(1) + '\n'); cur.last = 'old'; }
      else if (line.startsWith('+')) { cur.neu.push(line.slice(1) + '\n'); cur.last = 'neu'; }
      else if (line.startsWith('\\')) {
        for (const side of cur.last === 'both' ? ['old', 'neu'] : cur.last ? [cur.last] : []) {
          const n = cur[side].length - 1;
          if (n >= 0) cur[side][n] = cur[side][n].replace(/\n$/, '');
        }
      }
    }
    return files;
  };
  const strip = (p) => String(p).replace(/^[ab]\//, '').replace(/\t.*$/, '');
  const v1Diffs = (item) => {
    const files = item.patch && item.patch.text ? patchFiles(item.patch.text) : [];
    const out = [];
    for (const change of item.changes || []) {
      const path = change.path;
      const file = files.find((f) => {
        const name = strip(f.to === '/dev/null' ? f.from : f.to);
        return name === path || path.endsWith('/' + name) || name.endsWith(path);
      });
      if (file) {
        out.push({ type: 'diff', path,
          oldText: change.operation === 'add' ? null : file.old.join(''),
          newText: change.operation === 'delete' ? '' : file.neu.join('') });
      } else if (change.operation === 'add') {
        out.push({ type: 'diff', path, oldText: null, newText: '' });
      }
    }
    return out;
  };

  const make = (opts) => {
    const o = opts || {};
    // A stdio MCP server's command, absolute as v2 requires (`resolve`, the
    // host's PATH lookup; the identity where it has none).
    const resolve = o.resolve || ((command) => command);
    const key = o.key || (() => Date.now().toString(36) + Math.random().toString(36).slice(2));
    const st = {
      on: true,
      reqs: new Map(),
      prompts: new Map(),
      calls: new Map(),
      terms: new Map(),
      modes: new Map(),
      plans: new Map(),
      background: new Map(),
      // Subagents, each a session of its own on v2, by that session's id.
      kids: new Map(),
      // A subagent's terminal, by its id: the session to stop it in.
      kidTerms: new Map(),
    };
    const call = (session, id) => st.calls.get(session + ' ' + id);
    // A terminal: its tool call once one names it, the output already
    // given, and what it said before any did — the adapter sends a
    // terminal's update ahead of the tool call that carries it.
    const term = (session, id) => {
      const k = session + ' ' + id;
      let t = st.terms.get(k);
      if (!t) {
        t = { call: null, sent: '', told: false, early: [] };
        st.terms.set(k, t);
        if (st.terms.size > 4096) st.terms.delete(st.terms.keys().next().value);
      }
      return t;
    };
    const v2Servers = (servers) => (servers || []).map((s) => {
      if (!obj(s) || (s.type && s.type !== 'stdio')) return s;
      return { ...s, type: 'stdio', command: resolve(s.command) };
    });

    // --- client → agent ---------------------------------------------------
    const request = (m) => {
      const p = m.params || {};
      const as = (method, params) => ({ jsonrpc: '2.0', id: m.id, method, params });
      switch (m.method) {
        case 'initialize': {
          const caps = p.clientCapabilities || {};
          return as('initialize', {
            protocolVersion: 2,
            info: p.clientInfo || { name: 'taste-ide', version: '0' },
            capabilities: {
              ...(caps.auth ? { auth: caps.auth } : {}),
              ...(caps.elicitation ? { elicitation: caps.elicitation } : {}),
              ...(caps._meta ? { _meta: caps._meta } : {}),
            },
            ...(p._meta ? { _meta: p._meta } : {}),
          });
        }
        case 'authenticate':
          return as('auth/login', { methodId: p.methodId, ...(p._meta ? { _meta: p._meta } : {}) });
        case 'session/new':
          return as('session/new', { ...p, mcpServers: v2Servers(p.mcpServers) });
        // A load replays the conversation; a v1 resume does not. Both are
        // v2's resume, told whether to replay.
        case 'session/load':
          return as('session/resume', { ...p, mcpServers: v2Servers(p.mcpServers), replayFrom: { type: 'start' } });
        case 'session/resume':
          return as('session/resume', { ...p, mcpServers: v2Servers(p.mcpServers) });
        case 'session/prompt': {
          const queue = st.prompts.get(p.sessionId) || [];
          queue.push({ id: m.id, ended: false, answered: false, said: words(p.prompt), echoed: false });
          st.prompts.set(p.sessionId, queue);
          return as('session/prompt', { ...p, idempotencyKey: key() });
        }
        case 'session/set_mode': {
          const option = st.modes.get(p.sessionId);
          return as('session/set_config_option', { sessionId: p.sessionId,
            configId: option ? option.configId : 'mode', type: 'id', value: p.modeId });
        }
        case '_taste/terminal_cancel':
          // A subagent's command is stopped in the subagent's session.
          return as('terminal/cancel', { sessionId: st.kidTerms.get(p.terminalId) || p.sessionId,
            terminalId: p.terminalId });
        case 'session/set_config_option':
          return as('session/set_config_option', { ...p,
            type: p.type || (typeof p.value === 'boolean' ? 'boolean' : 'id') });
        default:
          return m;
      }
    };
    const down = (m) => {
      if (!st.on || !obj(m)) return [m];
      if (m.method !== undefined && m.id !== undefined && m.id !== null) {
        st.reqs.set(idOf(m.id), { method: m.method, params: m.params || {} });
        return [request(m)];
      }
      return [m];
    };

    // --- agent → client ---------------------------------------------------
    const learnOptions = (session, options) => {
      const option = modeOption(options);
      const before = st.modes.get(session);
      if (option) st.modes.set(session, option);
      return option && (!before || before.currentValue !== option.currentValue) ? option : null;
    };
    const commandsNote = (session, r) => (Array.isArray(r.availableCommands) && r.availableCommands.length
      ? [note(session, { sessionUpdate: 'available_commands_update', availableCommands: v1Commands(r.availableCommands) })]
      : []);
    const sessionResult = (session, r) => {
      const res = obj(r) ? r : {};
      learnOptions(session, res.configOptions);
      const modes = v1Modes(modeOption(res.configOptions));
      return {
        ...(own(res, 'sessionId') ? { sessionId: res.sessionId } : {}),
        configOptions: v1Options(res.configOptions),
        ...(modes ? { modes } : {}),
        ...(res._meta ? { _meta: res._meta } : {}),
      };
    };
    const response = (m) => {
      const r = st.reqs.get(idOf(m.id));
      if (!r) return [m];
      st.reqs.delete(idOf(m.id));
      const answer = (result) => ({ jsonrpc: '2.0', id: m.id, result });
      if (m.error !== undefined && r.method !== 'session/prompt') return [m];
      switch (r.method) {
        case 'initialize': {
          const res = m.result || {};
          // An agent that answers v1 is spoken to in v1 from here on.
          if (res.protocolVersion !== 2) { st.on = false; return [m]; }
          const session = (res.capabilities && res.capabilities.session) || {};
          const prompt = session.prompt || {};
          const mcp = session.mcp || {};
          return [answer({
            protocolVersion: 1,
            ...(res.info ? { agentInfo: res.info } : {}),
            agentCapabilities: {
              loadSession: true,
              promptCapabilities: { image: !!prompt.image, audio: !!prompt.audio, embeddedContext: !!prompt.embeddedContext },
              mcpCapabilities: { http: !!mcp.http, sse: false },
              sessionCapabilities: { resume: {} },
              ...(res.capabilities && res.capabilities._meta ? { _meta: res.capabilities._meta } : {}),
            },
            authMethods: v1AuthMethods(res.authMethods),
            ...(res._meta ? { _meta: res._meta } : {}),
          })];
        }
        case 'session/new': {
          const res = m.result || {};
          return [answer(sessionResult(res.sessionId, res)), ...commandsNote(res.sessionId, res)];
        }
        case 'session/load':
        case 'session/resume': {
          const session = r.params.sessionId;
          const { sessionId, ...result } = sessionResult(session, m.result);
          return [answer(result), ...commandsNote(session, m.result || {})];
        }
        case 'session/prompt': {
          const queue = st.prompts.get(r.params.sessionId) || [];
          const p = queue.find((x) => x.id === m.id);
          if (!p) return m.error !== undefined ? [m] : [];
          if (m.error !== undefined) {
            queue.splice(queue.indexOf(p), 1);
            return p.ended ? [] : [m];
          }
          p.answered = true;
          if (p.ended) queue.splice(queue.indexOf(p), 1);
          return [];
        }
        case 'session/set_mode': {
          const options = (m.result && m.result.configOptions) || [];
          const changed = learnOptions(r.params.sessionId, options);
          return [answer({}),
            note(r.params.sessionId, { sessionUpdate: 'config_option_update', configOptions: v1Options(options) }),
            ...(changed ? [note(r.params.sessionId, { sessionUpdate: 'current_mode_update', currentModeId: changed.currentValue })] : [])];
        }
        case 'session/set_config_option': {
          const options = (m.result && m.result.configOptions) || [];
          const changed = learnOptions(r.params.sessionId, options);
          return [answer({ configOptions: v1Options(options) }),
            ...(changed ? [note(r.params.sessionId, { sessionUpdate: 'current_mode_update', currentModeId: changed.currentValue })] : [])];
        }
        default:
          return [m];
      }
    };

    // The turn's end, as the v1 answer to the prompt it began with.
    const idle = (session, u) => {
      const queue = st.prompts.get(session) || [];
      const p = queue.find((x) => !x.ended);
      if (!p) return [];
      p.ended = true;
      if (p.answered) queue.splice(queue.indexOf(p), 1);
      if (u.stopReason === 'error') {
        const e = obj(u.error) ? u.error : {};
        return [{ jsonrpc: '2.0', id: p.id, error: { code: typeof e.code === 'number' ? e.code : -32603,
          message: e.message || 'the turn failed', ...(own(e, 'data') ? { data: e.data } : {}) } }];
      }
      return [{ jsonrpc: '2.0', id: p.id, result: { stopReason: u.stopReason || 'end_turn',
        ...(u.usage ? { usage: u.usage } : {}), ...(u._meta ? { _meta: u._meta } : {}) } }];
    };

    const v1Content = (session, toolCallId, items) => {
      const out = [];
      for (const item of items || []) {
        if (!obj(item)) continue;
        if (item.type === 'content') out.push(item);
        else if (item.type === 'terminal') {
          out.push(item);
          const t = term(session, item.terminalId);
          if (!t.call) t.call = toolCallId;
        } else if (item.type === 'diff') out.push(...(own(item, 'changes') ? v1Diffs(item) : [item]));
      }
      return out;
    };
    const metaOf = (c) => {
      const meta = { ...c.meta };
      if (c.name) meta.claudeCode = { ...(obj(meta.claudeCode) ? meta.claudeCode : {}), toolName: c.name };
      return meta;
    };
    // A v2 tool call update is an upsert whose `_meta` says only what
    // changed; v1 has a `tool_call` the first time and updates after, each
    // with the whole `_meta`.
    const toolCall = (session, u) => {
      const k = session + ' ' + u.toolCallId;
      const restart = TOOL_FIELDS.every((f) => own(u, f)) && TOOL_FIELDS.some((f) => u[f] === null);
      let c = st.calls.get(k);
      const starts = !c || restart;
      if (starts) { c = { meta: {}, name: null, title: '', content: [] }; st.calls.set(k, c); }
      for (const [name, value] of Object.entries(obj(u._meta) ? u._meta : {})) {
        if (value === null) delete c.meta[name]; else c.meta[name] = value;
      }
      if (u.name != null) c.name = u.name;
      if (u.title != null) c.title = u.title;
      const fields = {};
      for (const f of ['title', 'kind', 'status', 'locations', 'rawInput', 'rawOutput']) {
        if (own(u, f) && u[f] !== null) fields[f] = u[f];
      }
      if (u.content != null) { c.content = v1Content(session, u.toolCallId, u.content); fields.content = c.content; }
      if (st.calls.size > 4096) st.calls.delete(st.calls.keys().next().value);
      const out = [starts
        ? note(session, { sessionUpdate: 'tool_call', toolCallId: u.toolCallId, ...fields,
          title: c.title, content: c.content, _meta: metaOf(c) })
        : note(session, { sessionUpdate: 'tool_call_update', toolCallId: u.toolCallId, ...fields, _meta: metaOf(c) })];
      // What its terminals said before it was known, now that it is: the
      // adapter's terminal id is the tool call's own.
      const own2 = st.terms.get(session + ' ' + u.toolCallId);
      if (own2 && !own2.call) own2.call = u.toolCallId;
      for (const item of c.content) {
        if (item.type !== 'terminal') continue;
        const t = st.terms.get(session + ' ' + item.terminalId);
        if (t && t.call === u.toolCallId && t.early.length) out.push(...flush(session, item.terminalId, t));
      }
      if (own2 && own2.call === u.toolCallId && own2.early.length) out.push(...flush(session, u.toolCallId, own2));
      return out;
    };
    // A terminal's output and exit, as v1 carries them: on its tool call's
    // update, under `_meta`, the output appended to what was given before.
    // Held while no tool call has named the terminal.
    const terminal = (session, terminalId, output, exit, cancel) => {
      const t = term(session, terminalId);
      if (!t.call && call(session, terminalId)) t.call = terminalId;
      if (!t.call) { t.early.push({ output, exit, cancel }); return []; }
      return said(session, terminalId, t, output, exit, cancel);
    };
    // `cancel`: the agent says the terminal's command can be stopped
    // (`capabilities.cancel`, which the adapter gives a command running in
    // the background), told once as `tasteTerminalCancel`, and stopped with
    // `_taste/terminal_cancel` (`taste_core::agent_host::TERMINAL_CANCEL`).
    const said = (session, terminalId, t, output, exit, cancel) => {
      const c = call(session, t.call);
      const meta = c ? metaOf(c) : {};
      if (!t.told) { meta.terminal_info = { terminal_id: terminalId }; t.told = true; }
      if (cancel && !exit && !t.cancellable) {
        meta.tasteTerminalCancel = { terminal_id: terminalId };
        t.cancellable = true;
      }
      if (output) meta.terminal_output = { terminal_id: terminalId, data: output };
      if (exit) {
        meta.terminal_exit = { terminal_id: terminalId, exit_code: exit.exitCode == null ? null : exit.exitCode,
          signal: exit.signal == null ? null : exit.signal };
      }
      return [note(session, { sessionUpdate: 'tool_call_update', toolCallId: t.call, _meta: meta })];
    };
    const flush = (session, terminalId, t) => {
      const early = t.early;
      t.early = [];
      const output = early.map((e) => e.output || '').join('');
      const exit = early.reduce((x, e) => e.exit || x, null);
      return said(session, terminalId, t, output, exit, early.some((e) => e.cancel));
    };
    // Compaction, as the tool call the adapter draws it as for v1.
    const compaction = (session, u) => {
      const k = session + ' ' + u.compactionId;
      const first = !st.calls.has(k);
      if (first) st.calls.set(k, { meta: { claudeCode: { toolName: 'compact' } }, name: null, title: 'Compact conversation', content: [] });
      const status = V1_STATUS[u.status] || 'in_progress';
      const content = u.status === 'failed' && u.error
        ? { content: [{ type: 'content', content: { type: 'text', text: 'Compaction failed: ' + u.error } }] } : {};
      return [note(session, first
        ? { sessionUpdate: 'tool_call', toolCallId: u.compactionId, title: 'Compact conversation', kind: 'think',
          status, ...content, _meta: { claudeCode: { toolName: 'compact' } } }
        : { sessionUpdate: 'tool_call_update', toolCallId: u.compactionId, status, ...content,
          _meta: { claudeCode: { toolName: 'compact' } } })];
    };
    // --- subagents ---------------------------------------------------------
    // v2 runs each subagent as a session of its own, announced on its
    // parent's with `subagent_update`, its prompt a `session_message`, its
    // own work on its session, and its launching call never shown. v1 has
    // one session: the launch is a tool call (`Agent`, titled by its
    // description, kind `think`, its input the description, type, and
    // prompt), and the subagent's own calls are the conversation's, each
    // stamped with the launch's id as `parentToolUseId`. So the prompt
    // becomes the launch, the subagent's calls and terminals move to the
    // root session under its launch, and what v2 alone says of it — its
    // model, its state and how it ended, what it reported, and its last
    // message — rides on the launch as `tasteSubagent`
    // (`taste_core::agent_host::SUBAGENT_META`). Its prose and its own
    // state are not sent, as v1 sent neither.
    const MAX_KIDS = 1024;
    const kidMeta = (kid) => ({
      claudeCode: { toolName: 'Agent', ...(kid.above ? { parentToolUseId: kid.above } : {}) },
      tasteSubagent: {
        session: kid.session,
        state: kid.state,
        ...(kid.stopReason ? { stopReason: kid.stopReason } : {}),
        ...(kid.error ? { error: kid.error } : {}),
        ...(kid.model ? { model: kid.model } : {}),
        ...(kid.report ? { report: kid.report } : {}),
        ...(kid.state === 'idle' && kid.said && kid.said.text.trim() ? { lastMessage: kid.said.text.trim() } : {}),
      },
    });
    const kidInput = (kid) => ({ description: kid.title, ...(kid.role ? { subagent_type: kid.role } : {}),
      prompt: kid.prompt, ...(kid.background ? { run_in_background: true } : {}) });
    // A background launch is done once it starts, as v1's is; a foreground
    // one ends with its subagent's work.
    const kidStatus = (kid) => {
      if (kid.background) return 'completed';
      if (kid.state !== 'idle') return 'in_progress';
      return kid.stopReason === 'error' || kid.stopReason === 'cancelled' ? 'failed' : 'completed';
    };
    const kidContent = (kid) => {
      const words = kid.reply || (kidStatus(kid) === 'failed' && kid.error) || null;
      return words ? [{ type: 'content', content: { type: 'text', text: words } }] : null;
    };
    const launch = (kid, first) => {
      const meta = kidMeta(kid);
      const content = kidContent(kid);
      const c = st.calls.get(kid.root + ' ' + kid.launch) || { meta: {}, name: 'Agent', title: '', content: [] };
      c.meta = meta;
      c.title = kid.title || 'Agent';
      if (content) c.content = content;
      st.calls.set(kid.root + ' ' + kid.launch, c);
      return [note(kid.root, first
        ? { sessionUpdate: 'tool_call', toolCallId: kid.launch, title: c.title, kind: 'think', status: kidStatus(kid),
          rawInput: kidInput(kid), content: c.content, _meta: meta }
        : { sessionUpdate: 'tool_call_update', toolCallId: kid.launch, title: c.title, status: kidStatus(kid),
          rawInput: kidInput(kid), ...(content ? { content } : {}), _meta: meta })];
    };
    const relaunch = (kid) => (kid.launch ? launch(kid, false) : []);
    const subagent = (session, u) => {
      if (typeof u.sessionId !== 'string') return [];
      let kid = st.kids.get(u.sessionId);
      if (!kid) {
        const parent = st.kids.get(session);
        kid = { session: u.sessionId, root: parent ? parent.root : session, parent: session,
          above: parent ? parent.launch : null, launch: null, title: '', role: '', prompt: '',
          background: false, state: 'running', stopReason: null, error: null, model: null,
          report: null, reply: null, said: null };
        st.kids.set(u.sessionId, kid);
        if (st.kids.size > MAX_KIDS) st.kids.delete(st.kids.keys().next().value);
      }
      if (typeof u.title === 'string') kid.title = u.title;
      if (typeof u.description === 'string') kid.role = u.description;
      if (obj(u.state)) {
        kid.state = u.state.state;
        kid.stopReason = u.state.stopReason || null;
        if (obj(u.state.error) && u.state.error.message) kid.error = u.state.error.message;
        else if (kid.state === 'running') kid.error = null;
      }
      return relaunch(kid);
    };
    // A message between sessions, read on the side that is not the
    // subagent's: a prompt from its launcher, or a reply or report to it.
    const message = (session, u) => {
      const to = st.kids.get(u.recipientSessionId);
      const from = st.kids.get(u.senderSessionId);
      const said = words(u.content);
      if (to && session === u.senderSessionId) {
        if (!to.launch) {
          to.launch = u.messageId;
          to.prompt = said;
          return launch(to, true);
        }
        // A later message to a subagent already running, as v1 drew
        // SendMessage: a call of its sender's.
        const sender = st.kids.get(session);
        const meta = { claudeCode: { toolName: 'SendMessage', ...(sender && sender.launch ? { parentToolUseId: sender.launch } : {}) } };
        return [note(to.root, { sessionUpdate: 'tool_call', toolCallId: u.messageId, title: 'Message to ' + (to.title || 'subagent'),
          kind: 'other', status: 'completed', rawInput: { to: to.title, message: said },
          content: [{ type: 'content', content: { type: 'text', text: said } }], _meta: meta })];
      }
      if (from && session === u.recipientSessionId) {
        if (from.launch && u.messageId === from.launch + ':reply') from.reply = said;
        else from.report = said;
        return relaunch(from);
      }
      return [];
    };
    // What a subagent's own session says: its calls and terminals, moved to
    // the root session under its launch; its model; its last message.
    const fromKid = (kid, u) => {
      const kind = u.sessionUpdate;
      switch (kind) {
        case 'tool_call_update':
        case 'tool_call_content_chunk':
        case 'terminal_update':
        case 'terminal_output_chunk': {
          if (kind === 'terminal_update' || kind === 'terminal_output_chunk') {
            st.kidTerms.set(u.terminalId, kid.session);
            if (st.kidTerms.size > 4096) st.kidTerms.delete(st.kidTerms.keys().next().value);
          }
          const out = update(kid.root, u);
          if (!kid.launch) return out;
          // v2's `_meta` names only what changed, so a later update's
          // `claudeCode` can lack the parent the first one gave.
          for (const n of out) {
            const x = n.params && n.params.update;
            if (!x || !obj(x._meta)) continue;
            const claude = obj(x._meta.claudeCode) ? x._meta.claudeCode : {};
            if (claude.parentToolUseId) continue;
            x._meta = { ...x._meta, claudeCode: { ...claude, parentToolUseId: kid.launch } };
          }
          return out;
        }
        case 'config_option_update': {
          const model = (u.configOptions || []).find((o) => obj(o) && o.category === 'model');
          const type = (u.configOptions || []).find((o) => obj(o) && o.configId === 'agent');
          let changed = false;
          if (model && model.currentValue != null) {
            const entry = (model.options || []).find((o) => obj(o) && o.value === model.currentValue);
            const name = (entry && entry.name) || String(model.currentValue);
            if (name !== kid.model) { kid.model = name; changed = true; }
          }
          if (type && type.currentValue != null && !kid.role) { kid.role = String(type.currentValue); changed = true; }
          return changed ? relaunch(kid) : [];
        }
        case 'agent_message':
        case 'agent_message_chunk': {
          if (!kid.said || kid.said.id !== u.messageId) kid.said = { id: u.messageId, text: '' };
          const items = Array.isArray(u.content) ? u.content : [u.content];
          kid.said.text += words(items);
          return [];
        }
        default:
          return [];
      }
    };

    const update = (session, u) => {
      if (!obj(u)) return [];
      const kind = u.sessionUpdate;
      if (kind === 'subagent_update') return subagent(session, u);
      if (kind === 'session_message') return message(session, u);
      const kid = st.kids.get(session);
      if (kid) return fromKid(kid, u);
      if (SAME.has(kind)) return [note(session, u)];
      switch (kind) {
        case 'user_message': {
          // v2 says a prompt back as the turn takes it; v1 does not, and the
          // host has the prompt already, so the echo would draw it twice.
          // What a load replays has no prompt waiting, and goes through.
          const said = words(u.content);
          const p = (st.prompts.get(session) || []).find((x) => !x.echoed && !x.ended && x.said === said);
          if (p) { p.echoed = true; return []; }
        }
        // falls through
        case 'agent_message':
        case 'agent_thought':
          return (u.content || []).map((content) => note(session, { sessionUpdate: kind + '_chunk',
            messageId: u.messageId, content, ...(u._meta ? { _meta: u._meta } : {}) }));
        case 'tool_call_update':
          return toolCall(session, u);
        case 'tool_call_content_chunk': {
          const c = call(session, u.toolCallId);
          if (!c) return [];
          c.content = c.content.concat(v1Content(session, u.toolCallId, [u.content]));
          return [note(session, { sessionUpdate: 'tool_call_update', toolCallId: u.toolCallId, content: c.content })];
        }
        case 'terminal_update': {
          // A snapshot: only what it adds to what was given goes out.
          const t = term(session, u.terminalId);
          let delta = '';
          if (u.output && u.output.data != null) {
            const whole = text(u.output.data);
            delta = whole.startsWith(t.sent) ? whole.slice(t.sent.length) : whole;
            t.sent = whole;
          }
          const cancel = obj(u.capabilities) && obj(u.capabilities.cancel);
          if (!delta && !u.exitStatus && t.told && (!cancel || t.cancellable)) return [];
          return terminal(session, u.terminalId, delta, u.exitStatus || null, cancel);
        }
        case 'terminal_output_chunk': {
          const t = term(session, u.terminalId);
          const data = text(u.data);
          t.sent += data;
          return data ? terminal(session, u.terminalId, data, null, false) : [];
        }
        case 'plan_update': {
          const plan = u.plan || {};
          if (plan.type !== 'items') return [];
          st.plans.set(session, plan.planId);
          return [note(session, { sessionUpdate: 'plan', entries: plan.entries || [], ...(u._meta ? { _meta: u._meta } : {}) })];
        }
        case 'plan_removed':
          if (st.plans.get(session) !== u.planId) return [];
          st.plans.delete(session);
          return [note(session, { sessionUpdate: 'plan', entries: [] })];
        case 'available_commands_update':
          return [note(session, { ...u, availableCommands: v1Commands(u.availableCommands) })];
        case 'config_option_update': {
          const changed = learnOptions(session, u.configOptions);
          return [note(session, { ...u, configOptions: v1Options(u.configOptions) }),
            ...(changed ? [note(session, { sessionUpdate: 'current_mode_update', currentModeId: changed.currentValue })] : [])];
        }
        case 'compaction_update':
          return compaction(session, u);
        case 'state_update': {
          const out = [];
          if (own(u, 'background') && u.background !== null) {
            st.background.set(session, u.background || []);
            // A subagent in the background list was launched to run there.
            for (const item of u.background || []) {
              const kid = obj(item) && item.type === 'subagent' && st.kids.get(item.sessionId);
              if (!kid || kid.background) continue;
              kid.background = true;
              out.push(...relaunch(kid));
            }
          }
          return u.state === 'idle' ? out.concat(idle(session, u)) : out;
        }
        default:
          return [];
      }
    };
    const permission = (m) => {
      const p = m.params || {};
      const subject = obj(p.subject) ? p.subject : {};
      let toolCall;
      if (subject.type === 'tool_call' && obj(subject.toolCall)) {
        const t = subject.toolCall;
        const c = call(p.sessionId, t.toolCallId) || { meta: {}, name: null, title: '', content: [] };
        const meta = { ...metaOf(c), ...(obj(t._meta) ? t._meta : {}) };
        if (t.name) meta.claudeCode = { ...(obj(meta.claudeCode) ? meta.claudeCode : {}), toolName: t.name };
        toolCall = { toolCallId: t.toolCallId, title: t.title || c.title || p.title };
        for (const f of ['kind', 'status', 'locations', 'rawInput', 'rawOutput']) if (t[f] != null) toolCall[f] = t[f];
        if (t.content != null) toolCall.content = v1Content(p.sessionId, t.toolCallId, t.content);
        toolCall._meta = meta;
      } else {
        toolCall = { toolCallId: subject.toolCallId || 'permission-' + String(m.id), title: p.title };
      }
      return { jsonrpc: '2.0', id: m.id, method: 'session/request_permission',
        params: { sessionId: p.sessionId, toolCall, options: p.options || [], ...(p._meta ? { _meta: p._meta } : {}) } };
    };
    const up = (m) => {
      if (!st.on || !obj(m)) return [m];
      if (m.method === undefined) return m.id !== undefined ? response(m) : [m];
      // A subagent's request (a permission, a question) is its root
      // session's, the only one the client knows.
      if (m.method !== 'session/update' && obj(m.params) && st.kids.has(m.params.sessionId)) {
        m = { ...m, params: { ...m.params, sessionId: st.kids.get(m.params.sessionId).root } };
      }
      if (m.method === 'session/update') {
        const p = m.params || {};
        return update(p.sessionId, p.update);
      }
      if (m.method === 'session/request_permission') return [permission(m)];
      return [m];
    };
    return { down, up, state: st };
  };
  return { make };
})();
