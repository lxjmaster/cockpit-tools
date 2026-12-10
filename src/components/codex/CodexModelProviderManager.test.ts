import { resolveAccountUsageBaseUrl } from "../../utils/openaiOfficialUsage";
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';
import vm from 'node:vm';
import ts from 'typescript';
import { resolveCodexApiProviderPresetId, CODEX_API_PROVIDER_CUSTOM_ID } from '../../utils/codexProviderPresets';
import { isCodexApiKeyAccount } from '../../types/codex';
import type { CodexAccount } from '../../types/codex';
import { CodexCredentialRefreshPendingError, createCodexCredentialSaveRecovery } from '../../utils/codexCredentialSaveRecovery';
import {
  compareCodexModelProviderChatTestRecords,
  findCodexModelProviderForAccount,
  type CodexModelProviderChatTestRecord,
} from '../../services/codexModelProviderService';

// Execute the actual save handler with isolated IPC, rather than writing real account files.
const source = readFileSync(new URL('./CodexModelProviderManager.tsx', import.meta.url), 'utf8');
const start = source.indexOf('  const handleSaveApiKeyEdit =');
const end = source.indexOf('  }, [', start);
assert.ok(start > 0 && end > start);
const handler = `${source.slice(start, end)}  }, []); globalThis.save = handleSaveApiKeyEdit;`;

test('account save errors explain confirmed partial success and retain contention codes', () => {
  const file = ts.createSourceFile('manager.tsx', source, ts.ScriptTarget.Latest, true, ts.ScriptKind.TSX);
  let expression = '';
  function visit(node: ts.Node) {
    if (ts.isVariableDeclaration(node) && node.name.getText(file) === 'parseServiceError') {
      expression = node.initializer!.getText(file);
    }
    ts.forEachChild(node, visit);
  }
  visit(file);
  assert.ok(expression);
  const context: any = {
    useCallback: (value: unknown) => value, CodexCredentialRefreshPendingError,
    t: (_key: string, args: any) => typeof args === 'string' ? args
      : args.defaultValue.replace(/\{\{(\w+)\}\}/g, (_match: string, name: string) => args[name]),
  };
  vm.runInNewContext(ts.transpileModule(`globalThis.format = ${expression}`, {
    compilerOptions: { target: ts.ScriptTarget.ES2022 },
  }).outputText, context);
  for (const code of ['CODEX_LOCAL_ACCOUNT_TRANSPORT_BUSY', 'CODEX_LOCAL_ACCOUNT_REFRESH_BUSY']) {
    assert.match(context.format(code), /占用/);
    assert.ok(context.format(code).includes(code));
  }
  const message = context.format(new CodexCredentialRefreshPendingError('committed-account', 'fixture unavailable'));
  assert.match(message, /账户已保存/);
  assert.match(message, /重试刷新/);
  assert.match(message, /fixture unavailable/);
  assert.equal(context.format(new Error('fixture unrelated')), 'fixture unrelated');
});

test('switching a managed CLI to a gateway starts continuation through that gateway only', async () => {
  const file = ts.createSourceFile('manager.tsx', source, ts.ScriptTarget.Latest, true, ts.ScriptKind.TSX);
  let declaration: ts.Expression | undefined;
  function visit(node: ts.Node) {
    if (ts.isVariableDeclaration(node) && node.name.getText(file) === 'executeProviderLaunchPreview')
      declaration = node.initializer;
    ts.forEachChild(node, visit);
  }
  visit(file);
  assert.ok(declaration);
  const calls: string[][] = [];
  const run = vm.runInNewContext(ts.transpileModule(`(${declaration.getText(file)})`,
    { compilerOptions: { target: ts.ScriptTarget.ES2022 } }).outputText, {
    useCallback: (fn: unknown) => fn,
    providerLaunchPreview: {
      instanceId: 'cli-instance', instanceName: 'CLI',
      account: { id: 'custom-key' }, provider: { id: 'relay', baseUrl: 'https://fixture.invalid' },
    },
    setNotice() {},
    isCodexApiKeyAccount: () => true,
    updateAccountInstanceAccess() {},
    resolveCodexApiProviderPresetId: () => 'custom',
    resolveGatewayModeByWireApi: () => 'gateway',
    resolveProviderWireApi: () => 'responses',
    buildCodexProviderGatewayBindId: (id: string) => `gateway:${id}`,
    resolveCodexProviderBindAccountId: (_account: unknown, id: string) => id,
    async updateCodexInstance(payload: { bindAccountId: string }) {
      calls.push(['bind', payload.bindAccountId]);
      return { launchMode: 'cli' };
    },
    async startCodexInstance(id: string, options: { expectedSwitchBinding: string }) {
      calls.push(['start', id, options.expectedSwitchBinding]);
    },
    async switchInstanceAccount(id: string, binding: string) {
      calls.push(['switch', id, binding]);
      return false;
    },
    async reloadCurrentAccount() {},
    async reloadLocalAccessState() {},
    async reloadCodexInstances() {},
    setLastEnabledProviderId() {},
    setProviderLaunchPreview() {},
    parseServiceError: String,
    t: (key: string) => key,
  });
  assert.equal(await run(true), true);
  assert.equal(await run(false), true);
  assert.deepEqual(calls, [
    ['bind', 'gateway:custom-key'],
    ['start', 'cli-instance', 'gateway:custom-key'],
    ['switch', 'cli-instance', 'gateway:custom-key'],
  ]);
});

