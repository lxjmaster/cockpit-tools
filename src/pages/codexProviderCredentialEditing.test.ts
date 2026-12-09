import { findCodexModelProviderAccountIds, findCodexModelProviderForAccount } from '../services/codexModelProviderService';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';
import vm from 'node:vm';
import ts from 'typescript';
import { buildCodexModelProviderAccountSnapshot, mergeCodexModelProviderCredentialInput } from '../utils/codexModelProviderAccountSync';
import { contextWindowDraftsFromRecord, parseContextWindowDrafts } from '../utils/codexModelContextWindows';
import { resolveCodexModelProviderForApiKey } from '../utils/codexModelProviderKeyConfig';
import { resolveCodexProviderCapabilityProfile } from '../utils/codexProviderGateway';
import { resolveOllamaLocalPlaceholderKey } from '../utils/codexProviderPresets';
import { resolveCodexModelProviderAccountName } from '../utils/codexModelProviderAccountName';

function handler(name: string, state: Record<string, any>) {
  const file = 'useCodexAccountsAccessController.tsx';
  const source = ts.createSourceFile(file, readFileSync(new URL(file, import.meta.url), 'utf8'), ts.ScriptTarget.Latest, true, ts.ScriptKind.TSX);
  let declaration: ts.VariableDeclaration | undefined;
  const declarations = new Map<string, ts.VariableDeclaration>();
  const visit = (node: ts.Node) => {
    if (ts.isVariableDeclaration(node)) {
      declarations.set(node.name.getText(source), node);
      if (node.name.getText(source) === name) declaration = node;
    }
    ts.forEachChild(node, visit);
  };
  visit(source);
  assert.ok(declaration);
  const setup = name === 'handleApiKeyLogin'
    ? ['effectiveApiKeyInput', 'apiModelFetchWireApi', 'apiModelFetchAuthScheme'].map(key => `globalThis.${key} = ${declarations.get(key)!.initializer!.getText(source)};`).join('\n')
    : '';
  const code = ts.transpileModule(`${setup}\nglobalThis.run = ${declaration.initializer!.getText(source)}`, {
    compilerOptions: { target: ts.ScriptTarget.ES2022 },
  }).outputText;
  vm.runInNewContext(code, state);
  return state.run as (...args: any[]) => Promise<any>;
}

function harness() {
  const account = { id: 'account', auth_mode: 'apikey', api_provider_id: 'provider',
    api_base_url: 'https://relay.example/v1', openai_api_key: 'sk-test' };
  const provider = { id: 'provider', name: 'Relay', baseUrl: account.api_base_url,
    wireApi: 'responses', supportsWebsockets: true, apiKeys: [{ id: 'key', name: 'Key', apiKey: 'sk-test' }],
    createdAt: 1, updatedAt: 1 };
  const writes: any[] = [];
  const snapshots: any[] = [];
  const state: Record<string, any> = {
    useCallback: (value: any) => value,
    useRef: (value: any) => state.modelFetchState ?? { current: value },
    resolveCodexProviderCapabilityProfile, resolveCodexModelProviderAccountName, resolveOllamaLocalPlaceholderKey,
    apiBaseUrlInput: account.api_base_url, apiKeyInput: account.openai_api_key,
    apiProviderPresetId: 'custom', selectedManagedProvider: provider, sponsorApiProviderTemplates: [],
    accounts: [account], editingApiKeyCredentialsId: 'account', editingApiKeyCredentialsValue: 'sk-test',
    editingApiBaseUrlCredentialsValue: account.api_base_url, editingApiProviderPresetId: 'custom',
    editingManagedProviderId: 'provider', editingNewManagedProviderNameInput: 'Relay',
    editingApiModelCatalogDraft: ['model'], editingApiModelContextWindowsInput: {},
    editingApiSyncModelCatalogToCodex: false, editingApiSyncModelCatalogToApiService: true, savingApiKeyCredentials: false,
    editingApiWireApi: 'chat_completions', editingApiSupportsWebsockets: true,
    selectedEditingManagedProvider: provider, selectedEditingManagedProviderApiKey: provider.apiKeys[0],
    validateApiKeyCredentialInputs: () => ({ ok: true, apiKey: 'sk-test', apiBaseUrl: account.api_base_url }),
    buildApiProviderPayload: () => ({ apiProviderMode: 'custom', apiProviderId: 'provider', apiProviderName: 'Relay',
      apiWireApi: 'responses', apiSupportsWebsockets: true }),
    buildCodexModelProviderAccountSnapshot, findCodexModelProviderAccountIds, findCodexModelProviderForAccount, mergeCodexModelProviderCredentialInput,
    parseContextWindowDrafts, resolveCodexModelProviderForApiKey, contextWindowDraftsFromRecord, isSameHttpBaseUrl: (a: string, b: string) => a === b,
    isRelayApiProviderTemplateId: () => false, resolveManagedProviderIdForAccount: () => 'provider',
    upsertCodexModelProviderFromCredential: async (input: any) => {
      writes.push(input);
      return { ...provider, wireApi: input.wireApi, supportsWebsockets: input.supportsWebsockets };
    },
    queryCodexModelProviderUsage: async () => ({ mode: 'unknown' }), reloadManagedProviders: async () => {},
    updateApiKeyCredentials: async (...args: any[]) => { snapshots.push(args); return account; },
    codexService: { syncCodexApiKeyProviderAccounts: async (input: any) => { snapshots.push(input); return 1; } },
    emitAccountsChanged: async () => {},
    setEditingApiCredentialsError: (value: unknown) => { state.error = value; },
    setEditingApiKeyCredentialsId: (value: unknown) => { state.modalId = value; },
    setSavingApiKeyCredentials: (value: unknown) => { state.busy = value; },
    setMessage: (value: unknown) => { state.message = value; },
    setApiKeyUsageMap() {}, setEditingApiKeyCredentialsValue() {}, setEditingApiKeyCredentialsVisible() {},
    setEditingApiBaseUrlCredentialsValue() {}, setEditingApiProviderPresetId() {}, setEditingManagedProviderId() {},
    setEditingManagedProviderApiKeyId() {}, setEditingNewManagedProviderNameInput() {}, setEditingApiModelCatalogInput() {},
    setEditingApiSyncModelCatalogToCodex() {}, setEditingApiSyncModelCatalogToApiService() {}, setEditingApiModelCatalogError() {},
    DEFAULT_CODEX_API_BASE_URL: 'https://api.openai.com/v1', DEFAULT_CODEX_API_PROVIDER_ID: 'custom',
    COCKPIT_API_PROVIDER_ID: 'cockpit', t: (key: string) => key,
    modalId: 'account', error: 'old error',
  };
  return { state, writes, snapshots };
}

