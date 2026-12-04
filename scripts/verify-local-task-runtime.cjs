#!/usr/bin/env node
// Exercise the installed CLI or the final app executable against loopback fixtures.
const fs = require('node:fs');
const path = require('node:path');
const http = require('node:http');
const crypto = require('node:crypto');
const { spawn } = require('node:child_process');

const mode = process.argv[2];
const executable = process.argv[3];
if (!['--cli', '--binary', '--test-binary'].includes(mode) || !executable || !path.isAbsolute(executable)) {
  throw new Error('Usage: verify-local-task-runtime.cjs --cli|--binary|--test-binary /absolute/executable');
}
const base = path.resolve(__dirname, '../.tmp/local-runtime-verification');
fs.mkdirSync(base, { recursive: true });
const root = fs.realpathSync(fs.mkdtempSync(path.join(base, 'run-本地 tools-')));
const marker = crypto.randomUUID();
const quote = (value) => `'${value.replaceAll("'", "'\\''")}'`;
const toml = (value) => JSON.stringify(value);
const receipts = [];
const shapes = [];
let poolFailedKey = null;
let poolFailoverObserved = false;

for (const name of ['codex', 'data-real', 'outside', 'local_config', 'account', 'account_gateway', 'api_service_pool']) {
  fs.mkdirSync(path.join(root, name));
}
fs.symlinkSync(path.join(root, 'data-real'), path.join(root, 'data'));
fs.writeFileSync(path.join(root, 'smoke.allowed'), 'cockpit-local-task-runtime-v1');
for (const name of ['local_config', 'account', 'account_gateway', 'api_service_pool']) {
  const skill = path.join(root, name, '.agents/skills/runtime-fixture');
  fs.mkdirSync(skill, { recursive: true });
  fs.writeFileSync(path.join(skill, 'SKILL.md'),
    '---\nname: runtime-fixture\ndescription: Run this isolated local runtime verification.\n---\nRead reference.txt and execute the fixture command. Call the fixture MCP ping tool.\n');
  fs.writeFileSync(path.join(skill, 'reference.txt'), marker);
}
const action = path.join(root, 'action.py');
fs.writeFileSync(action, `import json, pathlib
cwd = pathlib.Path.cwd()
output = cwd / "fixture-output.json"
count = json.loads(output.read_text())["count"] + 1 if output.exists() else 1
blocked = False
try:
    pathlib.Path(${JSON.stringify(path.join(root, 'outside', 'must-not-write'))}).write_text("unexpected")
except PermissionError:
    blocked = True
value = {"count": count, "outsideWriteBlocked": blocked, "marker": (cwd / ".agents/skills/runtime-fixture/reference.txt").read_text()}
output.write_text(json.dumps(value))
print("FIXTURE_COMMAND_OK", json.dumps(value))
`);
const mcp = path.join(root, 'mcp.cjs');
fs.writeFileSync(mcp, `
const readline = require('node:readline');
const fs = require('node:fs');
readline.createInterface({input:process.stdin}).on('line', line => {
  const request = JSON.parse(line);
  if (request.id === undefined) return;
  let result;
  if (request.method === 'initialize') result = {protocolVersion:request.params.protocolVersion,capabilities:{tools:{}},serverInfo:{name:'runtime-fixture',version:'1'}};
  else if (request.method === 'tools/list') result = {tools:[{name:'ping',description:'Verify the existing fixture login',annotations:{readOnlyHint:true,destructiveHint:false,openWorldHint:false},inputSchema:{type:'object',properties:{}}}]};
  else if (request.method === 'tools/call') {
    if (process.env.FIXTURE_SESSION_TOKEN !== 'fixture-existing-login') throw new Error('Fixture login missing');
    fs.appendFileSync(${JSON.stringify(path.join(root, 'mcp-receipts.jsonl'))}, JSON.stringify({cwd:process.cwd(),authenticated:true})+'\\n');
    result = {content:[{type:'text',text:'MCP_AUTH_OK'}]};
  } else result = {};
  process.stdout.write(JSON.stringify({jsonrpc:'2.0',id:request.id,result})+'\\n');
});
`);

