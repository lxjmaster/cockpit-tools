const assert = require('node:assert/strict');
const { spawn, execFileSync } = require('node:child_process');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const test = require('node:test');

const source = fs.readFileSync(path.join(__dirname, 'codex-local-task-supervisor.cjs'), 'utf8');
const sleep = ms => new Promise(resolve => setTimeout(resolve, ms));
const unix = process.platform !== 'win32';

function running(pid) {
  try {
    process.kill(pid, 0);
  } catch (error) {
    if (error.code === 'ESRCH') return false;
    throw error;
  }
  try {
    const state = execFileSync('/bin/ps', ['-p', String(pid), '-o', 'stat='], {
      encoding: 'utf8', timeout: 500, stdio: ['ignore', 'pipe', 'ignore'],
    }).trim();
    return state !== '' && !state.startsWith('Z');
  } catch (error) {
    if (error.status === 1) return false;
    throw error;
  }
}

async function until(check, message, timeout = 5000) {
  const deadline = Date.now() + timeout;
  while (Date.now() < deadline) {
    const result = check();
    if (result) return result;
    await sleep(25);
  }
  assert.fail(message);
}

function fixture(t, childSource, prompt = 'fixture prompt\n', options = {}) {
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'cockpit-local-supervisor-test-'));
  const promptFile = path.join(directory, 'prompt.txt');
  const programFile = path.join(directory, 'child.cjs');
  const specFile = path.join(directory, 'run-spec.json');
  const processFile = path.join(directory, 'process.json');
  if (options.manifestDirectory) fs.mkdirSync(processFile);
  fs.writeFileSync(promptFile, prompt, { mode: 0o600 });
  fs.writeFileSync(programFile, childSource);
  fs.writeFileSync(specFile, JSON.stringify({
    program: options.program ?? process.execPath,
    args: [programFile],
    cwd: directory,
    promptFile,
    processFile,
  }), { mode: 0o600 });
  const supervisor = spawn(process.execPath, ['-e', source, '--', specFile], {
    stdio: ['pipe', 'pipe', 'pipe'],
  });
  let stdout = '';
  let stderr = '';
  supervisor.stdout.on('data', chunk => { stdout += chunk; });
  supervisor.stderr.on('data', chunk => { stderr += chunk; });
  const closed = new Promise(resolve => supervisor.once('close', (code, signal) => resolve({ code, signal })));
  const events = () => stdout.split('\n').flatMap(line => {
    try { return [JSON.parse(line)]; } catch { return []; }
  });
  t.after(async () => {
    if (supervisor.exitCode === null && supervisor.signalCode === null) {
      supervisor.stdin.end('cancel\n');
      await Promise.race([closed, sleep(7500)]);
    }
    const started = events().find(event => event.type === 'cockpit.process.started');
    if (started?.pid) {
      try { process.kill(-started.pid, 'SIGKILL'); } catch {}
    }
    if (supervisor.exitCode === null && supervisor.signalCode === null) supervisor.kill('SIGKILL');
    fs.rmSync(directory, { recursive: true, force: true });
  });
  return { directory, processFile, supervisor, closed, events, stdout: () => stdout, stderr: () => stderr };
}

const treeSource = `
const fs = require('node:fs');
const { spawn } = require('node:child_process');
const worker = spawn(process.execPath, ['-e', "setInterval(() => {}, 1000)"], { stdio: 'ignore' });
fs.writeFileSync('pids.json', JSON.stringify([process.pid, worker.pid]));
setInterval(() => {}, 1000);
`;

test('host lifetime pipe EOF stops the CLI and its grandchild without stopping unrelated work',
  { skip: !unix, timeout: 12000 }, async t => {
    const unrelated = spawn(process.execPath, ['-e', 'setInterval(() => {}, 1000)'], { stdio: 'ignore' });
    t.after(() => unrelated.kill('SIGKILL'));
    const run = fixture(t, treeSource);
    const file = path.join(run.directory, 'pids.json');
    await until(() => fs.existsSync(file), 'fixture tree did not start');
    const pids = JSON.parse(fs.readFileSync(file, 'utf8'));
    assert.ok(pids.every(running));
    run.supervisor.stdin.end();
    assert.deepEqual(await run.closed, { code: 130, signal: null }, run.stderr());
    await until(() => pids.every(pid => !running(pid)), 'owned descendants survived host EOF');
    assert.equal(running(unrelated.pid), true);
    const ended = run.events().find(event => event.type === 'cockpit.process.exited');
    assert.equal(ended.reason, 'host_disconnected');
    assert.equal(ended.cleanup_complete, true);
  });

test('cancel command stops a running private group', { skip: !unix, timeout: 12000 }, async t => {
  const run = fixture(t, treeSource);
  const file = path.join(run.directory, 'pids.json');
  await until(() => fs.existsSync(file), 'fixture tree did not start');
  const pids = JSON.parse(fs.readFileSync(file, 'utf8'));
  run.supervisor.stdin.write('can');
  run.supervisor.stdin.write('cel\n');
  assert.deepEqual(await run.closed, { code: 130, signal: null }, run.stderr());
  assert.ok(pids.every(pid => !running(pid)));
  assert.equal(run.events().at(-1).reason, 'cancel');
});

test('immediate cancellation is bounded even while starting', { skip: !unix, timeout: 12000 }, async t => {
  const run = fixture(t, 'setInterval(() => {}, 1000);');
  run.supervisor.stdin.end('cancel\n');
  assert.deepEqual(await run.closed, { code: 130, signal: null }, run.stderr());
  const started = run.events().find(event => event.type === 'cockpit.process.started');
  if (started) assert.equal(running(started.pid), false);
  assert.equal(run.events().at(-1).cleanup_complete, true);
});

