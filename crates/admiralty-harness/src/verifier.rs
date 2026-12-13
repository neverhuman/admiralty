//! Pure-Rust scope sealing, independent clean-worktree verification, and
//! optional cross-provider read-only diff review (**I4**, **I5**).

use crate::{
    authority::{DecisionLedger, HARNESS_VERIFIER_PRODUCER},
    briefs::render_reviewer_brief,
    executor::{
        ExecError, Executor, LocalExecutor, StartRunRequest, reserve_role_spend, settle_role_spend,
    },
};
use admiralty_core::{
    AttemptId, CandidateDecisionEvidence, CheckSpec, PrincipalId, TaskContract, content_digest,
    harness::{
        HARNESS_SCHEMA_VERSION, HarnessAttemptVerdict, HarnessRejectReason, HarnessRole,
        normalize_rel_path, paths_overlap,
    },
};
use admiralty_runtime::{
    contract_checks::{
        CheckRunConfig, ContractCheckError, ContractCheckOutcome, run_contract_checks,
    },
    models::ModelSpec,
    providers::adapter::{PermissionProfile, ProbeReport, SessionMode},
    workspace::worktree::{ManagedLane, WorktreeError, WorktreeManager},
};
use admiralty_store::{
    Store, StoreError,
    harness::{HarnessCommand, HarnessCommandEnvelope, HarnessQuery, HarnessQueryResult},
};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    path::Path,
    process::{Command, Stdio},
    sync::Arc,
    time::Duration,
};
use thiserror::Error;

pub const REVIEW_OUTPUT_REL_PATH: &str = ".admiralty/out/review.json";

