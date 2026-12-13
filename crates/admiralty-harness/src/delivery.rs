//! Final delivery gate (`ProjectGate`), rebase-only pull request publication,
//! superseding branch creation on base drift (NEVER force-pushing), and
//! lost-response reconciliation (**I7**, **I8**).

use crate::config::ProjectForge;
use admiralty_core::{
    CheckSpec, ProjectId,
    harness::{HarnessCheckResult, HarnessDeliverMode, HarnessLaneKind, HarnessOrderSpec},
    publication::{DecimalU64, PublicationScope},
};
use admiralty_runtime::{
    contract_checks::{CheckRunConfig, ContractCheckError, run_contract_checks},
    integration::publisher::{EffectObservation, Forge, PublicationRequest},
    workspace::worktree::{
        DetachedRequest, RebaseOutcome, WorktreeError, WorktreeManager, integration_branch_name,
        pr_branch_name,
    },
};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex},
};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum DeliveryError {
    #[error("worktree error during delivery: {0}")]
    Worktree(#[from] WorktreeError),
    #[error("final check error during delivery: {0}")]
    Check(#[from] ContractCheckError),
    #[error("forge error during delivery: {0}")]
    Forge(String),
    #[error("git error during delivery: {0}")]
    Git(String),
    #[error("delivery state error: {0}")]
    Invalid(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveredPull {
    pub pr_number: u64,
    pub pr_branch: String,
    pub head_commit: String,
    pub base_commit: String,
    pub merged: bool,
    pub outcome_unknown: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum DeliveryOutcome {
    DeliveredLocalFastForward {
        base_ref: String,
        commit: String,
        final_checks: Vec<HarnessCheckResult>,
    },
    DeliveredBranchOnly {
        branch: String,
        commit: String,
        final_checks: Vec<HarnessCheckResult>,
    },
    DeliveredPullRequest {
        pull: DeliveredPull,
        final_checks: Vec<HarnessCheckResult>,
    },
    RebaseConflict {
        paths: Vec<String>,
    },
    FinalChecksFailed {
        results: Vec<HarnessCheckResult>,
        tree_mutated: bool,
    },
}

type TargetLockMap = HashMap<(String, String), Arc<Mutex<()>>>;

/// Serializes final delivery per `(project_id, base_ref)` so concurrent orders
/// targeting the same base branch never race on base updates or PR landing.
#[derive(Default)]
pub struct ProjectGate {
    locks: Mutex<TargetLockMap>,
}

impl ProjectGate {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn lock_target(
        &self,
        project_id: &ProjectId,
        base_ref: &str,
    ) -> Result<Arc<Mutex<()>>, DeliveryError> {
        let mut guard = self
            .locks
            .lock()
            .map_err(|_| DeliveryError::Invalid("project gate mutex poisoned".into()))?;
        Ok(Arc::clone(
            guard
                .entry((project_id.as_str().to_owned(), base_ref.to_owned()))
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        ))
    }
}

#[derive(Clone, Debug)]
pub struct DeliveryTargetConfig {
    pub project_id: ProjectId,
    pub repo_path: PathBuf,
    pub forge: ProjectForge,
    pub repository_slug: String,
    pub remote_name: String,
    pub base_ref: String,
    pub original_base_commit: String,
    pub deliver_mode: HarnessDeliverMode,
    pub auto_merge: bool,
    pub pr_ordinal: u32,
    pub final_checks: Vec<CheckSpec>,
    pub check_config: CheckRunConfig,
    pub pr_body_markdown: String,
}

/// Executes the final delivery gate under `ProjectGate`:
/// 1. Fetches remote base (if remote exists) and compares against `original_base_commit`.
/// 2. If base moved, rebases `adm/wo-<order>/int` onto latest base in a detached verify lane.
/// 3. Runs `final_checks` in the clean detached verify lane.
/// 4. Delivers via `LocalFastForward`, `BranchOnly`, or rebase-only `PullRequest`
///    (pushing `adm/wo-<order>/pr-<ordinal>` — NEVER force-pushing!).
pub fn deliver_order_target<F: Forge>(
    gate: &ProjectGate,
    wt_mgr: &WorktreeManager,
    forge: Option<&mut F>,
    spec: &HarnessOrderSpec,
    target: &DeliveryTargetConfig,
) -> Result<DeliveryOutcome, DeliveryError> {
    let lock = gate.lock_target(&target.project_id, &target.base_ref)?;
    let _guard = lock
        .lock()
        .map_err(|_| DeliveryError::Invalid("project gate target lock poisoned".into()))?;

    let int_branch = integration_branch_name(&spec.order_id);
    let int_ref = format!("refs/heads/{int_branch}");
    let mut int_head = git_in(&target.repo_path, &["rev-parse", "--verify", &int_ref])?;

    // Determine live base commit (fetch remote if present for BranchOnly/PullRequest).
    let has_remote = !target.remote_name.is_empty()
        && git_in(
            &target.repo_path,
            &["remote", "get-url", &target.remote_name],
        )
        .is_ok();
    let live_base = if has_remote && target.deliver_mode != HarnessDeliverMode::LocalFastForward {
        git_in(
            &target.repo_path,
            &["fetch", &target.remote_name, &target.base_ref],
        )?;
        let remote_ref = format!("refs/remotes/{}/{}", target.remote_name, target.base_ref);
        git_in(&target.repo_path, &["rev-parse", "--verify", &remote_ref])?
    } else {
        let local_base_ref = format!("refs/heads/{}", target.base_ref);
        git_in(
            &target.repo_path,
            &["rev-parse", "--verify", &local_base_ref],
        )?
    };

    // Create clean detached verify lane for optional base rebase + final checks.
    let verify_lane = wt_mgr.create_detached(&DetachedRequest {
        project_id: target.project_id.clone(),
        repo_path: target.repo_path.clone(),
        worktree_root: None,
        order_id: spec.order_id.clone(),
        kind: HarnessLaneKind::Verify,
        slot_name: format!("final-pr{}", target.pr_ordinal),
        commit: int_head.clone(),
    })?;

    let gate_res = (|| -> Result<DeliveryOutcome, DeliveryError> {
        // Rebase integration branch if base moved since the order started.
        if live_base != target.original_base_commit
            && !is_ancestor(&target.repo_path, &live_base, &int_head)
        {
            match wt_mgr.rebase_onto(
                &verify_lane,
                &live_base,
                &target.original_base_commit,
                &int_head,
            )? {
                RebaseOutcome::Rebased { commit, .. } => {
                    wt_mgr.advance_ref(&target.repo_path, &int_ref, &commit, &int_head)?;
                    int_head = commit;
                }
                RebaseOutcome::Conflict { paths } => {
                    return Ok(DeliveryOutcome::RebaseConflict { paths });
                }
            }
        }

        // Run final checks on the exact final integration commit in clean verify lane.
        let final_results = if !target.final_checks.is_empty() {
            let outcome = run_contract_checks(
                &verify_lane.worktree_path,
                &target.final_checks,
                &target.check_config,
            )?;
            if !outcome.all_passed || outcome.tree_mutated {
                return Ok(DeliveryOutcome::FinalChecksFailed {
                    results: outcome.results,
                    tree_mutated: outcome.tree_mutated,
                });
            }
            outcome.results
        } else {
            Vec::new()
        };

        match target.deliver_mode {
            HarnessDeliverMode::LocalFastForward => {
                let base_ref_full = format!("refs/heads/{}", target.base_ref);
                // Verify fast-forward ancestry before CAS update (I8).
                if !is_ancestor(&target.repo_path, &live_base, &int_head) {
                    return Err(DeliveryError::Invalid(
                        "integration head is not a fast-forward descendant of base_ref".into(),
                    ));
                }
                wt_mgr.advance_ref(&target.repo_path, &base_ref_full, &int_head, &live_base)?;
                Ok(DeliveryOutcome::DeliveredLocalFastForward {
                    base_ref: target.base_ref.clone(),
                    commit: int_head,
                    final_checks: final_results,
                })
            }
            HarnessDeliverMode::BranchOnly => {
                let pr_branch = pr_branch_name(&spec.order_id, target.pr_ordinal);
                push_new_pr_branch(
                    &target.repo_path,
                    &target.remote_name,
                    &int_head,
                    &pr_branch,
                )?;
                Ok(DeliveryOutcome::DeliveredBranchOnly {
                    branch: pr_branch,
                    commit: int_head,
                    final_checks: final_results,
                })
            }
            HarnessDeliverMode::PullRequest => {
                if target.forge == ProjectForge::Jeryu {
                    return Err(DeliveryError::Forge(
                        "PullRequest delivery via GitHub CLI is not supported for ProjectForge::Jeryu; use BranchOnly or LocalFastForward".into(),
                    ));
                }
                let forge = forge.ok_or_else(|| {
                    DeliveryError::Invalid("PullRequest delivery requires a Forge instance".into())
                })?;
                let pr_branch = pr_branch_name(&spec.order_id, target.pr_ordinal);
                // Push to a fresh superseding branch name (NEVER `--force` or `+refspec`).
                push_new_pr_branch(
                    &target.repo_path,
                    &target.remote_name,
                    &int_head,
                    &pr_branch,
                )?;

                let title = if target.pr_ordinal == 1 {
                    format!("[{}] {}", spec.order_id, spec.title)
                } else {
                    format!(
                        "[{}] {} (superseding PR #{})",
                        spec.order_id, spec.title, target.pr_ordinal
                    )
                };
                let pr_number = forge
                    .open_pull(
                        &target.repository_slug,
                        &pr_branch,
                        &target.base_ref,
                        &title,
                        &target.pr_body_markdown,
                    )
                    .map_err(DeliveryError::Forge)?;

                let mut merged = false;
                let mut outcome_unknown = false;
                if target.auto_merge {
                    let delivery_task_id =
                        admiralty_core::TaskId::new(format!("{}.delivery", spec.order_id))
                            .map_err(|e| DeliveryError::Invalid(e.to_string()))?;
                    let req = PublicationRequest {
                        intent_key: format!(
                            "harness:{}:{}:pr{}",
                            spec.order_id,
                            target.project_id.as_str(),
                            target.pr_ordinal
                        ),
                        pull_request: pr_number,
                        scope: PublicationScope {
                            project_id: target.project_id.clone(),
                            root_id: spec.root_id.clone(),
                            task_id: delivery_task_id,
                            target_ref: format!("refs/heads/{}", target.base_ref),
                            authority_generation: DecimalU64::new(1),
                        },
                        expected_head: int_head.clone(),
                        expected_base: live_base.clone(),
                    };
                    let merge_call = forge.merge_rebase(&target.repository_slug, &req);
                    // Regardless of RPC result (including timeout / lost response), reconcile via readback!
                    match forge.reconcile(&target.repository_slug, &req) {
                        Ok(EffectObservation::Applied { .. }) => {
                            merged = true;
                        }
                        Ok(EffectObservation::NoEffect { .. }) => {
                            merged = false;
                        }
                        Ok(EffectObservation::Unknown) | Err(_) => {
                            if merge_call.is_err() {
                                outcome_unknown = true;
                            }
                        }
                    }
                }

                Ok(DeliveryOutcome::DeliveredPullRequest {
                    pull: DeliveredPull {
                        pr_number,
                        pr_branch,
                        head_commit: int_head,
                        base_commit: live_base,
                        merged,
                        outcome_unknown,
                    },
                    final_checks: final_results,
                })
            }
        }
    })();

    let _ = wt_mgr.retire(&verify_lane, &[], &[]);
    gate_res
}

/// Pushes `<head_oid>` to a brand-new remote branch `refs/heads/<pr_branch>`
/// WITHOUT force-pushing (`+` refspec and `--force` are intentionally absent).
fn push_new_pr_branch(
    repo_path: &Path,
    remote_name: &str,
    head_oid: &str,
    pr_branch: &str,
) -> Result<(), DeliveryError> {
    let refspec = format!("{head_oid}:refs/heads/{pr_branch}");
    git_in(repo_path, &["push", remote_name, &refspec])?;
    Ok(())
}

fn is_ancestor(repo_path: &Path, ancestor: &str, descendant: &str) -> bool {
    git_in(
        repo_path,
        &["merge-base", "--is-ancestor", ancestor, descendant],
    )
    .is_ok()
}

fn git_in(cwd: &Path, args: &[&str]) -> Result<String, DeliveryError> {
    let git_bin = [
        "/usr/bin/git",
        "/bin/git",
        "/usr/local/bin/git",
        "/opt/homebrew/bin/git",
    ]
    .into_iter()
    .find(|p| Path::new(p).is_file())
    .ok_or_else(|| DeliveryError::Git("git executable not found".into()))?;
    let out = Command::new(git_bin)
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C")
        .output()
        .map_err(|e| DeliveryError::Git(e.to_string()))?;
    if !out.status.success() {
        return Err(DeliveryError::Git(format!(
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}
