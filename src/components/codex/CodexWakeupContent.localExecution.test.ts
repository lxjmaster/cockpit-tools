import assert from 'node:assert/strict';
import test from 'node:test';
import { readFileSync } from 'node:fs';
import vm from 'node:vm';
import ts from 'typescript';
import { deferred, settlePromises } from '../../../tests/helpers/reactHookHarness';
import { getCodexLocalTaskResult, shouldRetainLocalTaskProgress } from './codexWakeupTaskResult';

const source = ts.createSourceFile(
  'CodexWakeupContent.tsx',
  readFileSync(new URL('./CodexWakeupContent.tsx', import.meta.url), 'utf8'),
  ts.ScriptTarget.Latest, true, ts.ScriptKind.TSX,
);
function declaration(name: string): ts.VariableDeclaration {
  let found: ts.VariableDeclaration | undefined;
  const visit = (node: ts.Node) => {
    if (ts.isVariableDeclaration(node) && node.name.getText(source) === name) found = node;
    ts.forEachChild(node, visit);
  };
  visit(source);
  assert.ok(found, `Missing source handler ${name}`);
  return found;
}
function callback(name: string) {
  const initializer = declaration(name).initializer;
  assert.ok(initializer && ts.isCallExpression(initializer));
  return initializer.arguments[0].getText(source);
}
function javascriptCallback(name: string) {
  return ts.transpileModule(`(${callback(name)})`, {
    compilerOptions: { target: ts.ScriptTarget.ES2022 },
  }).outputText;
}

test('native and pool task execution needs no imported account while local account selection includes API keys', () => {
  const oauth = { id: 'oauth', email: 'oauth@example.invalid' };
  const api = { id: 'api', email: 'API key' };
  const filter = vm.runInNewContext(javascriptCallback('filterWakeupAccounts'), {
    accounts: [oauth, api], oauthAccounts: [oauth], wakeupAccountMetaMap: new Map(),
    normalizeWakeupTag: (value: string) => value,
    getCodexPlanFilterKey: () => 'unknown',
  });
  const filters = { query: '', planTypes: [], tags: [] };
  assert.deepEqual(Array.from(filter(filters, true), (account: any) => account.id), ['oauth', 'api']);
  assert.deepEqual(Array.from(filter(filters, false), (account: any) => account.id), ['oauth']);
  const resolve = vm.runInNewContext(javascriptCallback('resolveTaskAccountIds'), {
    allAccountIdSet: new Set(['oauth', 'api']), oauthAccountIdSet: new Set(['oauth']),
    filterExistingWakeupAccountIds: (ids: string[], existing: Set<string>) => ids.filter(id => existing.has(id)),
  });
  for (const kind of ['local_config', 'api_service_pool']) {
    assert.deepEqual(Array.from(resolve({
      execution_backend: 'codex_exec', account_ids: [], local_execution: { model_source: { kind } },
    })), [kind]);
  }
  assert.deepEqual(Array.from(resolve({ execution_backend: 'codex_exec', account_ids: ['api'] })), ['api']);
  assert.deepEqual(Array.from(resolve({ account_ids: ['api'] })), []);
});

test('invalidated runs expose the same guarded reconciliation entry as other stopped runs', () => {
  let condition: ts.Expression | undefined;
  const visit = (node: ts.Node) => {
    if (ts.isBinaryExpression(node)) {
      const element = ts.isParenthesizedExpression(node.right) ? node.right.expression : node.right;
      if (ts.isJsxSelfClosingElement(element)
        && element.tagName.getText(source) === 'CodexLocalRunReconciliation') condition = node.left;
    }
    ts.forEachChild(node, visit);
  };
  visit(source);
  assert.ok(condition, 'Missing actual reconciliation render condition');
  const visible = (status: string | undefined, running = false, preview = false) =>
    vm.runInNewContext(`Boolean(${condition!.getText(source)})`, {
      executionSession: {
        running, preview,
        records: [{ localResult: status ? { execution_status: status } : undefined }],
      },
    });
  for (const status of ['invalidated', 'cancelled', 'timed_out', 'interrupted']) {
    assert.equal(visible(status), true, status);
    assert.equal(visible(status, true), false, 'live work cannot be released');
    assert.equal(visible(status, false, true), false, 'previews cannot release runs');
  }
  assert.equal(visible('completed'), false);
  assert.equal(visible(undefined), false, 'legacy API records do not expose local recovery');
});