test('provider test order prefers successful providers with shorter total duration', () => {
  const fixture = {
    providerName: 'Fixture', wireApi: 'responses', accessMode: 'gateway',
    prompt: 'ping', timestamp: 0,
  } as const;
  const records: CodexModelProviderChatTestRecord[] = [
    { ...fixture, providerId: 'failed-first', success: false, durationMs: 1 },
    { ...fixture, providerId: 'slow', success: true, firstTextMs: 5, durationMs: 100 },
    { ...fixture, providerId: 'unknown', success: true },
    { ...fixture, providerId: 'fast', success: true, firstTextMs: 10, durationMs: 30 },
    { ...fixture, providerId: 'failed-second', success: false },
  ];
  assert.deepEqual(records.sort(compareCodexModelProviderChatTestRecords).map((item) => item.providerId),
    ['fast', 'slow', 'unknown', 'failed-first', 'failed-second']);
});

test('testing from a provider card selects only that provider', () => {
  const start = source.indexOf('  const openBatchTestModal =');
  const end = source.indexOf('  const markBatchTestCancelled =', start);
  assert.ok(start > 0 && end > start);
  const first = { id: 'first' };
  const second = { id: 'second' };
  let selected: string[] = [];
  const set = () => {};
  const open = vm.runInNewContext(ts.transpileModule(
    `${source.slice(start, end)}globalThis.open = openBatchTestModal;`,
    { compilerOptions: { target: ts.ScriptTarget.ES2022 } },
  ).outputText + '\nglobalThis.open;', {
    useCallback: (fn: unknown) => fn,
    filteredProviders: [first, second],
    selectedProviderIds: new Set([second.id]),
    getSelectedProviderApiKey: () => ({ id: 'key' }),
    batchTestSession: null,
    setBatchTestSelectedProviderIds: (ids: Set<string>) => { selected = [...ids]; },
    setBatchTestResultSelectedProviderIds: set, setBatchTestSearchQuery: set, setBatchTestFilter: set,
    setBatchTestModelId: set, setBatchTestModelCustom: set, setBatchTestError: set,
    setBatchTestCancelling: set, setBatchTestSession: set, setBatchTestStep: set, setBatchTestModalOpen: set,
  });
  open(first);
  assert.deepEqual(selected, [first.id]);
  open();
  assert.deepEqual(selected, [second.id]);
});

test('opening a provider’s instance configuration forwards the chosen ID and surfaces opener errors', async () => {
  const file = ts.createSourceFile('manager.tsx', source, ts.ScriptTarget.Latest, true, ts.ScriptKind.TSX);
  let action: ts.Expression | undefined;
  function visit(node: ts.Node) {
    if (ts.isVariableDeclaration(node) && node.name.getText(file) === 'handleOpenInstanceConfig') action = node.initializer;
    ts.forEachChild(node, visit);
  }
  visit(file);
  assert.ok(action);
  const opened: string[] = [];
  const notices: Array<{ tone: string; text: string } | null> = [];
  const context = {
    useCallback: (fn: unknown) => fn,
    setNotice(value: (typeof notices)[number]) { notices.push(value); },
    async openCodexInstanceConfigToml(id: string) {
      opened.push(id);
      if (id === 'missing') throw new Error('config missing');
    },
    parseServiceError: (error: Error) => error.message,
    t: (key: string, args: { error: string }) => `${key} ${args.error}`,
  };
  const run = vm.runInNewContext(ts.transpileModule(`(${action.getText(file)})`, {
    compilerOptions: { target: ts.ScriptTarget.ES2022 },
  }).outputText, context);
  await run('missing');
  assert.equal(notices[notices.length - 1]?.tone, 'error');
  assert.equal(notices[notices.length - 1]?.text, 'instances.form.codexQuickConfig.openFailed config missing');
  await run('separate-profile');
  assert.deepEqual(opened, ['missing', 'separate-profile']);
  assert.equal(notices[notices.length - 1], null);
});

