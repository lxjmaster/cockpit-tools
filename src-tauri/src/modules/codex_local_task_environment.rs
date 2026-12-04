use super::{LocalTaskConfig, LocalTaskReadiness, ReadinessCheck};
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::{Path, PathBuf},
};
use toml_edit::{Document, Item, Table};

pub fn find_command(name: &str) -> Option<PathBuf> {
    let executable = |path: &Path| {
        let Ok(metadata) = fs::metadata(path) else {
            return false;
        };
        if !metadata.is_file() {
            return false;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            metadata.permissions().mode() & 0o111 != 0
        }
        #[cfg(not(unix))]
        {
            true
        }
    };
    let path = Path::new(name);
    if path.is_absolute() {
        return executable(path).then(|| path.to_path_buf());
    }
    crate::modules::codex_wakeup::collect_runtime_search_dirs()
        .iter()
        .map(|root| root.join(name))
        .find(|candidate| executable(candidate))
}

fn resolve_node_with(
    configured: Option<&str>,
    fallback: impl FnOnce() -> Option<PathBuf>,
) -> Result<PathBuf, String> {
    if let Some(configured) = configured.map(str::trim).filter(|path| !path.is_empty()) {
        let path = PathBuf::from(configured);
        let candidate = if path.is_dir() {
            path.join(if cfg!(windows) { "node.exe" } else { "node" })
        } else {
            path
        };
        return find_command(&candidate.to_string_lossy())
            .ok_or_else(|| format!("CODEX_LOCAL_CONFIGURED_NODE_INVALID:{configured}"));
    }
    fallback().ok_or_else(|| "CODEX_LOCAL_NODE_SUPERVISOR_REQUIRED".into())
}

pub fn resolve_node() -> Result<PathBuf, String> {
    let runtime = crate::modules::codex_wakeup::load_runtime_config()?;
    resolve_node_with(runtime.node_path.as_deref(), || find_command("node"))
}

pub(super) fn read_config(config: &LocalTaskConfig) -> Result<Document, String> {
    let source = config.source_home();
    let read = |path: &Path| -> Result<Document, String> {
        fs::read_to_string(path)
            .map_err(|_| "CODEX_LOCAL_CONFIG_UNREADABLE".to_string())?
            .parse::<Document>()
            .map_err(|_| "CODEX_LOCAL_CONFIG_INVALID".to_string())
    };
    let config_path = source.join("config.toml");
    let mut document = if config_path.exists() {
        read(&config_path)?
    } else {
        Document::new()
    };
    if let Some(profile) = &config.profile_name {
        let legacy = source.join(format!("{profile}.config.toml"));
        if legacy.exists() {
            let overlay = read(&legacy)?;
            merge(document.as_table_mut(), overlay.as_table());
        } else {
            let overlay = document
                .get("profiles")
                .and_then(|p| p.get(profile))
                .and_then(Item::as_table)
                .cloned()
                .ok_or("CODEX_LOCAL_PROFILE_MISSING")?;
            merge(document.as_table_mut(), &overlay);
        }
    }
    // These paths resolve against CODEX_HOME. Relocation must retain their source.
    for key in ["model_catalog_json", "model_instructions_file"] {
        if let Some(value) = document.get(key).and_then(Item::as_str).map(str::to_owned) {
            if Path::new(&value).is_relative() {
                document[key] = toml_edit::value(source.join(value).to_string_lossy().to_string());
            }
        }
    }
    Ok(document)
}

fn merge(base: &mut Table, overlay: &Table) {
    for (key, value) in overlay.iter() {
        if let (Some(left), Some(right)) = (
            base.get_mut(key).and_then(Item::as_table_mut),
            value.as_table(),
        ) {
            merge(left, right);
        } else {
            base.insert(key, value.clone());
        }
    }
}