function harness(cancelError?: Error) {
  const admission = deferred<any>();
  const scopes: string[] = [];
  const released: string[] = [];
  const localResult = {
    execution_status: 'queued', business_status: 'not_evaluated',
    evidence_level: 'none', tool_count: 0,
  };
  const ctx: Record<string, any> = {
    crypto: { randomUUID: () => 'proposed' },
    i18n: { language: 'en' },
    t: (_key: string, options?: { defaultValue?: string }) => options?.defaultValue ?? _key,
    confirmDialog: async () => true,
    resolveTaskAccountIds: (task: any) => task.account_ids,
    executionSession: null,
    localStopRequestedRunId: null,
    setLocalStopRequestedRunId: (value: any) => {
      ctx.localStopRequestedRunId = typeof value === 'function' ? value(ctx.localStopRequestedRunId) : value;
    },
    setExecutionSessionFromHistory() {},
    setExecutionSession: (value: any) => {
      ctx.executionSession = typeof value === 'function' ? value(ctx.executionSession) : value;
    },
    setNotice: (value: any) => { ctx.notice = value; },
    refreshHistory() {},
    onRefreshAccounts: async () => { throw new Error('Local admission must not refresh quota'); },
    runTask: () => admission.promise,
    cancelTestScope: async (scope: string) => { scopes.push(scope); if (cancelError) throw cancelError; },
    releaseTestScope: async (scope: string) => { released.push(scope); },
    getCodexLocalTaskResult,
    shouldRetainLocalTaskProgress,
    describeLocalTaskError: (error: unknown, language: string) =>
      `${language.startsWith('zh') ? '本地任务停止失败' : 'Local task stop failed'} (${error instanceof Error ? error.message : String(error)})`,
    buildExecutionSession: (runId: string, triggerType: string, accountIds: string[], _prompt: unknown, taskId: string) => ({
      runId, triggerType, taskId, total: accountIds.length, completed: 0,
      successCount: 0, failureCount: 0, running: true, preview: false,
      records: accountIds.map((accountId) => ({ id: `${runId}-${accountId}`, accountId, status: 'pending' })),
    }),
  };
  const statusFunction = source.statements.find((node) =>
    ts.isFunctionDeclaration(node) && node.name?.text === 'executionStatusFromRecord');
  assert.ok(statusFunction);
  const script = `
    ${statusFunction.getText(source)}
    globalThis.run = ${callback('handleRunTask')};
    globalThis.progress = ${callback('applyProgressPayload')};
    globalThis.cancel = ${callback('cancelLocalTask')};
    globalThis.stopAvailable = () => (${declaration('canStopLocalTask').initializer!.getText(source)});
  `;
  vm.runInNewContext(ts.transpileModule(script, {
    compilerOptions: { target: ts.ScriptTarget.ES2022 },
  }).outputText, ctx);
  const record = (execution_status = 'queued') => ({
    id: 'record', run_id: 'canonical', account_id: 'one', account_email: 'one@example.test',
    success: execution_status === 'completed',
    local_result: { ...localResult, execution_status },
  });
  return {
    ctx, scopes, released, admission, record,
    async start() {
      const pending = ctx.run({
        id: 'task', name: 'Local task', account_ids: ['one'], execution_backend: 'codex_exec',
      });
      await settlePromises();
      return { pending };
    },
    result: () => ({
      run_id: 'canonical', runtime: {}, records: [record()], success_count: 0, failure_count: 0,
    }),
    cancel() { ctx.canStopLocalTask = ctx.stopAvailable(); return ctx.cancel(); },
  };
}

