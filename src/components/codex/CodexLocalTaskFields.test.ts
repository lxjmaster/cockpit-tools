import assert from 'node:assert/strict';
import test from 'node:test';
import type { CodexLocalTaskReadiness } from '../../types/codexWakeup';
import { deferred, loadHookModule, settlePromises } from '../../../tests/helpers/reactHookHarness';
import * as form from './codexLocalTaskForm';

function nodes(node: any): any[] {
  if (!node || typeof node !== 'object') return [];
  if (Array.isArray(node)) return node.flatMap(nodes);
  return [node, ...nodes(node.props?.children)];
}

test('generic action authorization input does not prescribe a provider', () => {
  let value = form.createLocalTaskDraft();
  const hook = loadHookModule(new URL('./CodexLocalTaskFields.tsx', import.meta.url), {
    '@tauri-apps/plugin-dialog': { open: async () => null },
    '../../services/codexLocalAccessService': { getCodexLocalAccessState: async () => ({ collection: null }) },
    'react-i18next': {
      useTranslation: () => ({
        i18n: { language: 'en' },
        t: (_key: string, options: { defaultValue: string }) => options.defaultValue,
      }),
    },
    '../../services/codexWakeupService': { getCodexLocalTaskReadiness: async () => ({}) },
    './codexLocalTaskForm': form,
  });
  hook.render(() => hook.exports.CodexLocalTaskFields({
    value, onChange: (next: typeof value) => { value = next; },
  }));
  const control = (id: string) => nodes(hook.flush()).find((item) => item.props.id === id);
  const authorizations = control('codex-local-authorizations');
  assert.ok(authorizations);
  assert.equal(authorizations.props.value, '');
  authorizations.props.onChange({ target: { value: 'custom_provider.update\n' } });
  assert.equal(control('codex-local-authorizations').props.value, 'custom_provider.update\n');
  control('codex-local-authorizations').props.onChange({
    target: { value: `${control('codex-local-authorizations').props.value}custom_provider.delete` },
  });
  assert.deepEqual(form.buildLocalTaskConfig(value).tool_write_authorizations, [
    'custom_provider.update', 'custom_provider.delete',
  ]);
  authorizations.props.onChange({ target: { value: 'custom_provider.update\ncustom_provider.update\ncustom_provider.delete' } });
  assert.deepEqual(form.buildLocalTaskConfig(value).tool_write_authorizations, [
    'custom_provider.update', 'custom_provider.delete',
  ]);
  hook.unmount();
});

test('legacy Feishu action authorizations remain editable during load', () => {
  let value = form.createLocalTaskDraft({
    workflow: 'feishu_approval',
    tool_write_authorizations: ['feishu_approval.approve', 'feishu_approval.reject'],
  } as any);
  const hook = loadHookModule(new URL('./CodexLocalTaskFields.tsx', import.meta.url), {
    '@tauri-apps/plugin-dialog': { open: async () => null },
    '../../services/codexLocalAccessService': { getCodexLocalAccessState: async () => ({ collection: null }) },
    'react-i18next': {
      useTranslation: () => ({
        i18n: { language: 'en' },
        t: (_key: string, options: { defaultValue: string }) => options.defaultValue,
      }),
    },
    '../../services/codexWakeupService': { getCodexLocalTaskReadiness: async () => ({}) },
    './codexLocalTaskForm': form,
  });
  hook.render(() => hook.exports.CodexLocalTaskFields({
    value, onChange: (next: typeof value) => { value = next; },
  }));
  const control = (id: string) => nodes(hook.flush()).find((item) => item.props.id === id);
  assert.equal(control('codex-local-authorizations').props.value, 'feishu_approval.approve\nfeishu_approval.reject');
  assert.deepEqual(form.buildLocalTaskConfig(value).tool_write_authorizations, [
    'feishu_approval.approve', 'feishu_approval.reject',
  ]);
  hook.unmount();
});

test('environment checks cannot certify a changed configuration with an earlier result', async () => {
  let value = { ...form.createLocalTaskDraft(), workingDirectory: '/tmp/first-workspace' };
  const first = deferred<CodexLocalTaskReadiness>();
  const second = deferred<CodexLocalTaskReadiness>();
  const requests: string[] = [];
  const hook = loadHookModule(new URL('./CodexLocalTaskFields.tsx', import.meta.url), {
    '@tauri-apps/plugin-dialog': { open: async () => null },
    '../../services/codexLocalAccessService': { getCodexLocalAccessState: async () => ({ collection: null }) },
    'react-i18next': {
      useTranslation: () => ({
        i18n: { language: 'en' },
        t: (_key: string, options: { defaultValue: string }) => options.defaultValue,
      }),
    },
    '../../services/codexWakeupService': {
      getCodexLocalTaskReadiness: (config: { working_directory: string }) => {
        requests.push(config.working_directory);
        return requests.length === 1 ? first.promise : second.promise;
      },
    },
    './codexLocalTaskForm': form,
  });
  hook.render(() => hook.exports.CodexLocalTaskFields({
    value,
    onChange: (next: typeof value) => { value = next; },
  }));
  const check = () => {
    const button = nodes(hook.flush()).find((node) => node.props.id === 'codex-local-check');
    assert.ok(button);
    assert.equal(button.props.disabled, false);
    button.props.onClick();
    hook.flush();
  };
  check();
  const workingDirectory = nodes(hook.flush()).find((node) => node.props.id === 'codex-local-workingDirectory');
  workingDirectory.props.onChange({ target: { value: '/tmp/new-workspace' } });
  hook.flush();
  first.resolve({ ready: true, checks: [{ name: 'obsolete-check', ready: true }], warnings: [] });
  await settlePromises();
  assert.equal(nodes(hook.flush()).some((node) => node.props.role === 'status'), false);

  check();
  second.resolve({ ready: false, checks: [{ name: 'current-check', ready: false }], warnings: [] });
  await settlePromises();
  const status = nodes(hook.flush()).find((node) => node.props.role === 'status');
  assert.ok(status);
  assert.match(JSON.stringify(status.props.children), /current-check/);
  assert.doesNotMatch(JSON.stringify(status.props.children), /obsolete-check/);
  assert.deepEqual(requests, ['/tmp/first-workspace', '/tmp/new-workspace']);
  hook.unmount();
});

