//! Read-only Planner driver with static linting (`PL001`–`PL013`), baseline
//! discrimination (`PB001`–`PB004`), bounded repair rounds, and clean Store
//! submission of validated tasks in topological order.

use crate::{
    baseline::{BaselineError, BaselineProjectContext, BaselineReport, run_plan_baseline},
    briefs::{format_lint_diagnostics, render_planner_brief},
    executor::{
        ExecError, Executor, LocalExecutor, StartRunRequest, reserve_role_spend, settle_role_spend,
    },
};
use admiralty_core::{
    DomainEvent, ProjectId, SourceIdentity,
    harness::{
        HarnessLaneKind, HarnessLintPolicy, HarnessLintReport, HarnessOrderRecord,
        HarnessOrderSpec, HarnessPlanProposal, HarnessRole, lint_plan,
    },
};
use admiralty_runtime::{
    models::ModelSpec,
    providers::adapter::{PermissionProfile, ProbeReport, SessionMode},
    workspace::worktree::{DetachedRequest, WorktreeError, WorktreeManager},
};
use admiralty_store::{
    Store, StoreError,
    harness::{HarnessCommand, HarnessCommandEnvelope},
};
use chrono::Utc;
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};
use thiserror::Error;

pub const PLAN_OUTPUT_REL_PATH: &str = ".admiralty/out/plan.json";
pub const DEFAULT_MAX_PLAN_REPAIRS: u8 = 2;

