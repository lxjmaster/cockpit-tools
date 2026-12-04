import assert from 'node:assert/strict';
import test from 'node:test';
import { loadHookModule } from '../../tests/helpers/reactHookHarness';

test('local reconciliation defaults to inspection and sends explicit review separately', async () => {
  const calls: any[] = [];
  const { exports } = loadHookModule(new URL('./codexWakeupService.ts', import.meta.url), {
    '@tauri-apps/api/core': {
      invoke: async (command: string, payload: any) => {
        assert.equal(command, 'codex_wakeup_reconcile_local_run');
        calls.push(payload);
        return {
          resolved: payload.effectsReviewed, processClear: true, unknownOperations: 0,
          requiresManualReview: !payload.effectsReviewed, artifactDirectory: '/private/run', message: 'receipt',
        };
      },
    },
  });
  const inspection = await exports.reconcileCodexLocalRun('run');
  assert.equal(inspection.requires_manual_review, true);
  assert.equal(inspection.artifact_directory, '/private/run');
  assert.equal((await exports.reconcileCodexLocalRun('run', true)).resolved, true);
  assert.deepEqual(JSON.parse(JSON.stringify(calls)), [
    { runId: 'run', effectsReviewed: false }, { runId: 'run', effectsReviewed: true },
  ]);
});

test('local task configuration survives the frontend wire round trip without changing legacy tasks', async () => {
  const { exports } = loadHookModule(new URL('./codexWakeupService.ts', import.meta.url), {
    '@tauri-apps/api/core': {
      invoke: async (_command: string, payload: any) => {
        assert.equal(payload.tasks[0].executionBackend, 'codex_exec');
        assert.equal(payload.tasks[0].localExecution.workingDirectory, '/tmp/local task');
        assert.equal(payload.tasks[0].localExecution.sandboxMode, 'workspace-write');
        assert.deepEqual(payload.tasks[0].localExecution.requiredDependencies.commands, ['lark-cli']);
        assert.deepEqual(payload.tasks[0].localExecution.toolWriteAuthorizations, ['feishu_approval.approve']);
        assert.equal(payload.tasks[0].localExecution.networkPolicy, 'inherit');
        assert.deepEqual(JSON.parse(JSON.stringify(payload.tasks[0].localExecution.modelSource)), { kind: 'api_service_pool', apiKeyId: 'existing-scope' });
        assert.equal(payload.tasks[1].executionBackend, undefined);
        assert.equal(payload.tasks[1].localExecution, undefined);
        return payload;
      },
    },
  });
  const legacy = {
    id: 'legacy', name: 'Wakeup', enabled: true, account_ids: ['one'],
    schedule: { kind: 'daily', weekly_days: [], daily_time: '09:00' }, created_at: 1, updated_at: 1,
  };
  const local = {
    ...legacy, id: 'local', execution_backend: 'codex_exec',
    local_execution: {
      working_directory: '/tmp/local task', config_source_home: '/tmp/source home',
      sandbox_mode: 'workspace-write', network_access: true,
      network_policy: 'inherit', model_source: { kind: 'api_service_pool', api_key_id: 'existing-scope' },
      additional_writable_directories: ['/tmp/downloads'], timeout_seconds: 1200,
      required_dependencies: { commands: ['lark-cli'], skills: ['lark-approval'], mcp_servers: [] },
      workflow: 'feishu_approval',
      tool_write_authorizations: ['feishu_approval.approve'],
    },
  };
  const state = await exports.saveCodexWakeupState(true, [local, legacy], []);
  assert.deepEqual(JSON.parse(JSON.stringify(state.tasks[0].local_execution)), local.local_execution);
  assert.equal(state.tasks[0].execution_backend, 'codex_exec');
  assert.equal(state.tasks[1].execution_backend, undefined);
});

test('Codex wakeup service round-trips a quota-reset delay and older schedules without one', async () => {
  const { exports } = loadHookModule(new URL('./codexWakeupService.ts', import.meta.url), {
    '@tauri-apps/api/core': {
      invoke: async (command: string, payload: any) => {
        assert.equal(command, 'codex_wakeup_save_state');
        assert.equal(payload.tasks[0].schedule.quotaResetDelayMinutes, 5);
        assert.equal(payload.tasks[1].schedule.quotaResetDelayMinutes, undefined);
        return payload;
      },
    },
  });
  const oldTask = {
    id: 'old', name: 'Old task', enabled: true, account_ids: ['fixture'],
    schedule: { kind: 'quota_reset', weekly_days: [], quota_reset_window: 'primary_window' },
    created_at: 1, updated_at: 1,
  };
  const delayed = { ...oldTask, id: 'delayed', schedule: { ...oldTask.schedule, quota_reset_delay_minutes: 5 } };
  const state = await exports.saveCodexWakeupState(true, [delayed, oldTask], []);
  assert.equal(state.tasks[0].schedule.quota_reset_delay_minutes, 5);
  assert.equal(state.tasks[1].schedule.quota_reset_delay_minutes, undefined);
});

test('Codex wakeup service preserves dynamic pool tasks and reports the executed roster', async () => {
  const calls: string[] = [];
  const { exports } = loadHookModule(new URL('./codexWakeupService.ts', import.meta.url), {
    '@tauri-apps/api/core': {
      invoke: async (command: string, payload: any) => {
        calls.push(command);
        if (command === 'codex_wakeup_get_pool_accounts') return ['second', 'first'];
        assert.equal(command, 'codex_wakeup_save_state');
        assert.equal(payload.tasks[0].useApiServicePool, true);
        assert.equal(payload.tasks[0].accountIds.length, 0);
        return payload;
      },
    },
  });
  const state = await exports.saveCodexWakeupState(true, [{
    id: 'pool', name: 'Pool', enabled: true, account_ids: [], use_api_service_pool: true,
    schedule: { kind: 'startup', weekly_days: [] }, created_at: 1, updated_at: 1,
  }], []);
  assert.equal(state.tasks[0].use_api_service_pool, true);
  assert.equal(state.tasks[0].account_ids.length, 0);
  assert.deepEqual(await exports.loadCodexWakeupPoolAccounts(), ['second', 'first']);
  const progress = exports.fromRawWakeupProgressPayload({
    runId: 'run', triggerType: 'startup', total: 2, running: true,
    phase: 'batch_started', accountIds: ['second', 'first'],
  });
  assert.deepEqual(progress.account_ids, ['second', 'first']);
  assert.deepEqual(calls, ['codex_wakeup_save_state', 'codex_wakeup_get_pool_accounts']);
});

test('wakeup history preserves HTTP statuses and supports older results', async () => {
  const record = {
    id: 'current', runId: 'run', timestamp: 2, triggerType: 'scheduled',
    accountId: 'oauth-a', accountEmail: 'oauth-a@example.invalid', success: true,
  };
  const { exports } = loadHookModule(new URL('./codexWakeupService.ts', import.meta.url), {
    '@tauri-apps/api/core': {
      invoke: async (command: string) => {
        assert.equal(command, 'codex_wakeup_load_history');
        return {
          records: [{ ...record, httpStatus: 201 }, { ...record, id: 'older', timestamp: 1 }],
          migrationPending: false, migrationError: null,
        };
      },
    },
  });
  const history = await exports.loadCodexWakeupHistory();
  assert.equal(history.records[0].http_status, 201);
  assert.equal(history.records[1].http_status, undefined);
});