fn required_skill_path(config: &LocalTaskConfig, name: &str) -> Option<PathBuf> {
    let mut roots = vec![
        config.source_home().join("skills"),
        Path::new(&config.working_directory).join(".agents/skills"),
    ];
    if let Some(home) = dirs::home_dir() {
        roots.push(home.join(".agents/skills"));
    }
    roots
        .into_iter()
        .map(|root| root.join(name))
        .find(|path| path.join("SKILL.md").is_file())
}

struct Revision {
    digest: Sha256,
    entries: usize,
    bytes: u64,
}

impl Revision {
    fn add(&mut self, value: &[u8]) {
        self.digest.update((value.len() as u64).to_le_bytes());
        self.digest.update(value);
    }

    fn path(
        &mut self,
        path: &Path,
        required: bool,
        ancestors: &mut Vec<PathBuf>,
    ) -> Result<(), String> {
        self.add(path.to_string_lossy().as_bytes());
        let metadata = match fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && !required => {
                self.add(b"absent");
                return Ok(());
            }
            Err(_) => return Err("CODEX_LOCAL_CONFIG_REVISION_UNREADABLE".into()),
        };
        self.entries += 1;
        if self.entries > 10_000 || ancestors.len() > 24 {
            return Err("CODEX_LOCAL_CONFIG_REVISION_TOO_LARGE".into());
        }
        let canonical = path
            .canonicalize()
            .map_err(|_| "CODEX_LOCAL_CONFIG_REVISION_UNREADABLE")?;
        self.add(canonical.to_string_lossy().as_bytes());
        if ancestors.contains(&canonical) {
            return Err("CODEX_LOCAL_CONFIG_REVISION_SYMLINK_CYCLE".into());
        }
        let metadata = if metadata.file_type().is_symlink() {
            fs::metadata(path).map_err(|_| "CODEX_LOCAL_CONFIG_REVISION_UNREADABLE")?
        } else {
            metadata
        };
        if metadata.is_file() {
            self.bytes = self.bytes.saturating_add(metadata.len());
            if self.bytes > 64 * 1024 * 1024 {
                return Err("CODEX_LOCAL_CONFIG_REVISION_TOO_LARGE".into());
            }
            self.add(&fs::read(path).map_err(|_| "CODEX_LOCAL_CONFIG_REVISION_UNREADABLE")?);
        } else if metadata.is_dir() {
            let mut children = fs::read_dir(path)
                .map_err(|_| "CODEX_LOCAL_CONFIG_REVISION_UNREADABLE")?
                .map(|entry| entry.map(|entry| entry.path()))
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| "CODEX_LOCAL_CONFIG_REVISION_UNREADABLE")?;
            children.sort();
            ancestors.push(canonical);
            for child in children {
                if child.file_name().is_some_and(|name| name == ".git") {
                    continue;
                }
                self.path(&child, true, ancestors)?;
            }
            ancestors.pop();
        } else {
            return Err("CODEX_LOCAL_CONFIG_REVISION_UNSUPPORTED_FILE".into());
        }
        Ok(())
    }
}