test('local admission adopts its canonical run before queued or running cancellation', async () => {
  const h = harness();
  const { pending } = await h.start();
  assert.equal(h.ctx.executionSession.localAdmissionPending, true);
  await h.cancel();
  assert.deepEqual(h.scopes, []);
  h.admission.resolve(h.result());
  await pending;
  assert.equal(h.ctx.executionSession.runId, 'canonical');
  assert.equal(h.ctx.executionSession.localAdmissionPending, false);
  for (const status of ['queued', 'pending_confirmation', 'preparing', 'running']) {
    h.ctx.localStopRequestedRunId = null;
    h.ctx.executionSession.records[0].localResult.execution_status = status;
    assert.equal(h.ctx.stopAvailable(), true);
    await h.cancel();
    assert.equal(h.scopes[h.scopes.length - 1], 'codex-local-task:canonical');
    assert.equal(h.ctx.executionSession.records[0].localResult.execution_status, status);
    await h.cancel();
  }
  assert.equal(h.scopes.length, 4, 'An accepted stop remains pending and cannot be submitted repeatedly');
  assert.deepEqual(h.released, [], 'The worker owns scope release');
  h.ctx.executionSession.records[0].localResult.execution_status = 'completed';
  assert.equal(h.ctx.stopAvailable(), false);
  h.ctx.executionSession.preview = true;
  h.ctx.executionSession.records[0].localResult.execution_status = 'queued';
  assert.equal(h.ctx.stopAvailable(), false);
});

test('canonical progress arriving before the enqueue reply retains its terminal state', async () => {
  const h = harness();
  const { pending } = await h.start();
  h.ctx.progress({
    run_id: 'canonical', task_id: 'task', phase: 'account_completed',
    current_account_id: 'one', item: h.record('completed'),
    total: 1, completed: 1, success_count: 1, failure_count: 0, running: false,
  });
  assert.equal(h.ctx.executionSession.runId, 'canonical');
  h.admission.resolve(h.result());
  await pending;
  assert.equal(h.ctx.executionSession.runId, 'canonical');
  assert.equal(h.ctx.executionSession.localAdmissionPending, false);
  assert.equal(h.ctx.executionSession.records[0].localResult.execution_status, 'completed');
  assert.equal(h.ctx.executionSession.completed, 1);
});

test('preparation and execution start events update the same local row without losing state', async () => {
  const h = harness();
  const { pending } = await h.start();
  h.admission.resolve(h.result());
  await pending;
  for (const executionStatus of ['preparing', 'running']) {
    h.ctx.progress({
      run_id: 'canonical', task_id: 'task', phase: 'account_started',
      current_account_id: 'one', item: h.record(executionStatus), account_ids: ['one'],
      total: 1, completed: 0, success_count: 0, failure_count: 0, running: true,
    });
    assert.equal(h.ctx.executionSession.records[0].localResult.execution_status, executionStatus);
    assert.equal(h.ctx.executionSession.records[0].status, executionStatus === 'preparing' ? 'pending' : 'running');
    assert.equal(h.ctx.stopAvailable(), true);
  }
});

test('a failed local stop exposes the error and permits a retry without inventing cancellation', async () => {
  const h = harness(new Error('stop unavailable'));
  const { pending } = await h.start();
  h.admission.resolve(h.result());
  await pending;
  await h.cancel();
  assert.match(h.ctx.executionSession.errorText, /stop unavailable/);
  assert.equal(h.ctx.localStopRequestedRunId, null);
  assert.equal(h.ctx.executionSession.records[0].localResult.execution_status, 'queued');
  await h.cancel();
  assert.equal(h.scopes.length, 2);
  assert.deepEqual(h.released, []);
});
