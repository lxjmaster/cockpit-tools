//! Local task configuration, environment resolution and supervised CLI execution.
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[path = "codex_local_task_environment.rs"]
mod environment;
pub use environment::readiness;
#[path = "codex_local_task_identity.rs"]
mod identity;
#[path = "codex_local_task_runner.rs"]
mod runner;
pub use dispatch::{reconcile_run, LocalRunReconciliation};
pub use runner::owned_supervisor_alive;
#[path = "codex_local_task_dispatch.rs"]
mod dispatch;
pub(crate) use dispatch::next_interval_at;
pub(crate) use dispatch::shutdown_timeout;
pub(crate) use dispatch::task_revision;
pub use dispatch::{
    cancel_scope, current_due_at, enqueue, has_active_runs, invalidate_changed_tasks, shutdown,
    tick,
};
#[path = "codex_local_task_workflow.rs"]
mod workflow;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadinessCheck {
    pub name: String,
    pub ready: bool,
    pub message: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalTaskReadiness {
    pub ready: bool,
    pub checks: Vec<ReadinessCheck>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct RequiredDependencies {
    pub commands: Vec<String>,
    pub skills: Vec<String>,
    pub mcp_servers: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ModelSource {
    LocalConfig,
    Account,
    ApiServicePool {
        #[serde(default, rename = "apiKeyId", skip_serializing_if = "Option::is_none")]
        api_key_id: Option<String>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct LocalTaskConfig {
    pub working_directory: String,
    pub config_source_home: Option<String>,
    pub profile_name: Option<String>,
    pub sandbox_mode: String,
    pub network_access: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub network_policy: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_source: Option<ModelSource>,
    pub additional_writable_directories: Vec<String>,
    pub required_dependencies: RequiredDependencies,
    pub timeout_seconds: u64,
    pub workflow: Option<String>,
    pub tool_write_authorizations: Vec<String>,
}

impl Default for LocalTaskConfig {
    fn default() -> Self {
        Self {
            working_directory: String::new(),
            config_source_home: None,
            profile_name: None,
            sandbox_mode: "workspace-write".into(),
            network_access: true,
            network_policy: None,
            model_source: None,
            additional_writable_directories: Vec::new(),
            required_dependencies: RequiredDependencies::default(),
            timeout_seconds: 1800,
            workflow: None,
            tool_write_authorizations: Vec::new(),
        }
    }
}

impl LocalTaskConfig {
    pub fn validate(&self, ready_to_run: bool) -> Result<(), String> {
        if !matches!(
            self.sandbox_mode.as_str(),
            "read-only" | "workspace-write" | "danger-full-access"
        ) {
            return Err("CODEX_LOCAL_SANDBOX_INVALID".into());
        }
        if self.timeout_seconds == 0 {
            return Err("CODEX_LOCAL_TIMEOUT_INVALID".into());
        }
        if self
            .network_policy
            .as_deref()
            .is_some_and(|v| !matches!(v, "inherit" | "on" | "off"))
        {
            return Err("CODEX_LOCAL_NETWORK_POLICY_INVALID".into());
        }
        if self.network_policy.is_none()
            && ((self.sandbox_mode == "read-only" && self.network_access)
                || (self.sandbox_mode == "danger-full-access" && !self.network_access))
        {
            return Err("CODEX_LOCAL_SANDBOX_NETWORK_COMBINATION_UNSUPPORTED".into());
        }
        if self.sandbox_mode == "danger-full-access"
            && self.network_policy.as_deref() == Some("off")
        {
            return Err("CODEX_LOCAL_FULL_ACCESS_NETWORK_UNRESTRICTED".into());
        }
        if self
            .workflow
            .as_deref()
            .is_some_and(|value| value.trim().is_empty())
        {
            return Err("CODEX_LOCAL_WORKFLOW_INVALID".into());
        }
        for value in self.profile_name.iter() {
            if value.is_empty() || value.contains(['/', '\\']) || value == "." || value == ".." {
                return Err("CODEX_LOCAL_PROFILE_INVALID".into());
            }
        }
        if ready_to_run && expand_path(&self.working_directory).is_err() {
            return Err("CODEX_LOCAL_WORKING_DIRECTORY_REQUIRED".into());
        }
        if self
            .config_source_home
            .as_deref()
            .is_some_and(|v| expand_path(v).is_err())
        {
            return Err("CODEX_LOCAL_SOURCE_HOME_INVALID".into());
        }
        if self
            .additional_writable_directories
            .iter()
            .any(|v| expand_path(v).is_err())
        {
            return Err("CODEX_LOCAL_WRITABLE_DIRECTORY_INVALID".into());
        }
        Ok(())
    }

    pub fn source_home(&self) -> PathBuf {
        self.config_source_home
            .as_ref()
            .and_then(|value| expand_path(value).ok())
            .unwrap_or_else(crate::modules::codex_account::get_codex_home)
    }

    pub fn uses_account(&self) -> bool {
        matches!(self.model_source, None | Some(ModelSource::Account))
    }

    pub fn normalized(&self) -> Result<Self, String> {
        self.validate(true)?;
        let mut result = self.clone();
        let directory = |value: &str| -> Result<String, String> {
            let path = expand_path(value)?;
            if !path.is_dir() {
                return Err(format!(
                    "CODEX_LOCAL_DIRECTORY_UNAVAILABLE:{}",
                    path.display()
                ));
            }
            path.canonicalize()
                .map(|p| p.to_string_lossy().into_owned())
                .map_err(|e| e.to_string())
        };
        result.working_directory = directory(&self.working_directory)?;
        result.config_source_home = self
            .config_source_home
            .as_deref()
            .map(directory)
            .transpose()?;
        result.additional_writable_directories = self
            .additional_writable_directories
            .iter()
            .map(|value| directory(value))
            .collect::<Result<_, _>>()?;
        Ok(result)
    }
}

fn expand_path(value: &str) -> Result<PathBuf, String> {
    let value = value.trim();
    let path = if value == "~" || value.starts_with("~/") {
        let home = dirs::home_dir().ok_or("CODEX_LOCAL_HOME_UNAVAILABLE")?;
        if value == "~" {
            home
        } else {
            home.join(&value[2..])
        }
    } else {
        PathBuf::from(value)
    };
    path.is_absolute()
        .then_some(path)
        .ok_or_else(|| "CODEX_LOCAL_ABSOLUTE_PATH_REQUIRED".into())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalTaskResult {
    pub execution_status: String,
    pub business_status: String,
    pub evidence_level: String,
    pub tool_count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_reason: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn home_shorthand_and_links_share_one_existing_directory_resolution() {
        let home = dirs::home_dir().unwrap().canonicalize().unwrap();
        let config = LocalTaskConfig {
            working_directory: "~".into(),
            ..Default::default()
        };
        assert_eq!(
            PathBuf::from(config.normalized().unwrap().working_directory),
            home
        );
        assert!(expand_path("~another-user/project").is_err());
        assert!(expand_path("relative/project").is_err());
        let temporary = tempfile::tempdir().unwrap();
        let file = temporary.path().join("file");
        std::fs::write(&file, "").unwrap();
        let config = LocalTaskConfig {
            working_directory: file.to_string_lossy().into(),
            ..Default::default()
        };
        assert!(config
            .normalized()
            .unwrap_err()
            .contains("DIRECTORY_UNAVAILABLE"));
    }

    #[test]
    fn explicit_network_inheritance_is_distinct_from_legacy_saved_boolean() {
        let mut config = LocalTaskConfig {
            working_directory: "/tmp".into(),
            network_policy: Some("inherit".into()),
            ..Default::default()
        };
        assert!(config.validate(true).is_ok());
        config.sandbox_mode = "danger-full-access".into();
        config.network_policy = Some("off".into());
        assert!(config
            .validate(true)
            .unwrap_err()
            .contains("NETWORK_UNRESTRICTED"));
    }

    #[test]
    fn local_config_keeps_drafts_but_rejects_invalid_execution_paths_and_access() {
        let mut config = LocalTaskConfig::default();
        assert!(config.validate(false).is_ok());
        assert!(config.validate(true).is_err());
        config.working_directory = "/tmp/fixture with spaces".into();
        assert!(config.validate(true).is_ok());
        config.profile_name = Some("../source".into());
        assert!(config.validate(true).is_err());
        config.profile_name = None;
        config.sandbox_mode = "implicit-full-access".into();
        assert!(config.validate(true).is_err());
    }

    #[test]
    fn partial_local_config_gets_safe_explicit_defaults_and_round_trips() {
        let config: LocalTaskConfig = serde_json::from_value(serde_json::json!({
            "workingDirectory": "/tmp/fixture",
            "requiredDependencies": { "commands": ["lark-cli"], "skills": ["lark-approval"] },
            "workflow": "custom_provider"
        }))
        .unwrap();
        assert_eq!(config.sandbox_mode, "workspace-write");
        assert_eq!(config.timeout_seconds, 1800);
        assert_eq!(config.required_dependencies.commands, ["lark-cli"]);
        assert_eq!(config.workflow.as_deref(), Some("custom_provider"));
        assert!(config.tool_write_authorizations.is_empty());
        let roundtrip: LocalTaskConfig =
            serde_json::from_value(serde_json::to_value(&config).unwrap()).unwrap();
        assert_eq!(roundtrip, config);
    }

    #[test]
    fn custom_workflow_identifiers_are_valid_but_blank_identifiers_are_rejected() {
        let mut config = LocalTaskConfig {
            working_directory: "/tmp/fixture".into(),
            workflow: Some("custom_provider".into()),
            ..Default::default()
        };
        assert!(config.validate(true).is_ok());
        config.workflow = Some("   ".into());
        assert_eq!(
            config.validate(true).unwrap_err(),
            "CODEX_LOCAL_WORKFLOW_INVALID"
        );
    }

    #[test]
    fn exec_network_options_match_the_effective_sandbox() {
        let mut config = LocalTaskConfig {
            working_directory: "/tmp/fixture".into(),
            ..LocalTaskConfig::default()
        };
        config.sandbox_mode = "read-only".into();
        assert!(config.validate(true).is_err());
        config.network_access = false;
        assert!(config.validate(true).is_ok());
        config.sandbox_mode = "danger-full-access".into();
        assert!(config.validate(true).is_err());
        config.network_access = true;
        assert!(config.validate(true).is_ok());
    }
}
