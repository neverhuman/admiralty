//! Serialized merge train per `(order_id, project_id)` with optional parallel
//! pre-check reuse, clean detached verification, atomic CAS integration ref
//! advancement, and `TrustedLocalLifecycleAuthority` acceptance commits.

use crate::{
    authority::{DecisionLedger, HARNESS_VERIFIER_PRODUCER},
    verifier::{ReviewerRunConfig, VerifyError, verify_candidate_in_clean_lane},
};
use admiralty_core::{
    AttemptId, CheckSpec, LifecycleAction, LifecycleCommand, PrincipalId, ProjectId,
    SourceIdentity, TaskContract, content_digest,
    harness::{HarnessAttemptVerdict, HarnessLaneKind},
};
use admiralty_runtime::{
    contract_checks::{CheckRunConfig, ContractCheckOutcome, run_contract_checks},
    workspace::worktree::{
        DetachedRequest, ManagedLane, RebaseOutcome, RetireOutcome, WorktreeError, WorktreeManager,
        integration_branch_name,
    },
};
use admiralty_store::{
    Store, StoreError,
    harness::{HarnessCommand, HarnessCommandEnvelope},
};
use chrono::Utc;
use std::{
    collections::HashMap,
    path::Path,
    process::{Command, Stdio},
    sync::{Arc, Mutex},
};
use thiserror::Error;

const MAX_CAS_RETRIES: usize = 3;

