import type { TFunction } from 'i18next';
import type { CodexLocalTaskResult, CodexWakeupTask } from '../../types/codexWakeup';
import { codexBackgroundError } from '../../utils/codexBackgroundError';
import { describeLocalTaskError } from '../../utils/codexLocalTaskError';

function formatFailureReason(message: string, t: TFunction): string {
  switch (message) {
    case 'CODEX_CONFIRMATION_EXPIRED':
      return t('codex.wakeup.confirmationTimedOut');
    case 'CODEX_CONFIRMATION_DECLINED':
      return t('codex.wakeup.confirmationDeclined');
    case 'CODEX_CONFIRMATION_DECLINED_OR_EXPIRED':
      return t('codex.wakeup.confirmationDeclinedOrExpired');
    case 'CODEX_CONFIRMATION_CANCELLED':
    case 'Codex 唤醒测试已取消':
      return t('codex.wakeup.taskRunCancelled');
    case 'CODEX_CONFIRMATION_UI_UNAVAILABLE':
    case 'CODEX_CONFIRMATION_MODE_INVALID':
    case 'CODEX_CONFIRMATION_LOCK':
      return t('codex.wakeup.confirmationUnavailable');
    case 'CODEX_WAKEUP_RUN_INTERRUPTED':
      return t('codex.wakeup.taskRunInterrupted');
    case 'CODEX_WAKEUP_POOL_EMPTY':
      return t('codex.wakeup.taskAccountsApiPoolEmpty');
    default:
      return codexBackgroundError(message, t);
  }
}

export function getCodexLocalTaskResult(
  result: CodexLocalTaskResult,
  t: TFunction,
  language = 'zh-CN',
): { summary: string; accountError?: string; tone: 'success' | 'error' | 'pending' } {
  if (result.blocked_reason) {
    result = { ...result, blocked_reason: describeLocalTaskError(result.blocked_reason, language) };
  }
  const label = (name: string, zh: string, en: string) =>
    t(`codex.wakeup.local.result.${name}`, {
      defaultValue: language.startsWith('zh') ? zh : en,
    });
  const waiting: Record<string, string> = {
    queued: label('queued', '已排队', 'Queued'),
    pending_confirmation: label('pendingConfirmation', '等待开始确认', 'Awaiting start confirmation'),
    preparing: label('preparing', '正在准备执行环境', 'Preparing execution environment'),
    running: label('running', '正在执行本地任务', 'Running local task'),
  };
  const state = waiting[result.execution_status];
  if (state) return { summary: state, accountError: result.blocked_reason, tone: 'pending' };
  if (result.business_status === 'partial') {
    return { summary: label('partial', '业务部分完成', 'Business partially completed'), accountError: result.blocked_reason, tone: 'pending' };
  }
  if (result.business_status === 'blocked') {
    return { summary: label('blocked', '业务受阻', 'Business blocked'), accountError: result.blocked_reason, tone: 'error' };
  }
  if (result.business_status === 'unknown') {
    return { summary: label('unknown', '业务结果待核对', 'Business outcome needs verification'), accountError: result.blocked_reason, tone: 'pending' };
  }
  if (result.business_status === 'completed') {
    const verified = result.evidence_level === 'target_verified';
    return {
      summary: verified
        ? label('verified', '业务结果已核验', 'Business outcome verified')
        : label('reported', '代理报告完成，业务结果未核验', 'Agent reported completion; business outcome unverified'),
      accountError: result.blocked_reason,
      tone: verified ? 'success' : 'pending',
    };
  }
  const executionLabels: Record<string, string> = {
    failed: label('failed', '本地执行失败', 'Local execution failed'),
    cancelled: label('cancelled', '本地执行已取消', 'Local execution cancelled'),
    timed_out: label('timedOut', '本地执行超时', 'Local execution timed out'),
    interrupted: label('interrupted', '本地执行中断，等待核对', 'Local execution interrupted; reconciliation required'),
    invalidated: label('invalidated', '任务配置已变化，本次未执行', 'Task configuration changed; occurrence invalidated'),
  };
  return {
    summary: executionLabels[result.execution_status]
      ?? label('notEvaluated', '本地执行已返回，业务结果未评估', 'Local execution returned; business outcome not evaluated'),
    accountError: result.blocked_reason,
    tone: ['failed', 'timed_out'].includes(result.execution_status) ? 'error' : 'pending',
  };
}

export function shouldRetainLocalTaskProgress(
  current: CodexLocalTaskResult | undefined,
  incoming: CodexLocalTaskResult | undefined,
): boolean {
  const queued = ['queued', 'pending_confirmation'];
  return !!current && !!incoming
    && queued.includes(incoming.execution_status)
    && !queued.includes(current.execution_status);
}

export function getCodexWakeupTaskResult(
  task: CodexWakeupTask,
  t: TFunction,
  language = 'zh-CN',
): { summary: string; accountError?: string } {
  if (task.local_result && task.execution_backend !== 'api_direct') {
    const { summary, accountError } = getCodexLocalTaskResult(task.local_result, t, language);
    return accountError ? { summary, accountError } : { summary };
  }
  const message = task.last_message?.trim();
  const reason = message ? formatFailureReason(message, t) : undefined;
  // Older versions wrote a failed-account count of one for task-level errors.
  // A completed account batch always records a duration, including zero.
  if (task.last_status === 'error' && task.last_duration_ms == null) {
    return { summary: reason ?? t('codex.wakeup.historyFailed') };
  }

  const count = task.last_success_count ?? 0;
  const failed = task.last_failure_count ?? 0;
  if (failed > 0) {
    const summary = count > 0
      ? t('codex.wakeup.lastStatusMixedSummary', { success: count, failed })
      : t('codex.wakeup.lastStatusFailedSummary', { count: failed });
    return { summary, accountError: reason };
  }
  if (count > 0) return { summary: t('codex.wakeup.lastStatusSuccessSummary', { count }) };
  if (task.last_status === 'success') return { summary: t('common.success') };
  if (task.last_status === 'error') return { summary: reason ?? t('codex.wakeup.historyFailed') };
  return { summary: t('codex.wakeup.lastStatusIdle') };
}