test('sandbox selection fixes network access in read-only and full-access modes while workspace-write remains editable', () => {
  let value = form.createLocalTaskDraft();
  const hook = loadHookModule(new URL('./CodexLocalTaskFields.tsx', import.meta.url), {
    '@tauri-apps/plugin-dialog': { open: async () => null },
    '../../services/codexLocalAccessService': { getCodexLocalAccessState: async () => ({ collection: null }) },
    'react-i18next': {
      useTranslation: () => ({
        i18n: { language: 'en' },
        t: (_key: string, options: { defaultValue: string }) => options.defaultValue,
      }),
    },
    '../../services/codexWakeupService': { getCodexLocalTaskReadiness: async () => ({}) },
    './codexLocalTaskForm': form,
  });
  hook.render(() => hook.exports.CodexLocalTaskFields({
    value, onChange: (next: typeof value) => { value = next; },
  }));
  const control = (id: string) => {
    const node = nodes(hook.flush()).find((item) => item.props.id === id);
    assert.ok(node, `Missing control ${id}`);
    return node;
  };
  const sandbox = (mode: string) => {
    control('codex-local-sandbox').props.onChange({ target: { value: mode } });
    hook.flush();
  };
  sandbox('read-only');
  assert.equal(value.networkAccess, false);
  assert.equal(control('codex-local-network').props.value, 'inherit');
  assert.equal(control('codex-local-network').props.disabled, true);
  assert.equal(value.networkPolicy, 'inherit');

  sandbox('danger-full-access');
  assert.equal(value.networkAccess, true);
  assert.equal(control('codex-local-network').props.value, 'inherit');
  assert.equal(control('codex-local-network').props.disabled, true);
  assert.equal(value.networkPolicy, 'inherit');

  sandbox('workspace-write');
  assert.equal(control('codex-local-network').props.disabled, false);
  control('codex-local-network').props.onChange({ target: { value: 'off' } });
  assert.equal(value.networkPolicy, 'off');
  control('codex-local-network').props.onChange({ target: { checked: true } });
  assert.equal(value.networkAccess, true);
  hook.unmount();
});

test('model source copy distinguishes native config, account/API key and service pool', () => {
  let value = form.createLocalTaskDraft();
  const hook = loadHookModule(new URL('./CodexLocalTaskFields.tsx', import.meta.url), {
    'react-i18next': {
      useTranslation: () => ({
        i18n: { language: 'en' },
        t: (_key: string, options: { defaultValue: string }) => options.defaultValue,
      }),
    },
    '../../services/codexWakeupService': { getCodexLocalTaskReadiness: async () => ({}) },
    '../../services/codexLocalAccessService': { getCodexLocalAccessState: async () => ({ collection: { apiKeys: [] } }) },
    './codexLocalTaskForm': form,
  });
  hook.render(() => hook.exports.CodexLocalTaskFields({
    value, onChange: (next: typeof value) => { value = next; },
  }));
  const node = (id: string) => {
    const item = nodes(hook.flush()).find((candidate) => candidate.props.id === id);
    assert.ok(item, `Missing control ${id}`);
    return item;
  };
  const source = node('codex-local-model-source');
  const optionText = (value: string) => nodes(source.props.children).find((item) => item.props?.value === value)?.props.children;
  assert.match(String(optionText('local_config')), /computer|configuration/i);
  assert.match(String(optionText('account')), /account|API key/i);
  assert.match(String(optionText('api_service_pool')), /API service.*pool/i);
  hook.unmount();
});

test('advanced dependency inputs remain available for a new task and are not tied to Feishu', () => {
  const value = form.createLocalTaskDraft();
  const hook = loadHookModule(new URL('./CodexLocalTaskFields.tsx', import.meta.url), {
    'react-i18next': {
      useTranslation: () => ({
        i18n: { language: 'en' },
        t: (_key: string, options: { defaultValue: string }) => options.defaultValue,
      }),
    },
    '../../services/codexWakeupService': { getCodexLocalTaskReadiness: async () => ({}) },
    './codexLocalTaskForm': form,
  });
  hook.render(() => hook.exports.CodexLocalTaskFields({ value, onChange: () => {} }));
  const rendered = nodes(hook.flush());
  for (const id of ['codex-local-requiredCommands', 'codex-local-requiredSkills', 'codex-local-requiredMcpServers']) {
    assert.ok(rendered.some((node) => node.props?.id === id), `Missing optional dependency input ${id}`);
  }
  const dependencyHint = rendered.find((node) =>
    node.type === 'p' && typeof node.props?.children === 'string'
      && node.props.children.includes('Optional: list commands'),
  );
  assert.ok(dependencyHint);
  assert.doesNotMatch(dependencyHint.props.children, /Feishu/i);
  hook.unmount();
});
