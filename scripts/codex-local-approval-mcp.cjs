'use strict';

// This transport deliberately has no CLI, shell, URL, or arbitrary-argument tool.
// The host owns authentication, request validation, journaling, and write admission.
const fs = require('node:fs');
const net = require('node:net');
const readline = require('node:readline');

const MAX_MESSAGE = 4 * 1024 * 1024;
const text = { type: 'string', minLength: 1 };
const identifier = { ...text, maxLength: 200, pattern: '^[A-Za-z0-9_-]+$' };
function schema(properties, required) {
  return { type: 'object', properties, required, additionalProperties: false };
}
const tools = [
  {
    name: 'approval_tasks_list',
    description: 'Read the pinned user’s native approval tasks. Follow page_token until has_more is false.',
    inputSchema: schema({
      topic: { type: 'string', enum: ['1', '2'], default: '1' },
      page_token: { type: 'string', maxLength: 4096 },
      page_size: { type: 'integer', minimum: 1, maximum: 100, default: 50 },
    }, []),
    annotations: { readOnlyHint: true, openWorldHint: true },
  },
  {
    name: 'approval_instance_get',
    description: 'Read a native approval’s full form, tasks, operation history, and context.',
    inputSchema: schema({ instance_code: identifier }, ['instance_code']),
    annotations: { readOnlyHint: true, openWorldHint: true },
  },
  {
    name: 'approval_comments_list',
    description: 'Read native instance comments through the documented application-token API, attributed to the pinned human user.',
    inputSchema: schema({
      instance_code: identifier,
      page_token: { type: 'string', maxLength: 4096 },
    }, ['instance_code']),
    annotations: { readOnlyHint: true, openWorldHint: true },
  },
  {
    name: 'approval_task_decide',
    description: 'Approve or reject one pending task assigned to the pinned user. Supply a stable operation_id and the actual reason. The action must be explicitly authorized in the saved task settings; tool arguments cannot grant authorization. The host journals and checks the latest state; service confirmation may still block this action. Never substitute a comment for an approval and never retry an unknown send.',
    inputSchema: schema({
      operation_id: identifier, instance_code: identifier, task_id: identifier,
      decision: { type: 'string', enum: ['approve', 'reject'] },
      comment: { ...text, maxLength: 4000 },
    }, ['operation_id', 'instance_code', 'task_id', 'decision', 'comment']),
    annotations: { readOnlyHint: false, destructiveHint: true, idempotentHint: false, openWorldHint: true },
  },
  {
    name: 'approval_instance_report',
    description: 'Post the requested progress report to a native approval instance. This is a separate write from approval. Uses application-token transport with the pinned human user_id. Preserve the same operation_id for identical content; never resend an unknown operation.',
    inputSchema: schema({
      operation_id: identifier, instance_code: identifier,
      content: { ...text, maxLength: 12000 },
    }, ['operation_id', 'instance_code', 'content']),
    annotations: { readOnlyHint: false, destructiveHint: false, idempotentHint: false, openWorldHint: true },
  },
  {
    name: 'approval_operation_get',
    description: 'Read a durable operation receipt. reconcile=true performs readback only; it never repeats the write. Absence of a matching remote record does not prove non-delivery.',
    inputSchema: schema({
      operation_id: identifier, reconcile: { type: 'boolean', default: false },
    }, ['operation_id']),
    annotations: { readOnlyHint: true, openWorldHint: true },
  },
];

function readSpec(path) {
  const stat = fs.statSync(path);
  if (process.platform !== 'win32' && (stat.mode & 0o077) !== 0) {
    throw new Error('CODEX_APPROVAL_SPEC_NOT_PRIVATE');
  }
  const spec = JSON.parse(fs.readFileSync(path, 'utf8'));
  if (spec.host !== '127.0.0.1' || !Number.isInteger(spec.port) ||
      spec.port < 1 || spec.port > 65535 || typeof spec.token !== 'string' ||
      spec.token.length < 32) {
    throw new Error('CODEX_APPROVAL_SPEC_INVALID');
  }
  return spec;
}