/// Bind queued work to its configuration/instructions, excluding auth.json and
/// other rotating account state. This is a change detector, not a sandbox.
pub fn configuration_revision(config: &LocalTaskConfig) -> Result<String, String> {
    let config = &config.normalized()?;
    let document = read_config(config)?;
    let source = config.source_home();
    let mut revision = Revision {
        digest: Sha256::new(),
        entries: 0,
        bytes: 0,
    };
    revision.add(&serde_json::to_vec(config).map_err(|e| e.to_string())?);
    revision.add(document.to_string().as_bytes());
    let runtime = crate::modules::codex_wakeup::load_runtime_config()?;
    revision.add(&serde_json::to_vec(&runtime).map_err(|error| error.to_string())?);
    for (name, configured) in [
        ("codex", runtime.codex_cli_path),
        (
            "node",
            resolve_node()
                .ok()
                .map(|path| path.to_string_lossy().into_owned()),
        ),
    ] {
        if let Some(path) = configured.map(PathBuf::from).or_else(|| find_command(name)) {
            revision.add(path.to_string_lossy().as_bytes());
            if let Ok(metadata) = fs::metadata(&path) {
                revision.add(&metadata.len().to_le_bytes());
                if let Ok(modified) = metadata.modified().and_then(|value| {
                    value
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_err(std::io::Error::other)
                }) {
                    revision.add(&modified.as_nanos().to_le_bytes());
                }
            }
        }
    }
    let mut ancestors = Vec::new();
    revision.path(&source.join("config.toml"), false, &mut ancestors)?;
    if let Some(profile) = &config.profile_name {
        revision.path(
            &source.join(format!("{profile}.config.toml")),
            false,
            &mut ancestors,
        )?;
    }
    for name in ["AGENTS.md", "AGENTS.override.md", "hooks.json", "rules"] {
        revision.path(&source.join(name), false, &mut ancestors)?;
    }
    for key in ["model_catalog_json", "model_instructions_file"] {
        if let Some(path) = document.get(key).and_then(Item::as_str) {
            revision.path(Path::new(path), true, &mut ancestors)?;
        }
    }
    // Codex can inherit project instructions from parents of the chosen cwd.
    for directory in Path::new(&config.working_directory).ancestors() {
        for name in ["AGENTS.md", "AGENTS.override.md", ".codex/config.toml"] {
            revision.path(&directory.join(name), false, &mut ancestors)?;
        }
        if directory.join(".git").exists() {
            break;
        }
    }
    for name in &config.required_dependencies.skills {
        let path = required_skill_path(config, name).ok_or("CODEX_LOCAL_REQUIRED_SKILL_MISSING")?;
        revision.path(&path, true, &mut ancestors)?;
    }
    for name in &config.required_dependencies.commands {
        let path = find_command(name).ok_or("CODEX_LOCAL_REQUIRED_COMMAND_MISSING")?;
        let metadata =
            fs::metadata(&path).map_err(|_| "CODEX_LOCAL_REQUIRED_COMMAND_UNREADABLE")?;
        revision.add(
            path.canonicalize()
                .map_err(|e| e.to_string())?
                .to_string_lossy()
                .as_bytes(),
        );
        revision.add(&metadata.len().to_le_bytes());
        let modified = metadata
            .modified()
            .map_err(|_| "CODEX_LOCAL_REQUIRED_COMMAND_UNREADABLE")?
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|_| "CODEX_LOCAL_REQUIRED_COMMAND_UNREADABLE")?;
        revision.add(&modified.as_nanos().to_le_bytes());
    }
    Ok(format!("{:x}", revision.digest.finalize()))
}

