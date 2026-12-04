'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const net = require('node:net');
const { spawn } = require('node:child_process');
const readline = require('node:readline');
const { tools, readSpec, relay } = require('./codex-local-approval-mcp.cjs');

async function fixture(t, handler) {
  const sockets = new Set();
  const server = net.createServer(socket => {
    sockets.add(socket);
    socket.once('close', () => sockets.delete(socket));
    let bytes = '';
    socket.on('data', chunk => {
      bytes += chunk;
      if (bytes.includes('\n')) handler(socket, JSON.parse(bytes.split('\n')[0]));
    });
  });
  await new Promise(resolve => server.listen(0, '127.0.0.1', resolve));
  t.after(async () => {
    for (const socket of sockets) socket.destroy();
    await new Promise(resolve => server.close(resolve));
  });
  return { host: '127.0.0.1', port: server.address().port, token: 'fixture-token-0000000000000000000000' };
}

test('stdio initializes, lists only typed tools and relays one action', async t => {
  const requests = [];
  const spec = await fixture(t, (socket, request) => {
    requests.push(request);
    socket.end(JSON.stringify({ ok: true, data: { receipt: 'fixture' } }) + '\n');
  });
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'approval-mcp-'));
  t.after(() => fs.rmSync(directory, { recursive: true, force: true }));
  const specPath = path.join(directory, 'spec.json');
  fs.writeFileSync(specPath, JSON.stringify(spec), { mode: 0o600 });
  const child = spawn(process.execPath, [path.join(__dirname, 'codex-local-approval-mcp.cjs'), specPath]);
  t.after(() => child.kill());
  const responses = [];
  const pending = new Map();
  const lines = readline.createInterface({ input: child.stdout });
  lines.on('line', line => {
    const value = JSON.parse(line);
    responses.push(value);
    pending.get(value.id)?.(value);
  });
  const call = message => new Promise(resolve => {
    pending.set(message.id, resolve);
    child.stdin.write(JSON.stringify({ jsonrpc: '2.0', ...message }) + '\n');
  });
  const init = await call({ id: 1, method: 'initialize', params: { protocolVersion: '2025-06-18' } });
  assert.equal(init.result.protocolVersion, '2025-06-18');
  const listed = await call({ id: 2, method: 'tools/list' });
  assert.equal(listed.result.tools.length, 6);
  assert.equal(JSON.stringify(listed).includes(spec.token), false);
  const unknown = await call({ id: 3, method: 'tools/call', params: { name: 'shell', arguments: {} } });
  assert.equal(unknown.error.code, -32602);
  assert.equal(requests.length, 0);
  const action = await call({ id: 4, method: 'tools/call', params: {
    name: 'approval_task_decide', arguments: { operation_id: 'stable-fixture' },
  } });
  assert.equal(action.result.isError, false);
  assert.equal(requests.length, 1);
  assert.equal(requests[0].token, spec.token);
  assert.equal(requests[0].arguments.operation_id, 'stable-fixture');
  assert.equal(JSON.stringify(responses).includes(spec.token), false);
  child.stdin.end();
});

test('a lost write response never causes another connection or retry', async t => {
  let connections = 0;
  const spec = await fixture(t, socket => {
    connections += 1;
    socket.end();
  });
  await assert.rejects(relay(spec, 'approval_task_decide', { operation_id: 'stable' }),
    /CODEX_APPROVAL_RESPONSE_LOST/);
  assert.equal(connections, 1);
});

test('runtime capability must stay private and loopback only', t => {
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'approval-private-'));
  t.after(() => fs.rmSync(directory, { recursive: true, force: true }));
  const specPath = path.join(directory, 'spec.json');
  const spec = { host: '127.0.0.1', port: 12345, token: 'fixture-token-0000000000000000000000' };
  fs.writeFileSync(specPath, JSON.stringify(spec), { mode: 0o600 });
  assert.deepEqual(readSpec(specPath), spec);
  if (process.platform !== 'win32') {
    fs.chmodSync(specPath, 0o644);
    assert.throws(() => readSpec(specPath), /SPEC_NOT_PRIVATE/);
    fs.chmodSync(specPath, 0o600);
  }
  fs.writeFileSync(specPath, JSON.stringify({ ...spec, host: 'example.test' }));
  assert.throws(() => readSpec(specPath), /SPEC_INVALID/);
  for (const tool of tools) {
    assert.equal(tool.inputSchema.additionalProperties, false);
    assert.equal(Object.hasOwn(tool.inputSchema.properties, 'argv'), false);
  }
});
