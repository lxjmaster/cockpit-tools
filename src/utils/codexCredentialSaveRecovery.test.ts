import assert from 'node:assert/strict';
import test from 'node:test';
import type { CodexAccount } from '../types/codex';
import {
  CodexCredentialRefreshPendingError,
  createCodexCredentialSaveRecovery,
  normalizeCodexCredentialSaveError,
} from './codexCredentialSaveRecovery';

const account = (id: string) => ({ id, auth_mode: 'apikey' }) as CodexAccount;
const pending = (accountId: string) => ({
  code: 'CODEX_API_SERVICE_REFRESH_PENDING',
  accountId,
  message: 'fixture refresh unavailable',
});

test('a saved key rotation retries only the refresh using the committed account ID', async () => {
  const writes: string[] = [];
  const refreshes: string[] = [];
  let refreshFails = true;
  const recovery = createCodexCredentialSaveRecovery(
    async (accountId: string, _key: string) => {
      writes.push(accountId);
      throw pending('rotated-account');
    },
    async accountId => {
      refreshes.push(accountId);
      if (refreshFails) throw pending(accountId);
      return account(accountId);
    },
  );

  await assert.rejects(recovery.save('original-account', 'fixture-key'), {
    name: 'CodexCredentialRefreshPendingError',
    accountId: 'rotated-account',
  });
  await assert.rejects(recovery.save('original-account', 'fixture-key'));
  refreshFails = false;
  assert.equal((await recovery.save('original-account', 'fixture-key')).id, 'rotated-account');
  assert.deepEqual(writes, ['original-account']);
  assert.deepEqual(refreshes, ['rotated-account', 'rotated-account']);
});

test('changing the draft after a committed rotation writes to the current account', async () => {
  const writes: Array<[string, string, string]> = [];
  const recovery = createCodexCredentialSaveRecovery(
    async (accountId: string, key: string, model: string) => {
      writes.push([accountId, key, model]);
      if (writes.length === 1) throw pending('rotated-account');
      return account(accountId);
    },
    async () => { throw new Error('A changed draft must be saved before refreshing'); },
  );
  await assert.rejects(recovery.save('original-account', 'fixture-key', 'model-a'));
  await recovery.save('original-account', 'fixture-key', 'model-b');
  assert.deepEqual(writes, [
    ['original-account', 'fixture-key', 'model-a'],
    ['rotated-account', 'fixture-key', 'model-b'],
  ]);
});

test('completed account writes are reused while later editor steps are retried', async () => {
  let writes = 0;
  const recovery = createCodexCredentialSaveRecovery(
    async (_accountId: string, _key: string) => { writes += 1; return account('saved-account'); },
    async () => { throw new Error('A completed save needs no refresh retry'); },
  );
  await recovery.save('original-account', 'fixture-key');
  await recovery.save('original-account', 'fixture-key');
  await recovery.save('saved-account', 'fixture-key');
  assert.equal(writes, 1);
  recovery.clear();
  await recovery.save('saved-account', 'fixture-key');
  assert.equal(writes, 2);
});

test('ordinary save failures do not claim that an account has been committed', async () => {
  const writes: string[] = [];
  const recovery = createCodexCredentialSaveRecovery(
    async (accountId: string, _key: string) => {
      writes.push(accountId);
      throw 'CODEX_LOCAL_ACCOUNT_TRANSPORT_BUSY';
    },
    async () => { throw new Error('An uncommitted save cannot resume at refresh'); },
  );
  await assert.rejects(recovery.save('original-account', 'fixture-key'));
  await assert.rejects(recovery.save('original-account', 'fixture-key'));
  assert.deepEqual(writes, ['original-account', 'original-account']);
});

test('closing an editor prevents a late outcome from restoring its checkpoint', async () => {
  let reject!: (error: unknown) => void;
  let writes = 0;
  const recovery = createCodexCredentialSaveRecovery(
    async (_accountId: string, _key: string): Promise<CodexAccount> => {
      writes += 1;
      if (writes === 1) return new Promise((_resolve, failure) => { reject = failure; });
      return account('current-account');
    },
    async () => { throw new Error('The closed editor must not retain a refresh checkpoint'); },
  );
  const saving = recovery.save('original-account', 'fixture-key');
  const failed = assert.rejects(saving);
  recovery.clear();
  reject(pending('saved-by-closed-editor'));
  await failed;
  await recovery.save('original-account', 'fixture-key');
  assert.equal(writes, 2);
});

test('only a well-formed committed-save error is normalized', () => {
  const error = normalizeCodexCredentialSaveError(pending('saved-account'));
  assert.ok(error instanceof CodexCredentialRefreshPendingError);
  assert.equal(error.accountId, 'saved-account');
  assert.match(error.message, /账户已保存/);
  assert.equal(normalizeCodexCredentialSaveError(error), error);
  for (const invalid of [
    'CODEX_API_SERVICE_REFRESH_PENDING',
    { code: 'OTHER', accountId: 'saved-account', message: 'failure' },
    { code: 'CODEX_API_SERVICE_REFRESH_PENDING', accountId: '', message: 'failure' },
    { code: 'CODEX_API_SERVICE_REFRESH_PENDING', accountId: 'saved-account' },
  ]) {
    assert.equal(normalizeCodexCredentialSaveError(invalid), invalid);
  }
});