#[derive(Debug, Error)]
pub enum VerifyError {
    #[error("worktree error during verification: {0}")]
    Worktree(#[from] WorktreeError),
    #[error("check runner error during verification: {0}")]
    Check(#[from] ContractCheckError),
    #[error("store error during verification: {0}")]
    Store(#[from] StoreError),
    #[error("reviewer execution error: {0}")]
    Exec(#[from] ExecError),
    #[error("invalid verification state: {0}")]
    Invalid(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SealOutcome {
    Sealed {
        head_commit: String,
        tree_oid: String,
        changed_paths: Vec<String>,
        committed_snapshot: bool,
    },
    NoChanges,
    ScopeViolation {
        head_commit: String,
        changed_paths: Vec<String>,
        offending_paths: Vec<String>,
    },
}

/// Checks whether a repo-relative file path falls strictly within an owned path
/// (exact match or nested beneath an owned directory prefix).
pub fn path_within_owned(changed_path: &str, owned: &str) -> bool {
    let c = normalize_rel_path(changed_path);
    let o = normalize_rel_path(owned);
    if o.is_empty() || o == "." {
        return true;
    }
    c == o || c.starts_with(&format!("{o}/"))
}

/// Snapshots any uncommitted changes with `Agent-Task` / `Agent-Model` /
/// `Agent-Session` trailers, checks `NoChanges`, and verifies every changed path
/// lies strictly inside `owned_paths` and outside `forbidden_paths` and
/// `protected_paths` (**I5**).
pub fn seal_and_check_scope(
    wt_mgr: &WorktreeManager,
    lane: &ManagedLane,
    contract: &TaskContract,
    protected_paths: &[String],
    model_name: &str,
    session_id: &str,
    snapshot_exclude: &[String],
) -> Result<SealOutcome, VerifyError> {
    let mut trailers = vec![
        ("Agent-Task".into(), contract.task_id.to_string()),
        ("Agent-Model".into(), model_name.to_owned()),
        ("Agent-Session".into(), session_id.to_owned()),
    ];
    if let Some((order_id, _)) = contract.task_id.as_str().split_once('.')
        && !order_id.is_empty()
    {
        trailers.push(("Admiralty-Order".into(), order_id.to_owned()));
    }
    let snap = wt_mgr.snapshot(
        lane,
        &format!("harness({}): seal candidate work", contract.task_id),
        &trailers,
        snapshot_exclude,
    )?;

    if snap.head_commit == lane.base_commit {
        return Ok(SealOutcome::NoChanges);
    }

    let changed = wt_mgr.changed_paths(lane, &lane.base_commit, &snap.head_commit)?;
    if changed.is_empty() {
        return Ok(SealOutcome::NoChanges);
    }

    let mut changed_paths = Vec::with_capacity(changed.len());
    let mut offending_paths = Vec::new();
    for entry in changed {
        let p = normalize_rel_path(&entry.path);
        let in_owned = contract
            .owned_paths
            .iter()
            .any(|owned| path_within_owned(&p, owned));
        let in_forbidden = contract
            .forbidden_paths
            .iter()
            .any(|forbid| paths_overlap(&p, forbid));
        let in_protected = protected_paths.iter().any(|prot| paths_overlap(&p, prot));
        if !in_owned || in_forbidden || in_protected {
            offending_paths.push(p.clone());
        }
        changed_paths.push(p);
    }

    if !offending_paths.is_empty() {
        return Ok(SealOutcome::ScopeViolation {
            head_commit: snap.head_commit,
            changed_paths,
            offending_paths,
        });
    }

    Ok(SealOutcome::Sealed {
        head_commit: snap.head_commit,
        tree_oid: snap.tree_oid,
        changed_paths,
        committed_snapshot: snap.committed_snapshot,
    })
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReviewFinding {
    pub severity: String,
    pub path: Option<String>,
    pub detail: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ReviewVerdict {
    pub verdict: String,
    pub summary: String,
    #[serde(default)]
    pub findings: Vec<ReviewFinding>,
}

pub struct ReviewerRunConfig<'a> {
    pub executor: &'a LocalExecutor,
    pub model: &'a ModelSpec,
    pub effort: &'a str,
    pub probe: &'a ProbeReport,
    pub project_env: BTreeMap<String, String>,
    pub deadline: Duration,
}

#[derive(Clone, Debug)]
pub struct VerifiedCandidate {
    pub verdict: HarnessAttemptVerdict,
    pub evidence: CandidateDecisionEvidence,
}

/// Runs independent verification checks at an exact commit in a clean detached
/// verify worktree, optionally runs a cross-provider read-only reviewer,
/// persists the verdict in SQLite + `DecisionLedger`, and returns the bound
/// [`CandidateDecisionEvidence`] required by `Store::execute_lifecycle`.
#[allow(clippy::too_many_arguments)]
pub fn verify_candidate_in_clean_lane(
    store: &Store,
    ledger: &Arc<DecisionLedger>,
    verify_lane_path: &Path,
    order_id: &str,
    contract: &TaskContract,
    attempt_id: &AttemptId,
    candidate_commit: &str,
    candidate_tree: &str,
    changed_paths: &[String],
    checks: &[CheckSpec],
    check_config: &CheckRunConfig,
    prechecked: Option<ContractCheckOutcome>,
    reviewer: Option<&ReviewerRunConfig<'_>>,
) -> Result<VerifiedCandidate, VerifyError> {
    let outcome = match prechecked {
        Some(cached) => cached,
        None => run_contract_checks(verify_lane_path, checks, check_config)?,
    };

    let mut accepted = outcome.all_passed && !outcome.tree_mutated;
    let mut reject_reason = if !accepted {
        Some(HarnessRejectReason::CheckFailed)
    } else {
        None
    };
    let mut summary = if outcome.tree_mutated {
        "verification rejected: check mutated git tree or HEAD".to_owned()
    } else if accepted {
        format!("all {} verification checks passed", outcome.results.len())
    } else {
        let failed: Vec<&str> = outcome
            .results
            .iter()
            .filter(|r| !r.passed)
            .map(|r| r.check_id.as_str())
            .collect();
        format!("verification checks failed: {}", failed.join(", "))
    };

    if accepted && let Some(rev_cfg) = reviewer {
        let HarnessQueryResult::Order(Some(order)) =
            store.harness_query(HarnessQuery::GetOrder {
                order_id: order_id.to_owned(),
            })?
        else {
            return Err(VerifyError::Invalid(format!(
                "unknown order `{order_id}` for reviewer budget check"
            )));
        };
        let run_id = format!(
            "review-{}-{}",
            attempt_id.as_str(),
            &candidate_commit[..8.min(candidate_commit.len())]
        );
        let ceiling = reserve_role_spend(
            store,
            &order,
            HarnessRole::Reviewer,
            &run_id,
            rev_cfg.model,
            rev_cfg.probe,
            Some(attempt_id),
            &Utc::now().to_rfc3339(),
        )
        .map_err(VerifyError::Invalid)?;

        let diff_text = git_show_diff(verify_lane_path, candidate_commit);
        let brief = render_reviewer_brief(contract, &diff_text);
        let review_file = verify_lane_path.join(REVIEW_OUTPUT_REL_PATH);
        let _ = fs::remove_file(&review_file);
        let _handle = rev_cfg.executor.start(StartRunRequest {
            run_id: run_id.clone(),
            role: HarnessRole::Reviewer,
            model: rev_cfg.model.clone(),
            effort: rev_cfg.effort.to_owned(),
            lane_root: verify_lane_path.to_path_buf(),
            cwd: verify_lane_path.to_path_buf(),
            brief_rel_path: ".admiralty/brief.md".into(),
            brief_markdown: brief.markdown,
            permissions: PermissionProfile::ReadOnly,
            allow_bypass: false,
            allow_unknown_dialect: true,
            session: SessionMode::Fresh,
            probe: rev_cfg.probe.clone(),
            output_schema_path: None,
            max_turns: Some(10),
            max_budget_microusd: Some(ceiling),
            mcp_config: None,
            extra_read_dirs: Vec::new(),
            project_env: rev_cfg.project_env.clone(),
            auth_env_passthrough: Vec::new(),
            deadline_override: Some(rev_cfg.deadline),
            stall_timeout_override: Some(Duration::from_secs(120)),
        })?;
        let exit = rev_cfg
            .executor
            .wait_for_exit(&run_id, rev_cfg.deadline + Duration::from_secs(5))?;
        settle_role_spend(
            store,
            &run_id,
            &rev_cfg.model.provider,
            &exit.usage,
            &Utc::now().to_rfc3339(),
        )?;
        if let Ok(raw) = fs::read_to_string(&review_file)
            && let Ok(rv) = serde_json::from_str::<ReviewVerdict>(&raw)
            && rv.verdict == "request_changes"
        {
            accepted = false;
            reject_reason = Some(HarnessRejectReason::CheckFailed);
            let details: Vec<String> = rv
                .findings
                .iter()
                .map(|f| format!("[{}] {}", f.severity, f.detail))
                .collect();
            summary = format!(
                "reviewer requested changes: {} ({})",
                rv.summary,
                details.join("; ")
            );
        }
    }

    let now = Utc::now().to_rfc3339();
    let verdict_id = format!("verdict-{}", attempt_id.as_str());
    let verdict = HarnessAttemptVerdict {
        schema_version: HARNESS_SCHEMA_VERSION,
        verdict_id,
        order_id: order_id.to_owned(),
        task_id: contract.task_id.clone(),
        attempt_id: attempt_id.clone(),
        candidate_commit: candidate_commit.to_owned(),
        accepted,
        reject_reason,
        checks: outcome.results,
        changed_paths: changed_paths.to_vec(),
        out_of_scope_paths: Vec::new(),
        tree_mutated_by_check: outcome.tree_mutated,
        summary,
        decided_utc: now.clone(),
    };
    verdict
        .validate()
        .map_err(|e| VerifyError::Invalid(format!("verdict validation failed: {e}")))?;

    // Persist durably in SQLite AND update DecisionLedger BEFORE calling execute_lifecycle!
    store.harness(HarnessCommandEnvelope {
        command_id: format!("record-verdict-{}", attempt_id.as_str()),
        observed_utc: now,
        command: HarnessCommand::RecordVerdict {
            verdict: verdict.clone(),
        },
    })?;
    ledger.record(verdict.clone());

    let contract_digest = content_digest(contract)
        .map_err(|e| VerifyError::Invalid(format!("contract digest: {e}")))?;
    let receipt_digest = content_digest(&verdict)
        .map_err(|e| VerifyError::Invalid(format!("receipt digest: {e}")))?;
    let custody_digest = content_digest(&(candidate_commit, candidate_tree, changed_paths))
        .map_err(|e| VerifyError::Invalid(format!("custody digest: {e}")))?;
    let closure_digest = content_digest(&(
        attempt_id.as_str(),
        candidate_commit,
        accepted,
        &receipt_digest,
    ))
    .map_err(|e| VerifyError::Invalid(format!("closure digest: {e}")))?;
    let policy_digest = outcome.environment_digest;

    let evidence = CandidateDecisionEvidence {
        contract_digest,
        verification_policy_digest: policy_digest,
        receipt_digest,
        custody_digest,
        closure_digest,
        source_commit_sha: candidate_commit.to_owned(),
        source_tree_sha: candidate_tree.to_owned(),
        verifier: PrincipalId::new(HARNESS_VERIFIER_PRODUCER)
            .map_err(|e| VerifyError::Invalid(e.to_string()))?,
    };

    Ok(VerifiedCandidate { verdict, evidence })
}

/// Records a non-check rejection verdict (e.g. `ScopeViolation`, `NoChanges`) in
/// SQLite + `DecisionLedger` for auditability and retry brief feedback.
#[allow(clippy::too_many_arguments)]
pub fn record_rejection_verdict(
    store: &Store,
    ledger: &Arc<DecisionLedger>,
    order_id: &str,
    contract: &TaskContract,
    attempt_id: &AttemptId,
    candidate_commit: &str,
    reason: HarnessRejectReason,
    changed_paths: Vec<String>,
    out_of_scope_paths: Vec<String>,
    summary: String,
) -> Result<HarnessAttemptVerdict, VerifyError> {
    let now = Utc::now().to_rfc3339();
    let verdict = HarnessAttemptVerdict {
        schema_version: HARNESS_SCHEMA_VERSION,
        verdict_id: format!("verdict-{}", attempt_id.as_str()),
        order_id: order_id.to_owned(),
        task_id: contract.task_id.clone(),
        attempt_id: attempt_id.clone(),
        candidate_commit: candidate_commit.to_owned(),
        accepted: false,
        reject_reason: Some(reason),
        checks: Vec::new(),
        changed_paths,
        out_of_scope_paths,
        tree_mutated_by_check: false,
        summary,
        decided_utc: now.clone(),
    };
    verdict
        .validate()
        .map_err(|e| VerifyError::Invalid(format!("rejection verdict validation: {e}")))?;
    store.harness(HarnessCommandEnvelope {
        command_id: format!("record-verdict-{}", attempt_id.as_str()),
        observed_utc: now,
        command: HarnessCommand::RecordVerdict {
            verdict: verdict.clone(),
        },
    })?;
    ledger.record(verdict.clone());
    Ok(verdict)
}

fn git_show_diff(cwd: &Path, commit: &str) -> String {
    let git_bin = [
        "/usr/bin/git",
        "/bin/git",
        "/usr/local/bin/git",
        "/opt/homebrew/bin/git",
    ]
    .into_iter()
    .find(|p| Path::new(p).is_file())
    .unwrap_or("/usr/bin/git");
    Command::new(git_bin)
        .args(["show", "--stat", "--patch", commit])
        .current_dir(cwd)
        .stdin(Stdio::null())
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default()
}