pub fn readiness(config: &LocalTaskConfig) -> LocalTaskReadiness {
    let normalized = config.normalized();
    let config = normalized.as_ref().unwrap_or(config);
    let mut checks = Vec::new();
    let mut add = |name: &str, ready: bool, message: Option<String>| {
        checks.push(ReadinessCheck {
            name: name.into(),
            ready,
            message,
        });
    };
    let validation = config.validate(true);
    add("configuration", validation.is_ok(), validation.err());
    add(
        "paths",
        normalized.is_ok(),
        normalized.as_ref().err().cloned(),
    );
    let network_supported = config.network_policy.is_some()
        || match config.sandbox_mode.as_str() {
            "workspace-write" => true,
            "read-only" => !config.network_access,
            "danger-full-access" => config.network_access,
            _ => false,
        };
    add(
        "sandbox_network",
        network_supported,
        (!network_supported).then(|| match config.sandbox_mode.as_str() {
            "read-only" => "CODEX_LOCAL_READ_ONLY_NETWORK_NOT_CONFIGURABLE".into(),
            "danger-full-access" => "CODEX_LOCAL_FULL_ACCESS_NETWORK_UNRESTRICTED".into(),
            _ => "CODEX_LOCAL_SANDBOX_INVALID".into(),
        }),
    );
    add(
        "working_directory",
        Path::new(&config.working_directory).is_dir(),
        Some(config.working_directory.clone()),
    );
    let cli = crate::modules::codex_wakeup::get_cli_status();
    add("codex_cli", cli.available, cli.message);
    let node = resolve_node();
    add("node_supervisor", node.is_ok(), node.err());
    add(
        "platform",
        cfg!(unix),
        (!cfg!(unix)).then(|| "CODEX_LOCAL_PLATFORM_UNSUPPORTED".into()),
    );
    let document = read_config(config);
    add(
        "config_source",
        document.is_ok(),
        document.as_ref().err().cloned(),
    );
    let network = match config.sandbox_mode.as_str() {
        "danger-full-access" => true,
        "read-only" => false,
        _ => match config.network_policy.as_deref() {
            Some("inherit") => document
                .as_ref()
                .ok()
                .and_then(|doc| doc.get("sandbox_workspace_write"))
                .and_then(|table| table.get("network_access"))
                .and_then(Item::as_bool)
                .unwrap_or(false),
            Some("on") => true,
            Some("off") => false,
            _ => config.network_access,
        },
    };
    add(
        "effective_command_network",
        true,
        Some(
            if network {
                "允许 / Allowed"
            } else {
                "禁止 / Blocked"
            }
            .into(),
        ),
    );
    for name in &config.required_dependencies.commands {
        add(
            &format!("command:{name}"),
            find_command(name).is_some(),
            None,
        );
    }
    for name in &config.required_dependencies.skills {
        add(
            &format!("skill:{name}"),
            required_skill_path(config, name).is_some(),
            None,
        );
    }
    for name in &config.required_dependencies.mcp_servers {
        let configured = document
            .as_ref()
            .ok()
            .and_then(|doc| doc.get("mcp_servers"))
            .and_then(|item| item.get(name))
            .is_some_and(|item| item.get("enabled").and_then(Item::as_bool) != Some(false));
        add(&format!("mcp_config:{name}"), configured, None);
    }
    LocalTaskReadiness {
        ready: checks.iter().all(|check| check.ready), checks,
        warnings: vec![
            "External MCP tools have their own access boundary; command sandbox settings do not restrict every server.".into(),
            "Path/configuration checks do not verify remote service rights, hook execution or MCP connectivity.".into(),
        ],
    }
}