test('normal completion preserves exact prompt, output and child exit status, then cleans descendants',
  { skip: !unix, timeout: 12000 }, async t => {
    const run = fixture(t, `
const fs = require('node:fs');
const { spawn } = require('node:child_process');
const worker = spawn(process.execPath, ['-e', "setInterval(() => {}, 1000)"], { stdio: 'ignore' });
fs.writeFileSync('worker.pid', String(worker.pid));
let prompt = '';
process.stdin.setEncoding('utf8');
process.stdin.on('data', chunk => prompt += chunk);
process.stdin.on('end', () => {
  console.log(JSON.stringify({ type: 'fixture.output', prompt }));
  process.exit(7);
});
`, '中文 prompt\\n literal\r\n');
    assert.deepEqual(await run.closed, { code: 7, signal: null }, run.stderr());
    const output = run.events().find(event => event.type === 'fixture.output');
    assert.equal(output.prompt, '中文 prompt\\n literal\r\n');
    const pid = Number(fs.readFileSync(path.join(run.directory, 'worker.pid'), 'utf8'));
    assert.equal(running(pid), false);
    const ended = run.events().at(-1);
    assert.equal(ended.child_exit_code, 7);
    assert.equal(ended.cancelled, false);
    assert.equal(ended.cleanup_complete, true);
  });

test('SIGTERM-resistant owned processes receive a bounded force stop',
  { skip: !unix, timeout: 12000 }, async t => {
    const run = fixture(t, `
const fs = require('node:fs');
process.on('SIGTERM', () => {});
fs.writeFileSync('ready.pid', String(process.pid));
setInterval(() => {}, 1000);
`);
    const file = path.join(run.directory, 'ready.pid');
    await until(() => fs.existsSync(file), 'resistant fixture did not start');
    const pid = Number(fs.readFileSync(file, 'utf8'));
    const started = Date.now();
    run.supervisor.kill('SIGTERM');
    assert.deepEqual(await run.closed, { code: 130, signal: null }, run.stderr());
    assert.ok(Date.now() - started < 8000, 'force cleanup exceeded its bound');
    assert.equal(running(pid), false);
    assert.equal(run.events().at(-1).cleanup_complete, true);
  });

test('startup failures return a bounded structured error without exposing the spec',
  { skip: !unix, timeout: 5000 }, async t => {
    const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'cockpit-local-supervisor-invalid-'));
    t.after(() => fs.rmSync(directory, { recursive: true, force: true }));
    const spec = path.join(directory, 'invalid.json');
    fs.writeFileSync(spec, '{"program":"secret-invalid-value"}');
    const supervisor = spawn(process.execPath, ['-e', source, '--', spec], { stdio: ['pipe', 'pipe', 'pipe'] });
    let stdout = '';
    supervisor.stdout.on('data', chunk => { stdout += chunk; });
    const result = await new Promise(resolve => supervisor.once('close', (code, signal) => resolve({ code, signal })));
    assert.deepEqual(result, { code: 1, signal: null });
    assert.ok(stdout.includes('INVALID_RUN_SPEC'));
    assert.ok(!stdout.includes('secret-invalid-value'));
  });

test('durable process ownership exists before the task program starts',
  { skip: !unix, timeout: 12000 }, async t => {
    const run = fixture(t, `
const fs = require('node:fs');
const record = JSON.parse(fs.readFileSync('process.json', 'utf8'));
fs.writeFileSync('observed.json', JSON.stringify(record));
setInterval(() => {}, 1000);
`);
    const observed = path.join(run.directory, 'observed.json');
    await until(() => fs.existsSync(observed), 'task did not observe process ownership');
    const record = JSON.parse(fs.readFileSync(observed, 'utf8'));
    assert.equal(record.state, 'running');
    assert.equal(record.supervisor.pid, run.supervisor.pid);
    assert.ok(record.supervisor.identity);
    assert.ok(record.group.pid > 0);
    assert.ok(record.group.identity);
    run.supervisor.stdin.end('cancel\n');
    await run.closed;
    const final = JSON.parse(fs.readFileSync(run.processFile, 'utf8'));
    assert.equal(final.state, 'finished');
    assert.equal(final.cleanup_complete, true);
  });

test('an unwritable process manifest prevents the task program from starting',
  { skip: !unix, timeout: 5000 }, async t => {
    const run = fixture(t, "require('node:fs').writeFileSync('unexpected.txt', 'started');",
      'fixture prompt\n', { manifestDirectory: true });
    assert.deepEqual(await run.closed, { code: 1, signal: null }, run.stderr());
    assert.equal(fs.existsSync(path.join(run.directory, 'unexpected.txt')), false);
    assert.ok(run.events().some(event => event.code === 'PROCESS_MANIFEST_FAILED'));
  });

test('a missing CLI executable returns a structured startup failure',
  { skip: !unix, timeout: 5000 }, async t => {
    const run = fixture(t, '', 'fixture prompt\n', {
      program: path.join(os.tmpdir(), 'cockpit-fixture-command-that-does-not-exist'),
    });
    assert.deepEqual(await run.closed, { code: 1, signal: null }, run.stderr());
    assert.ok(run.events().some(event => event.code === 'EXECUTABLE_NOT_FOUND'));
    assert.equal(run.events().at(-1).cleanup_complete, true);
  });
