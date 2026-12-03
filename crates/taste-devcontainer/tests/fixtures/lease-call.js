'use strict';
// One MCP tool call on the agent host's MCP socket, as an agent's bridge
// makes it, for the live tests of the keep-awake lease: no `initialize`
// first, since the host answers the lease tools itself. Prints the answer's
// line. `node -e "$(cat this)" <mcp.sock> <tool> <arguments as JSON>`.
const net = require('net');
const [sock, name, args] = process.argv.slice(1);
const c = net.connect(sock);
let got = '';
c.on('connect', () => c.write(JSON.stringify({ jsonrpc: '2.0', id: 1, method: 'tools/call',
  params: { name, arguments: JSON.parse(args || '{}') } }) + '\n'));
c.on('data', (d) => {
  got += d;
  const i = got.indexOf('\n');
  if (i >= 0) { console.log(got.slice(0, i)); process.exit(0); }
});
c.on('error', (e) => { console.error(e.message); process.exit(1); });
setTimeout(() => { console.error('no answer within 15s'); process.exit(1); }, 15000);
