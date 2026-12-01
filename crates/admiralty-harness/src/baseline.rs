//! Baseline discrimination (`PB001`–`PB004`) and dispatch-time preflight checks.
//!
//! Ensures feature/bugfix plans include at least one check that actually FAILS
//! on the base commit (proving the check discriminates), while refactor/docs/chore
//! checks pass cleanly at base, with per-`(check_digest, base_tree)` caching.

use admiralty_core::{
    CheckSpec, ProjectId, content_digest,
    harness::{
        HarnessBaseExpectation, HarnessCheckResult, HarnessLaneKind, HarnessPlanProposal,
        HarnessPlannedTask, HarnessTaskKind,
    },
};
use admiralty_runtime::{
    contract_checks::{CheckRunConfig, ContractCheckError, run_contract_checks},
    workspace::worktree::{DetachedRequest, WorktreeError, WorktreeManager},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum BaselineError {
    #[error("worktree error during baseline check: {0}")]
    Worktree(#[from] WorktreeError),
    #[error("contract check error during baseline check: {0}")]
    Check(#[from] ContractCheckError),
    #[error("baseline configuration error: {0}")]
    Invalid(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BaselineCode {
    Pb001FeatureCheckPassedAtBase,
    Pb002BaselineCheckFailed,
    Pb003InfraFailure,
    Pb004SlowCheckWarning,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaselineDiagnostic {
    pub code: BaselineCode,
    pub error: bool,
    pub task_key: String,
    pub check_id: String,
    pub message: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaselineReport {
    pub diagnostics: Vec<BaselineDiagnostic>,
    pub observations: BTreeMap<String, HarnessCheckResult>,
    pub cache_hits: usize,
    pub cache_misses: usize,
}

impl BaselineReport {
    pub fn is_valid(&self) -> bool {
        !self.diagnostics.iter().any(|d| d.error)
    }

    pub fn format_diagnostics(&self) -> Vec<String> {
        self.diagnostics
            .iter()
            .map(|d| {
                let sev = if d.error { "Error" } else { "Warning" };
                format!(
                    "[{sev}/{:?}] task `{}` check `{}`: {}",
                    d.code, d.task_key, d.check_id, d.message
                )
            })
            .collect()
    }
}

#[derive(Clone, Debug)]
pub struct BaselineProjectContext {
    pub project_id: ProjectId,
    pub repo_path: PathBuf,
    pub worktree_root: Option<PathBuf>,
    pub base_commit: String,
    pub check_config: CheckRunConfig,
    pub infra_exit_codes: BTreeSet<i32>,
    pub worker_deadline_secs: u32,
}

/// Runs every distinct base check in a detached verify worktree (cached by
/// `(check_digest, base_tree_oid)`) and evaluates `PB001`–`PB004`.
pub fn run_plan_baseline(
    wt_mgr: &WorktreeManager,
    proposal: &HarnessPlanProposal,
    projects: &BTreeMap<String, BaselineProjectContext>,
) -> Result<BaselineReport, BaselineError> {
    let mut report = BaselineReport::default();
    let mut cache: BTreeMap<(String, String), (HarnessCheckResult, String)> = BTreeMap::new();

    // Group tasks by project so we create at most one detached baseline lane per project.
    let mut tasks_by_project: BTreeMap<String, Vec<&HarnessPlannedTask>> = BTreeMap::new();
    for task in &proposal.tasks {
        tasks_by_project
            .entry(task.project_id.as_str().to_owned())
            .or_default()
            .push(task);
    }

    for (proj_key, tasks) in tasks_by_project {
        let proj = projects.get(&proj_key).ok_or_else(|| {
            BaselineError::Invalid(format!("missing baseline project context for `{proj_key}`"))
        })?;

        let baseline_lane = wt_mgr.create_detached(&DetachedRequest {
            project_id: proj.project_id.clone(),
            repo_path: proj.repo_path.clone(),
            worktree_root: proj.worktree_root.clone(),
            order_id: proposal.order_id.clone(),
            kind: HarnessLaneKind::Verify,
            slot_name: format!("baseline-r{}", proposal.plan_revision),
            commit: proj.base_commit.clone(),
        })?;

        let eval_res = (|| -> Result<(), BaselineError> {
            let slow_threshold_ms = u64::from(proj.worker_deadline_secs) * 250; // 25% of deadline in ms
            let mut base_tree_oid: Option<String> = None;

            for task in tasks {
                let is_root = task.depends_on.is_empty() && task.cross_project_after.is_empty();
                let mut task_results: Vec<(CheckSpec, HarnessBaseExpectation, HarnessCheckResult)> =
                    Vec::new();

                for pchk in &task.checks {
                    // Only run baseline checks for root tasks OR checks explicitly marked Pass.
                    if !is_root && pchk.on_base != HarnessBaseExpectation::Pass {
                        continue;
                    }
                    let spec = pchk.to_check_spec();
                    let chk_digest = content_digest(&spec)
                        .map_err(|e| BaselineError::Invalid(format!("check digest: {e}")))?;

                    let cached = base_tree_oid
                        .as_ref()
                        .and_then(|tree| cache.get(&(chk_digest.clone(), tree.clone())))
                        .cloned();

                    let res = if let Some((hit, _)) = cached {
                        report.cache_hits += 1;
                        hit
                    } else {
                        report.cache_misses += 1;
                        let outcome = run_contract_checks(
                            &baseline_lane.worktree_path,
                            std::slice::from_ref(&spec),
                            &proj.check_config,
                        )?;
                        let tree = outcome.tree_before.clone();
                        base_tree_oid = Some(tree.clone());
                        let first = outcome.results.into_iter().next().ok_or_else(|| {
                            BaselineError::Invalid("contract check returned empty results".into())
                        })?;
                        cache.insert((chk_digest, tree), (first.clone(), proj_key.clone()));
                        first
                    };

                    report
                        .observations
                        .insert(format!("{}:{}", task.key, pchk.id), res.clone());

                    // PB003: infrastructure failure (missing binary 127, timeout, or configured infra_exit_codes).
                    let is_infra = res.timed_out
                        || res.exit_code == Some(127)
                        || res
                            .exit_code
                            .is_some_and(|code| proj.infra_exit_codes.contains(&code));
                    if is_infra {
                        report.diagnostics.push(BaselineDiagnostic {
                            code: BaselineCode::Pb003InfraFailure,
                            error: true,
                            task_key: task.key.clone(),
                            check_id: pchk.id.clone(),
                            message: format!(
                                "baseline check failed for infra/setup reason (exit={:?}, timed_out={})",
                                res.exit_code, res.timed_out
                            ),
                        });
                    }

                    // PB004: duration > 25% of worker deadline warning.
                    if slow_threshold_ms > 0 && res.duration_ms.get() > slow_threshold_ms {
                        report.diagnostics.push(BaselineDiagnostic {
                            code: BaselineCode::Pb004SlowCheckWarning,
                            error: false,
                            task_key: task.key.clone(),
                            check_id: pchk.id.clone(),
                            message: format!(
                                "baseline check took {}ms (>25% of {}s worker deadline)",
                                res.duration_ms.get(),
                                proj.worker_deadline_secs
                            ),
                        });
                    }

                    task_results.push((spec, pchk.on_base, res));
                }

                // PB001: Root Feature/Bugfix MUST have at least one check that fails at base.
                if is_root
                    && matches!(
                        task.kind,
                        HarnessTaskKind::Feature | HarnessTaskKind::Bugfix
                    )
                {
                    let any_failed = task_results.iter().any(|(_, _, r)| !r.passed);
                    if !any_failed {
                        report.diagnostics.push(BaselineDiagnostic {
                            code: BaselineCode::Pb001FeatureCheckPassedAtBase,
                            error: true,
                            task_key: task.key.clone(),
                            check_id: task
                                .checks
                                .first()
                                .map(|c| c.id.clone())
                                .unwrap_or_else(|| "none".into()),
                            message: "all checks for root feature/bugfix task already pass at base commit; add a discriminating test or `admiralty check run --require-output`".into(),
                        });
                    }
                }

                // PB002: Refactor/Docs/Chore checks (and explicit `on_base: Pass`) must pass at base.
                if matches!(
                    task.kind,
                    HarnessTaskKind::Refactor | HarnessTaskKind::Docs | HarnessTaskKind::Chore
                ) {
                    for (spec, exp, res) in &task_results {
                        if *exp != HarnessBaseExpectation::Fail && !res.passed {
                            report.diagnostics.push(BaselineDiagnostic {
                                code: BaselineCode::Pb002BaselineCheckFailed,
                                error: true,
                                task_key: task.key.clone(),
                                check_id: spec.id.clone(),
                                message: format!(
                                    "baseline check `{}` for {:?} task failed at base commit (exit={:?})",
                                    spec.id, task.kind, res.exit_code
                                ),
                            });
                        }
                    }
                }
            }
            Ok(())
        })();

        let _ = wt_mgr.retire(&baseline_lane, &[], &[]);
        eval_res?;
    }

    Ok(report)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PreflightOutcome {
    ReadyToDispatch,
    AlreadyPassingContractWrong,
}

/// Dispatch-time PB001 preflight for dependent `Feature`/`Bugfix` tasks whose lane
/// base commit differs from the order's original base commit.
pub fn run_dispatch_preflight(
    lane_path: &std::path::Path,
    task: &HarnessPlannedTask,
    check_config: &CheckRunConfig,
) -> Result<PreflightOutcome, BaselineError> {
    if !matches!(
        task.kind,
        HarnessTaskKind::Feature | HarnessTaskKind::Bugfix
    ) {
        return Ok(PreflightOutcome::ReadyToDispatch);
    }
    let discriminating: Vec<CheckSpec> = task
        .checks
        .iter()
        .filter(|c| c.on_base == HarnessBaseExpectation::Fail)
        .map(|c| c.to_check_spec())
        .collect();
    if discriminating.is_empty() {
        return Ok(PreflightOutcome::ReadyToDispatch);
    }
    let mut cfg = check_config.clone();
    cfg.require_clean_before = false;
    let outcome = run_contract_checks(lane_path, &discriminating, &cfg)?;
    if outcome.all_passed {
        Ok(PreflightOutcome::AlreadyPassingContractWrong)
    } else {
        Ok(PreflightOutcome::ReadyToDispatch)
    }
}
