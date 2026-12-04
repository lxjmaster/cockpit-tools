import { useEffect, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { confirm as confirmNative } from '@tauri-apps/plugin-dialog';
import { reconcileCodexLocalRun } from '../../services/codexWakeupService';

interface Props {
  runId: string;
  onResolved: () => void;
}

type Reconciliation = Awaited<ReturnType<typeof reconcileCodexLocalRun>>;

export function CodexLocalRunReconciliation({ runId, onResolved }: Props) {
  const { t, i18n } = useTranslation();
  const [result, setResult] = useState<Reconciliation | null>(null);
  const [checking, setChecking] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const generation = useRef(0);
  useEffect(() => {
    generation.current += 1;
    setResult(null);
    setError(null);
    setChecking(false);
    return () => { generation.current += 1; };
  }, [runId]);
  const label = (name: string, zh: string, en: string) =>
    t(`codex.wakeup.local.reconcile.${name}`, { defaultValue: i18n.language.startsWith('zh') ? zh : en });
  const canReview = !!result && !result.resolved && result.requires_manual_review
    && result.process_clear && result.unknown_operations === 0;
  const check = async (effectsReviewed: boolean) => {
    if (checking || (effectsReviewed && !canReview)) return;
    const request = ++generation.current;
    setChecking(true);
    setError(null);
    try {
      if (effectsReviewed) {
        const confirmed = await confirmNative(
          `${label('confirmation', '请先检查本次执行记录，并在外部服务中核对实际发生的动作。确认已核对全部外部动作、没有结果不明的操作，允许后续调度继续？本次历史执行结果不会改为完成。', 'First inspect this run’s records and verify its actual actions in the external services. Confirm that all external actions have been reviewed, no uncertain effects remain, and future scheduling may continue? This historical run will not be marked completed.')}\n\n${runId}\n${result?.artifact_directory ?? ''}`,
          {
            title: label('confirmationTitle', '确认已核对外部动作', 'Confirm external actions reviewed'),
            kind: 'warning',
            okLabel: label('confirmRelease', '确认核对并解除后续阻塞', 'Confirm review and release future scheduling'),
            cancelLabel: t('common.cancel', { defaultValue: i18n.language.startsWith('zh') ? '取消' : 'Cancel' }),
          },
        );
        if (!confirmed || request !== generation.current) return;
      }
      const response = await reconcileCodexLocalRun(runId, effectsReviewed);
      if (request !== generation.current) return;
      setResult(response);
      if (response.resolved) onResolved();
    } catch (failure) {
      if (request === generation.current) setError(String(failure));
    } finally {
      if (request === generation.current) setChecking(false);
    }
  };
  return (
    <section className="wakeup-mode-panel">
      <p className="wakeup-hint">
        {label('purpose', '核对本次中断执行的进程、操作记录与外部动作，决定后续调度是否可以继续。核对不会重新执行本次任务。', 'Review this interrupted run’s processes, operation records and external actions to determine whether future scheduling can continue. This does not rerun the task.')}
      </p>
      <button type="button" className="btn btn-secondary" onClick={() => void check(false)} disabled={checking}>
        {checking
          ? label('checking', '正在核对…', 'Checking…')
          : label('check', '核对中断执行', 'Check interrupted run')}
      </button>
      {error && <p role="alert" className="codex-wakeup-field-error">{error}</p>}
      {result && (
        <div role="status" aria-live="polite">
          <p>{result.message}</p>
          <p>{label('artifacts', '本次执行记录目录', 'Run artifact directory')}：<code>{result.artifact_directory}</code></p>
          {result.resolved ? (
            <p>{label('resolved', '后续调度的阻塞已解除。本次历史执行结果保持原样。', 'The hold on future scheduling has been released. This historical run’s outcome remains unchanged.')}</p>
          ) : !result.process_clear || result.unknown_operations > 0 ? (
            <p>{label('blocked', '仍有进程或结果未知的操作，不能解除阻塞。请先完成对应核对。', 'Processes or operations with unknown outcomes remain. Resolve them before releasing the hold.')}</p>
          ) : canReview && (
            <>
              <p>{label('manualReview', '请检查上述记录目录，并到外部服务核对本次执行实际发生的全部动作；完成后再确认解除后续阻塞。', 'Inspect the artifact directory above and verify every action this run actually performed in the external services. Then confirm to release future scheduling.')}</p>
              <button type="button" className="btn btn-secondary" onClick={() => void check(true)} disabled={checking}>
                {label('review', '已核对外部动作，解除后续阻塞', 'Reviewed external actions; release future scheduling')}
              </button>
            </>
          )}
        </div>
      )}
    </section>
  );
}