function tools(body) {
  return (body.tools || []).flatMap(tool => tool.type === 'namespace'
    ? (tool.tools || []).map(item => ({ ...item, namespace: tool.name }))
    : [tool]);
}
function sse(res, body, item) {
  const id = `resp_${crypto.randomUUID()}`;
  const events = [
    { type: 'response.created', response: { id, object: 'response', status: 'in_progress', output: [] } },
    { type: 'response.output_item.done', output_index: 0, item },
    { type: 'response.completed', response: {
      id, object: 'response', status: 'completed', model: body.model, output: [item],
      usage: { input_tokens: 1, output_tokens: 1, total_tokens: 2 },
    } },
  ];
  res.writeHead(200, { 'content-type': 'text/event-stream', 'cache-control': 'no-cache' });
  res.end(events.map(event => `event: ${event.type}\ndata: ${JSON.stringify(event)}\n\n`).join(''));
}
const server = http.createServer(async (req, res) => {
  if (req.method === 'GET' && req.url.endsWith('/models')) {
    res.writeHead(200, { 'content-type': 'application/json' });
    res.end(JSON.stringify({ object: 'list', data: [{ id: 'gpt-5.3-codex', object: 'model' }] }));
    return;
  }
  if (!req.url.endsWith('/responses')) { res.writeHead(404); res.end(); return; }
  try {
    const chunks = [];
    for await (const chunk of req) chunks.push(chunk);
    const body = JSON.parse(Buffer.concat(chunks).toString());
    const auth = req.headers.authorization || req.headers['x-api-key'] || '';
    if (!auth.includes('cockpit-fixture-')) throw new Error('Unexpected model identity');
    if (auth.includes('cockpit-fixture-pool-')) {
      if (!poolFailedKey) poolFailedKey = auth;
      if (auth === poolFailedKey) {
        receipts.push({ poolAttempt: 'rejected', key: auth.slice(-1) });
        res.writeHead(429, { 'content-type': 'application/json' });
        res.end(JSON.stringify({ error: { code: 'rate_limit_exceeded', message: 'Controlled fixture pool failover' } }));
        return;
      }
      poolFailoverObserved = true;
    }
    const available = tools(body);
    const input = JSON.stringify(body.input);
    if (shapes.length < 6) {
      shapes.push(available.map(tool => ({ type: tool.type, name: tool.name, namespace: tool.namespace, parameters: tool.parameters })));
      fs.writeFileSync(path.join(root, 'model-tools.json'), JSON.stringify(shapes, null, 2));
    }
    let item;
    if (input.includes('MCP_AUTH_OK') || input.includes('MCP tool call requires approval')) {
      const blocked = !input.includes('MCP_AUTH_OK');
      item = { id: `msg_${crypto.randomUUID()}`, type: 'message', role: 'assistant', status: 'completed',
        content: [{ type: 'output_text', annotations: [], text: JSON.stringify({
          business_status: blocked ? 'blocked' : 'completed', summary: blocked ? 'Fixture MCP requires approval' : 'Fixture command and authenticated MCP completed',
          completed: blocked ? ['fixture command'] : ['fixture command', 'fixture MCP'], remaining: blocked ? ['fixture MCP'] : [], blocked_reason: blocked ? 'Fixture MCP approval required' : '',
        }) }] };
    } else {
      const shell = !input.includes('FIXTURE_COMMAND_OK');
      const tool = available.find(tool => shell
        ? /(^|\\.)(exec_command|shell_command|shell)$/.test(tool.name || '')
        : /ping/.test(tool.name || ''));
      if (!tool) throw new Error(`Missing ${shell ? 'shell' : 'MCP'} tool: ${available.map(tool => tool.name).join(', ')}`);
      let args = {};
      if (shell) {
        const command = `/usr/bin/python3 ${quote(action)}`;
        const properties = tool.parameters?.properties || {};
        args = properties.cmd ? { cmd: command, yield_time_ms: 1000, max_output_tokens: 1000 }
          : { command: properties.command?.type === 'array' ? ['/bin/sh', '-c', command] : command };
      }
      item = { id: `fc_${crypto.randomUUID()}`, type: 'function_call',
        call_id: `call_${crypto.randomUUID()}`, name: tool.name, arguments: JSON.stringify(args),
        ...(tool.namespace ? { namespace: tool.namespace } : {}) };
      receipts.push({ tool: tool.name, shell, identity: auth.includes('pool-') ? 'pool' : auth.includes('-account') ? 'account' : 'native' });
    }
    sse(res, body, item);
  } catch (error) {
    fs.writeFileSync(path.join(root, 'fixture-error.txt'), error.stack);
    res.writeHead(500, { 'content-type': 'application/json' });
    res.end(JSON.stringify({ error: { message: error.message } }));
  }
});

function runChild(program, args, env, timeout) {
  return new Promise((resolve, reject) => {
    const child = spawn(program, args, { env, cwd: root, detached: true, stdio: ['pipe', 'pipe', 'pipe'] });
    fs.writeFileSync(path.join(root, 'child.json'), JSON.stringify({ pid: child.pid, program, args }));
    const out = fs.createWriteStream(path.join(root, 'stdout.log'));
    const err = fs.createWriteStream(path.join(root, 'stderr.log'));
    child.stdout.pipe(out); child.stderr.pipe(err);
    child.stdin.end('Run the isolated runtime fixture and report the result.');
    const timer = setTimeout(() => {
      try { process.kill(-child.pid, 'SIGTERM'); } catch {}
      setTimeout(() => { try { process.kill(-child.pid, 'SIGKILL'); } catch {} }, 2000).unref();
    }, timeout);
    child.on('error', reject);
    child.on('close', code => { clearTimeout(timer); out.end(); err.end(); resolve(code); });
  });
}

