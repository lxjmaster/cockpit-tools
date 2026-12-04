export function CodexProviderModelSyncToggle({ label, description, checked, disabled, onChange }: {
  label: string;
  description: string;
  checked: boolean;
  disabled?: boolean;
  onChange: (checked: boolean) => void;
}) {
  return (
    <label className="codex-import-api-service-toggle api-model-catalog-sync-toggle">
      <span className="codex-import-api-service-toggle-copy">
        <strong>{label}</strong>
        <small>{description}</small>
      </span>
      <input type="checkbox" checked={checked} disabled={disabled} onChange={event => onChange(event.target.checked)} />
      <span className="codex-import-api-service-switch" />
    </label>
  );
}
