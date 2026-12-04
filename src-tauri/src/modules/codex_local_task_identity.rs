//! Per-run model connection overrides, separate from native tool state.
use super::{workflow, LocalTaskConfig, ModelSource};
use crate::modules::{codex_account, codex_local_account_lease, codex_wakeup::CodexWakeupTask};
use std::path::{Path, PathBuf};

pub struct Invocation {
    pub home: PathBuf,
    pub managed: bool,
    pub overrides: Vec<String>,
    pub environment: Vec<(String, String)>,
    pub default_model: Option<String>,
    clear_model_auth: bool,
}

impl Invocation {
    pub fn managed(home: &Path) -> Self {
        Self {
            home: home.into(),
            managed: true,
            overrides: vec![],
            environment: vec![],
            default_model: None,
            clear_model_auth: true,
        }
    }
    pub fn native(config: &LocalTaskConfig) -> Self {
        Self {
            home: config.source_home(),
            managed: false,
            overrides: vec![],
            environment: vec![],
            default_model: None,
            clear_model_auth: false,
        }
    }
    pub fn native_oauth(config: &LocalTaskConfig) -> Self {
        let mut result = Self::native(config);
        result.clear_model_auth = true;
        result.overrides = vec![
            "model_provider=\"cockpit_oauth\"".into(),
            "model_providers.cockpit_oauth={name=\"Selected OAuth account\",wire_api=\"responses\",requires_openai_auth=true}".into(),
        ];
        result
    }
    pub fn model_connection(
        config: &LocalTaskConfig,
        base: &str,
        key: String,
        header: &str,
    ) -> Result<Self, String> {
        let url = url::Url::parse(base).map_err(|_| "CODEX_LOCAL_MODEL_URL_INVALID")?;
        if !matches!(url.scheme(), "http" | "https")
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err("CODEX_LOCAL_MODEL_URL_INVALID".into());
        }
        let mut result = Self::native(config);
        result.clear_model_auth = true;
        let mut provider = toml_edit::InlineTable::new();
        provider.insert("name", "Cockpit task model".into());
        provider.insert("base_url", base.trim_end_matches('/').into());
        provider.insert("wire_api", "responses".into());
        provider.insert("requires_openai_auth", false.into());
        if header == "x-api-key" {
            let mut headers = toml_edit::InlineTable::new();
            headers.insert("x-api-key", "COCKPIT_TASK_MODEL_KEY".into());
            provider.insert("env_http_headers", headers.into());
        } else {
            provider.insert("env_key", "COCKPIT_TASK_MODEL_KEY".into());
        }
        result.overrides = vec![
            "model_provider=\"cockpit_task\"".into(),
            format!("model_providers.cockpit_task={provider}"),
        ];
        result
            .environment
            .push(("COCKPIT_TASK_MODEL_KEY".into(), key));
        Ok(result)
    }
    pub fn account(
        config: &LocalTaskConfig,
        account: &crate::models::codex::CodexAccount,
    ) -> Result<Self, String> {
        if account
            .api_wire_api
            .as_deref()
            .is_some_and(|wire| wire != "responses")
        {
            return Err("CODEX_LOCAL_PROVIDER_REQUIRES_API_SERVICE".into());
        }
        let key = account
            .openai_api_key
            .as_ref()
            .filter(|key| !key.is_empty())
            .ok_or("CODEX_LOCAL_API_KEY_MISSING")?
            .clone();
        let mut result = Self::model_connection(
            config,
            account
                .api_base_url
                .as_deref()
                .unwrap_or("https://api.openai.com/v1"),
            key,
            account.api_auth_scheme.as_deref().unwrap_or("bearer"),
        )?;
        result.default_model = account.api_model_catalog.first().cloned();
        Ok(result)
    }
    pub fn has_model_override(&self) -> bool {
        self.clear_model_auth
    }
}

pub struct SourceLease {
    account: Option<codex_local_account_lease::AccountRunLease>,
    _profile: Option<codex_account::CodexProfileMutationLease>,
    profile_run: Option<codex_local_account_lease::AccountRunLease>,
    _transport: Option<codex_local_account_lease::AccountTransportLease>,
}
impl SourceLease {
    pub fn bind_run_directory(&self, directory: &Path) -> Result<(), String> {
        if let Some(profile) = &self._profile {
            profile.bind_local_run(directory)?;
        }
        if let Some(lease) = &self.account {
            lease.bind_run_directory(directory)?;
        }
        if let Some(lease) = &self.profile_run {
            lease.bind_run_directory(directory)?;
        }
        Ok(())
    }
}

pub fn selected_account(task: &CodexWakeupTask) -> Option<&str> {
    task.local_execution
        .as_ref()
        .filter(|config| config.uses_account())
        .and_then(|_| task.account_ids.first().map(String::as_str))
}

