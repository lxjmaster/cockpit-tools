import assert from 'node:assert/strict';
import test from 'node:test';
import { createInstance } from 'i18next';
import zhCN from '../../locales/zh-CN.json';
import type { CodexWakeupTask } from '../../types/codexWakeup';
import { getCodexLocalTaskResult, getCodexWakeupTaskResult, shouldRetainLocalTaskProgress } from './codexWakeupTaskResult';

const task: CodexWakeupTask = {
  id: 'wakeup',
  name: 'Scheduled wakeup',
  enabled: true,
  account_ids: ['first', 'second'],
  schedule: { kind: 'daily', weekly_days: [] },
  created_at: 1,
  updated_at: 2,
  last_status: 'error',
};

async function translate() {
  const i18n = createInstance();
  await i18n.init({ lng: 'zh-CN', resources: { 'zh-CN': { translation: zhCN } } });
  return i18n.t.bind(i18n);
}

test('a proved startup failure is shown as execution failure with the real diagnostic', async () => {
  const t = await translate();
  const result = getCodexLocalTaskResult({
    execution_status: 'failed', business_status: 'not_evaluated',
    evidence_level: 'none', tool_count: 0,
    blocked_reason: 'CODEX_LOCAL_CLI_FAILED:Not a directory (os error 20)',
  }, t, 'zh-CN');
  assert.equal(result.tone, 'error');
  assert.match(result.summary, /执行失败/);
  assert.match(result.accountError ?? '', /Codex CLI.*Not a directory/);
  assert.doesNotMatch(result.accountError ?? '', /REPORT_INVALID/);
});
test('task-level failures show the reason instead of an account count, including legacy results', async () => {
  const t = await translate();
  for (const [message, summary] of [
    ['CODEX_CONFIRMATION_EXPIRED', '确认超时'],
    ['CODEX_CONFIRMATION_DECLINED', '已拒绝执行'],
    ['CODEX_CONFIRMATION_DECLINED_OR_EXPIRED', '已拒绝执行或确认超时'],
  ]) {
    assert.deepEqual(getCodexWakeupTaskResult({
      ...task,
      last_message: message,
      last_failure_count: message === 'CODEX_CONFIRMATION_DECLINED_OR_EXPIRED' ? 1 : undefined,
    }, t), { summary });
  }
});

test('a completed account batch shows its actual counts and the first recorded failure', async () => {
  const t = await translate();
  assert.deepEqual(getCodexWakeupTaskResult({
    ...task,
    last_message: 'Upstream rejected the model',
    last_duration_ms: 0,
    last_success_count: 1,
    last_failure_count: 1,
  }, t), {
    summary: '成功 1 个，失败 1 个',
    accountError: 'Upstream rejected the model',
  });
});

test('local results separate CLI completion, business outcome and independently verified evidence', async () => {
  const t = await translate();
  const local = {
    execution_status: 'completed', business_status: 'completed',
    evidence_level: 'agent_report', tool_count: 3,
  };
  assert.equal(getCodexLocalTaskResult(local, t).summary, '代理报告完成，业务结果未核验');
  assert.equal(getCodexLocalTaskResult(local, t).tone, 'pending');
  assert.equal(getCodexLocalTaskResult({ ...local, evidence_level: 'target_verified' }, t).summary, '业务结果已核验');
  for (const [business_status, summary] of [
    ['partial', '业务部分完成'], ['blocked', '业务受阻'], ['unknown', '业务结果待核对'],
  ]) {
    assert.deepEqual(getCodexWakeupTaskResult({
      ...task, last_status: 'success', last_success_count: 1,
      local_result: { ...local, business_status, blocked_reason: 'Required action unverified' },
    }, t), { summary, accountError: 'Required action unverified' });
  }
});

test('queued local results override legacy success counts and explain the actual waiting state', async () => {
  const t = await translate();
  const local = {
    execution_status: 'queued', business_status: 'not_evaluated',
    evidence_level: 'none', tool_count: 0,
  };
  assert.deepEqual(getCodexWakeupTaskResult({
    ...task, last_status: 'success', last_success_count: 1, local_result: local,
  }, t), { summary: '已排队' });
  assert.equal(getCodexLocalTaskResult({ ...local, execution_status: 'pending_confirmation' }, t).summary, '等待开始确认');
  assert.equal(getCodexLocalTaskResult(local, t, 'en').summary, 'Queued');
});

test('a late enqueue response cannot replace newer local execution progress', () => {
  const queued = {
    execution_status: 'queued', business_status: 'not_evaluated',
    evidence_level: 'none', tool_count: 0,
  };
  for (const execution_status of ['preparing', 'running', 'completed', 'failed', 'interrupted']) {
    assert.equal(shouldRetainLocalTaskProgress({ ...queued, execution_status }, queued), true);
  }
  assert.equal(shouldRetainLocalTaskProgress(undefined, queued), false);
  assert.equal(shouldRetainLocalTaskProgress(queued, queued), false);
  assert.equal(shouldRetainLocalTaskProgress(queued, { ...queued, execution_status: 'completed' }), false);
});

test('switching a task to API execution ignores an older local result', async () => {
  const t = await translate();
  const apiTask = {
    ...task, execution_backend: 'api_direct' as const,
    last_status: 'success', last_success_count: 1, last_failure_count: 0,
  };
  assert.deepEqual(getCodexWakeupTaskResult({
    ...apiTask,
    local_result: {
      execution_status: 'queued', business_status: 'not_evaluated',
      evidence_level: 'none', tool_count: 0,
    },
  }, t), getCodexWakeupTaskResult(apiTask, t));
});
