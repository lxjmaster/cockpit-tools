// Embedded by the desktop runner. stdin is a host-lifetime pipe, not the CLI prompt.
const { spawn, execFileSync } = require('node:child_process');
const fs = require('node:fs');
const path = require('node:path');
const { constants } = require('node:os');

const GRACE_MS = 5000;
const FORCE_MS = 1500;
let child;
let childExited = false;
let childCode = 1;
let stopping = false;
let cancelled = false;
let reason;
let finished = false;
let outputAvailable = true;
let poll;
let graceTimer;
let forceTimer;
let spec;
let supervisorIdentity;
let groupIdentity;

// The private group starts as a gate. The actual CLI cannot start until the
// supervisor has durably recorded that group's identity and releases the gate.
const GATE_SOURCE = String.raw`
const { spawn } = require('node:child_process');
const fs = require('node:fs');
const { constants } = require('node:os');
let started = false;
let control = '';
process.stdin.setEncoding('utf8');
process.stdin.on('data', chunk => {
  if (started) return;
  control += chunk;
  if (!control.includes('\n')) return;
  if (control !== 'start\n') process.exit(1);
  started = true;
  try {
    const spec = JSON.parse(fs.readFileSync(process.argv.at(-1), 'utf8'));
    const prompt = fs.readFileSync(spec.promptFile);
    const cli = spawn(spec.program, spec.args, {
      cwd: spec.cwd, env: process.env, stdio: ['pipe', 'inherit', 'inherit'],
    });
    cli.once('error', error => {
      const code = error.code === 'ENOENT' ? 'EXECUTABLE_NOT_FOUND'
        : error.code === 'EACCES' ? 'EXECUTABLE_NOT_PERMITTED' : 'SPAWN_FAILED';
      process.stdout.write(JSON.stringify({ type: 'cockpit.process.error', code }) + '\n',
        () => process.exit(1));
    });
    cli.once('exit', (code, signal) => process.exit(
      code ?? (signal ? 128 + (constants.signals[signal] ?? 1) : 1),
    ));
    cli.stdin.on('error', error => { if (error.code !== 'EPIPE') process.exit(1); });
    cli.stdin.end(prompt);
    process.stdin.pause();
  } catch { process.exit(1); }
});
process.stdin.on('end', () => { if (!started) process.exit(130); });
process.stdin.on('error', () => { if (!started) process.exit(130); });
process.stdin.resume();
`;

function processIdentity(pid) {
  const value = execFileSync('/bin/ps', [
    '-p', String(pid), '-o', 'lstart=', '-o', 'comm=',
  ], { encoding: 'utf8', timeout: 500, stdio: ['ignore', 'pipe', 'ignore'] }).trim();
  if (!value) throw new Error();
  return value;
}

function writeProcessManifest(state, cleanupComplete = false) {
  if (!spec?.processFile || !supervisorIdentity) throw new Error();
  const record = {
    version: 1,
    state,
    supervisor: { pid: process.pid, identity: supervisorIdentity },
    group: child?.pid && groupIdentity ? { pid: child.pid, identity: groupIdentity } : null,
    cleanup_complete: cleanupComplete,
  };
  const temporary = `${spec.processFile}.${process.pid}.tmp`;
  let fd;
  try {
    fd = fs.openSync(temporary, 'wx', 0o600);
    fs.writeFileSync(fd, JSON.stringify(record));
    fs.fsyncSync(fd);
    fs.closeSync(fd);
    fd = undefined;
    fs.renameSync(temporary, spec.processFile);
  } finally {
    if (fd !== undefined) fs.closeSync(fd);
    try { fs.unlinkSync(temporary); } catch {}
  }
}

function emit(event) {
  if (outputAvailable) process.stdout.write(`${JSON.stringify(event)}\n`);
}

function signalGroup(signal) {
  if (!child?.pid) return;
  try {
    process.kill(-child.pid, signal);
  } catch (error) {
    if (error.code !== 'ESRCH') emit({ type: 'cockpit.process.error', code: 'GROUP_SIGNAL_FAILED' });
  }
}

function groupIsRunning() {
  if (!child?.pid) return false;
  try {
    process.kill(-child.pid, 0);
  } catch (error) {
    if (error.code === 'ESRCH') return false;
    return true;
  }
  // Reparented grandchildren can briefly remain zombies. They cannot execute work,
  // and only their adopting parent can reap them. Inspect this private group only.
  try {
    const output = execFileSync('/bin/ps', [
      '-o', 'pid=,pgid=,stat=', '-g', String(child.pid),
    ], { encoding: 'utf8', timeout: 300, stdio: ['ignore', 'pipe', 'ignore'] });
    const members = output.split('\n').flatMap(line => {
      const match = line.match(/^\s*(\d+)\s+(\d+)\s+(\S+)/);
      return match && Number(match[2]) === child.pid ? [match[3]] : [];
    });
    // An unrecognized ps result must not be reported as verified cleanup.
    return members.length === 0 || members.some(state => !state.startsWith('Z'));
  } catch (error) {
    if (error.status === 1) {
      try { process.kill(-child.pid, 0); } catch (signalError) {
        if (signalError.code === 'ESRCH') return false;
      }
    }
    return true;
  }
}

