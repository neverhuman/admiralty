//! Provider capability probing and throwaway-repository end-to-end smoke runner.

use crate::executor::{ExecError, Executor, LocalExecutor, StartRunRequest};
use admiralty_core::{
    ProjectId,
    harness::{HarnessRole, HarnessUsageTotals},
};
use admiralty_runtime::{
    models::{ModelRegistry, ModelSpec, Provider},
    providers::adapter::{
        AdapterRegistry, ExitClass, PermissionProfile, ProbeReport, ProbeStatus, SessionMode,
        resolve_program,
    },
    session::SessionLimits,
    workspace::worktree::{
        LaneRequest, RetireOutcome, WorktreeConfig, WorktreeError, WorktreeManager,
    },
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Arc,
    time::{Duration, Instant},
};
use thiserror::Error;
use uuid::Uuid;

#[derive(Debug, Error)]
pub enum SmokeError {
    #[error("provider not configured or adapter missing: {0}")]
    MissingProvider(String),
    #[error("provider probe unavailable: {0}")]
    ProbeUnavailable(String),
    #[error("worktree error: {0}")]
    Worktree(#[from] WorktreeError),
    #[error("executor error: {0}")]
    Exec(#[from] ExecError),
    #[error("smoke I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("git setup failed: {0}")]
    GitSetup(String),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ModelProbeEntry {
    pub model_id: String,
    pub provider: Provider,
    pub provider_model: String,
    pub report: ProbeReport,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CgroupPeaks {
    pub pids_peak: Option<String>,
    pub pids_events: Option<String>,
    pub memory_peak: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SmokeReport {
    pub model_id: String,
    pub provider: Provider,
    pub provider_model: String,
    pub probe_status: ProbeStatus,
    pub observed_version: Option<String>,
    pub events_parsed: u64,
    pub provider_session_id: Option<String>,
    pub observed_model: Option<String>,
    pub usage: HarnessUsageTotals,
    pub exit_class: ExitClass,
    pub check_passed: bool,
    pub retired_cleanly: bool,
    pub wall_ms: u64,
    pub cgroup_peaks: Option<CgroupPeaks>,
}

/// Probes all standard (or filtered) adapters discovered on `PATH`.
pub fn probe_adapters(
    adapters: &AdapterRegistry,
    filter: Option<&Provider>,
    timeout: Duration,
) -> Vec<ProbeReport> {
    let mut reports = Vec::new();
    for provider in adapters.providers() {
        if let Some(wanted) = filter
            && wanted != &provider
        {
            continue;
        }
        let Some(adapter) = adapters.get(&provider) else {
            continue;
        };
        let default_name = adapter.default_program();
        let report = match admiralty_runtime::providers::adapter::find_on_path(default_name) {
            Some(prog) => adapter.probe(&prog, timeout),
            None => ProbeReport::unavailable(
                provider,
                PathBuf::from(default_name),
                format!("program `{default_name}` not found on PATH"),
            ),
        };
        reports.push(report);
    }
    reports
}

/// Probes every model entry in a `ModelRegistry`.
pub fn probe_registry_models(
    registry: &ModelRegistry,
    adapters: &AdapterRegistry,
    timeout: Duration,
) -> Vec<ModelProbeEntry> {
    let mut out = Vec::new();
    for model in &registry.models {
        let report = match adapters.get(&model.provider) {
            Some(adapter) => match resolve_program(model, adapter.default_program()) {
                Some(prog) => adapter.probe(&prog, timeout),
                None => ProbeReport::unavailable(
                    model.provider.clone(),
                    PathBuf::from(adapter.default_program()),
                    format!("program `{}` not found on PATH", adapter.default_program()),
                ),
            },
            None => ProbeReport::unavailable(
                model.provider.clone(),
                PathBuf::new(),
                format!("no adapter registered for {:?}", model.provider),
            ),
        };
        out.push(ModelProbeEntry {
            model_id: model.id.clone(),
            provider: model.provider.clone(),
            provider_model: model.provider_model.clone(),
            report,
        });
    }
    out
}

pub struct SmokeOptions {
    pub effort: String,
    pub max_budget_microusd: Option<u64>,
    pub deadline: Duration,
    pub permissions: PermissionProfile,
    pub allow_bypass: bool,
    pub launch_wrapper: Vec<String>,
    pub project_env: BTreeMap<String, String>,
    pub auth_env_passthrough: Vec<String>,
}

impl Default for SmokeOptions {
    fn default() -> Self {
        Self {
            effort: "low".into(),
            max_budget_microusd: Some(500_000),
            deadline: Duration::from_secs(180),
            permissions: PermissionProfile::WorkspaceWrite,
            allow_bypass: false,
            launch_wrapper: Vec::new(),
            project_env: BTreeMap::new(),
            auth_env_passthrough: Vec::new(),
        }
    }
}

/// Runs a complete throwaway-repo smoke task ("create `hello.txt` containing `ok`")
/// through `WorktreeManager` + `LocalExecutor` and verifies via `git grep -q ok -- hello.txt`.
pub fn run_provider_smoke(
    model: &ModelSpec,
    adapters: Arc<AdapterRegistry>,
    options: SmokeOptions,
) -> Result<SmokeReport, SmokeError> {
    let started = Instant::now();
    let adapter = adapters
        .get(&model.provider)
        .ok_or_else(|| SmokeError::MissingProvider(format!("{:?}", model.provider)))?;
    let program = resolve_program(model, adapter.default_program()).ok_or_else(|| {
        SmokeError::ProbeUnavailable(format!(
            "program `{}` not found on PATH",
            adapter.default_program()
        ))
    })?;
    let probe = adapter.probe(&program, Duration::from_secs(10));
    if !probe.status.is_launchable(true) {
        return Err(SmokeError::ProbeUnavailable(format!(
            "{:?} probe unavailable: {:?}",
            model.provider, probe.notes
        )));
    }

    let tmp = tempfile::tempdir()?;
    let repo_dir = tmp.path().join("repo");
    let state_dir = tmp.path().join("state");
    fs::create_dir_all(&repo_dir)?;
    fs::create_dir_all(&state_dir)?;

    let base_commit = init_throwaway_repo(&repo_dir)?;
    let wt_mgr = WorktreeManager::new(WorktreeConfig {
        min_free_disk_bytes: 0,
        max_active_lanes_per_project: 4,
        git_timeout: Duration::from_secs(30),
    })?;

    let order_id = format!("smoke-{}", &Uuid::new_v4().simple().to_string()[..8]);
    let project_id =
        ProjectId::new("smoke-project").map_err(|err| SmokeError::GitSetup(err.to_string()))?;
    let lane = wt_mgr.create_worker(&LaneRequest {
        project_id,
        repo_path: repo_dir.clone(),
        worktree_root: None,
        order_id: order_id.clone(),
        task_key: "hello".into(),
        attempt: 1,
        base_commit,
    })?;

    let executor = LocalExecutor::new(
        state_dir,
        adapters,
        SessionLimits::harness_default(),
        options.launch_wrapper,
    )?;

    let run_id = format!("smoke-run-{}", &Uuid::new_v4().simple().to_string()[..10]);
    let brief = "# Smoke Test Task\n\nCreate a file named `hello.txt` in the workspace root containing the exact line `ok`.\nDo not modify any other files.\n";
    let _handle = executor.start(StartRunRequest {
        run_id: run_id.clone(),
        role: HarnessRole::Worker,
        model: model.clone(),
        effort: options.effort,
        lane_root: lane.worktree_path.clone(),
        cwd: lane.worktree_path.clone(),
        brief_rel_path: ".admiralty/brief.md".into(),
        brief_markdown: brief.into(),
        permissions: options.permissions,
        allow_bypass: options.allow_bypass,
        allow_unknown_dialect: true,
        session: SessionMode::Fresh,
        probe: probe.clone(),
        output_schema_path: None,
        max_turns: Some(12),
        max_budget_microusd: options.max_budget_microusd,
        mcp_config: None,
        extra_read_dirs: Vec::new(),
        project_env: options.project_env,
        auth_env_passthrough: options.auth_env_passthrough,
        deadline_override: Some(options.deadline),
        stall_timeout_override: Some(Duration::from_secs(120)),
    })?;

    let exit_rec = executor.wait_for_exit(&run_id, options.deadline + Duration::from_secs(10))?;

    let trailers = vec![
        ("Agent-Task".into(), "smoke.hello".into()),
        ("Agent-Model".into(), model.provider_model.clone()),
        ("Agent-Session".into(), run_id.clone()),
    ];
    let _snap = wt_mgr.snapshot(&lane, "smoke: hello.txt", &trailers, &[])?;

    // Independent verification check in the lane after snapshot.
    let git_bin = find_git()?;
    let check_passed = Command::new(&git_bin)
        .args(["grep", "-q", "ok", "--", "hello.txt"])
        .current_dir(&lane.worktree_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|st| st.success())
        .unwrap_or(false);

    let retired_cleanly = matches!(
        wt_mgr.retire(&lane, &trailers, &[])?,
        RetireOutcome::Retired
    );

    let cgroup_peaks = read_self_cgroup_peaks();

    Ok(SmokeReport {
        model_id: model.id.clone(),
        provider: model.provider.clone(),
        provider_model: model.provider_model.clone(),
        probe_status: probe.status,
        observed_version: probe.observed_version,
        events_parsed: exit_rec.summary.total_events,
        provider_session_id: exit_rec.summary.provider_session_id,
        observed_model: exit_rec.summary.observed_model,
        usage: exit_rec.usage,
        exit_class: exit_rec.exit_class,
        check_passed,
        retired_cleanly,
        wall_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        cgroup_peaks,
    })
}

fn find_git() -> Result<PathBuf, SmokeError> {
    for path in [
        "/usr/bin/git",
        "/bin/git",
        "/usr/local/bin/git",
        "/opt/homebrew/bin/git",
    ] {
        let candidate = Path::new(path);
        if candidate.is_file() {
            return Ok(candidate.to_path_buf());
        }
    }
    Err(SmokeError::GitSetup("git executable not found".into()))
}

fn init_throwaway_repo(repo_dir: &Path) -> Result<String, SmokeError> {
    let git_bin = find_git()?;
    let run = |args: &[&str]| -> Result<String, SmokeError> {
        let out = Command::new(&git_bin)
            .args(args)
            .current_dir(repo_dir)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("LC_ALL", "C")
            .output()?;
        if !out.status.success() {
            return Err(SmokeError::GitSetup(
                String::from_utf8_lossy(&out.stderr).trim().to_owned(),
            ));
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    };
    run(&["init", "-b", "main"])?;
    fs::write(repo_dir.join("README.md"), "admiralty provider smoke\n")?;
    run(&["add", "README.md"])?;
    run(&[
        "-c",
        "user.name=Admiralty Smoke",
        "-c",
        "user.email=smoke@admiralty.local",
        "commit",
        "--no-gpg-sign",
        "-m",
        "initial commit",
    ])?;
    run(&["rev-parse", "HEAD"])
}

#[cfg(target_os = "linux")]
fn read_self_cgroup_peaks() -> Option<CgroupPeaks> {
    let cg = fs::read_to_string("/proc/self/cgroup").ok()?;
    let rel = cg
        .lines()
        .find_map(|line| line.strip_prefix("0::"))?
        .trim_start_matches('/');
    let base = Path::new("/sys/fs/cgroup").join(rel);
    let pids_peak = fs::read_to_string(base.join("pids.peak"))
        .ok()
        .map(|s| s.trim().to_owned());
    let pids_events = fs::read_to_string(base.join("pids.events"))
        .ok()
        .map(|s| s.trim().to_owned());
    let memory_peak = fs::read_to_string(base.join("memory.peak"))
        .ok()
        .map(|s| s.trim().to_owned());
    if pids_peak.is_none() && pids_events.is_none() && memory_peak.is_none() {
        None
    } else {
        Some(CgroupPeaks {
            pids_peak,
            pids_events,
            memory_peak,
        })
    }
}

#[cfg(not(target_os = "linux"))]
fn read_self_cgroup_peaks() -> Option<CgroupPeaks> {
    None
}