#[derive(Debug, Error)]
pub enum MergeTrainError {
    #[error("worktree error in merge train: {0}")]
    Worktree(#[from] WorktreeError),
    #[error("verification error in merge train: {0}")]
    Verify(#[from] VerifyError),
    #[error("store error in merge train: {0}")]
    Store(#[from] StoreError),
    #[error("merge train state error: {0}")]
    Invalid(String),
}

#[derive(Clone, Debug)]
pub enum MergeOutcome {
    Merged {
        rebased_commit: String,
        rebased_tree: String,
        verdict: HarnessAttemptVerdict,
        retired_cleanly: bool,
    },
    Rejected {
        verdict: HarnessAttemptVerdict,
    },
    Conflict {
        paths: Vec<String>,
    },
}

type MergeSlotMap = HashMap<(String, String), Arc<Mutex<()>>>;

/// Manages serialized candidate integration per `(order_id, project_id)` and
/// caches parallel pre-check results keyed by `(candidate_commit, checks_digest)`.
pub struct MergeTrain {
    wt_mgr: WorktreeManager,
    slots: Mutex<MergeSlotMap>,
    precheck_cache: Mutex<HashMap<(String, String), ContractCheckOutcome>>,
}

impl MergeTrain {
    pub fn new(wt_mgr: WorktreeManager) -> Self {
        Self {
            wt_mgr,
            slots: Mutex::new(HashMap::new()),
            precheck_cache: Mutex::new(HashMap::new()),
        }
    }

    fn slot_lock(
        &self,
        order_id: &str,
        project_id: &ProjectId,
    ) -> Result<Arc<Mutex<()>>, MergeTrainError> {
        let mut guard = self
            .slots
            .lock()
            .map_err(|_| MergeTrainError::Invalid("merge slot mutex poisoned".into()))?;
        Ok(Arc::clone(
            guard
                .entry((order_id.to_owned(), project_id.as_str().to_owned()))
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        ))
    }

    /// Runs task checks in a detached verify slot before serial merge queue entry
    /// so they can be reused if integration head `H == lane.base_commit`.
    pub fn precheck_candidate(
        &self,
        lane: &ManagedLane,
        order_id: &str,
        slot_name: &str,
        candidate_commit: &str,
        checks: &[CheckSpec],
        check_config: &CheckRunConfig,
    ) -> Result<ContractCheckOutcome, MergeTrainError> {
        let verify_lane = self.wt_mgr.create_detached(&DetachedRequest {
            project_id: lane.project_id.clone(),
            repo_path: lane.repo_path.clone(),
            worktree_root: None,
            order_id: order_id.to_owned(),
            kind: HarnessLaneKind::Verify,
            slot_name: slot_name.to_owned(),
            commit: candidate_commit.to_owned(),
        })?;
        let res = run_contract_checks(&verify_lane.worktree_path, checks, check_config)
            .map_err(VerifyError::from)
            .map_err(MergeTrainError::from);
        let _ = self.wt_mgr.retire(&verify_lane, &[], &[]);
        let outcome = res?;
        if outcome.all_passed
            && !outcome.tree_mutated
            && let Ok(digest) = content_digest(&checks)
            && let Ok(mut cache) = self.precheck_cache.lock()
        {
            cache.insert((candidate_commit.to_owned(), digest), outcome.clone());
        }
        Ok(outcome)
    }

    /// Executes the serialized merge train for one sealed candidate:
    /// enqueue -> rebase onto `adm/wo-<order>/int` -> verify in clean detached
    /// verify worktree -> CAS `git update-ref` -> `DecideCandidate` in Store ->
    /// retire worker lane.
    #[allow(clippy::too_many_arguments)]
    pub fn integrate_candidate(
        &self,
        store: &Store,
        ledger: &Arc<DecisionLedger>,
        verifier_seq: &mut u64,
        order_id: &str,
        lane: &ManagedLane,
        contract: &TaskContract,
        attempt_id: &AttemptId,
        candidate_commit: &str,
        candidate_ref: &str,
        changed_paths: &[String],
        integration_checks: &[CheckSpec],
        check_config: &CheckRunConfig,
        reviewer: Option<&ReviewerRunConfig<'_>>,
        retire_on_merge: bool,
    ) -> Result<MergeOutcome, MergeTrainError> {
        let slot_lock = self.slot_lock(order_id, &lane.project_id)?;
        let _guard = slot_lock
            .lock()
            .map_err(|_| MergeTrainError::Invalid("merge train slot poisoned".into()))?;

        let now = Utc::now().to_rfc3339();
        let entry_id = format!("mq-{}", attempt_id.as_str());
        store.harness(HarnessCommandEnvelope {
            command_id: format!("enqueue-merge-{}", attempt_id.as_str()),
            observed_utc: now.clone(),
            command: HarnessCommand::EnqueueMerge {
                entry_id: entry_id.clone(),
                order_id: order_id.to_owned(),
                project_id: lane.project_id.clone(),
                task_id: contract.task_id.clone(),
                attempt_id: attempt_id.clone(),
                candidate_commit: candidate_commit.to_owned(),
            },
        })?;

        let int_branch = integration_branch_name(order_id);
        let int_ref = format!("refs/heads/{int_branch}");

        // Create a dedicated clean detached verify worktree for this integration step.
        let verify_lane = self.wt_mgr.create_detached(&DetachedRequest {
            project_id: lane.project_id.clone(),
            repo_path: lane.repo_path.clone(),
            worktree_root: None,
            order_id: order_id.to_owned(),
            kind: HarnessLaneKind::Verify,
            slot_name: format!("merge-{}", attempt_id.as_str()),
            commit: candidate_commit.to_owned(),
        })?;

        let outcome = (|| -> Result<MergeOutcome, MergeTrainError> {
            let mut combined_checks = contract.checks.clone();
            combined_checks.extend(integration_checks.iter().cloned());
            let checks_digest = content_digest(&combined_checks)
                .map_err(|e| MergeTrainError::Invalid(format!("checks digest: {e}")))?;

            for _cas_try in 0..MAX_CAS_RETRIES {
                let current_int_head = resolve_ref(&lane.repo_path, &int_ref)?;
                let (rebased_commit, rebased_tree) = match self.wt_mgr.rebase_onto(
                    &verify_lane,
                    &current_int_head,
                    &lane.base_commit,
                    candidate_commit,
                )? {
                    RebaseOutcome::Rebased { commit, tree } => (commit, tree),
                    RebaseOutcome::Conflict { paths } => {
                        let _ = store.harness(HarnessCommandEnvelope {
                            command_id: format!("mq-conflict-{}", attempt_id.as_str()),
                            observed_utc: Utc::now().to_rfc3339(),
                            command: HarnessCommand::UpdateMergeEntry {
                                entry_id: entry_id.clone(),
                                state: "conflict".into(),
                            },
                        });
                        return Ok(MergeOutcome::Conflict { paths });
                    }
                };

                // Reuse cached parallel pre-check ONLY when integration head did not advance
                // beyond `lane.base_commit` and there are no extra integration checks.
                let cached = if current_int_head == lane.base_commit
                    && rebased_commit == candidate_commit
                    && integration_checks.is_empty()
                {
                    self.precheck_cache.lock().ok().and_then(|c| {
                        c.get(&(candidate_commit.to_owned(), checks_digest.clone()))
                            .cloned()
                    })
                } else {
                    None
                };

                let verified = verify_candidate_in_clean_lane(
                    store,
                    ledger,
                    &verify_lane.worktree_path,
                    order_id,
                    contract,
                    attempt_id,
                    &rebased_commit,
                    &rebased_tree,
                    changed_paths,
                    &combined_checks,
                    check_config,
                    cached,
                    reviewer,
                )?;

                if !verified.verdict.accepted {
                    // Record authoritative rejection through Store::execute_lifecycle.
                    commit_lifecycle_decision(
                        store,
                        verifier_seq,
                        order_id,
                        &contract.task_id,
                        attempt_id,
                        candidate_ref,
                        verified.evidence,
                        false,
                    )?;
                    let _ = store.harness(HarnessCommandEnvelope {
                        command_id: format!("mq-rejected-{}", attempt_id.as_str()),
                        observed_utc: Utc::now().to_rfc3339(),
                        command: HarnessCommand::UpdateMergeEntry {
                            entry_id: entry_id.clone(),
                            state: "rejected".into(),
                        },
                    });
                    return Ok(MergeOutcome::Rejected {
                        verdict: verified.verdict,
                    });
                }

                // CAS advance integration branch from `current_int_head` -> `rebased_commit`.
                match self.wt_mgr.advance_ref(
                    &lane.repo_path,
                    &int_ref,
                    &rebased_commit,
                    &current_int_head,
                ) {
                    Ok(()) => {
                        commit_lifecycle_decision(
                            store,
                            verifier_seq,
                            order_id,
                            &contract.task_id,
                            attempt_id,
                            candidate_ref,
                            verified.evidence,
                            true,
                        )?;
                        let _ = store.harness(HarnessCommandEnvelope {
                            command_id: format!("mq-merged-{}", attempt_id.as_str()),
                            observed_utc: Utc::now().to_rfc3339(),
                            command: HarnessCommand::UpdateMergeEntry {
                                entry_id: entry_id.clone(),
                                state: "merged".into(),
                            },
                        });
                        let retired_cleanly = if retire_on_merge {
                            matches!(self.wt_mgr.retire(lane, &[], &[])?, RetireOutcome::Retired)
                        } else {
                            false
                        };
                        return Ok(MergeOutcome::Merged {
                            rebased_commit,
                            rebased_tree,
                            verdict: verified.verdict,
                            retired_cleanly,
                        });
                    }
                    Err(WorktreeError::CasRefConflict { .. }) => {
                        // Integration head moved concurrently; retry rebase & verify from latest H!
                        continue;
                    }
                    Err(other) => return Err(MergeTrainError::Worktree(other)),
                }
            }

            Err(MergeTrainError::Invalid(format!(
                "CAS ref advance for {int_ref} failed after {MAX_CAS_RETRIES} retries"
            )))
        })();

        // Always retire temporary verify lane cleanly.
        let _ = self.wt_mgr.retire(&verify_lane, &[], &[]);
        outcome
    }
}

#[allow(clippy::too_many_arguments)]
fn commit_lifecycle_decision(
    store: &Store,
    verifier_seq: &mut u64,
    order_id: &str,
    task_id: &admiralty_core::TaskId,
    attempt_id: &AttemptId,
    candidate_ref: &str,
    evidence: admiralty_core::CandidateDecisionEvidence,
    accepted: bool,
) -> Result<(), MergeTrainError> {
    let snap = store.snapshot()?;
    let task_view =
        snap.projection.tasks.get(task_id).ok_or_else(|| {
            MergeTrainError::Invalid(format!("task {task_id} missing from store"))
        })?;
    let expected_task_digest = content_digest(task_view)
        .map_err(|e| MergeTrainError::Invalid(format!("task digest: {e}")))?;

    *verifier_seq += 1;
    let source = SourceIdentity {
        producer_id: HARNESS_VERIFIER_PRODUCER.into(),
        incarnation: format!("order-{order_id}"),
        sequence: verifier_seq.to_string(),
    };
    let command = LifecycleCommand {
        protocol_version: 2,
        task_id: task_id.clone(),
        expected_task_digest,
        actor: PrincipalId::new(HARNESS_VERIFIER_PRODUCER)
            .map_err(|e| MergeTrainError::Invalid(e.to_string()))?,
        action: LifecycleAction::DecideCandidate {
            attempt_id: attempt_id.clone(),
            candidate_ref: candidate_ref.to_owned(),
            evidence,
            accepted,
        },
    };
    store.execute_lifecycle(source, command, Utc::now().to_rfc3339(), None)?;
    Ok(())
}

fn resolve_ref(repo_path: &Path, ref_name: &str) -> Result<String, MergeTrainError> {
    let git_bin = [
        "/usr/bin/git",
        "/bin/git",
        "/usr/local/bin/git",
        "/opt/homebrew/bin/git",
    ]
    .into_iter()
    .find(|p| Path::new(p).is_file())
    .ok_or(MergeTrainError::Worktree(WorktreeError::GitNotFound))?;
    let out = Command::new(git_bin)
        .args(["rev-parse", "--verify", ref_name])
        .current_dir(repo_path)
        .stdin(Stdio::null())
        .output()
        .map_err(WorktreeError::Io)?;
    if !out.status.success() {
        return Err(MergeTrainError::Worktree(WorktreeError::GitFailed {
            args: format!("rev-parse --verify {ref_name}"),
            detail: String::from_utf8_lossy(&out.stderr).trim().to_owned(),
        }));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}