test('explicit WebSocket false overrides the canonical provider when changing credentials', () => {
  const h = harness();
  const input = mergeCodexModelProviderCredentialInput(h.state.selectedEditingManagedProvider, {
    apiBaseUrl: 'https://relay.example/v1', apiKey: 'sk-test', wireApi: 'responses', supportsWebsockets: false,
  });
  assert.equal(input.supportsWebsockets, false);
});

for (const scheme of ['bearer', 'x-api-key', undefined] as const) {
  test(`quick switch persists the target authentication (${scheme ?? 'default'})`, async () => {
    const h = harness();
    Object.assign(h.state, {
      quickSwitchAccount: { ...h.state.accounts[0], api_auth_scheme: scheme === 'bearer' ? 'x-api-key' : 'bearer' },
      selectedQuickSwitchProvider: { ...h.state.selectedManagedProvider, wireApi: 'anthropic', authScheme: scheme },
      selectedQuickSwitchApiKey: h.state.selectedManagedProvider.apiKeys[0],
      setQuickSwitchSubmitting() {}, setQuickSwitchError(value: unknown) { h.state.error = value; },
      setQuickSwitchAccountId(value: unknown) { h.state.modalId = value; },
      setQuickSwitchProviderId() {}, setQuickSwitchApiKeyId() {},
    });
    await handler('handleSubmitQuickSwitch', h.state)();
    assert.equal(h.snapshots[0][10], 'anthropic');
    assert.equal(h.snapshots[0][15], scheme ?? 'x-api-key');
    assert.equal(h.state.modalId, null);
    assert.equal(h.state.error, null);
  });
}

