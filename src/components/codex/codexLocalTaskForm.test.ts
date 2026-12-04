import assert from 'node:assert/strict';
import test from 'node:test';
import {
  buildLocalTaskConfig,
  createLocalTaskDraft,
  localTaskModelSourceNeedsAccount,
  validateLocalTaskDraft,
} from './codexLocalTaskForm';

test('local configuration edit preserves directories with spaces, dependency lists and permissions', () => {
  const config = {
    working_directory: '/tmp/work with spaces',
    config_source_home: '/tmp/codex home',
    profile_name: 'scheduled',
    sandbox_mode: 'read-only' as const,
    network_access: false,
    additional_writable_directories: ['/tmp/downloads with spaces', '/tmp/output'],
    required_dependencies: {
      commands: ['lark-cli'],
      skills: ['lark-approval', 'lark-shared'],
      mcp_servers: ['required-server'],
    },
    timeout_seconds: 91,
    workflow: 'feishu_approval' as const,
    tool_write_authorizations: ['feishu_approval.approve'],
  };
  const draft = createLocalTaskDraft(config);
  assert.deepEqual(buildLocalTaskConfig(draft), config);
  draft.requiredCommands = ' lark-cli \n\nlark-cli\n/opt/tools/command with spaces';
  assert.deepEqual(buildLocalTaskConfig(draft).required_dependencies.commands, [
    'lark-cli', '/opt/tools/command with spaces',
  ]);
});

test('old tasks remain unconfirmed and permission edits do not mutate the saved config', () => {
  const config = buildLocalTaskConfig(createLocalTaskDraft());
  assert.equal(config.tool_write_authorizations, undefined);
  const saved = {
    ...config, tool_write_authorizations: ['feishu_approval.approve'],
  };
  const draft = createLocalTaskDraft(saved);
  draft.toolWriteAuthorizations += '\nfeishu_approval.reject';
  assert.deepEqual(saved.tool_write_authorizations, ['feishu_approval.approve']);
  assert.deepEqual(buildLocalTaskConfig(draft).tool_write_authorizations, [
    'feishu_approval.approve', 'feishu_approval.reject',
  ]);
});
test('local drafts validate single execution context and reject incompatible schedules before save', () => {
  const draft = { ...createLocalTaskDraft(), modelSource: 'account' as const, workingDirectory: '/tmp/work' };
  assert.equal(validateLocalTaskDraft(draft, ['one'], false, 'daily'), undefined);
  assert.equal(validateLocalTaskDraft(draft, ['one', 'two'], false, 'daily'), 'oneAccount');
  assert.equal(validateLocalTaskDraft(draft, [], false, 'daily'), 'oneAccount');
  assert.equal(validateLocalTaskDraft({ ...draft, modelSource: 'api_service_pool' }, [], true, 'daily'), undefined);
  assert.equal(validateLocalTaskDraft(draft, ['one'], false, 'quota_reset'), 'quotaReset');
  assert.equal(validateLocalTaskDraft({ ...draft, workingDirectory: ' ' }, ['one'], false, 'daily'), 'workingDirectory');
  for (const timeoutSeconds of ['', '0', '-1', 'NaN', '1.5', 'Infinity']) {
    assert.equal(validateLocalTaskDraft({ ...draft, timeoutSeconds }, ['one'], false, 'daily'), 'timeout');
  }
});

test('saved and loaded command network access matches the selected sandbox capability', () => {
  const base = buildLocalTaskConfig(createLocalTaskDraft());
  for (const sandbox_mode of ['read-only', 'workspace-write', 'danger-full-access'] as const) {
    for (const requested of [false, true]) {
      const expected = sandbox_mode === 'read-only' ? false : sandbox_mode === 'danger-full-access' ? true : requested;
      const draft = createLocalTaskDraft({ ...base, sandbox_mode, network_access: requested });
      assert.equal(draft.networkAccess, expected);
      assert.equal(buildLocalTaskConfig({ ...draft, networkAccess: requested }).network_access, expected);
    }
  }
});


test('new local tasks reuse native identity and network configuration without importing an account', () => {
  const draft = { ...createLocalTaskDraft(), workingDirectory: '~/Projects/example' };
  assert.equal(validateLocalTaskDraft(draft, [], false, 'daily'), undefined);
  const config = buildLocalTaskConfig(draft);
  assert.deepEqual(config.model_source, { kind: 'local_config' });
  assert.equal(config.network_policy, 'inherit');
  assert.equal(draft.followSourceModel, true);
  assert.deepEqual(config.required_dependencies, { commands: [], skills: [], mcp_servers: [] });
  const pool = buildLocalTaskConfig({ ...draft, modelSource: 'api_service_pool', apiServiceKeyId: 'selected-key-id' });
  assert.deepEqual(pool.model_source, { kind: 'api_service_pool', api_key_id: 'selected-key-id' });
});

test('model source determines account requirements without making every local task single-account', () => {
  const base = { ...createLocalTaskDraft(), workingDirectory: '/tmp/work' };
  assert.equal(localTaskModelSourceNeedsAccount('local_config'), false);
  assert.equal(localTaskModelSourceNeedsAccount('api_service_pool'), false);
  assert.equal(localTaskModelSourceNeedsAccount('account'), true);
  assert.equal(validateLocalTaskDraft({ ...base, modelSource: 'local_config' }, [], false, 'daily'), undefined);
  assert.equal(validateLocalTaskDraft({ ...base, modelSource: 'api_service_pool' }, [], false, 'daily'), undefined);
  assert.equal(validateLocalTaskDraft({ ...base, modelSource: 'account' }, [], false, 'daily'), 'oneAccount');
  assert.equal(validateLocalTaskDraft({ ...base, modelSource: 'account' }, ['account'], false, 'daily'), undefined);
  assert.equal(validateLocalTaskDraft({ ...base, modelSource: 'account' }, ['first', 'second'], false, 'daily'), 'oneAccount');
});

test('advanced dependency checks remain optional and generic across all model sources', () => {
  const base = { ...createLocalTaskDraft(), workingDirectory: '/tmp/work' };
  for (const modelSource of ['local_config', 'account', 'api_service_pool'] as const) {
    const config = buildLocalTaskConfig({
      ...base,
      modelSource,
      apiServiceKeyId: modelSource === 'api_service_pool' ? 'pool' : '',
      requiredCommands: '',
      requiredSkills: '',
      requiredMcpServers: '',
    });
    assert.deepEqual(config.required_dependencies, { commands: [], skills: [], mcp_servers: [] });
  }
  const configured = buildLocalTaskConfig({
    ...base,
    requiredCommands: 'git\nnode',
    requiredSkills: 'local-skill',
    requiredMcpServers: 'local-server',
  });
  assert.deepEqual(configured.required_dependencies, {
    commands: ['git', 'node'],
    skills: ['local-skill'],
    mcp_servers: ['local-server'],
  });
});

test('custom workflow adapter ids survive the local task wire round trip', () => {
  const config = buildLocalTaskConfig({
    ...createLocalTaskDraft(),
    workingDirectory: '/tmp/work',
    workflow: 'custom_provider',
  });
  assert.equal(config.workflow, 'custom_provider');
  assert.equal(createLocalTaskDraft(config).workflow, 'custom_provider');
});
