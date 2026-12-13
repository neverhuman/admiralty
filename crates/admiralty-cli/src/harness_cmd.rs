//! CLI subcommands for harness diagnostics (`admiralty harness doctor`),
//! project registry & worktree inspection (`admiralty project {register,list,worktrees}`),
//! and synthetic harness demo seeding (`admiralty demo --harness --snapshot-only`).

use admiralty_core::{
    AttemptId, ProjectId, RootId, TaskId,
    harness::{
        HARNESS_SCHEMA_VERSION, HarnessApprovalMode, HarnessAttemptRecord, HarnessAttemptState,
        HarnessDeliverMode, HarnessLaneKind, HarnessLaneRecord, HarnessLaneState,
        HarnessOrderBudget, HarnessOrderEvent, HarnessOrderSpec, HarnessOrderTarget,
        HarnessOutcomeSpec, HarnessUsageTotals,
    },
    interfaces::DecimalU64,
};
use admiralty_harness::{
    Admiral, AdmiralForge, AdmiralOptions, DecisionLedger, HarnessConfig, HostGuard,
    LinuxProcProbe, SystemClock, install_trusted_local_authorities,
};
use admiralty_runtime::{
    models::{ModelRegistry, RegistryFile},
    providers::adapter::{AdapterRegistry, resolve_program},
    workspace::worktree::{WorktreeConfig, WorktreeManager},
};
use admiralty_store::{
    Store,
    harness::{
        HarnessCommand as StoreHarnessCommand, HarnessCommandEnvelope, HarnessQuery,
        HarnessQueryResult,
    },
};
use chrono::Utc;
use clap::Subcommand;
use serde_json::json;
use std::{
    error::Error,
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

type HarnessCliResult<T> = Result<T, Box<dyn Error + Send + Sync>>;

#[derive(Subcommand)]
pub enum HarnessCommand {
    /// Validate `harness.toml`, probe provider adapters, evaluate host capacity, and inspect worktree drift.
    Doctor {
        #[arg(long)]
        harness_config: PathBuf,
    },
}

#[derive(Subcommand)]
pub enum ProjectCommand {
    /// Register or update a repository entry in the harness SQLite store.
    Register {
        #[arg(long)]
        harness_config: PathBuf,
        #[arg(long)]
        project_id: String,
        #[arg(long)]
        repo: PathBuf,
        #[arg(long, default_value = "main")]
        base_ref: String,
        #[arg(long, default_value_t = 8)]
        max_active_lanes: u16,
    },
    /// List registered projects in the harness SQLite store.
    List {
        #[arg(long)]
        harness_config: PathBuf,
    },
    /// Inspect active/quarantined worktree lanes and on-disk git worktree drift.
    Worktrees {
        #[arg(long)]
        harness_config: PathBuf,
        #[arg(long)]
        project_id: Option<String>,
    },
    /// Dynamically enroll a project JSON manifest into an observer `projects_dir` (`0600`, atomic).
    Enroll {
        #[arg(long)]
        projects_dir: PathBuf,
        #[arg(long)]
        project_id: String,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        repo: PathBuf,
        #[arg(long)]
        say: Option<String>,
        #[arg(long)]
        alias: Vec<String>,
        #[arg(long)]
        forge: Option<String>,
    },
    /// Retire a dynamically enrolled project from an observer `projects_dir`.
    Retire {
        #[arg(long)]
        projects_dir: PathBuf,
        #[arg(long)]
        project_id: String,
    },
}

fn open_store(state_dir: &Path) -> HarnessCliResult<(Store, Arc<DecisionLedger>)> {
    fs::create_dir_all(state_dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(state_dir, fs::Permissions::from_mode(0o700))?;
    }
    let db_path = state_dir.join("admiralty.db");
    let boot = Store::open(&db_path)?;
    let ledger = Arc::new(DecisionLedger::from_store(&boot)?);
    drop(boot);
    let authorities = install_trusted_local_authorities(Arc::clone(&ledger));
    let store = Store::open_with_startup_authorities(&db_path, authorities)?;
    Ok((store, ledger))
}

fn load_models(path: &Path) -> HarnessCliResult<ModelRegistry> {
    if let Ok(rf) = RegistryFile::new(path)
        && let Ok(reg) = rf.read()
    {
        return Ok(reg);
    }
    let raw = fs::read_to_string(path)?;
    let reg: ModelRegistry = serde_json::from_str(&raw)?;
    reg.validate()?;
    Ok(reg)
}

pub fn run_harness(cmd: HarnessCommand) -> HarnessCliResult<()> {
    match cmd {
        HarnessCommand::Doctor { harness_config } => {
            let cfg = HarnessConfig::load_private(&harness_config)?;
            let models = load_models(&cfg.models_file)?;
            let adapters = AdapterRegistry::standard();
            let mut probe_rows = Vec::new();
            for model in &models.models {
                if let Some(adapter) = adapters.get(&model.provider) {
                    if let Some(program) = resolve_program(model, adapter.default_program()) {
                        let report = adapter.probe(&program, Duration::from_secs(10));
                        probe_rows.push(json!({
                            "profile_id": model.id,
                            "provider": model.provider,
                            "program": program,
                            "status": report.status,
                            "observed_version": report.observed_version,
                            "notes": report.notes,
                        }));
                    } else {
                        probe_rows.push(json!({
                            "profile_id": model.id,
                            "provider": model.provider,
                            "status": "unavailable",
                            "notes": ["program not found on PATH"],
                        }));
                    }
                }
            }
            let host_guard = HostGuard::system(cfg.host.clone(), cfg.state_dir.clone());
            let host = host_guard.evaluate(0);
            let wt_mgr = WorktreeManager::new(WorktreeConfig {
                min_free_disk_bytes: cfg.host.min_free_disk_bytes,
                max_active_lanes_per_project: cfg
                    .projects
                    .iter()
                    .map(|p| p.max_active_lanes)
                    .max()
                    .unwrap_or(8),
                git_timeout: Duration::from_secs(30),
            })?;
            let mut projects = Vec::new();
            for p in &cfg.projects {
                let exists = p.repo.exists();
                let drift = if exists {
                    wt_mgr.reconcile(&p.repo, None, &[]).ok()
                } else {
                    None
                };
                projects.push(json!({
                    "project_id": p.id,
                    "repo": p.repo,
                    "repo_exists": exists,
                    "base_ref": p.base_ref,
                    "max_active_lanes": p.max_active_lanes,
                    "permissions": p.permissions,
                    "approval": p.approval,
                    "deliver": p.deliver,
                    "on_overlap": p.on_overlap,
                    "reconcile": drift,
                }));
            }
            let proc_self_starttime =
                admiralty_harness::read_linux_proc_starttime(std::process::id());
            let proc_probe_ok = admiralty_harness::ProcessLivenessProbe::is_alive(
                &LinuxProcProbe,
                std::process::id(),
                proc_self_starttime,
            );
            crate::print_json(json!({
                "schema_version": HARNESS_SCHEMA_VERSION,
                "execution_profile": cfg.execution_profile.as_str(),
                "state_dir": cfg.state_dir,
                "models_file": cfg.models_file,
                "host": host,
                "proc_liveness_probe_supported": proc_probe_ok,
                "adapters": probe_rows,
                "pools": cfg.pools,
                "projects": projects,
                "legacy_native_execution_qualified": false,
            }))
        }
    }
}

pub fn run_project(cmd: ProjectCommand) -> HarnessCliResult<()> {
    match cmd {
        ProjectCommand::Register {
            harness_config,
            project_id,
            repo,
            base_ref,
            max_active_lanes,
        } => {
            let cfg = HarnessConfig::load_private(&harness_config)?;
            let pid = ProjectId::new(project_id)?;
            let (store, _) = open_store(&cfg.state_dir)?;
            let now = Utc::now().to_rfc3339();
            let config_json = json!({ "max_active_lanes": max_active_lanes }).to_string();
            let receipt = store.harness(HarnessCommandEnvelope {
                command_id: format!(
                    "cli-register-project-{}-{}",
                    pid.as_str(),
                    Utc::now().timestamp_millis()
                ),
                observed_utc: now,
                command: StoreHarnessCommand::RegisterProject {
                    project_id: pid,
                    repo_path: repo.to_string_lossy().into_owned(),
                    base_ref,
                    config_json,
                },
            })?;
            crate::print_json(serde_json::to_value(receipt)?)
        }
        ProjectCommand::List { harness_config } => {
            let cfg = HarnessConfig::load_private(&harness_config)?;
            let (store, ledger) = open_store(&cfg.state_dir)?;
            let host_guard = Arc::new(HostGuard::system(cfg.host.clone(), cfg.state_dir.clone()));
            let admiral = Admiral::from_config(
                store,
                ledger,
                cfg,
                host_guard,
                Arc::new(SystemClock),
                AdmiralForge::None,
                AdmiralOptions::default(),
            )?;
            admiral.sync_configured_projects()?;
            let projects = admiral.projects_list()?;
            crate::print_json(json!({
                "schema_version": HARNESS_SCHEMA_VERSION,
                "projects": projects,
            }))
        }
        ProjectCommand::Worktrees {
            harness_config,
            project_id,
        } => {
            let cfg = HarnessConfig::load_private(&harness_config)?;
            let (store, ledger) = open_store(&cfg.state_dir)?;
            let host_guard = Arc::new(HostGuard::system(cfg.host.clone(), cfg.state_dir.clone()));
            let admiral = Admiral::from_config(
                store.clone(),
                ledger,
                cfg,
                host_guard,
                Arc::new(SystemClock),
                AdmiralForge::None,
                AdmiralOptions::default(),
            )?;
            if let Some(pid_raw) = project_id {
                let pid = ProjectId::new(pid_raw)?;
                let resp = admiral.project_worktrees(&pid)?;
                return crate::print_json(serde_json::to_value(resp)?);
            }
            let lanes = match store.harness_query(HarnessQuery::ListLanes { order_id: None })? {
                HarnessQueryResult::Lanes(list) => list,
                _ => Vec::new(),
            };
            let overlaps = admiral.detect_overlaps()?;
            crate::print_json(json!({
                "schema_version": HARNESS_SCHEMA_VERSION,
                "lanes": lanes,
                "overlaps": overlaps,
            }))
        }
        ProjectCommand::Enroll {
            projects_dir,
            project_id,
            name,
            repo,
            say,
            alias,
            forge,
        } => {
            let pid = ProjectId::new(project_id)?;
            if !repo.is_absolute() {
                return Err("--repo must be an absolute path".into());
            }
            fs::create_dir_all(&projects_dir)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&projects_dir, fs::Permissions::from_mode(0o700))?;
            }
            let cfg = admiralty_observe::config::ProjectConfig {
                id: pid.as_str().to_owned(),
                name: name.unwrap_or_else(|| pid.as_str().to_owned()),
                repository: repo,
                say,
                aliases: alias,
                forge,
                tracker: json!({ "kind": "none" }),
                manager_screen: None,
                worker_prefixes: Vec::new(),
                coordination_log: None,
                git_health: None,
            };
            let target = projects_dir.join(format!("{}.json", pid.as_str()));
            let tmp = projects_dir.join(format!(".{}.json.tmp", pid.as_str()));
            let mut bytes = serde_json::to_vec_pretty(&cfg)?;
            bytes.push(b'\n');
            fs::write(&tmp, &bytes)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
            }
            fs::rename(&tmp, &target)?;
            crate::print_json(json!({
                "enrolled": true,
                "project_id": pid.as_str(),
                "manifest": target,
            }))
        }
        ProjectCommand::Retire {
            projects_dir,
            project_id,
        } => {
            let pid = ProjectId::new(project_id)?;
            let target = projects_dir.join(format!("{}.json", pid.as_str()));
            let existed = target.exists();
            if existed {
                fs::remove_file(&target)?;
            }
            crate::print_json(json!({
                "retired": true,
                "existed": existed,
                "project_id": pid.as_str(),
                "manifest": target,
            }))
        }
    }
}