// One connection, one request, one response. No retry: a dropped response can
// mean that the remote write succeeded and its receipt was lost.
function relay(spec, name, args) {
  return new Promise((resolve, reject) => {
    const socket = net.createConnection({ host: spec.host, port: spec.port });
    socket.setEncoding('utf8');
    let buffer = '';
    let finished = false;
    const finish = (error, value) => {
      if (finished) return;
      finished = true;
      socket.destroy();
      if (error) reject(error); else resolve(value);
    };
    socket.setTimeout(130000, () => finish(new Error('CODEX_APPROVAL_BRIDGE_TIMEOUT')));
    socket.once('error', () => finish(new Error('CODEX_APPROVAL_BRIDGE_UNAVAILABLE')));
    socket.once('connect', () => {
      socket.write(JSON.stringify({ token: spec.token, name, arguments: args }) + '\n');
    });
    socket.on('data', chunk => {
      buffer += chunk.toString('utf8');
      if (Buffer.byteLength(buffer) > MAX_MESSAGE) {
        return finish(new Error('CODEX_APPROVAL_RESPONSE_TOO_LARGE'));
      }
      const newline = buffer.indexOf('\n');
      if (newline < 0) return;
      try { finish(null, JSON.parse(buffer.slice(0, newline))); }
      catch { finish(new Error('CODEX_APPROVAL_RESPONSE_INVALID')); }
    });
    socket.once('end', () => finish(new Error('CODEX_APPROVAL_RESPONSE_LOST')));
  });
}

function run(spec) {
  const lines = readline.createInterface({ input: process.stdin, crlfDelay: Infinity });
  const send = message => process.stdout.write(JSON.stringify(message) + '\n');
  lines.on('line', async line => {
    let message;
    try {
      if (Buffer.byteLength(line) > MAX_MESSAGE) throw new Error('too large');
      message = JSON.parse(line);
    } catch {
      send({ jsonrpc: '2.0', id: null, error: { code: -32700, message: 'Parse error' } });
      return;
    }
    if (!Object.prototype.hasOwnProperty.call(message, 'id')) return;
    const id = message.id;
    if (message.method === 'initialize') {
      const supported = ['2024-11-05', '2025-03-26', '2025-06-18', '2025-11-25'];
      const requested = message.params?.protocolVersion;
      send({ jsonrpc: '2.0', id, result: {
        protocolVersion: supported.includes(requested) ? requested : '2025-11-25',
        capabilities: { tools: {} },
        serverInfo: { name: 'cockpit-local-approval', version: '1.0.0' },
      } });
    } else if (message.method === 'ping') {
      send({ jsonrpc: '2.0', id, result: {} });
    } else if (message.method === 'tools/list') {
      send({ jsonrpc: '2.0', id, result: { tools } });
    } else if (message.method === 'tools/call') {
      const name = message.params?.name;
      if (!tools.some(tool => tool.name === name)) {
        send({ jsonrpc: '2.0', id, error: { code: -32602, message: 'Unknown tool' } });
        return;
      }
      try {
        const result = await relay(spec, name, message.params.arguments ?? {});
        send({ jsonrpc: '2.0', id, result: {
          content: [{ type: 'text', text: JSON.stringify(result) }],
          isError: result.ok !== true,
        } });
      } catch (error) {
        send({ jsonrpc: '2.0', id, result: {
          content: [{ type: 'text', text: JSON.stringify({
            ok: false, error: error.message,
            instruction: 'Do not retry a write. Read the durable operation receipt first.',
          }) }],
          isError: true,
        } });
      }
    } else {
      send({ jsonrpc: '2.0', id, error: { code: -32601, message: 'Method not found' } });
    }
  });
}

if (require.main === module) {
  try { run(readSpec(process.argv[2])); }
  catch {
    process.stderr.write('CODEX_APPROVAL_MCP_START_FAILED\n');
    process.exitCode = 1;
  }
}
module.exports = { tools, readSpec, relay, run };
