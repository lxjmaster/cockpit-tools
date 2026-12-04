import { useEffect, useRef, useState } from 'react';
import { open as selectFolder } from '@tauri-apps/plugin-dialog';
import { useTranslation } from 'react-i18next';
import { getCodexLocalTaskReadiness } from '../../services/codexWakeupService';
import type { CodexLocalTaskReadiness } from '../../types/codexWakeup';
import { buildLocalTaskConfig, resolveLocalTaskNetworkAccess, type LocalTaskDraft } from './codexLocalTaskForm';
import { getCodexLocalAccessState } from '../../services/codexLocalAccessService';
import { describeLocalTaskError } from '../../utils/codexLocalTaskError';

interface Props {
  value: LocalTaskDraft;
  onChange: (value: LocalTaskDraft) => void;
}

export function CodexLocalTaskFields({ value, onChange }: Props) {
  const { t, i18n } = useTranslation();
  const [checking, setChecking] = useState(false);
  const [readiness, setReadiness] = useState<CodexLocalTaskReadiness | null>(null);
  const [checkError, setCheckError] = useState<string | null>(null);
  const checkGeneration = useRef(0);
  const [poolKeys, setPoolKeys] = useState<{ id: string; label: string }[]>([]);
  useEffect(() => {
    if (value.modelSource !== 'api_service_pool') return;
    let active = true;
    void getCodexLocalAccessState().then((state) => {
      if (active) setPoolKeys((state.collection?.apiKeys ?? []).filter((key) => key.enabled)
        .map(({ id, label }) => ({ id, label })));
    }).catch((error) => { if (active) setCheckError(describeLocalTaskError(error, i18n.language)); });
    return () => { active = false; };
  }, [value.modelSource]);
  useEffect(() => {
    checkGeneration.current += 1;
    setReadiness(null);
    setCheckError(null);
    setChecking(false);
    return () => { checkGeneration.current += 1; };
  }, [value]);
  const label = (name: string, zh: string, en: string) =>
    t(`codex.wakeup.local.${name}`, { defaultValue: i18n.language.startsWith('zh') ? zh : en });
  const checkEnvironment = async () => {
    const generation = ++checkGeneration.current;
    setChecking(true);
    setReadiness(null);
    setCheckError(null);
    try {
      const result = await getCodexLocalTaskReadiness(buildLocalTaskConfig(value));
      if (generation === checkGeneration.current) setReadiness(result);
    } catch (error) {
      if (generation === checkGeneration.current) setCheckError(describeLocalTaskError(error, i18n.language));
    } finally {
      if (generation === checkGeneration.current) setChecking(false);
    }
  };
  const textField = (
    field: 'workingDirectory' | 'configSourceHome' | 'profileName',
    name: string, zh: string, en: string, placeholder?: string,
  ) => (
    <div className="wakeup-form-group">
      <label htmlFor={`codex-local-${field}`}>{label(name, zh, en)}</label>
      <input
        id={`codex-local-${field}`} className="wakeup-input" value={value[field]}
        placeholder={placeholder}
        onChange={(event) => onChange({ ...value, [field]: event.target.value })}
      />
    </div>
  );
  const listField = (
    field: 'additionalWritableDirectories' | 'requiredCommands' | 'requiredSkills' | 'requiredMcpServers',
    name: string, zh: string, en: string,
  ) => (
    <div className="wakeup-form-group">
      <label htmlFor={`codex-local-${field}`}>{label(name, zh, en)}</label>
      <textarea
        id={`codex-local-${field}`} className="wakeup-input" rows={2} value={value[field]}
        placeholder={label('onePerLine', '每行一项，可留空', 'One entry per line; optional')}
        onChange={(event) => onChange({ ...value, [field]: event.target.value })}
      />
    </div>
  );
  return (
    <fieldset className="wakeup-mode-panel">
      <legend>{label('settings', '本地执行设置', 'Local execution settings')}</legend>
      <p className="wakeup-hint">
        {label('availabilityV2', '复用本机 Codex 的命令、技能和工具连接。执行时 Cockpit 必须保持运行，电脑需要处于可用状态。', 'Reuse this computer’s Codex commands, skills and tool connections. Cockpit must remain running and the computer available.')}
      </p>
      <p className="wakeup-hint">{label('platformSupport', 'Windows 暂不支持本地任务执行。', 'Local task execution is currently unsupported on Windows.')}</p>
      <div className="wakeup-form-group">
        <label htmlFor="codex-local-model-source">{label('modelSource', '模型来源', 'Model source')}</label>
        <select id="codex-local-model-source" className="wakeup-input" value={value.modelSource}
          onChange={(event) => onChange({ ...value, modelSource: event.target.value as LocalTaskDraft['modelSource'], sourceExplicit: true })}>
          <option value="local_config">{label('nativeSource', '使用本机 Codex 配置（默认）', 'Use this computer’s Codex configuration (default)')}</option>
          <option value="account">{label('accountSource', '指定账号或 API Key', 'Select an account or API key')}</option>
          <option value="api_service_pool">{label('poolSource', '使用 API 服务账号池', 'Use the API service account pool')}</option>
        </select>
        <p className="wakeup-hint">
          {value.modelSource === 'local_config'
            ? label('nativeSourceHint', '使用本机 Codex 配置目录中的模型和连接；不要求在 Cockpit 中选择账号。', 'Use the model and connection from this computer’s Codex configuration; no Cockpit account selection is required.')
            : value.modelSource === 'account'
              ? label('accountSourceHint', '使用一个已配置的 Cockpit 账号或 API Key；本地工具仍使用本机运行环境。', 'Use one configured Cockpit account or API key; local tools still run in this computer’s environment.')
              : label('poolSourceHint', '使用 API 服务池进行模型路由；不要求在任务中导入或选择单个账号。', 'Use the API service pool for model routing; the task does not require importing or selecting one account.')}
        </p>
      </div>
      {value.modelSource === 'api_service_pool' && (
        <div className="wakeup-form-group">
          <label htmlFor="codex-local-pool-key">{label('poolScope', '账号池连接', 'Pool connection')}</label>
          <select id="codex-local-pool-key" className="wakeup-input" value={value.apiServiceKeyId}
            onChange={(event) => onChange({ ...value, apiServiceKeyId: event.target.value })}>
            <option value="">{label('defaultPool', '当前 API 服务账号池', 'Current API service account pool')}</option>
            {poolKeys.map((key) => <option key={key.id} value={key.id}>{key.label || key.id}</option>)}
            {value.apiServiceKeyId && !poolKeys.some((key) => key.id === value.apiServiceKeyId)
              && <option value={value.apiServiceKeyId}>{label('missingPoolKey', '已保存的连接（当前不可用）', 'Saved connection (currently unavailable)')}</option>}
          </select>
          <p className="wakeup-hint">{label('poolHint', '使用已运行的 API 服务。每次只执行一份任务，账号池负责模型路由。', 'Uses the running API service. Each trigger executes one task; the pool routes model requests.')}</p>
        </div>
      )}
      <label htmlFor="codex-local-follow-model">
        <input id="codex-local-follow-model" type="checkbox" checked={value.followSourceModel}
          onChange={(event) => onChange({ ...value, followSourceModel: event.target.checked })} />{' '}
        {label('followModel', '模型和推理强度跟随来源配置', 'Use the source’s model and reasoning settings')}
      </label>
      {textField('workingDirectory', 'workingDirectory', '工作目录（必填）', 'Working directory (required)', '~/Projects/example')}
      <button type="button" className="btn btn-secondary" onClick={() => {
        void selectFolder({ directory: true, multiple: false }).then((path) => {
          if (typeof path === 'string') onChange({ ...value, workingDirectory: path });
        }).catch((error) => setCheckError(describeLocalTaskError(error, i18n.language)));
      }}>{label('chooseDirectory', '选择文件夹', 'Choose folder')}</button>
      <p className="wakeup-hint">{label('pathHint', '支持 ~/Projects/example 或完整路径；~ 表示你的用户主目录。环境检查会显示实际路径。', 'Use ~/Projects/example or a full path. ~ means your user home. The environment check shows the resolved path.')}</p>
      <div className="wakeup-form-group">
        <label htmlFor="codex-local-sandbox">{label('sandbox', '命令文件访问权限', 'Command filesystem access')}</label>
        <select id="codex-local-sandbox" className="wakeup-input" value={value.sandboxMode}
          onChange={(event) => {
            const sandboxMode = event.target.value as LocalTaskDraft['sandboxMode'];
            onChange({ ...value, sandboxMode,
              networkPolicy: sandboxMode === 'danger-full-access' && value.networkPolicy === 'off' ? 'on' : value.networkPolicy,
              networkAccess: resolveLocalTaskNetworkAccess(sandboxMode, value.networkAccess) });
          }}>
          {value.sandboxMode === 'read-only' && <option value="read-only">{label('readOnly', '只读', 'Read only')}</option>}
          <option value="workspace-write">{label('workspaceWrite', '允许写入工作目录', 'Allow workspace writes')}</option>
          <option value="danger-full-access">{label('fullAccessV2', '完整文件访问', 'Full filesystem access')}</option>
        </select>
        <p className="wakeup-hint">{label('permissionBoundaryV2', '工作目录模式限制本地命令的写入范围。外部工具连接仍使用自身权限。', 'Workspace mode limits command writes. External tool connections retain their own permissions.')}</p>
      </div>
      <details>
      <summary>{label('advanced', '高级设置（可选）', 'Advanced settings (optional)')}</summary>
      {textField('configSourceHome', 'configSourceHome', 'Codex 配置来源目录', 'Codex configuration source directory')}
      <p className="wakeup-hint">{label('configSourceHint', '留空使用当前用户的 Codex 配置目录。', 'Leave blank to use the current user’s Codex configuration directory.')}</p>
      {textField('profileName', 'profileName', '配置档案（可选）', 'Configuration profile (optional)')}
      <div className="wakeup-form-group">
        <label htmlFor="codex-local-network">{label('networkPolicy', '命令网络访问', 'Command network access')}</label>
        <select id="codex-local-network" className="wakeup-input" value={value.networkPolicy}
          disabled={value.sandboxMode !== 'workspace-write'}
          onChange={(event) => onChange({ ...value, networkPolicy: event.target.value as LocalTaskDraft['networkPolicy'] })}>
          <option value="inherit">{label('inheritNetwork', '沿用本机配置', 'Follow local configuration')}</option>
          <option value="on">{label('networkOn', '允许', 'Allow')}</option>
          <option value="off">{label('networkOff', '禁止', 'Block')}</option>
          {value.networkPolicy === 'legacy' && <option value="legacy">{label('savedNetwork', '沿用任务已保存的设置', 'Keep the task’s saved setting')}</option>}
        </select>
        <p className="wakeup-hint">
          {value.sandboxMode === 'read-only'
            ? label('readOnlyNetwork', '只读模式固定关闭命令网络访问。', 'Read-only mode always disables command network access.')
            : value.sandboxMode === 'danger-full-access'
              ? label('fullAccessNetwork', '完整文件访问模式不提供网络隔离，命令可以访问网络。', 'Full filesystem access provides no network isolation; commands can access the network.')
              : label('workspaceNetwork', '工作目录写入模式可单独控制命令网络访问。', 'Workspace-write mode allows command network access to be configured separately.')}
        </p>
        <p className="wakeup-hint">
          {label('permissionBoundary', '以上设置约束受沙箱管理的命令。MCP 等外部工具使用自己的进程和服务权限；业务动作仍需符合任务授权。', 'These settings govern sandboxed commands. External tools such as MCP use their own process and service access. Business actions must remain within the task’s authorization.')}
        </p>
      </div>
      {listField('additionalWritableDirectories', 'writableDirectories', '额外可写目录', 'Additional writable directories')}
      <p className="wakeup-hint">
        {label('dependencyChecks', '可选：列出任务开始前应检查的命令、技能或 MCP 连接。它们不会自动启用工具，也不限定任务必须使用某种业务流程。', 'Optional: list commands, skills or MCP connections to check before the task starts. These entries do not enable tools or prescribe a business workflow.')}
      </p>
      {listField('requiredCommands', 'requiredCommands', '必需命令（可选）', 'Required commands (optional)')}
      {listField('requiredSkills', 'requiredSkills', '必需技能（可选）', 'Required skills (optional)')}
      {listField('requiredMcpServers', 'requiredMcpServers', '必需 MCP 连接（可选）', 'Required MCP connections (optional)')}
      <div className="wakeup-form-group">
        <label htmlFor="codex-local-timeout">{label('timeout', '准备和执行超时（秒）', 'Preparation and execution timeout (seconds)')}</label>
        <input
          id="codex-local-timeout" className="wakeup-input" type="number" min={1} step={1}
          value={value.timeoutSeconds}
          onChange={(event) => onChange({ ...value, timeoutSeconds: event.target.value })}
        />
        <p className="wakeup-hint">
          {label('credentialTimeoutHint', '排队和等待开始确认不计入此超时。到期后，进行中的凭据续期会先保存结果再收尾。', 'Queue and start-confirmation waiting are excluded. If credentials are being renewed at expiry, their result is saved before cleanup finishes.')}
        </p>
      </div>
      <div className="wakeup-form-group">
        <label htmlFor="codex-local-workflow">{label('workflow', '任务流程', 'Task workflow')}</label>
        <input
          id="codex-local-workflow"
          className="wakeup-input"
          list="codex-local-workflow-options"
          value={value.workflow}
          onChange={(event) => onChange({ ...value, workflow: event.target.value })}
          placeholder={label('workflowPlaceholder', 'generic 或已安装的工作流适配器标识', 'generic or an installed workflow adapter id')}
        />
        <datalist id="codex-local-workflow-options">
          <option value="generic">{label('generic', '通用本地任务', 'General local task')}</option>
          <option value="feishu_approval">{label('approval', '飞书审批与实例汇报', 'Feishu approvals and instance reports')}</option>
        </datalist>
        <p className="wakeup-hint">
          {value.workflow === 'feishu_approval'
            ? label('workflowReceiptHint', '核验本任务实际执行的审批和汇报回执，处理对象及完成条件以任务说明为准。', 'Verify receipts for this task’s approval and report actions. Targets and completion criteria come from the task instructions.')
            : value.workflow === 'generic'
              ? label('genericWorkflowHint', '按任务说明执行，复用本机命令、技能和工具连接，无需逐项填写依赖。', 'Follow the task instructions using existing local commands, skills and tool connections. No dependency list is required.')
              : label('customWorkflowHint', '自定义标识会作为任务上下文保留，并由通用本地执行器按任务说明运行。', 'Custom identifiers are retained as task context and run through the general local executor.')}
        </p>
        <div className="wakeup-form-group">
          <label htmlFor="codex-local-authorizations">
            {label('authorizations', '工具动作授权（可选）', 'Tool action authorizations (optional)')}
          </label>
          <textarea
            id="codex-local-authorizations"
            className="wakeup-input"
            rows={2}
            value={value.toolWriteAuthorizations}
            placeholder={label(
              'authorizationsPlaceholder',
              '每行一个 provider.action，例如 custom_provider.update',
              'One provider.action per line, for example custom_provider.update',
            )}
            onChange={(event) => onChange({
              ...value,
              toolWriteAuthorizations: event.target.value,
            })}
          />
          <p className="wakeup-hint">
            {label(
              'actionAuthorizationHint',
              '这些标识仅由对应的内置工作流适配器使用。通用任务和自定义流程不会解释它们；填写标识不会授予本机工具或外部服务权限。旧任务中的值会保留。',
              'These identifiers are used only by the matching built-in workflow adapter. General tasks and custom workflows do not interpret them. Entering them grants no local tool or external service permissions. Existing values are preserved.',
            )}
          </p>
        </div>
      </div>
      </details>
      <div className="wakeup-form-group">
        <button id="codex-local-check" type="button" className="btn btn-secondary" onClick={() => void checkEnvironment()} disabled={checking}>
          {checking
            ? label('checking', '正在检查运行环境…', 'Checking environment…')
            : label('check', '检查运行环境', 'Check execution environment')}
        </button>
        <p className="wakeup-hint">
          {label('environmentCheckBoundary', '此检查核对配置、路径和所需依赖，不执行任务，也不证明账号登录、模型连通性或外部服务操作权限。', 'This checks configuration, paths and required dependencies. It does not execute the task or prove login, model connectivity or permission to act on external services.')}
        </p>
        {checkError && <p role="alert" className="codex-wakeup-field-error">{checkError}</p>}
        {readiness && (
          <div role="status" aria-live="polite">
            <p>{readiness.ready
              ? label('checkPassed', '静态环境检查通过，实际执行前仍会检查账号与运行条件。', 'Static environment checks passed; account and runtime checks still run before execution.')
              : label('checkBlocked', '运行环境存在待解决项。', 'Execution environment has unresolved checks.')}</p>
            <ul className="wakeup-preview-list">
              {readiness.checks.map((check, index) => (
                <li key={`${check.name}-${index}`}>
                  {check.ready ? '✓' : '✕'} {check.name}{check.message ? `: ${describeLocalTaskError(check.message, i18n.language)}` : ''}
                </li>
              ))}
              {readiness.warnings.map((warning, index) => <li key={`warning-${index}`}>{warning}</li>)}
            </ul>
          </div>
        )}
      </div>
    </fieldset>
  );
}