/// Seeds a purely synthetic harness work order, lane, and attempt into a demo Store
/// (`simulated = true`, zero real repositories, zero provider calls).
pub fn seed_harness_demo(store: &Store) -> HarnessCliResult<serde_json::Value> {
    let now = Utc::now().to_rfc3339();
    let project_id = ProjectId::new("demo-repo")?;
    let root_id = RootId::new("demo-root")?;
    let order_id = "demo-wo-001".to_owned();

    store.harness(HarnessCommandEnvelope {
        command_id: "demo-register-project".into(),
        observed_utc: now.clone(),
        command: StoreHarnessCommand::RegisterProject {
            project_id: project_id.clone(),
            repo_path: "/synthetic/demo-repo".into(),
            base_ref: "main".into(),
            config_json: json!({ "max_active_lanes": 4, "simulated": true }).to_string(),
        },
    })?;

    let spec = HarnessOrderSpec {
        schema_version: HARNESS_SCHEMA_VERSION,
        order_id: order_id.clone(),
        root_id,
        title: "Synthetic demo work order".into(),
        request_text: "Demonstrate isolated harness work-order state without real providers."
            .into(),
        targets: vec![HarnessOrderTarget {
            project_id: project_id.clone(),
            base_ref: "main".into(),
            deliver: HarnessDeliverMode::BranchOnly,
        }],
        outcomes: vec![HarnessOutcomeSpec {
            id: "O1".into(),
            text: "Display synthetic harness work-order snapshot".into(),
            source_quote: Some("Demonstrate isolated harness work-order state".into()),
        }],
        budget: HarnessOrderBudget {
            max_cost_microusd: DecimalU64::new(0),
            max_input_tokens: DecimalU64::new(0),
            max_output_tokens: DecimalU64::new(0),
            max_wall_secs: 600,
            max_total_attempts: 4,
        },
        approval: HarnessApprovalMode::Review,
        requested_planner_profile: Some("synthetic-fake".into()),
        requested_worker_profile: Some("synthetic-fake".into()),
    };

    store.harness(HarnessCommandEnvelope {
        command_id: "demo-create-order".into(),
        observed_utc: now.clone(),
        command: StoreHarnessCommand::CreateOrder { spec },
    })?;

    store.harness(HarnessCommandEnvelope {
        command_id: "demo-start-planning".into(),
        observed_utc: now.clone(),
        command: StoreHarnessCommand::TransitionOrder {
            order_id: order_id.clone(),
            expected_revision: DecimalU64::new(1),
            expected_captain_epoch: DecimalU64::new(1),
            event: HarnessOrderEvent::StartPlanning,
        },
    })?;

    let task_id = TaskId::new("demo-wo-001-t1")?;
    let lane_id = "lane-demo-t1-a1".to_owned();
    store.harness(HarnessCommandEnvelope {
        command_id: "demo-register-lane".into(),
        observed_utc: now.clone(),
        command: StoreHarnessCommand::RegisterLane {
            lane: HarnessLaneRecord {
                schema_version: HARNESS_SCHEMA_VERSION,
                lane_id: lane_id.clone(),
                order_id: order_id.clone(),
                project_id,
                task_id: Some(task_id.clone()),
                attempt_number: 1,
                kind: HarnessLaneKind::Task,
                state: HarnessLaneState::Active,
                branch: "adm/wo-demo-wo-001/t/t1/a1".into(),
                worktree_path: "/synthetic/demo-repo/.agent/worktrees/wo-demo-wo-001/t-t1-a1"
                    .into(),
                base_commit: "0000000000000000000000000000000000000000".into(),
                head_commit: None,
                created_utc: now.clone(),
                updated_utc: now.clone(),
            },
        },
    })?;

    store.harness(HarnessCommandEnvelope {
        command_id: "demo-start-attempt".into(),
        observed_utc: now.clone(),
        command: StoreHarnessCommand::StartAttempt {
            attempt: HarnessAttemptRecord {
                schema_version: HARNESS_SCHEMA_VERSION,
                attempt_id: AttemptId::new("att-demo-1")?,
                order_id: order_id.clone(),
                task_id,
                attempt_number: 1,
                counted_attempt: true,
                state: HarnessAttemptState::Queued,
                reject_reason: None,
                lane_id: Some(lane_id),
                profile_id: "synthetic-fake".into(),
                requested_model: "fake-demo-model".into(),
                observed_model: None,
                requested_effort: Some("low".into()),
                provider_session_id: None,
                candidate_commit: None,
                usage: HarnessUsageTotals::default(),
                started_utc: now,
                finished_utc: None,
            },
        },
    })?;

    let orders = match store.harness_query(HarnessQuery::ListOrders {
        state: None,
        limit: 16,
    })? {
        HarnessQueryResult::Orders(list) => list,
        _ => Vec::new(),
    };
    let counts = match store.harness_query(HarnessQuery::SummaryCounts)? {
        HarnessQueryResult::SummaryCounts(c) => c,
        _ => unreachable!(),
    };
    Ok(json!({
        "simulated": true,
        "native_execution_qualified": false,
        "execution_profile": "synthetic_demo",
        "counts": counts,
        "orders": orders,
    }))
}
