import { useId, type ComponentProps } from "react";
import { useTranslation } from "react-i18next";
import { CodexProviderModelFetch } from "./CodexProviderModelFetch";
import "./CodexProviderModelCatalog.css";

export function CodexProviderModelCatalog({
  value, count, loading, onChange, ...fetchProps
}: Omit<ComponentProps<typeof CodexProviderModelFetch>, "onModels"> & {
  value: string;
  count: number;
  loading: boolean;
  onChange: (value: string) => void;
}) {
  const { t } = useTranslation();
  const id = useId();
  return (
    <div className="api-model-catalog-panel">
      <div className="api-model-catalog-header">
        <label htmlFor={id}>{t("codex.api.modelCatalog.label")}</label>
        <span className="api-model-catalog-count">{t("codex.api.modelCatalog.count", { count })}</span>
      </div>
      <textarea
        id={id}
        className="form-input api-model-catalog-input"
        rows={5}
        value={value}
        onChange={(event) => onChange(event.target.value)}
        placeholder={t("codex.api.modelCatalog.placeholder")}
        disabled={fetchProps.disabled || loading}
        aria-describedby={`${id}-hint`}
      />
      <p id={`${id}-hint`} className="api-model-catalog-hint">{t("codex.api.modelCatalog.editHint")}</p>
      <CodexProviderModelFetch {...fetchProps} onModels={(models) => onChange(models.join("\n"))} />
    </div>
  );
}