test('provider dragging persists only the final order, even if mouse-up is handled twice', () => {
  const from = source.indexOf('  const stopProviderCustomSortDragging =');
  const to = source.indexOf('  const resetProviderCustomSortOrder =', from);
  assert.ok(from > 0 && to > from);
  const saved: string[][] = [];
  const context = {
    providerCustomSortProviderIds: ['p1', 'p2', 'p3'],
    draggedProviderCustomSortId: 'p1',
    dragOrderRef: { current: null },
    useCallback: (fn: unknown) => fn,
    saveProviderOrder: (order: string[]) => saved.push([...order]),
    setDraggedProviderCustomSortId() {},
    setProviderCustomSortDropTargetId() {},
    setDragOrder(order: string[] | null) {
      if (order) context.providerCustomSortProviderIds = order;
    },
    move: (_target: string) => {},
    stop: () => {},
  };
  const handlers = source.slice(from, to)
    + 'globalThis.move = handleProviderCustomSortDragMove; globalThis.stop = stopProviderCustomSortDragging;';
  vm.runInNewContext(ts.transpileModule(handlers, { compilerOptions: { target: ts.ScriptTarget.ES2022 } }).outputText, context);
  context.move('p2');
  context.move('p3');
  assert.equal(saved.length, 0);
  context.stop();
  context.stop();
  assert.deepEqual(saved, [['p2', 'p3', 'p1']]);
});

test('editing only a provider key retains each linked account mode and its model settings', async () => {
  const provider = {
    id: 'provider', name: 'Official endpoint', baseUrl: 'https://api.openai.com/v1',
    modelCatalog: ['provider-default'], wireApi: 'responses', supportsWebsockets: true,
    apiKeys: [{ id: 'key', apiKey: 'new-key', name: 'Key' }],
  };
  const account = {
    email: 'api@example.com', tokens: { access_token: '', id_token: '' }, created_at: 1, last_used: 1,
    id: 'old-id', auth_mode: 'apikey', openai_api_key: 'old-key', api_base_url: provider.baseUrl,
    api_provider_mode: 'custom', api_model_catalog: ['account-model'], api_wire_api: 'responses',
    api_sync_model_catalog_to_codex: true, api_supports_vision: true,
    api_model_vision_support: { 'account-model': true }, api_vision_routing_model: 'account-model',
    api_model_context_windows: { 'account-model': 256000 }, api_supports_websockets: false,
    account_name: 'Original',
  } as CodexAccount;
  const updates: unknown[][] = [];
  const context: Record<string, any> = {
    useCallback: (fn: unknown) => fn, saving: false, providers: [provider], accounts: [account],
    editingApiKey: { providerId: 'provider', apiKeyId: 'key', apiKey: 'new-key', originalApiKey: 'old-key' },
    isCodexApiKeyAccount, findCodexModelProviderForAccount, resolveCodexApiProviderPresetId, CODEX_API_PROVIDER_CUSTOM_ID, resolveAccountUsageBaseUrl,
    normalizeCodexModelProviderBaseUrl: (url: string) => url.replace(/\/+$/, '').toLowerCase(),
    resolveProviderWireApi: () => 'responses',
    updateApiKeyOnCodexModelProvider: async () => provider,
    updateCodexApiKeyCredentials: async (...args: unknown[]) => { updates.push(args); return { ...account, id: 'new-id' }; },
    reloadProviders: async () => {}, emitAccountsChanged: async () => {},
    setSaving() {}, setNotice() {}, setFormError() {}, setEditingApiKey() {}, t: (key: string) => key,
    parseServiceError: String,
  };
  context.credentialSaveRecovery = createCodexCredentialSaveRecovery(
    context.updateCodexApiKeyCredentials,
    async () => { throw new Error('Unexpected refresh retry'); },
  );
  vm.runInNewContext(ts.transpileModule(handler, { compilerOptions: { target: ts.ScriptTarget.ES2022 } }).outputText, context);
  await context.save();
  assert.equal(updates.length, 1);
  assert.equal(updates[0][1], 'new-key');
  assert.equal(updates[0][3], 'custom', 'official URL must not rewrite an existing custom mode');
  assert.deepEqual(updates[0][6], ['account-model']);
  assert.deepEqual(updates[0][8], { 'account-model': true });
  assert.equal(updates[0][9], 'account-model');
  assert.equal(updates[0][11], false);
  assert.equal(updates[0][12], true);
  assert.equal(updates[0][13], 'Original');
  assert.deepEqual(updates[0][14], { 'account-model': 256000 });
  context.credentialSaveRecovery.clear();
  account.api_provider_mode = 'openai_builtin';
  await context.save();
  assert.equal(updates[1][3], 'openai_builtin');
  context.credentialSaveRecovery.clear();
  account.api_base_url = undefined;
  await context.save();
  assert.equal(updates[2][3], 'openai_builtin', 'implicit official URL still links to the provider key');
});

