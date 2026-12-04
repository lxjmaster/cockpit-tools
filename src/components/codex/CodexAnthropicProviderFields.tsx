import { useEffect, useRef, useState } from 'react';
import { useTranslation } from 'react-i18next';
import { SingleSelectDropdown } from '../SingleSelectDropdown';
import { readText } from '@tauri-apps/plugin-clipboard-manager';
import { parseCodexAnthropicImport, type CodexAnthropicImport } from '../../utils/codexAnthropicImport';
import { Info } from 'lucide-react';
import './CodexAnthropicProviderFields.css';

export function CodexAnthropicProviderFields({ scope, authScheme, disabled, onAuthScheme, onImport }: {
  scope: string;
  authScheme: 'x-api-key' | 'bearer';
  disabled: boolean;
  onAuthScheme: (value: 'x-api-key' | 'bearer') => void;
  onImport: (config: CodexAnthropicImport) => void;
}) {
  const { t } = useTranslation();
  const [importFailed, setImportFailed] = useState(false);
  const [importing, setImporting] = useState(false);
  const errorRef = useRef<HTMLParagraphElement>(null);
  useEffect(() => {
    if (importFailed) errorRef.current?.scrollIntoView({ block: 'nearest', behavior: 'smooth' });
  }, [importFailed]);
  const importGeneration = useRef(0);
  useEffect(() => {
    setImportFailed(false);
    return () => { importGeneration.current += 1; };
  }, [scope, authScheme, disabled]);

  async function importConfig() {
    setImportFailed(false);
    setImporting(true);
    const generation = ++importGeneration.current;
    try {
      const config = parseCodexAnthropicImport(await readText() ?? '');
      if (generation !== importGeneration.current) return;
      if (config) onImport(config);
      else setImportFailed(true);
    } catch {
      if (generation === importGeneration.current) setImportFailed(true);
    } finally {
      setImporting(false);
    }
  }
  return <div className="form-group codex-anthropic-fields">
    <label>{t('codex.modelProviders.anthropic.auth')}</label>
    <SingleSelectDropdown value={authScheme} disabled={disabled || importing}
      options={[{ value: 'x-api-key', label: 'x-api-key' }, { value: 'bearer', label: 'Bearer' }]}
      onChange={value => onAuthScheme(value as 'x-api-key' | 'bearer')} />
    <p className="codex-anthropic-hint"><Info size={15} aria-hidden="true" /><span>{t('codex.modelProviders.anthropic.hint')}</span></p>
    <div className="codex-anthropic-actions">
    <button type="button" className="btn btn-secondary" disabled={disabled || importing}
      onClick={() => { void importConfig(); }}>{t('codex.modelProviders.anthropic.import')}</button>
    </div>
    {importFailed && <p ref={errorRef} className="form-error" role="alert">{t('codex.modelProviders.anthropic.importFailed')}</p>}
  </div>;
}
