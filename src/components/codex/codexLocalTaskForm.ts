import type { CodexLocalTaskConfig, CodexWakeupScheduleKind } from '../../types/codexWakeup';

export interface LocalTaskDraft {
  workingDirectory: string;
  configSourceHome: string;
  profileName: string;
  sandboxMode: CodexLocalTaskConfig['sandbox_mode'];
  networkAccess: boolean;
  networkPolicy: 'inherit' | 'on' | 'off' | 'legacy';
  modelSource: 'local_config' | 'account' | 'api_service_pool';
  sourceExplicit: boolean;
  apiServiceKeyId: string;
  followSourceModel: boolean;
  additionalWritableDirectories: string;
  requiredCommands: string;
  requiredSkills: string;
  requiredMcpServers: string;
  timeoutSeconds: string;
  workflow: string;
  toolWriteAuthorizations: string;
}

export type LocalTaskModelSource = LocalTaskDraft['modelSource'];

export function localTaskModelSourceNeedsAccount(source: LocalTaskModelSource): boolean {
  return source === 'account';
}

export function resolveLocalTaskNetworkAccess(
  sandboxMode: LocalTaskDraft['sandboxMode'],
  requested: boolean,
): boolean {
  if (sandboxMode === 'read-only') return false;
  if (sandboxMode === 'danger-full-access') return true;
  return requested;
}

export function createLocalTaskDraft(config?: CodexLocalTaskConfig): LocalTaskDraft {
  const sandboxMode = config?.sandbox_mode ?? 'workspace-write';
  return {
    workingDirectory: config?.working_directory ?? '',
    configSourceHome: config?.config_source_home ?? '',
    profileName: config?.profile_name ?? '',
    sandboxMode,
    networkAccess: resolveLocalTaskNetworkAccess(sandboxMode, config?.network_access ?? true),
    networkPolicy: config ? config.network_policy ?? 'legacy' : 'inherit',
    modelSource: config ? config.model_source?.kind ?? 'account' : 'local_config',
    sourceExplicit: !config || !!config.model_source,
    apiServiceKeyId: config?.model_source?.kind === 'api_service_pool' ? config.model_source.api_key_id ?? '' : '',
    followSourceModel: !config,
    additionalWritableDirectories: config?.additional_writable_directories?.join('\n') ?? '',
    requiredCommands: config?.required_dependencies?.commands?.join('\n') ?? '',
    requiredSkills: config?.required_dependencies?.skills?.join('\n') ?? '',
    requiredMcpServers: config?.required_dependencies?.mcp_servers?.join('\n') ?? '',
    timeoutSeconds: String(config?.timeout_seconds ?? 1800),
    workflow: config?.workflow ?? 'generic',
    toolWriteAuthorizations: (config?.tool_write_authorizations ?? []).join('\n'),
  };
}

function lines(value: string): string[] {
  return [...new Set(value.split(/\r?\n/).map((line) => line.trim()).filter(Boolean))];
}

export function buildLocalTaskConfig(draft: LocalTaskDraft): CodexLocalTaskConfig {
  const authorizations = lines(draft.toolWriteAuthorizations);
  return {
    working_directory: draft.workingDirectory.trim(),
    config_source_home: draft.configSourceHome.trim() || undefined,
    profile_name: draft.profileName.trim() || undefined,
    sandbox_mode: draft.sandboxMode,
    network_access: resolveLocalTaskNetworkAccess(draft.sandboxMode, draft.networkAccess),
    ...(draft.networkPolicy !== 'legacy' ? { network_policy: draft.networkPolicy } : {}),
    ...(draft.sourceExplicit || draft.modelSource !== 'account'
      ? { model_source: draft.modelSource === 'api_service_pool'
        ? { kind: draft.modelSource, ...(draft.apiServiceKeyId ? { api_key_id: draft.apiServiceKeyId } : {}) }
        : { kind: draft.modelSource } }
      : {}),
    additional_writable_directories: lines(draft.additionalWritableDirectories),
    required_dependencies: {
      commands: lines(draft.requiredCommands),
      skills: lines(draft.requiredSkills),
      mcp_servers: lines(draft.requiredMcpServers),
    },
    timeout_seconds: Number(draft.timeoutSeconds),
    workflow: draft.workflow,
    ...(authorizations.length > 0
      ? { tool_write_authorizations: authorizations }
      : {}),
  };
}

export type LocalTaskValidationError = 'oneAccount' | 'quotaReset' | 'workingDirectory' | 'timeout';

export function validateLocalTaskDraft(
  draft: LocalTaskDraft,
  accountIds: string[],
  _useApiServicePool: boolean,
  scheduleKind: CodexWakeupScheduleKind,
): LocalTaskValidationError | undefined {
  if (localTaskModelSourceNeedsAccount(draft.modelSource) && new Set(accountIds).size !== 1) return 'oneAccount';
  if (scheduleKind === 'quota_reset') return 'quotaReset';
  if (!draft.workingDirectory.trim()) return 'workingDirectory';
  const timeout = Number(draft.timeoutSeconds);
  if (!Number.isSafeInteger(timeout) || timeout < 1) return 'timeout';
  return undefined;
}