function finish(cleanupComplete) {
  if (finished) return;
  finished = true;
  clearInterval(poll);
  clearTimeout(graceTimer);
  clearTimeout(forceTimer);
  process.stdin.pause();
  process.stdin.removeAllListeners();
  process.stdin.destroy();
  const code = cancelled ? 130 : cleanupComplete ? childCode : 1;
  if (spec?.processFile && supervisorIdentity) {
    try { writeProcessManifest('finished', cleanupComplete); } catch {
      emit({ type: 'cockpit.process.error', code: 'PROCESS_MANIFEST_FAILED' });
    }
  }
  emit({
    type: 'cockpit.process.exited',
    pid: child?.pid ?? null,
    supervisor_pid: process.pid,
    exit_code: code,
    child_exit_code: childExited ? childCode : null,
    cancelled,
    reason: reason ?? 'child_exit',
    cleanup_complete: cleanupComplete,
  });
  // Bound shutdown even if the host's output pipe is unavailable or backed up.
  const forcedExit = setTimeout(() => process.exit(code), 250);
  if (outputAvailable) {
    process.stdout.write('', () => {
      clearTimeout(forcedExit);
      process.exit(code);
    });
  } else {
    clearTimeout(forcedExit);
    process.exit(code);
  }
}

function checkCleanup() {
  if (childExited && !groupIsRunning()) finish(true);
}

function stop(stopReason, isCancellation = true) {
  if (finished) return;
  if (isCancellation && !cancelled) {
    cancelled = true;
    reason = stopReason;
  }
  if (stopping) return;
  stopping = true;
  reason ??= stopReason;
  signalGroup('SIGTERM');
  poll = setInterval(checkCleanup, 50);
  graceTimer = setTimeout(() => {
    signalGroup('SIGKILL');
    forceTimer = setTimeout(() => {
      checkCleanup();
      if (!finished) finish(false);
    }, FORCE_MS);
    checkCleanup();
  }, GRACE_MS);
  checkCleanup();
}

function startupError(code) {
  emit({ type: 'cockpit.process.error', code });
  childExited = true;
  childCode = 1;
  stop('startup_error', false);
}

process.stdout.on('error', () => {
  outputAvailable = false;
  stop('host_output_closed');
});
process.stderr.on('error', () => stop('host_output_closed'));
process.on('SIGTERM', () => stop('signal'));
process.on('SIGINT', () => stop('signal'));
process.stdin.on('end', () => stop('host_disconnected'));
process.stdin.on('error', () => stop('host_disconnected'));
process.stdin.setEncoding('utf8');
let control = '';
process.stdin.on('data', chunk => {
  control += chunk;
  let newline;
  while ((newline = control.indexOf('\n')) >= 0) {
    const message = control.slice(0, newline).trim();
    control = control.slice(newline + 1);
    if (message === 'cancel') stop('cancel');
  }
  if (control.length > 256) stop('invalid_control');
});
process.stdin.resume();

if (process.platform === 'win32') {
  startupError('UNSUPPORTED_PLATFORM');
} else {
  let valid = false;
  let specPath;
  try {
    specPath = process.argv.at(-1);
    if (!specPath || !path.isAbsolute(specPath)) throw new Error();
    spec = JSON.parse(fs.readFileSync(specPath, 'utf8'));
    if (!path.isAbsolute(spec.program) || !Array.isArray(spec.args)
        || spec.args.some(value => typeof value !== 'string')
        || !path.isAbsolute(spec.cwd) || !path.isAbsolute(spec.promptFile)
        || !path.isAbsolute(spec.processFile)) throw new Error();
    fs.accessSync(spec.promptFile, fs.constants.R_OK);
    valid = true;
  } catch {
    startupError('INVALID_RUN_SPEC');
  }
  if (valid && !stopping) {
    try {
      supervisorIdentity = processIdentity(process.pid);
      writeProcessManifest('starting');
    } catch {
      startupError('PROCESS_MANIFEST_FAILED');
    }
    if (!stopping) try {
      child = spawn(process.execPath, ['-e', GATE_SOURCE, '--', specPath], {
        cwd: spec.cwd,
        env: process.env,
        detached: true,
        stdio: ['pipe', 'inherit', 'inherit'],
      });
      child.once('error', error => startupError(
        error.code === 'ENOENT' ? 'EXECUTABLE_NOT_FOUND'
          : error.code === 'EACCES' ? 'EXECUTABLE_NOT_PERMITTED' : 'SPAWN_FAILED',
      ));
      child.once('exit', (code, signal) => {
        childExited = true;
        childCode = code ?? (signal ? 128 + (constants.signals[signal] ?? 1) : 1);
        stop('child_exit', false);
      });
      child.stdin.on('error', error => {
        if (error.code !== 'EPIPE') stop('prompt_pipe_failed');
      });
      child.once('spawn', () => {
        try {
          groupIdentity = processIdentity(child.pid);
          writeProcessManifest('running');
        } catch {
          startupError('PROCESS_MANIFEST_FAILED');
          return;
        }
        emit({
          type: 'cockpit.process.started',
          pid: child.pid,
          supervisor_pid: process.pid,
        });
        if (stopping) {
          signalGroup('SIGTERM');
        } else {
          child.stdin.end('start\n');
        }
      });
    } catch {
      startupError('SPAWN_FAILED');
    }
  }
}
