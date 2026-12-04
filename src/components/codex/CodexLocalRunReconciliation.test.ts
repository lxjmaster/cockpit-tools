import assert from 'node:assert/strict';
import test from 'node:test';
import { deferred, loadHookModule, settlePromises } from '../../../tests/helpers/reactHookHarness';

function nodes(node: any): any[] {
  if (!node || typeof node !== 'object') return [];
  if (Array.isArray(node)) return node.flatMap(nodes);
  return [node, ...nodes(node.props?.children)];
}
const review = {
  resolved: false, process_clear: true, unknown_operations: 0, requires_manual_review: true,
  artifact_directory: '/tmp/run artifacts/actual-run', message: 'Inspect this run’s external effects',
};
function harness(options: {
  response?: typeof review;
  confirm?: () => Promise<boolean>;
} = {}) {
  let runId = 'actual-run';
  let resolvedCount = 0;
  const calls: [string, boolean][] = [];
  const confirmations: string[] = [];
  const hook = loadHookModule(new URL('./CodexLocalRunReconciliation.tsx', import.meta.url), {
    'react-i18next': {
      useTranslation: () => ({
        i18n: { language: 'en' },
        t: (_key: string, args: { defaultValue: string }) => args.defaultValue,
      }),
    },
    '@tauri-apps/plugin-dialog': {
      confirm: async (message: string) => {
        confirmations.push(message);
        return options.confirm?.() ?? true;
      },
    },
    '../../services/codexWakeupService': {
      reconcileCodexLocalRun: async (id: string, effectsReviewed: boolean) => {
        calls.push([id, effectsReviewed]);
        return effectsReviewed
          ? { ...review, resolved: true, requires_manual_review: false }
          : options.response ?? review;
      },
    },
  });
  hook.render(() => hook.exports.CodexLocalRunReconciliation({
    runId, onResolved: () => { resolvedCount += 1; },
  }));
  const buttons = () => nodes(hook.flush()).filter((node) => node.type === 'button');
  return {
    hook, calls, confirmations, buttons,
    resolvedCount: () => resolvedCount,
    click(index: number) {
      const button = buttons()[index];
      assert.ok(button);
      assert.equal(button.props.disabled, false);
      button.props.onClick();
      hook.flush();
    },
    changeRun(id: string) { runId = id; hook.flush(); },
  };
}

test('manual reconciliation first inspects the actual run, then requires native confirmation to release its hold', async () => {
  let confirmed = false;
  const h = harness({ confirm: async () => confirmed });
  h.click(0);
  await settlePromises();
  assert.deepEqual(h.calls, [['actual-run', false]]);
  assert.equal(h.confirmations.length, 0);
  assert.match(JSON.stringify(h.hook.flush()), /\/tmp\/run artifacts\/actual-run/);
  assert.match(JSON.stringify(h.hook.flush()), /Inspect this run/);
  assert.equal(h.buttons().length, 2);

  h.click(1);
  await settlePromises();
  assert.deepEqual(h.calls, [['actual-run', false]], 'Declining the native dialog sends no reviewed assertion');
  assert.match(h.confirmations[0], /actual-run/);
  assert.match(h.confirmations[0], /will not be marked completed/);

  confirmed = true;
  h.click(1);
  await settlePromises();
  assert.deepEqual(h.calls, [['actual-run', false], ['actual-run', true]]);
  assert.equal(h.resolvedCount(), 1);
  assert.match(JSON.stringify(h.hook.flush()), /historical run’s outcome remains unchanged/);
  assert.equal(h.buttons().length, 1);
  h.hook.unmount();
});

for (const [name, response] of [
  ['live processes', { ...review, process_clear: false }],
  ['unknown operations', { ...review, unknown_operations: 1 }],
] as const) {
  test(`reconciliation offers no manual override while ${name} remain`, async () => {
    const h = harness({ response });
    h.click(0);
    await settlePromises();
    assert.equal(h.buttons().length, 1);
    assert.deepEqual(h.calls, [['actual-run', false]]);
    assert.equal(h.confirmations.length, 0);
    assert.equal(h.resolvedCount(), 0);
    h.hook.unmount();
  });
}

test('a native confirmation for an obsolete run cannot release a different run', async () => {
  const confirmation = deferred<boolean>();
  const h = harness({ confirm: () => confirmation.promise });
  h.click(0);
  await settlePromises();
  h.click(1);
  h.changeRun('different-run');
  confirmation.resolve(true);
  await settlePromises();
  assert.deepEqual(h.calls, [['actual-run', false]]);
  assert.equal(h.resolvedCount(), 0);
  assert.equal(h.buttons().length, 1);
  h.hook.unmount();
});
