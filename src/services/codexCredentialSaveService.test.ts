import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';
import vm from 'node:vm';
import ts from 'typescript';
import {
  CodexCredentialRefreshPendingError,
  createCodexCredentialSaveRecovery,
  normalizeCodexCredentialSaveError,
} from '../utils/codexCredentialSaveRecovery';

// Execute the production service functions with the native IPC boundary isolated.
function service(invoke: (command: string, args: any) => Promise<unknown>) {
  const file = ts.createSourceFile('codexService.ts',
    readFileSync(new URL('./codexService.ts', import.meta.url), 'utf8'),
    ts.ScriptTarget.Latest, true, ts.ScriptKind.TS);
  const names = ['updateCodexApiKeyCredentials', 'retryCodexApiServiceRefresh'];
  const declarations = file.statements.filter(node =>
    ts.isFunctionDeclaration(node) && node.name && names.includes(node.name.text));
  assert.equal(declarations.length, names.length);
  const source = declarations.map(node => node.getText(file).replace(/^export /, '')).join('\n')
    + '\nglobalThis.service = { updateCodexApiKeyCredentials, retryCodexApiServiceRefresh };';
  const context: any = { invoke, normalizeCodexCredentialSaveError };
  vm.runInNewContext(ts.transpileModule(source, {
    compilerOptions: { target: ts.ScriptTarget.ES2022 },
  }).outputText, context);
  return context.service;
}

test('a successful credential update preserves the existing account response', async () => {
  const saved = { id: 'saved-account', auth_mode: 'apikey' };
  const calls: Array<{ command: string; args: any }> = [];
  const api = service(async (command, args) => { calls.push({ command, args }); return saved; });
  assert.equal(await api.updateCodexApiKeyCredentials('original', 'fixture-key'), saved);
  assert.equal(calls.length, 1);
  assert.equal(calls[0].command, 'update_codex_api_key_credentials');
  assert.equal(calls[0].args.accountId, 'original');
  assert.equal(calls[0].args.apiSyncModelCatalogToApiService, null);
});

test('the native saved-account outcome resumes at refresh without replaying the key edit', async () => {
  const calls: Array<{ command: string; args: any }> = [];
  const saved = { id: 'committed-new-id', auth_mode: 'apikey' };
  const api = service(async (command, args) => {
    calls.push({ command, args });
    if (command === 'update_codex_api_key_credentials') {
      throw { code: 'CODEX_API_SERVICE_REFRESH_PENDING', accountId: saved.id, message: 'fixture unavailable' };
    }
    assert.equal(command, 'codex_retry_api_service_refresh');
    assert.equal(args.accountId, saved.id);
    assert.equal('apiKey' in args, false);
    return saved;
  });
  const recovery = createCodexCredentialSaveRecovery(
    api.updateCodexApiKeyCredentials as (accountId: string, key: string) => Promise<any>,
    api.retryCodexApiServiceRefresh,
  );
  await assert.rejects(recovery.save('original-id', 'fixture-rotated'), error =>
    error instanceof CodexCredentialRefreshPendingError && error.accountId === saved.id);
  assert.equal(await recovery.save('original-id', 'fixture-rotated'), saved);
  assert.deepEqual(calls.map(call => call.command), [
    'update_codex_api_key_credentials', 'codex_retry_api_service_refresh',
  ]);
});

test('an account contention error remains an uncommitted failure', async () => {
  const api = service(async () => { throw 'CODEX_LOCAL_ACCOUNT_TRANSPORT_BUSY'; });
  await assert.rejects(api.updateCodexApiKeyCredentials('original', 'fixture-key'),
    error => error === 'CODEX_LOCAL_ACCOUNT_TRANSPORT_BUSY');
});