for (const scheme of ['bearer', 'x-api-key'] as const) {
  test(`adding an Anthropic account preserves ${scheme} authentication and the API Service model choice`, async () => {
    const h = harness();
    Object.assign(h.state.selectedManagedProvider, { wireApi: 'anthropic', authScheme: scheme });
    const account = h.state.accounts[0];
    let added: any[] = [];
    Object.assign(h.state, {
      page: { setAddStatus() {}, setAddMessage() {} },
      isCodexApiKeyAccount: () => true,
      buildApiProviderPayload: () => ({ apiProviderMode: 'custom', apiProviderId: 'provider', apiProviderName: 'Relay' }),
      managedProviderId: 'provider',
      newManagedProviderNameInput: '',
      selectedManagedProviderApiKey: h.state.selectedManagedProvider.apiKeys[0],
      apiSyncModelCatalogToCodex: false,
      apiSyncModelCatalogToApiService: true,
      apiModelCatalogDraft: ['claude-model'],
      apiModelContextWindowsInput: {},
      setApiModelCatalogError() {},
      prefetchCodexLaunchModels() {},
      fetchAccounts: async () => {},
      fetchCurrentAccount: async () => {},
      assignCodexAccountsToTargetGroup: async () => {},
      syncImportedAccountsToApiService: async () => {},
      resolveCodexAccountDisplayName: () => account.id,
      maskAccountText: (value: string) => value,
      setApiKeyInput() {}, setApiBaseUrlInput() {}, setApiProviderPresetId() {},
      setManagedProviderId() {}, setManagedProviderApiKeyId() {}, setNewManagedProviderNameInput() {},
      closeAddModal() {}, setTimeout() {},
      codexService: { addCodexAccountWithApiKey: async (...args: any[]) => { added = args; return account; } },
    });
    await handler('handleApiKeyLogin', h.state)();
    assert.equal(h.state.apiModelFetchWireApi, 'anthropic');
    assert.equal(h.state.apiModelFetchAuthScheme, scheme);
    assert.equal(h.writes[0].wireApi, 'anthropic');
    assert.equal(h.writes[0].authScheme, scheme);
    assert.deepEqual(h.writes[0].modelCatalog, ['claude-model']);
    assert.equal(added[14], scheme);
    assert.equal(added[15], true);
  });
}

test('local Ollama can load models with a blank key and a remote endpoint still needs a key', async () => {
  const h = harness();
  const requests: any[] = [];
  const fetchSource = ts.createSourceFile('fetch.tsx', readFileSync(new URL('../components/codex/CodexProviderModelFetch.tsx', import.meta.url), 'utf8'), ts.ScriptTarget.Latest, true, ts.ScriptKind.TSX);
  const component = fetchSource.statements.find((node): node is ts.FunctionDeclaration => ts.isFunctionDeclaration(node) && node.name?.text === 'CodexProviderModelFetch');
  assert.ok(component);
  const dialogSource = ts.createSourceFile('dialog.tsx', readFileSync(new URL('CodexAddAccountDialog.tsx', import.meta.url), 'utf8'), ts.ScriptTarget.Latest, true, ts.ScriptKind.TSX);
  let apiKeyExpression = '';
  const visit = (node: ts.Node) => {
    if (ts.isJsxSelfClosingElement(node) && node.tagName.getText(dialogSource) === 'CodexProviderModelCatalog') {
      const attribute = node.attributes.properties.find((item): item is ts.JsxAttribute => ts.isJsxAttribute(item) && item.name.getText(dialogSource) === 'apiKey');
      if (attribute?.initializer && ts.isJsxExpression(attribute.initializer)) apiKeyExpression = attribute.initializer.expression!.getText(dialogSource);
    }
    ts.forEachChild(node, visit);
  };
  visit(dialogSource);
  assert.ok(apiKeyExpression);
  const state: Record<string, any> = {
    React: { Fragment: 'fragment', createElement: (type: unknown, props: any, ...children: any[]) => ({ type, props, children }) },
    RefreshCw: 'icon', ModalErrorMessage: 'error', useEffect() {},
    useState: (initial: unknown) => [initial, () => {}], useRef: (initial: unknown) => ({ current: initial }),
    useTranslation: () => ({ t: h.state.t }),
    async listModelProviderModels(request: any) { requests.push(request); return { models: [{ id: 'local-model' }] }; },
  };
  vm.runInNewContext(ts.transpileModule(`${component.getText(fetchSource).replace(/^export /, '')}; globalThis.render = CodexProviderModelFetch;`, {
    fileName: 'fetch.tsx', compilerOptions: { target: ts.ScriptTarget.ES2022, jsx: ts.JsxEmit.React },
  }).outputText, state);
  const render = (baseUrl: string) => {
    const apiKey = vm.runInNewContext(apiKeyExpression, { apiKeyInput: '', localPlaceholderKey: resolveOllamaLocalPlaceholderKey(baseUrl) });
    const wireApi = resolveCodexProviderCapabilityProfile({ baseUrl, presetId: 'ollama_local' }).wireApi;
    const tree = state.render({ baseUrl, apiKey, wireApi, onModels: (models: string[]) => { h.state.modelDraft = models.join('\n'); } });
    return tree.children.find((child: any) => child.type === 'button');
  };
  const local = render('http://127.0.0.1:11434/v1');
  assert.equal(local.props.disabled, false);
  local.props.onClick();
  await new Promise<void>(resolve => setImmediate(resolve));
  assert.equal(requests[0].apiKey, resolveOllamaLocalPlaceholderKey('http://127.0.0.1:11434/v1'));
  assert.equal(requests[0].wireApi, 'chat_completions');
  assert.equal(h.state.modelDraft, 'local-model');
  const remote = render('https://ollama.com/v1');
  assert.equal(remote.props.disabled, true);
  assert.equal(requests.length, 1);
});