#[derive(Debug, Error)]
pub enum PlannerError {
    #[error("worktree error during planning: {0}")]
    Worktree(#[from] WorktreeError),
    #[error("executor error during planning: {0}")]
    Exec(#[from] ExecError),
    #[error("baseline error during planning: {0}")]
    Baseline(#[from] BaselineError),
    #[error("store error during planning: {0}")]
    Store(#[from] StoreError),
    #[error("planner I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("planner exhausted {attempts} attempts with unresolved errors: {diagnostics:?}")]
    PlanRejected {
        attempts: u32,
        diagnostics: Vec<String>,
    },
    #[error("invalid planner configuration: {0}")]
    Invalid(String),
}

#[derive(Clone, Debug)]
pub struct PlannerTargetRepo {
    pub project_id: ProjectId,
    pub repo_path: PathBuf,
    pub worktree_root: Option<PathBuf>,
    pub base_commit: String,
    pub protected_paths: Vec<String>,
    pub allowed_check_programs: Vec<String>,
    pub baseline_ctx: BaselineProjectContext,
}

#[derive(Clone, Debug)]
pub struct PlannerConfig {
    pub model: ModelSpec,
    pub effort: String,
    pub probe: ProbeReport,
    pub max_repairs: u8,
    pub lint_policy: HarnessLintPolicy,
    pub run_baseline: bool,
    pub deadline: Duration,
    pub project_env: BTreeMap<String, String>,
    pub auth_env_passthrough: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct PlannerOutcome {
    pub proposal: HarnessPlanProposal,
    pub lint_report: HarnessLintReport,
    pub baseline_report: BaselineReport,
    pub planner_runs: u32,
    pub template_sha256: String,
}

/// Executes the read-only Planner in a detached `plan` lane with up to
/// `config.max_repairs` bounded repair rounds. Refuses plans if the planner
/// mutates any file outside `.admiralty/`.
pub fn propose_plan(
    store: &Store,
    executor: &LocalExecutor,
    wt_mgr: &WorktreeManager,
    order: &HarnessOrderRecord,
    targets: &[PlannerTargetRepo],
    config: &PlannerConfig,
) -> Result<PlannerOutcome, PlannerError> {
    let spec = &order.spec;
    let primary = targets
        .first()
        .ok_or_else(|| PlannerError::Invalid("order requires at least one target".into()))?;

    let mut base_commits = BTreeMap::new();
    let mut baseline_projects = BTreeMap::new();
    let mut protected_all = Vec::new();
    let mut allowed_all = Vec::new();
    for t in targets {
        base_commits.insert(t.project_id.as_str().to_owned(), t.base_commit.clone());
        baseline_projects.insert(t.project_id.as_str().to_owned(), t.baseline_ctx.clone());
        protected_all.extend(t.protected_paths.iter().cloned());
        allowed_all.extend(t.allowed_check_programs.iter().cloned());
    }
    protected_all.sort();
    protected_all.dedup();
    allowed_all.sort();
    allowed_all.dedup();

    // Create detached read-only plan lane(s).
    let primary_lane = wt_mgr.create_detached(&DetachedRequest {
        project_id: primary.project_id.clone(),
        repo_path: primary.repo_path.clone(),
        worktree_root: primary.worktree_root.clone(),
        order_id: spec.order_id.clone(),
        kind: HarnessLaneKind::Plan,
        slot_name: "plan".into(),
        commit: primary.base_commit.clone(),
    })?;

    let mut extra_lanes = Vec::new();
    let mut extra_read_dirs = Vec::new();
    for (idx, t) in targets.iter().skip(1).enumerate() {
        let extra = wt_mgr.create_detached(&DetachedRequest {
            project_id: t.project_id.clone(),
            repo_path: t.repo_path.clone(),
            worktree_root: t.worktree_root.clone(),
            order_id: spec.order_id.clone(),
            kind: HarnessLaneKind::Plan,
            slot_name: format!("plan-extra-{}", idx + 1),
            commit: t.base_commit.clone(),
        })?;
        extra_read_dirs.push(extra.worktree_path.clone());
        extra_lanes.push(extra);
    }

    let result = (|| -> Result<PlannerOutcome, PlannerError> {
        let repo_map = collect_repo_map(&primary_lane.worktree_path);
        let max_attempts = u32::from(config.max_repairs) + 1;
        let mut repair_diagnostics: Vec<String> = Vec::new();
        let mut planner_runs = 0_u32;

        for attempt in 1..=max_attempts {
            // Clean any prior `.admiralty/out/plan.json` before launching repair attempt.
            let plan_file = primary_lane.worktree_path.join(PLAN_OUTPUT_REL_PATH);
            let _ = fs::remove_file(&plan_file);

            let run_id = format!(
                "plan-{}-r{}-a{}",
                spec.order_id,
                order.revision.get(),
                attempt
            );
            let ceiling = reserve_role_spend(
                store,
                order,
                HarnessRole::Planner,
                &run_id,
                &config.model,
                &config.probe,
                None,
                &Utc::now().to_rfc3339(),
            )
            .map_err(PlannerError::Invalid)?;

            planner_runs += 1;

            let brief = render_planner_brief(
                spec,
                &base_commits,
                &protected_all,
                &allowed_all,
                &repo_map,
                &repair_diagnostics,
            );
            let mut env = config.project_env.clone();
            env.insert("ADMIRALTY_PLAN_ATTEMPT".into(), attempt.to_string());
            env.insert(
                "ADMIRALTY_PLAN_DIAGNOSTICS_COUNT".into(),
                repair_diagnostics.len().to_string(),
            );

            let _handle = executor.start(StartRunRequest {
                run_id: run_id.clone(),
                role: HarnessRole::Planner,
                model: config.model.clone(),
                effort: config.effort.clone(),
                lane_root: primary_lane.worktree_path.clone(),
                cwd: primary_lane.worktree_path.clone(),
                brief_rel_path: ".admiralty/brief.md".into(),
                brief_markdown: brief.markdown,
                permissions: PermissionProfile::ReadOnly,
                allow_bypass: false,
                allow_unknown_dialect: true,
                session: SessionMode::Fresh,
                probe: config.probe.clone(),
                output_schema_path: None,
                max_turns: Some(25),
                max_budget_microusd: Some(ceiling),
                mcp_config: None,
                extra_read_dirs: extra_read_dirs.clone(),
                project_env: env,
                auth_env_passthrough: config.auth_env_passthrough.clone(),
                deadline_override: Some(config.deadline),
                stall_timeout_override: Some(Duration::from_secs(300)),
            })?;

            let exit =
                executor.wait_for_exit(&run_id, config.deadline + Duration::from_secs(10))?;
            settle_role_spend(
                store,
                &run_id,
                &config.model.provider,
                &exit.usage,
                &Utc::now().to_rfc3339(),
            )?;

            // Enforce strict read-only rule: planner MUST NOT mutate anything outside `.admiralty/`.
            if let Some(dirty) = dirty_paths_outside_admiralty(&primary_lane.worktree_path) {
                repair_diagnostics = vec![format!(
                    "planner violated read-only rule by modifying repository files: {dirty}"
                )];
                // Clean mutations before any retry so the detached lane stays pristine.
                reset_detached_lane(&primary_lane.worktree_path);
                continue;
            }

            let raw_plan = match fs::read_to_string(&plan_file) {
                Ok(text) => text,
                Err(err) => {
                    repair_diagnostics = vec![format!(
                        "planner did not write `{PLAN_OUTPUT_REL_PATH}`: {err}"
                    )];
                    continue;
                }
            };

            let mut proposal: HarnessPlanProposal = match serde_json::from_str(&raw_plan) {
                Ok(p) => p,
                Err(err) => {
                    repair_diagnostics = vec![format!(
                        "invalid HarnessPlanProposal JSON in plan.json: {err}"
                    )];
                    continue;
                }
            };
            // Ensure base_commits reflect authoritative observed commits.
            if proposal.base_commits.is_empty() {
                proposal.base_commits = base_commits.clone();
            }

            let lint_report = lint_plan(spec, &proposal, &config.lint_policy);
            if !lint_report.is_valid() {
                repair_diagnostics =
                    format_lint_diagnostics(&lint_report.errors().cloned().collect::<Vec<_>>());
                continue;
            }

            let baseline_report = if config.run_baseline {
                run_plan_baseline(wt_mgr, &proposal, &baseline_projects)?
            } else {
                BaselineReport::default()
            };
            if !baseline_report.is_valid() {
                repair_diagnostics = baseline_report.format_diagnostics();
                continue;
            }

            return Ok(PlannerOutcome {
                proposal,
                lint_report,
                baseline_report,
                planner_runs,
                template_sha256: brief.template_sha256,
            });
        }

        Err(PlannerError::PlanRejected {
            attempts: planner_runs,
            diagnostics: repair_diagnostics,
        })
    })();

    // Always retire detached plan lanes cleanly (I11).
    let _ = wt_mgr.retire(&primary_lane, &[], &[]);
    for extra in extra_lanes {
        let _ = wt_mgr.retire(&extra, &[], &[]);
    }

    result
}

/// Persists the plan proposal in `harness_plans` and submits all task contracts
/// into the authoritative `Store` event log in topological dependency order.
pub fn submit_approved_plan_tasks(
    store: &Store,
    spec: &HarnessOrderSpec,
    proposal: &HarnessPlanProposal,
    topological_order: &[String],
    captain_seq: &mut u64,
    authority_ref: &str,
    simulated: bool,
) -> Result<(), PlannerError> {
    let now = Utc::now().to_rfc3339();
    // Record plan revision only when it is not already persisted in `harness_plans`.
    let already_recorded = matches!(
        store.harness_query(admiralty_store::harness::HarnessQuery::GetPlan {
            order_id: spec.order_id.clone(),
            plan_revision: proposal.plan_revision,
        })?,
        admiralty_store::harness::HarnessQueryResult::Plan(Some(_))
    );
    if !already_recorded {
        let _ = store.harness(HarnessCommandEnvelope {
            command_id: format!("record-plan-{}-r{}", spec.order_id, proposal.plan_revision),
            observed_utc: now.clone(),
            command: HarnessCommand::RecordPlan {
                proposal: proposal.clone(),
                authority_ref: authority_ref.to_owned(),
                simulated,
            },
        })?;
    }

    let snapshot = store.snapshot()?;
    let by_key: BTreeMap<&str, _> = proposal.tasks.iter().map(|t| (t.key.as_str(), t)).collect();

    let order_keys: Vec<String> = if topological_order.len() == proposal.tasks.len() {
        topological_order.to_vec()
    } else {
        proposal.tasks.iter().map(|t| t.key.clone()).collect()
    };

    for key in order_keys {
        let Some(task) = by_key.get(key.as_str()) else {
            continue;
        };
        let contract = task
            .to_contract(&spec.root_id, &spec.order_id, authority_ref, simulated)
            .map_err(|e| PlannerError::Invalid(e.to_string()))?;
        if snapshot.projection.tasks.contains_key(&contract.task_id) {
            continue;
        }
        *captain_seq += 1;
        let source = SourceIdentity {
            producer_id: crate::authority::HARNESS_CAPTAIN_PRODUCER.into(),
            incarnation: format!("order-{}", spec.order_id),
            sequence: captain_seq.to_string(),
        };
        store.append(source, DomainEvent::TaskSubmitted { contract }, now.clone())?;
    }
    Ok(())
}

fn collect_repo_map(repo_dir: &Path) -> String {
    let git_bin = [
        "/usr/bin/git",
        "/bin/git",
        "/usr/local/bin/git",
        "/opt/homebrew/bin/git",
    ]
    .into_iter()
    .find(|p| Path::new(p).is_file())
    .unwrap_or("/usr/bin/git");
    let out = Command::new(git_bin)
        .args(["ls-files"])
        .current_dir(repo_dir)
        .stdin(Stdio::null())
        .output();
    match out {
        Ok(o) if o.status.success() => {
            let text = String::from_utf8_lossy(&o.stdout);
            text.lines().take(200).collect::<Vec<_>>().join("\n")
        }
        _ => String::new(),
    }
}

fn dirty_paths_outside_admiralty(lane_path: &Path) -> Option<String> {
    let git_bin = [
        "/usr/bin/git",
        "/bin/git",
        "/usr/local/bin/git",
        "/opt/homebrew/bin/git",
    ]
    .into_iter()
    .find(|p| Path::new(p).is_file())
    .unwrap_or("/usr/bin/git");
    let out = Command::new(git_bin)
        .args(["status", "--porcelain=v1", "-z"])
        .current_dir(lane_path)
        .stdin(Stdio::null())
        .output()
        .ok()?;
    let mut dirty = Vec::new();
    for entry in out.stdout.split(|&b| b == 0).filter(|s| !s.is_empty()) {
        let s = String::from_utf8_lossy(entry);
        let path = s.get(3..).unwrap_or(&s).trim();
        if !path.is_empty()
            && !path.starts_with(".admiralty/")
            && path != ".admiralty"
            && !path.starts_with(".agent/")
            && path != ".agent"
        {
            dirty.push(path.to_owned());
        }
    }
    if dirty.is_empty() {
        None
    } else {
        Some(dirty.join(", "))
    }
}

fn reset_detached_lane(lane_path: &Path) {
    let git_bin = [
        "/usr/bin/git",
        "/bin/git",
        "/usr/local/bin/git",
        "/opt/homebrew/bin/git",
    ]
    .into_iter()
    .find(|p| Path::new(p).is_file())
    .unwrap_or("/usr/bin/git");
    let _ = Command::new(git_bin)
        .args(["checkout", "--", "."])
        .current_dir(lane_path)
        .stdin(Stdio::null())
        .output();
    let _ = Command::new(git_bin)
        .args(["clean", "-fd"])
        .current_dir(lane_path)
        .stdin(Stdio::null())
        .output();
}
