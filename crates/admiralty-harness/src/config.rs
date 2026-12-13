//! Private `harness.toml` configuration loader and strict fail-closed validation.

use crate::profile::ExecutionProfile;
use admiralty_core::{
    ProjectId,
    harness::{
        HARNESS_SCHEMA_VERSION, HarnessDeliverMode, HarnessLintPolicy, HarnessProjectLintPolicy,
    },
    safe_relative_path,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

pub const MAX_CONFIG_BYTES: usize = 256 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum HarnessConfigError {
    #[error("harness config I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("harness config TOML parse error: {0}")]
    Toml(#[from] toml::de::Error),
    #[error("invalid harness config: {0}")]
    Invalid(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkerPermissionMode {
    ReadOnly,
    WorkspaceWrite,
    Bypass,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectApprovalSetting {
    Review,
    Auto,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectForge {
    #[default]
    Github,
    Jeryu,
    Local,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverlapPolicy {
    Warn,
    Serialize,
    Ask,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostConfig {
    pub max_workers: u16,
    pub max_load_percent: u16,
    pub min_free_memory_bytes: u64,
    pub min_free_disk_bytes: u64,
    #[serde(default)]
    pub launch_wrapper: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RolePolicyConfig {
    #[serde(default)]
    pub models: Vec<String>,
    pub effort: Option<String>,
    #[serde(default)]
    pub start_tier: Option<i32>,
    #[serde(default)]
    pub max_attempts_per_task: Option<u16>,
    #[serde(default)]
    pub prefer_other_vendor: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RolesConfig {
    pub planner: RolePolicyConfig,
    pub captain: RolePolicyConfig,
    pub worker: RolePolicyConfig,
    pub reviewer: Option<RolePolicyConfig>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PoolConfig {
    pub id: String,
    pub max_concurrent: u16,
    #[serde(default = "default_pool_backoff_secs")]
    pub default_backoff_secs: u32,
}

fn default_pool_backoff_secs() -> u32 {
    1_800
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectCheckConfig {
    pub id: String,
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default = "default_cwd")]
    pub cwd: String,
    pub timeout_secs: u32,
}

fn default_cwd() -> String {
    ".".to_owned()
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectConfig {
    pub id: ProjectId,
    pub repo: PathBuf,
    pub base_ref: String,
    pub max_active_lanes: u16,
    pub permissions: WorkerPermissionMode,
    #[serde(default)]
    pub allow_bypass: bool,
    pub approval: ProjectApprovalSetting,
    pub deliver: HarnessDeliverMode,
    #[serde(default)]
    pub forge: ProjectForge,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forge_slug: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub say: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
    #[serde(default)]
    pub auto_merge: bool,
    #[serde(default)]
    pub allowed_providers: Vec<String>,
    #[serde(default)]
    pub protected_paths: Vec<String>,
    #[serde(default)]
    pub test_path_globs: Vec<String>,
    #[serde(default)]
    pub allowed_check_programs: Vec<String>,
    #[serde(default)]
    pub snapshot_exclude: Vec<String>,
    #[serde(default)]
    pub infra_exit_codes: Vec<i32>,
    #[serde(default = "default_max_task_paths")]
    pub max_task_paths: u16,
    #[serde(default)]
    pub integration_checks: Vec<ProjectCheckConfig>,
    #[serde(default)]
    pub final_checks: Vec<ProjectCheckConfig>,
    #[serde(default = "default_overlap_policy")]
    pub on_overlap: OverlapPolicy,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

fn default_max_task_paths() -> u16 {
    12
}

fn default_overlap_policy() -> OverlapPolicy {
    OverlapPolicy::Warn
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HarnessConfig {
    pub schema_version: u32,
    pub state_dir: PathBuf,
    pub execution_profile: ExecutionProfile,
    pub models_file: PathBuf,
    pub host: HostConfig,
    pub roles: RolesConfig,
    #[serde(default)]
    pub pools: Vec<PoolConfig>,
    #[serde(default)]
    pub projects: Vec<ProjectConfig>,
}

fn contains_secret_marker(text: &str) -> bool {
    text.contains("PRIVATE KEY-----")
        || text
            .split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_' && ch != '-')
            .any(|token| {
                token.len() >= 20
                    && [
                        "sk-",
                        "ghp_",
                        "github_pat_",
                        "xoxb-",
                        "xoxp-",
                        "AIza",
                        "AKIA",
                    ]
                    .iter()
                    .any(|prefix| token.starts_with(prefix))
            })
}

fn valid_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value != "."
        && value != ".."
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte))
}

impl HarnessConfig {
    /// Loads and validates a private `harness.toml` file.
    ///
    /// Enforces: regular non-symlink file, `<= 256 KiB`, `0600` mode on Unix,
    /// zero embedded secret markers, and full schema/policy validation.
    pub fn load_private(path: &Path) -> Result<Self, HarnessConfigError> {
        let meta = fs::symlink_metadata(path)?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(HarnessConfigError::Invalid(
                "harness config must be a regular non-symlink file".into(),
            ));
        }
        if meta.len() > MAX_CONFIG_BYTES as u64 {
            return Err(HarnessConfigError::Invalid(
                "harness config exceeds 256 KiB bound".into(),
            ));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = meta.permissions().mode() & 0o777;
            if mode & 0o077 != 0 {
                return Err(HarnessConfigError::Invalid(format!(
                    "harness config must be owner-only (0600), found {mode:04o}"
                )));
            }
        }
        let raw = fs::read_to_string(path)?;
        Self::parse_str(&raw)
    }

    /// Parses and validates a `harness.toml` string (used by tests and example validation).
    pub fn parse_str(raw: &str) -> Result<Self, HarnessConfigError> {
        if raw.len() > MAX_CONFIG_BYTES {
            return Err(HarnessConfigError::Invalid(
                "harness config exceeds 256 KiB bound".into(),
            ));
        }
        if contains_secret_marker(raw) {
            return Err(HarnessConfigError::Invalid(
                "harness config must not embed API keys or private keys".into(),
            ));
        }
        let config: Self = toml::from_str(raw)?;
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> Result<(), HarnessConfigError> {
        let fail = |msg: &str| HarnessConfigError::Invalid(msg.to_owned());
        if self.schema_version != HARNESS_SCHEMA_VERSION {
            return Err(fail("harness config requires schema_version = 1"));
        }
        if !self.state_dir.is_absolute() || !self.models_file.is_absolute() {
            return Err(fail("state_dir and models_file must be absolute paths"));
        }
        if self.host.max_workers == 0 || !(1..=100).contains(&self.host.max_load_percent) {
            return Err(fail(
                "host.max_workers must be positive and max_load_percent in 1..=100",
            ));
        }
        if self
            .host
            .launch_wrapper
            .iter()
            .any(|arg| arg.is_empty() || arg.contains('\0'))
        {
            return Err(fail("host.launch_wrapper contains invalid argument"));
        }
        let mut pool_ids = BTreeSet::new();
        for pool in &self.pools {
            if !valid_id(&pool.id) || !pool_ids.insert(pool.id.as_str()) || pool.max_concurrent == 0
            {
                return Err(fail("pools require unique IDs and positive max_concurrent"));
            }
        }
        let mut project_ids = BTreeSet::new();
        for project in &self.projects {
            if !project_ids.insert(project.id.as_str()) {
                return Err(fail("duplicate project id in harness config"));
            }
            if !project.repo.is_absolute() {
                return Err(fail("project.repo must be an absolute path"));
            }
            if project.max_active_lanes == 0 || project.max_task_paths == 0 {
                return Err(fail(
                    "project max_active_lanes and max_task_paths must be positive",
                ));
            }
            if project.permissions == WorkerPermissionMode::Bypass && !project.allow_bypass {
                return Err(fail(
                    "permissions = 'bypass' requires explicit allow_bypass = true",
                ));
            }
            for protected in &project.protected_paths {
                if !safe_relative_path(protected) {
                    return Err(fail("protected_paths must be repo-relative"));
                }
            }
            for check in project
                .integration_checks
                .iter()
                .chain(&project.final_checks)
            {
                if !valid_id(&check.id)
                    || check.program.trim().is_empty()
                    || check.timeout_secs == 0
                    || !safe_relative_path(&check.cwd)
                {
                    return Err(fail("invalid project integration or final check"));
                }
            }
        }
        Ok(())
    }

    /// Converts project config entries into a pure [`HarnessLintPolicy`] for `admiralty-core`.
    pub fn to_lint_policy(&self) -> HarnessLintPolicy {
        let mut projects = BTreeMap::new();
        for project in &self.projects {
            let mut proj_policy = HarnessProjectLintPolicy {
                protected_paths: project.protected_paths.clone(),
                max_owned_paths: usize::from(project.max_task_paths),
                ..HarnessProjectLintPolicy::default()
            };
            if !project.allowed_check_programs.is_empty() {
                proj_policy.allowed_check_programs =
                    project.allowed_check_programs.iter().cloned().collect();
            }
            if !project.test_path_globs.is_empty() {
                proj_policy.test_path_prefixes = project
                    .test_path_globs
                    .iter()
                    .map(|glob| glob.split('*').next().unwrap_or("").to_owned())
                    .filter(|prefix| !prefix.is_empty())
                    .collect();
            }
            projects.insert(project.id.as_str().to_owned(), proj_policy);
        }
        HarnessLintPolicy {
            projects,
            ..HarnessLintPolicy::default()
        }
    }
}