test('provider key editing resumes a committed rotation at refresh and permits a changed draft', async () => {
  for (const changeDraft of [false, true]) {
    const provider = {
      id: 'provider', name: 'Relay', baseUrl: 'https://relay.invalid/v1',
      apiKeys: [{ id: 'key', apiKey: 'old-key', name: 'Key' }],
    };
    const account = {
      id: 'old-account', auth_mode: 'apikey', openai_api_key: 'old-key',
      api_base_url: provider.baseUrl, api_provider_mode: 'custom',
    } as CodexAccount;
    const writes: string[][] = [];
    const refreshes: string[] = [];
    let saved = account;
    let failRefresh = true;
    const context: Record<string, any> = {
      useCallback: (fn: unknown) => fn, saving: false, providers: [provider], accounts: [account],
      editingApiKey: { providerId: provider.id, apiKeyId: 'key', apiKey: 'rotated-key', originalApiKey: 'old-key' },
      isCodexApiKeyAccount, findCodexModelProviderForAccount, resolveCodexApiProviderPresetId, CODEX_API_PROVIDER_CUSTOM_ID, resolveAccountUsageBaseUrl,
      normalizeCodexModelProviderBaseUrl: (url: string) => url.replace(/\/+$/, '').toLowerCase(),
      resolveProviderWireApi: () => 'responses',
      async updateApiKeyOnCodexModelProvider(_provider: string, _keyId: string, apiKey: string) {
        provider.apiKeys[0].apiKey = apiKey;
        return provider;
      },
      reloadProviders: async () => {}, emitAccountsChanged: async () => {},
      setSaving(value: boolean) { context.saving = value; },
      setNotice() {}, setFormError(value: unknown) { context.error = value; },
      setEditingApiKey(value: unknown) { context.editingApiKey = value; },
      t: (key: string, args?: any) => args?.error ?? key, parseServiceError: String,
    };
    context.credentialSaveRecovery = createCodexCredentialSaveRecovery(
      async (accountId: string, apiKey: string) => {
        assert.equal(accountId, saved.id, 'The old account ID no longer exists after rotation');
        writes.push([accountId, apiKey]);
        saved = { ...saved, id: `saved-${apiKey}`, openai_api_key: apiKey };
        if (failRefresh) throw { code: 'CODEX_API_SERVICE_REFRESH_PENDING', accountId: saved.id, message: 'fixture unavailable' };
        return saved;
      },
      async accountId => {
        assert.equal(accountId, saved.id);
        refreshes.push(accountId);
        return saved;
      },
    );
    vm.runInNewContext(ts.transpileModule(handler, {
      compilerOptions: { target: ts.ScriptTarget.ES2022 },
    }).outputText, context);
    await context.save();
    assert.match(context.error, /账户已保存/);
    assert.ok(context.editingApiKey);
    failRefresh = false;
    if (changeDraft) context.editingApiKey.apiKey = 'changed-key';
    await context.save();
    assert.equal(context.error, null);
    assert.equal(context.editingApiKey, null);
    assert.deepEqual(writes, changeDraft
      ? [['old-account', 'rotated-key'], ['saved-rotated-key', 'changed-key']]
      : [['old-account', 'rotated-key']]);
    assert.deepEqual(refreshes, changeDraft ? [] : ['saved-rotated-key']);
  }
});