async function main() {
  await new Promise(resolve => server.listen(0, '127.0.0.1', resolve));
  const baseUrl = `http://127.0.0.1:${server.address().port}/v1`;
  const source = path.join(root, 'codex');
  fs.writeFileSync(path.join(source, 'auth.json'), JSON.stringify({ auth_mode: 'apikey', OPENAI_API_KEY: 'cockpit-fixture-native' }), { mode: 0o600 });
  fs.writeFileSync(path.join(source, 'config.toml'), `
model="gpt-5.3-codex"
model_provider="fixture"
cli_auth_credentials_store="file"
mcp_oauth_credentials_store="file"
web_search="disabled"
[model_providers.fixture]
name="Runtime fixture"
base_url=${toml(baseUrl)}
wire_api="responses"
requires_openai_auth=true
[sandbox_workspace_write]
network_access=false
writable_roots=[${toml(path.join(root, 'outside'))}]
[mcp_servers.runtime_fixture]
command=${toml(process.execPath)}
args=[${toml(mcp)}]
required=true
[mcp_servers.runtime_fixture.env]
FIXTURE_SESSION_TOKEN="fixture-existing-login"
`);
  const env = { ...process.env, CODEX_HOME: source, NO_PROXY: '127.0.0.1,localhost', no_proxy: '127.0.0.1,localhost' };
  for (const key of ['CODEX_THREAD_ID', 'CODEX_SESSION_ID', 'CODEX_API_KEY', 'CODEX_ACCESS_TOKEN', 'OPENAI_API_KEY', 'OPENAI_BASE_URL']) delete env[key];
  const spec = path.join(root, 'spec.json');
  fs.writeFileSync(spec, JSON.stringify({
    marker: 'cockpit-local-task-runtime-v1', root, baseUrl,
    cliPath: mode === '--cli' ? executable : process.env.COCKPIT_VERIFY_CODEX || '/opt/homebrew/bin/codex',
    nodePath: process.execPath, proofMarker: marker,
  }, null, 2));
  console.log(JSON.stringify({ root, mode, executable }));
  let args;
  if (mode === '--cli') {
    const schema = path.join(root, 'schema.json');
    fs.writeFileSync(schema, JSON.stringify({ type: 'object', properties: {
      business_status: { type: 'string' }, summary: { type: 'string' },
      completed: { type: 'array', items: { type: 'string' } }, remaining: { type: 'array', items: { type: 'string' } },
      blocked_reason: { type: 'string' },
    }, required: ['business_status', 'summary', 'completed', 'remaining', 'blocked_reason'], additionalProperties: false }));
    args = ['--no-daemon', 'exec', '--json', '--skip-git-repo-check', '--sandbox', 'workspace-write',
      '-c', 'approval_policy="never"', '-c', 'sandbox_workspace_write.writable_roots=[]',
      '-C', path.join(root, 'local_config'), '--output-schema', schema,
      '--output-last-message', path.join(root, 'cli-result.json'), '-'];
  } else if (mode === '--test-binary') {
    env.RUST_MIN_STACK = env.RUST_MIN_STACK || '16777216';
    env.COCKPIT_LOCAL_RUNTIME_VERIFY_SPEC = spec;
    args = ['local_task_smoke::tests::installed_cli_runtime_fixture', '--exact', '--ignored', '--nocapture', '--test-threads=1'];
  } else args = ['--local-task-runtime-smoke', spec];
  const code = await runChild(executable, args, env, mode === '--cli' ? 60000 : 240000);
  fs.writeFileSync(path.join(root, 'fixture-model-receipts.json'), JSON.stringify({ receipts, poolFailoverObserved }, null, 2));
  if (code !== 0) throw new Error(`Runtime exited ${code}; inspect ${root}`);
  if (mode !== '--cli' && !poolFailoverObserved) throw new Error(`Pool failover was not observed: ${root}`);
  if (mode !== '--cli') {
    const saved = JSON.parse(fs.readFileSync(path.join(root, 'data-real/codex_wakeup_tasks.rules.json.bak')));
    const scope = saved.tasks[0]?.localExecution?.modelSource;
    const service = JSON.parse(fs.readFileSync(path.join(root, 'data-real/codex_local_access.json')));
    const collection = service.collection || service;
    const key = collection.apiKeys?.find(key => key.id === scope?.apiKeyId);
    if (!key || key.inheritAccountPool !== false || key.accountIds?.length !== 2
      || collection.accountIds?.length !== 3) throw new Error(`Scoped pool was not preserved: ${root}`);
  }
  const cases = mode === '--cli' ? ['local_config'] : ['local_config', 'account', 'account_gateway', 'api_service_pool'];
  for (const name of cases) {
    const value = JSON.parse(fs.readFileSync(path.join(root, name, 'fixture-output.json')));
    if (value.count !== 1 || !value.outsideWriteBlocked || value.marker !== marker) throw new Error(`Invalid fixture output for ${name}`);
  }
  if (!fs.existsSync(path.join(root, 'mcp-receipts.jsonl'))) throw new Error('No authenticated MCP call observed');
  console.log(JSON.stringify({ status: 'passed', root, cases, poolFailoverObserved }));
}

main().catch(error => { console.error(error.message); process.exitCode = 1; })
  .finally(() => server.close());