pub fn prepare_home(config: &LocalTaskConfig, destination: &Path) -> Result<(), String> {
    config.validate(true)?;
    let mut document = read_config(config)?;
    for name in &config.required_dependencies.mcp_servers {
        let server = document
            .get_mut("mcp_servers")
            .and_then(|servers| servers.get_mut(name))
            .ok_or_else(|| format!("CODEX_LOCAL_REQUIRED_MCP_MISSING:{name}"))?;
        if server.get("enabled").and_then(Item::as_bool) == Some(false) {
            return Err(format!("CODEX_LOCAL_REQUIRED_MCP_DISABLED:{name}"));
        }
        server["required"] = toml_edit::value(true);
        if server.get("startup_readiness").and_then(Item::as_str) == Some("catalog") {
            server
                .as_table_like_mut()
                .ok_or("CODEX_LOCAL_MCP_CONFIG_INVALID")?
                .remove("startup_readiness");
        }
    }
    fs::create_dir_all(destination).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(destination, fs::Permissions::from_mode(0o700))
            .map_err(|e| e.to_string())?;
    }
    crate::modules::atomic_write::write_string_atomic(
        &destination.join("config.toml"),
        &document.to_string(),
    )?;
    let source = config
        .source_home()
        .canonicalize()
        .map_err(|e| e.to_string())?;
    for name in [
        "AGENTS.md",
        "AGENTS.override.md",
        "hooks.json",
        "skills",
        "rules",
        "plugins",
    ] {
        let original = source.join(name);
        let target = destination.join(name);
        let present = original.try_exists().map_err(|e| e.to_string())?;
        if let Ok(metadata) = fs::symlink_metadata(&target) {
            if !metadata.file_type().is_symlink() {
                return Err(format!("CODEX_LOCAL_MANAGED_DEPENDENCY_CONFLICT:{name}"));
            }
            if present && fs::read_link(&target).ok().as_ref() == Some(&original) {
                continue;
            }
            fs::remove_file(&target).map_err(|e| e.to_string())?;
        }
        if !present {
            continue;
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(&original, &target).map_err(|e| e.to_string())?;
        #[cfg(not(unix))]
        return Err("CODEX_LOCAL_PLATFORM_UNSUPPORTED".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn named_profile_files_are_shared_by_all_model_sources() {
        let temporary = tempfile::tempdir().unwrap();
        fs::write(temporary.path().join("config.toml"), "model='base'\n").unwrap();
        fs::write(
            temporary.path().join("scheduled.config.toml"),
            "model='scheduled'\n[mcp_servers.profile_tool]\ncommand='fixture'\n",
        )
        .unwrap();
        for model_source in [
            None,
            Some(super::super::ModelSource::LocalConfig),
            Some(super::super::ModelSource::Account),
            Some(super::super::ModelSource::ApiServicePool { api_key_id: None }),
        ] {
            let config = LocalTaskConfig {
                working_directory: temporary.path().to_string_lossy().into(),
                config_source_home: Some(temporary.path().to_string_lossy().into()),
                profile_name: Some("scheduled".into()),
                model_source,
                ..Default::default()
            };
            let document = read_config(&config).unwrap();
            assert_eq!(document["model"].as_str(), Some("scheduled"));
            assert!(document["mcp_servers"].get("profile_tool").is_some());
        }
    }

    #[test]
    fn table_profiles_remain_available_when_no_named_file_exists() {
        let temporary = tempfile::tempdir().unwrap();
        fs::write(
            temporary.path().join("config.toml"),
            "model='base'\n[profiles.scheduled]\nmodel='table-profile'\n",
        )
        .unwrap();
        let config = LocalTaskConfig {
            config_source_home: Some(temporary.path().to_string_lossy().into()),
            profile_name: Some("scheduled".into()),
            model_source: Some(super::super::ModelSource::LocalConfig),
            ..Default::default()
        };
        assert_eq!(
            read_config(&config).unwrap()["model"].as_str(),
            Some("table-profile")
        );
    }

    #[cfg(unix)]
    #[test]
    fn supervisor_uses_configured_node_file_or_directory_without_path_fallback() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let node = temp.path().join("node");
        fs::write(&node, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&node, fs::Permissions::from_mode(0o700)).unwrap();
        for configured in [&node, temp.path()] {
            assert_eq!(
                resolve_node_with(configured.to_str(), || panic!("configured Node must win"))
                    .unwrap(),
                node
            );
        }
        assert!(
            resolve_node_with(temp.path().join("missing-node").to_str(), || panic!(
                "invalid configuration must not silently fall back"
            ),)
            .unwrap_err()
            .contains("CONFIGURED_NODE_INVALID")
        );
        assert_eq!(
            resolve_node_with(None, || Some(node.clone())).unwrap(),
            node
        );
        assert!(resolve_node_with(None, || None).is_err());
    }

    #[test]
    fn generated_home_rebases_relative_catalog_and_layers_profile_without_source_mutation() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let managed = temp.path().join("managed");
        fs::create_dir(&source).unwrap();
        let original = "model_catalog_json='catalog.json'\nmodel='base'\n[mcp_servers.fixture]\ncommand='node'\n";
        fs::write(source.join("config.toml"), original).unwrap();
        fs::write(
            source.join("test.config.toml"),
            "model='profile'\n[mcp_servers.fixture]\nargs=['helper.js']\n",
        )
        .unwrap();
        fs::create_dir(source.join("skills")).unwrap();
        let config = LocalTaskConfig {
            working_directory: temp.path().to_string_lossy().into(),
            config_source_home: Some(source.to_string_lossy().into()),
            profile_name: Some("test".into()),
            required_dependencies: super::super::RequiredDependencies {
                mcp_servers: vec!["fixture".into()],
                ..super::super::RequiredDependencies::default()
            },
            ..LocalTaskConfig::default()
        };
        prepare_home(&config, &managed).unwrap();
        let result: Document = fs::read_to_string(managed.join("config.toml"))
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(result["model"].as_str(), Some("profile"));
        assert_eq!(
            result["model_catalog_json"].as_str(),
            Some(source.join("catalog.json").to_str().unwrap())
        );
        assert_eq!(
            result["mcp_servers"]["fixture"]["command"].as_str(),
            Some("node")
        );
        assert_eq!(
            result["mcp_servers"]["fixture"]["required"].as_bool(),
            Some(true)
        );
        assert_eq!(
            fs::read_to_string(source.join("config.toml")).unwrap(),
            original
        );
        assert!(managed.join("skills").is_dir());
    }

    #[test]
    fn changing_source_removes_absent_managed_links_and_preserves_regular_conflicts() {
        let temp = tempfile::tempdir().unwrap();
        let first = temp.path().join("first");
        let second = temp.path().join("second");
        let managed = temp.path().join("managed");
        for source in [&first, &second] {
            fs::create_dir(source).unwrap();
            fs::write(source.join("config.toml"), "model='fixture'\n").unwrap();
        }
        fs::write(first.join("AGENTS.override.md"), "old instructions").unwrap();
        fs::create_dir(first.join("skills")).unwrap();
        let mut config = LocalTaskConfig {
            working_directory: temp.path().to_string_lossy().into(),
            config_source_home: Some(first.to_string_lossy().into()),
            ..LocalTaskConfig::default()
        };
        prepare_home(&config, &managed).unwrap();
        config.config_source_home = Some(second.to_string_lossy().into());
        prepare_home(&config, &managed).unwrap();
        assert!(fs::symlink_metadata(managed.join("AGENTS.override.md")).is_err());
        assert!(fs::symlink_metadata(managed.join("skills")).is_err());
        fs::write(managed.join("AGENTS.override.md"), "preserve me").unwrap();
        assert!(prepare_home(&config, &managed)
            .unwrap_err()
            .contains("DEPENDENCY_CONFLICT"));
        assert_eq!(
            fs::read_to_string(managed.join("AGENTS.override.md")).unwrap(),
            "preserve me"
        );
    }

    #[test]
    fn revision_tracks_required_skill_references_and_instructions_but_not_auth_rotation() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let skill = source.join("skills/fixture");
        fs::create_dir_all(&skill).unwrap();
        fs::write(source.join("config.toml"), "model='fixture'\n").unwrap();
        fs::write(source.join("auth.json"), "{\"token\":\"first\"}").unwrap();
        fs::write(skill.join("SKILL.md"), "Read reference.txt").unwrap();
        fs::write(skill.join("reference.txt"), "first reference").unwrap();
        let config = LocalTaskConfig {
            working_directory: temp.path().to_string_lossy().into(),
            config_source_home: Some(source.to_string_lossy().into()),
            required_dependencies: super::super::RequiredDependencies {
                skills: vec!["fixture".into()],
                ..Default::default()
            },
            ..LocalTaskConfig::default()
        };
        let initial = configuration_revision(&config).unwrap();
        fs::write(source.join("auth.json"), "{\"token\":\"rotated\"}").unwrap();
        assert_eq!(configuration_revision(&config).unwrap(), initial);
        fs::write(skill.join("reference.txt"), "changed reference").unwrap();
        let changed_skill = configuration_revision(&config).unwrap();
        assert_ne!(changed_skill, initial);
        fs::write(temp.path().join("AGENTS.md"), "changed local instructions").unwrap();
        assert_ne!(configuration_revision(&config).unwrap(), changed_skill);
    }
}