fn needs_profile_lease(config: &LocalTaskConfig, has_selected_account: bool) -> bool {
    config.profile_name.is_some()
        || matches!(config.model_source, Some(ModelSource::LocalConfig))
        || (config.model_source.is_none()
            && (!has_selected_account
                || workflow::uses_managed_identity(config.workflow.as_deref())))
}

pub fn acquire(task: &CodexWakeupTask) -> Result<Option<SourceLease>, String> {
    let config = task
        .local_execution
        .as_ref()
        .ok_or("CODEX_LOCAL_CONFIG_REQUIRED")?;
    let selected = selected_account(task).map(str::to_owned);
    let oauth = selected
        .as_deref()
        .and_then(codex_account::load_account)
        .is_some_and(|account| !account.is_api_key_auth());
    let managed = config.model_source.is_none()
        && (config.profile_name.is_some()
            || workflow::uses_managed_identity(config.workflow.as_deref()));
    let native_account = codex_account::local_task_profile_account_id(&config.source_home());
    let gateway = oauth && !managed && native_account.as_deref() != selected.as_deref();
    // Explicit model connections use the local config as optional defaults.
    // They do not mutate native credentials, so a missing CODEX_HOME must not
    // prevent API-key or service-pool tasks from running.
    let (profile, profile_run) = if !needs_profile_lease(config, selected.is_some()) {
        (None, None)
    } else {
        let home = config
            .source_home()
            .canonicalize()
            .map_err(|e| format!("CODEX_LOCAL_SOURCE_HOME_INVALID:{e}"))?;
        let key = format!("native-profile:{}", home.display());
        let Some(run) = codex_local_account_lease::try_acquire(&key)? else {
            return Ok(None);
        };
        if codex_account::profile_mutation_lease_held_by_other_process(&home) {
            return Ok(None);
        }
        let profile = match codex_account::try_acquire_profile_mutation_lease(&home, "local-task") {
            Ok(profile) => profile,
            Err(_) if codex_account::profile_mutation_lease_held_by_other_process(&home) => {
                return Ok(None)
            }
            Err(error) => return Err(error),
        };
        (Some(profile), Some(run))
    };
    let account_id = selected.or_else(|| {
        matches!(config.model_source, Some(ModelSource::LocalConfig))
            .then(|| codex_account::local_task_profile_account_id(&config.source_home()))
            .flatten()
    });
    let mut transport = None;
    let account = match account_id {
        Some(id) if gateway => {
            let Some(lease) = codex_local_account_lease::transport_lease(&id)? else {
                return Ok(None);
            };
            transport = Some(lease);
            None
        }
        Some(id) => {
            let Some(lease) = codex_local_account_lease::try_acquire(&id)? else {
                return Ok(None);
            };
            Some(lease)
        }
        None => None,
    };
    Ok(Some(SourceLease {
        account,
        _profile: profile,
        profile_run,
        _transport: transport,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn model_key_is_not_in_arguments_and_native_tool_home_is_preserved() {
        let temporary = tempfile::tempdir().unwrap();
        let config = LocalTaskConfig {
            config_source_home: Some(temporary.path().to_string_lossy().into()),
            ..Default::default()
        };
        let invocation = Invocation::model_connection(
            &config,
            "http://127.0.0.1:1/v1",
            "fixture-secret-only-in-env".into(),
            "bearer",
        )
        .unwrap();
        assert_eq!(invocation.home, temporary.path());
        assert!(!invocation.managed);
        assert!(!invocation.overrides.join(" ").contains("fixture-secret"));
        assert_eq!(invocation.environment[0].1, "fixture-secret-only-in-env");
        assert!(Invocation::model_connection(
            &config,
            "http://user:password@localhost/v1",
            "fixture".into(),
            "bearer"
        )
        .is_err());
    }

    #[test]
    fn explicit_model_sources_do_not_require_a_native_profile_directory() {
        let base = LocalTaskConfig {
            model_source: Some(ModelSource::Account),
            ..Default::default()
        };
        assert!(!needs_profile_lease(&base, false));
        assert!(!needs_profile_lease(
            &LocalTaskConfig {
                model_source: Some(ModelSource::ApiServicePool { api_key_id: None }),
                ..base.clone()
            },
            false
        ));
        assert!(needs_profile_lease(
            &LocalTaskConfig {
                model_source: Some(ModelSource::LocalConfig),
                ..base.clone()
            },
            true
        ));
        assert!(needs_profile_lease(
            &LocalTaskConfig {
                profile_name: Some("scheduled".into()),
                ..base
            },
            true
        ));
    }

    #[test]
    fn legacy_selected_account_does_not_require_codex_home() {
        let config = LocalTaskConfig {
            model_source: None,
            ..Default::default()
        };
        assert!(needs_profile_lease(&config, false));
        assert!(!needs_profile_lease(&config, true));
        assert!(needs_profile_lease(
            &LocalTaskConfig {
                workflow: Some("feishu_approval".into()),
                ..config
            },
            true,
        ));
    }
}
