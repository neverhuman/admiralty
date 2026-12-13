//! Foreground `admiralty order {submit,plan,approve,run,status,cancel}` CLI commands.

use admiralty_core::{
    CheckSpec,
    harness::{HarnessOrderEvent, HarnessOrderSpec},
};
use admiralty_harness::{
    CaptainProjectContext, CaptainRunner, CaptainRuntimeConfig, DecisionLedger, HarnessConfig,
    LocalExecutor, ProjectGate, SystemClock, WorkerPermissionMode,
    install_trusted_local_authorities,
};
use admiralty_runtime::{
    contract_checks::CheckRunConfig,
    integration::publisher::GhForge,
    models::{ModelRegistry, RegistryFile},
    providers::adapter::{AdapterRegistry, PermissionProfile, resolve_program},
    session::SessionLimits,
    workspace::worktree::{WorktreeConfig, WorktreeManager},
};
use admiralty_store::{
    Store,
    harness::{HarnessCommand, HarnessCommandEnvelope, HarnessQuery, HarnessQueryResult},
};
use chrono::Utc;
use clap::Subcommand;
use serde_json::json;
use std::{
    collections::BTreeMap,
    error::Error,
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

type OrderResult<T> = Result<T, Box<dyn Error + Send + Sync>>;

#[derive(Subcommand)]
pub enum OrderCommand {
    /// Submit a `HarnessOrderSpec` JSON file into the local harness SQLite store.
    Submit {
        #[arg(long)]
        harness_config: PathBuf,
        #[arg(long)]
        order_file: PathBuf,
    },
    /// Generate and validate a task DAG plan for a submitted order.
    Plan {
        #[arg(long)]
        harness_config: PathBuf,
        #[arg(long)]
        order_id: String,
    },
    /// Approve a pending plan revision and submit its tasks to the Store.
    Approve {
        #[arg(long)]
        harness_config: PathBuf,
        #[arg(long)]
        order_id: String,
        #[arg(long, default_value_t = 1)]
        plan_revision: u32,
    },
    /// Run a work order end-to-end in the foreground (plan -> approve -> execute -> deliver).
    Run {
        #[arg(long)]
        harness_config: PathBuf,
        #[arg(long)]
        order_file: PathBuf,
        /// Auto-approve lint-clean plans without pausing in `plan_review`.
        #[arg(long)]
        auto_approve: bool,
    },
    /// Print current status, active lanes, attempts, and verdicts for an order.
    Status {
        #[arg(long)]
        harness_config: PathBuf,
        #[arg(long)]
        order_id: String,
    },
    /// Cancel an order while preserving all dirty/unmerged branches.
    Cancel {
        #[arg(long)]
        harness_config: PathBuf,
        #[arg(long)]
        order_id: String,
    },
}

fn open_harness_store(state_dir: &Path) -> OrderResult<(Store, Arc<DecisionLedger>)> {
    fs::create_dir_all(state_dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(state_dir, fs::Permissions::from_mode(0o700))?;
    }
    let db_path = state_dir.join("admiralty.db");
    let boot_store = Store::open(&db_path)?;
    let ledger = Arc::new(DecisionLedger::from_store(&boot_store)?);
    drop(boot_store);
    let authorities = install_trusted_local_authorities(Arc::clone(&ledger));
    let store = Store::open_with_startup_authorities(&db_path, authorities)?;
    Ok((store, ledger))
}

fn load_models(path: &Path) -> OrderResult<ModelRegistry> {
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

fn build_captain(cfg: &HarnessConfig) -> OrderResult<CaptainRunner> {
    let (store, ledger) = open_harness_store(&cfg.state_dir)?;
    let models = load_models(&cfg.models_file)?;
    let adapters = Arc::new(AdapterRegistry::standard());

    let mut probes = BTreeMap::new();
    for m in &models.models {
        if let Some(adapter) = adapters.get(&m.provider)
            && let Some(prog) = resolve_program(m, adapter.default_program())
        {
            let rep = adapter.probe(&prog, Duration::from_secs(10));
            probes.insert(m.id.clone(), rep);
        }
    }

    let wt_mgr = WorktreeManager::new(WorktreeConfig {
        min_free_disk_bytes: cfg.host.min_free_disk_bytes,
        max_active_lanes_per_project: cfg
            .projects
            .iter()
            .map(|p| p.max_active_lanes)
            .max()
            .unwrap_or(8),
        git_timeout: Duration::from_secs(60),
    })?;
    let executor = Arc::new(LocalExecutor::new(
        cfg.state_dir.clone(),
        adapters,
        SessionLimits::harness_default(),
        cfg.host.launch_wrapper.clone(),
    )?);

    let mut projects = Vec::new();
    for p in &cfg.projects {
        let permissions = match p.permissions {
            WorkerPermissionMode::ReadOnly => PermissionProfile::ReadOnly,
            WorkerPermissionMode::WorkspaceWrite => PermissionProfile::WorkspaceWrite,
            WorkerPermissionMode::Bypass => PermissionProfile::Bypass,
        };
        let to_check = |c: &admiralty_harness::config::ProjectCheckConfig| CheckSpec {
            id: c.id.clone(),
            program: c.program.clone(),
            args: c.args.clone(),
            cwd: c.cwd.clone(),
            timeout_secs: c.timeout_secs,
        };
        projects.push(CaptainProjectContext {
            project_id: p.id.clone(),
            repo_path: p.repo.clone(),
            forge: p.forge,
            repository_slug: p
                .forge_slug
                .clone()
                .unwrap_or_else(|| format!("local/{}", p.id.as_str())),
            remote_name: "origin".into(),
            base_ref: p.base_ref.clone(),
            worktree_root: None,
            permissions,
            allow_bypass: p.allow_bypass,
            protected_paths: p.protected_paths.clone(),
            allowed_check_programs: p.allowed_check_programs.clone(),
            snapshot_exclude: p.snapshot_exclude.clone(),
            infra_exit_codes: p.infra_exit_codes.iter().copied().collect(),
            integration_checks: p.integration_checks.iter().map(to_check).collect(),
            final_checks: p.final_checks.iter().map(to_check).collect(),
            check_config: CheckRunConfig {
                project_env: p.env.clone(),
                allowed_programs: p.allowed_check_programs.iter().cloned().collect(),
                ..CheckRunConfig::default()
            },
            worker_env: p.env.clone(),
            auth_env_passthrough: Vec::new(),
            auto_merge: p.auto_merge,
            worker_deadline: Duration::from_secs(2700),
        });
    }

    let planner_model_id = cfg
        .roles
        .planner
        .models
        .first()
        .cloned()
        .or_else(|| models.models.first().map(|m| m.id.clone()))
        .ok_or("no planner model configured")?;
    let runtime_cfg = CaptainRuntimeConfig {
        models,
        probes,
        planner_model_id,
        planner_effort: cfg
            .roles
            .planner
            .effort
            .clone()
            .unwrap_or_else(|| "high".into()),
        captain_model_id: cfg.roles.captain.models.first().cloned(),
        captain_effort: cfg
            .roles
            .captain
            .effort
            .clone()
            .unwrap_or_else(|| "medium".into()),
        worker_default_effort: cfg
            .roles
            .worker
            .effort
            .clone()
            .unwrap_or_else(|| "medium".into()),
        lint_policy: cfg.to_lint_policy(),
        run_baseline: true,
        max_plan_repairs: 2,
        max_attempts_per_task: u32::from(cfg.roles.worker.max_attempts_per_task.unwrap_or(4)),
        max_parallel_workers: usize::from(cfg.host.max_workers),
        simulated: false,
    };

    Ok(CaptainRunner::new(
        store,
        ledger,
        wt_mgr,
        executor,
        Arc::new(ProjectGate::new()),
        Arc::new(SystemClock),
        runtime_cfg,
        projects,
    )?)
}

pub fn run(command: OrderCommand) -> OrderResult<()> {
    match command {
        OrderCommand::Submit {
            harness_config,
            order_file,
        } => {
            let cfg = HarnessConfig::load_private(&harness_config)?;
            let raw = fs::read_to_string(&order_file)?;
            let spec: HarnessOrderSpec = serde_json::from_str(&raw)?;
            let (store, _) = open_harness_store(&cfg.state_dir)?;
            let now = Utc::now().to_rfc3339();
            let receipt = store.harness(HarnessCommandEnvelope {
                command_id: format!("cli-submit-{}", spec.order_id),
                observed_utc: now,
                command: HarnessCommand::CreateOrder { spec: spec.clone() },
            })?;
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "order_id": spec.order_id,
                    "state": "draft",
                    "receipt": receipt,
                }))?
            );
            Ok(())
        }
        OrderCommand::Plan {
            harness_config,
            order_id,
        } => {
            let cfg = HarnessConfig::load_private(&harness_config)?;
            let captain = build_captain(&cfg)?;
            let (record, proposal, planner_runs) = captain.plan_order(&order_id)?;
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "order_id": record.order_id,
                    "state": record.state,
                    "plan_revision": proposal.plan_revision,
                    "task_count": proposal.tasks.len(),
                    "planner_runs": planner_runs,
                }))?
            );
            Ok(())
        }
        OrderCommand::Approve {
            harness_config,
            order_id,
            plan_revision,
        } => {
            let cfg = HarnessConfig::load_private(&harness_config)?;
            let captain = build_captain(&cfg)?;
            let record = captain.approve_plan(&order_id, plan_revision)?;
            println!("{}", serde_json::to_string_pretty(&record)?);
            Ok(())
        }
        OrderCommand::Run {
            harness_config,
            order_file,
            auto_approve,
        } => {
            let cfg = HarnessConfig::load_private(&harness_config)?;
            let raw = fs::read_to_string(&order_file)?;
            let mut spec: HarnessOrderSpec = serde_json::from_str(&raw)?;
            if auto_approve {
                spec.approval = admiralty_core::harness::HarnessApprovalMode::Auto;
            }
            let captain = build_captain(&cfg)?;
            let order_id = spec.order_id.clone();
            let _ = captain.submit_order(spec)?;
            let (planned, proposal, planner_runs) = captain.plan_order(&order_id)?;
            if planned.state == admiralty_core::harness::HarnessOrderState::PlanReview {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "order_id": order_id,
                        "state": "plan_review",
                        "plan_revision": proposal.plan_revision,
                        "tasks": proposal.tasks.len(),
                        "planner_runs": planner_runs,
                        "next": format!("Run `admiralty order approve --harness-config {} --order-id {} --plan-revision {}` to proceed.", harness_config.display(), order_id, proposal.plan_revision)
                    }))?
                );
                return Ok(());
            }
            let primary_repo = cfg
                .projects
                .first()
                .map(|p| p.repo.clone())
                .unwrap_or_else(|| PathBuf::from("."));
            let mut forge = GhForge::new(primary_repo);
            let mut report = captain.run_to_completion(&order_id, Some(&mut forge), None)?;
            report.planner_runs = planner_runs;
            println!("{}", serde_json::to_string_pretty(&report)?);
            Ok(())
        }
        OrderCommand::Status {
            harness_config,
            order_id,
        } => {
            let cfg = HarnessConfig::load_private(&harness_config)?;
            let (store, _) = open_harness_store(&cfg.state_dir)?;
            let order = match store.harness_query(HarnessQuery::GetOrder {
                order_id: order_id.clone(),
            })? {
                HarnessQueryResult::Order(Some(o)) => o,
                _ => return Err(format!("unknown order `{order_id}`").into()),
            };
            let lanes = match store.harness_query(HarnessQuery::ListLanes {
                order_id: Some(order_id.clone()),
            })? {
                HarnessQueryResult::Lanes(v) => v,
                _ => Vec::new(),
            };
            let attempts = match store.harness_query(HarnessQuery::ListAttempts {
                order_id: order_id.clone(),
                task_id: None,
            })? {
                HarnessQueryResult::Attempts(v) => v,
                _ => Vec::new(),
            };
            let verdicts = match store.harness_query(HarnessQuery::ListVerdicts {
                order_id: Some(order_id),
            })? {
                HarnessQueryResult::Verdicts(v) => v,
                _ => Vec::new(),
            };
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({
                    "order": order,
                    "lanes": lanes,
                    "attempts": attempts,
                    "verdicts": verdicts,
                }))?
            );
            Ok(())
        }
        OrderCommand::Cancel {
            harness_config,
            order_id,
        } => {
            let cfg = HarnessConfig::load_private(&harness_config)?;
            let (store, _) = open_harness_store(&cfg.state_dir)?;
            let order = match store.harness_query(HarnessQuery::GetOrder {
                order_id: order_id.clone(),
            })? {
                HarnessQueryResult::Order(Some(o)) => o,
                _ => return Err(format!("unknown order `{order_id}`").into()),
            };
            let now = Utc::now().to_rfc3339();
            let receipt = store.harness(HarnessCommandEnvelope {
                command_id: format!("cli-cancel-{order_id}-r{}", order.revision.get()),
                observed_utc: now,
                command: HarnessCommand::TransitionOrder {
                    order_id,
                    expected_revision: order.revision,
                    expected_captain_epoch: order.captain_epoch,
                    event: HarnessOrderEvent::Cancel,
                },
            })?;
            println!("{}", serde_json::to_string_pretty(&receipt)?);
            Ok(())
        }
    }
}
