import type { CodexAccount } from '../types/codex';

export class CodexCredentialRefreshPendingError extends Error {
  readonly code = 'CODEX_API_SERVICE_REFRESH_PENDING';

  constructor(
    readonly accountId: string,
    readonly refreshError: string,
  ) {
    super(`账户已保存，但 API 服务刷新失败：${refreshError}`);
    this.name = 'CodexCredentialRefreshPendingError';
  }
}

/** A committed account ID comes from the backend, never from guessing the new key. */
export function normalizeCodexCredentialSaveError(error: unknown): unknown {
  if (error instanceof CodexCredentialRefreshPendingError) return error;
  if (typeof error !== 'object' || error === null) return error;
  const value = error as Record<string, unknown>;
  return value.code === 'CODEX_API_SERVICE_REFRESH_PENDING'
    && typeof value.accountId === 'string' && value.accountId.trim().length > 0
    && typeof value.message === 'string'
    ? new CodexCredentialRefreshPendingError(value.accountId, value.message)
    : error;
}

/**
 * Keep checkpoints only for an open editor. Callers serialize submissions and
 * clear the session on close. A changed draft is saved against the committed ID.
 */
export function createCodexCredentialSaveRecovery<Args extends [string, ...unknown[]]>(
  write: (...args: Args) => Promise<CodexAccount>,
  refresh: (accountId: string) => Promise<CodexAccount>,
) {
  interface Checkpoint {
    accountId: string;
    input: string;
    account?: CodexAccount;
  }
  const checkpoints = new Map<string, Checkpoint>();
  let generation = 0;
  return {
    clear() { generation += 1; checkpoints.clear(); },
    async save(...args: Args): Promise<CodexAccount> {
      const startedGeneration = generation;
      const [requestedId, ...values] = args;
      let checkpoint = checkpoints.get(requestedId);
      const accountId = checkpoint?.accountId ?? requestedId;
      const input = JSON.stringify(values);
      const remember = (savedId: string, account?: CodexAccount) => {
        if (generation !== startedGeneration) return;
        if (checkpoint) Object.assign(checkpoint, { accountId: savedId, input, account });
        else checkpoint = { accountId: savedId, input, account };
        checkpoints.set(requestedId, checkpoint);
        checkpoints.set(savedId, checkpoint);
      };
      try {
        if (checkpoint?.input === input && checkpoint.account) return checkpoint.account;
        const saved = checkpoint?.input === input
          ? await refresh(accountId)
          : await write(...[accountId, ...values] as Args);
        remember(saved.id, saved);
        return saved;
      } catch (failure) {
        const error = normalizeCodexCredentialSaveError(failure);
        if (error instanceof CodexCredentialRefreshPendingError) remember(error.accountId);
        throw error;
      }
    },
  };
}
