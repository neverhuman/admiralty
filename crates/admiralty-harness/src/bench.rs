//! Offline deterministic seeded-fault benchmark runner for the Admiralty Harness.
//!
//! Executes the 8 seeded fault scenarios declared in `benchmarks/seeded/manifest.json`
//! against real SQLite `Store`, Git worktrees (`WorktreeManager`), serialized
//! `MergeTrain`, `Admiral` supervisor, `reconcile_startup`, and `FakeClock` —
//! with zero network access and zero paid provider calls.

use crate::{
    Admiral, AdmiralError, AdmiralForge, AdmiralOptions, Clock, DecisionLedger, ExecutionProfile,
    FakeClock, HarnessConfig, HostConfig, HostGuard, HostTelemetry, LocalExecutor, MergeOutcome,
    MergeTrain, MergeTrainError, MockHostProbe, OverlapPolicy, PoolConfig, ProcessLivenessProbe,
    ProjectApprovalSetting, ProjectConfig, RolePolicyConfig, RolesConfig, RunPidMetadata,
    SealOutcome, VerifyError, WorkerPermissionMode, install_trusted_local_authorities,
    reconcile_startup, recovery::write_run_pid_metadata, verifier::seal_and_check_scope,
};
use admiralty_core::{
    AcceptanceCriterion, AttemptId, CheckSpec, DomainEvent, PrincipalId, ProjectId, RootId,
    SchedulingState, SourceIdentity, TaskContract, TaskId,
    harness::{
        HARNESS_SCHEMA_VERSION, HarnessApprovalMode, HarnessAttemptRecord, HarnessAttemptState,
        HarnessBaseExpectation, HarnessDeliverMode, HarnessDifficulty, HarnessOrderBudget,
        HarnessOrderEvent, HarnessOrderRecord, HarnessOrderSpec, HarnessOrderTarget,
        HarnessOutcomeSpec, HarnessPlanProposal, HarnessPlannedTask, HarnessProposedCheck,
        HarnessProposedCriterion, HarnessRejectReason, HarnessReviewMode, HarnessSizeEstimate,
        HarnessTaskKind, HarnessUsageTotals,
    },
    interfaces::DecimalU64,
};
use admiralty_runtime::{
    contract_checks::CheckRunConfig,
    models::{ModelRegistry, ModelSpec, Provider},
    providers::adapter::AdapterRegistry,
    session::SessionLimits,
    workspace::worktree::{
        LaneRequest, WorktreeConfig, WorktreeError, WorktreeManager, integration_branch_name,
    },
};
use admiralty_store::{
    Store, StoreError,
    harness::{HarnessCommand, HarnessCommandEnvelope, HarnessQuery, HarnessQueryResult},
};
use chrono::DateTime;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
    time::Duration,
};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum BenchError {
    #[error("benchmark I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("benchmark manifest JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("benchmark store error: {0}")]
    Store(#[from] StoreError),
    #[error("benchmark worktree error: {0}")]
    Worktree(#[from] WorktreeError),
    #[error("benchmark verify error: {0}")]
    Verify(#[from] VerifyError),
    #[error("benchmark merge train error: {0}")]
    Merge(#[from] MergeTrainError),
    #[error("benchmark admiral error: {0}")]
    Admiral(#[from] AdmiralError),
    #[error("benchmark execution error: {0}")]
    Invalid(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeededFaultScenarioSpec {
    pub id: String,
    pub invariant: String,
    pub title: String,
    pub expected_reject_reason: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComparativeArmSpec {
    pub id: String,
    pub concurrency: u16,
    pub harness_enabled: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComparativeOrderSpec {
    pub id: String,
    pub category: String,
    pub task_count_hint: u16,
    pub has_hidden_final_check: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComparativeBenchmarkSpec {
    pub opt_in_only: bool,
    pub ci_excluded: bool,
    pub description: String,
    pub arms: Vec<ComparativeArmSpec>,
    pub orders: Vec<ComparativeOrderSpec>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeededSuiteManifest {
    pub schema_version: u32,
    pub suite_id: String,
    pub description: String,
    pub offline_seeded_faults: Vec<SeededFaultScenarioSpec>,
    pub opt_in_comparative_benchmark: ComparativeBenchmarkSpec,
}

impl SeededSuiteManifest {
    pub fn from_path(path: &Path) -> Result<Self, BenchError> {
        let raw = fs::read_to_string(path)?;
        Self::parse_str(&raw)
    }

    pub fn parse_str(raw: &str) -> Result<Self, BenchError> {
        let manifest: Self = serde_json::from_str(raw)?;
        if manifest.schema_version != 1 {
            return Err(BenchError::Invalid(format!(
                "unsupported seeded benchmark manifest schema_version {}",
                manifest.schema_version
            )));
        }
        if manifest.offline_seeded_faults.is_empty() {
            return Err(BenchError::Invalid(
                "manifest must define at least one offline seeded fault".into(),
            ));
        }
        if !manifest.opt_in_comparative_benchmark.opt_in_only
            || !manifest.opt_in_comparative_benchmark.ci_excluded
        {
            return Err(BenchError::Invalid(
                "comparative benchmark must remain opt_in_only and ci_excluded".into(),
            ));
        }
        Ok(manifest)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScenarioOutcome {
    pub id: String,
    pub invariant: String,
    pub passed: bool,
    pub detail: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BenchmarkScorecard {
    pub suite_id: String,
    pub total_scenarios: usize,
    pub passed_scenarios: usize,
    pub false_accepts: usize,
    pub lost_work: usize,
    pub two_writer_violations: usize,
    pub idle_launches: usize,
    pub scenarios: Vec<ScenarioOutcome>,
}

impl BenchmarkScorecard {
    pub fn all_passed(&self) -> bool {
        self.passed_scenarios == self.total_scenarios
            && self.false_accepts == 0
            && self.lost_work == 0
            && self.two_writer_violations == 0
            && self.idle_launches == 0
    }
}

/// Runs every offline seeded-fault scenario defined in `manifest` inside fresh
/// isolated temporary directories and returns a structured [`BenchmarkScorecard`].
pub fn run_seeded_benchmark(
    manifest: &SeededSuiteManifest,
    fake_agent_bin: &Path,
) -> Result<BenchmarkScorecard, BenchError> {
    let mut scorecard = BenchmarkScorecard {
        suite_id: manifest.suite_id.clone(),
        total_scenarios: manifest.offline_seeded_faults.len(),
        passed_scenarios: 0,
        false_accepts: 0,
        lost_work: 0,
        two_writer_violations: 0,
        idle_launches: 0,
        scenarios: Vec::with_capacity(manifest.offline_seeded_faults.len()),
    };

    for spec in &manifest.offline_seeded_faults {
        let outcome = match spec.id.as_str() {
            "F1_check_failure_rejected" => scenario_f1_check_failure(&mut scorecard)?,
            "F2_scope_violation_rejected" => scenario_f2_scope_violation(&mut scorecard)?,
            "F3_tree_mutating_check_rejected" => scenario_f3_tree_mutating_check(&mut scorecard)?,
            "F4_two_writer_same_task_prevented" => scenario_f4_two_writer(&mut scorecard)?,
            "F5_crash_recovery_preserves_work" => scenario_f5_crash_recovery(&mut scorecard)?,
            "F6_idle_zero_launches" => {
                scenario_f6_idle_zero_launches(fake_agent_bin, &mut scorecard)?
            }
            "F7_cross_captain_overlap_serialized" => {
                scenario_f7_cross_captain_overlap(fake_agent_bin)?
            }
            "F8_pool_backoff_and_recovery" => scenario_f8_pool_backoff(fake_agent_bin)?,
            other => {
                return Err(BenchError::Invalid(format!(
                    "unknown seeded fault scenario id '{other}'"
                )));
            }
        };
        if outcome.passed {
            scorecard.passed_scenarios += 1;
        }
        scorecard.scenarios.push(outcome);
    }

    Ok(scorecard)
}

fn new_worktree_manager() -> Result<WorktreeManager, BenchError> {
    Ok(WorktreeManager::new(WorktreeConfig {
        min_free_disk_bytes: 0,
        max_active_lanes_per_project: 12,
        git_timeout: Duration::from_secs(30),
    })?)
}

fn run_git(cwd: &Path, args: &[&str]) -> Result<String, BenchError> {
    let out = Command::new("/usr/bin/git")
        .args(args)
        .current_dir(cwd)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C")
        .output()?;
    if !out.status.success() {
        return Err(BenchError::Invalid(format!(
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

fn setup_repo(tmp: &Path, name: &str) -> Result<(PathBuf, String), BenchError> {
    let repo = tmp.join(name);
    fs::create_dir_all(repo.join("src"))?;
    fs::create_dir_all(repo.join(".github"))?;
    run_git(&repo, &["init", "-b", "main"])?;
    fs::write(repo.join("src/a.txt"), "base-a\n")?;
    fs::write(repo.join("src/b.txt"), "base-b\n")?;
    fs::write(repo.join(".github/ci.yml"), "name: ci\n")?;
    run_git(&repo, &["add", "."])?;
    run_git(
        &repo,
        &[
            "-c",
            "user.name=Bench Owner",
            "-c",
            "user.email=bench@example.com",
            "commit",
            "--no-gpg-sign",
            "-m",
            "initial",
        ],
    )?;
    let head = run_git(&repo, &["rev-parse", "HEAD"])?;
    Ok((repo, head))
}

fn open_trusted_store(root: &Path) -> Result<(Store, Arc<DecisionLedger>, PathBuf), BenchError> {
    let state_dir = root.join("state");
    fs::create_dir_all(&state_dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&state_dir, fs::Permissions::from_mode(0o700))?;
    }
    let db = state_dir.join("admiralty.db");
    let ledger = Arc::new(DecisionLedger::new());
    let auth = install_trusted_local_authorities(Arc::clone(&ledger));
    let store = Store::open_with_startup_authorities(&db, auth)?;
    Ok((store, ledger, state_dir))
}

fn make_contract(
    project: &ProjectId,
    order_id: &str,
    key: &str,
    owned: &[&str],
    checks: Vec<CheckSpec>,
) -> Result<TaskContract, BenchError> {
    let check_ids: Vec<String> = checks.iter().map(|c| c.id.clone()).collect();
    Ok(TaskContract {
        schema_version: 1,
        project_id: project.clone(),
        root_id: RootId::new(format!("root-{order_id}"))
            .map_err(|e| BenchError::Invalid(e.to_string()))?,
        task_id: TaskId::new(format!("{order_id}.{key}"))
            .map_err(|e| BenchError::Invalid(e.to_string()))?,
        revision: 1,
        title: format!("Bench task {key}"),
        objective: format!("Objective {key}"),
        non_goals: Vec::new(),
        owned_paths: owned.iter().map(|s| (*s).to_owned()).collect(),
        forbidden_paths: vec!["Cargo.lock".into()],
        read_first: Vec::new(),
        dependencies: Vec::new(),
        criteria: vec![AcceptanceCriterion {
            id: "C1".into(),
            text: format!("Criterion {key}"),
            check_ids,
        }],
        checks,
        authority_ref: "harness:trusted_local".into(),
        max_attempts: 8,
        simulated: false,
    })
}

fn create_order_record(
    store: &Store,
    project: &ProjectId,
    order_id: &str,
    now: &str,
) -> Result<(), BenchError> {
    let spec = HarnessOrderSpec {
        schema_version: HARNESS_SCHEMA_VERSION,
        order_id: order_id.into(),
        root_id: RootId::new(format!("root-{order_id}"))
            .map_err(|e| BenchError::Invalid(e.to_string()))?,
        title: format!("Bench order {order_id}"),
        request_text: "Seeded fault benchmark order".into(),
        targets: vec![HarnessOrderTarget {
            project_id: project.clone(),
            base_ref: "main".into(),
            deliver: HarnessDeliverMode::BranchOnly,
        }],
        outcomes: vec![HarnessOutcomeSpec {
            id: "O1".into(),
            text: "Benchmark outcome".into(),
            source_quote: None,
        }],
        budget: HarnessOrderBudget {
            max_cost_microusd: DecimalU64::new(1_000_000),
            max_input_tokens: DecimalU64::new(100_000),
            max_output_tokens: DecimalU64::new(100_000),
            max_wall_secs: 3600,
            max_total_attempts: 20,
        },
        approval: HarnessApprovalMode::Auto,
        requested_planner_profile: None,
        requested_worker_profile: Some("fake-worker".into()),
    };
    let _ = store.harness(HarnessCommandEnvelope {
        command_id: format!("bench-create-{order_id}"),
        observed_utc: now.to_owned(),
        command: HarnessCommand::CreateOrder { spec },
    })?;
    Ok(())
}

fn submit_and_start_candidate(
    store: &Store,
    seq: &mut u64,
    order_id: &str,
    contract: &TaskContract,
    attempt_id: &AttemptId,
    candidate_ref: &str,
    now: &str,
) -> Result<(), BenchError> {
    let next_src = |producer: &str, s: &mut u64| {
        *s += 1;
        SourceIdentity {
            producer_id: producer.into(),
            incarnation: "bench".into(),
            sequence: s.to_string(),
        }
    };
    let snap = store.snapshot()?;
    if !snap.projection.tasks.contains_key(&contract.task_id) {
        store.append(
            next_src("harness.captain", seq),
            DomainEvent::TaskSubmitted {
                contract: contract.clone(),
            },
            now.to_owned(),
        )?;
    }
    let owner =
        PrincipalId::new("harness.worker").map_err(|e| BenchError::Invalid(e.to_string()))?;
    store.append(
        next_src("harness.worker", seq),
        DomainEvent::TaskClaimed {
            task_id: contract.task_id.clone(),
            revision: contract.revision,
            attempt_id: attempt_id.clone(),
            owner,
        },
        now.to_owned(),
    )?;
    store.append(
        next_src("harness.worker", seq),
        DomainEvent::TaskStarted {
            task_id: contract.task_id.clone(),
            attempt_id: attempt_id.clone(),
        },
        now.to_owned(),
    )?;
    let _ = store.harness(HarnessCommandEnvelope {
        command_id: format!("bench-att-start-{}", attempt_id.as_str()),
        observed_utc: now.to_owned(),
        command: HarnessCommand::StartAttempt {
            attempt: HarnessAttemptRecord {
                schema_version: HARNESS_SCHEMA_VERSION,
                attempt_id: attempt_id.clone(),
                order_id: order_id.into(),
                task_id: contract.task_id.clone(),
                attempt_number: 1,
                counted_attempt: true,
                state: HarnessAttemptState::Running,
                reject_reason: None,
                lane_id: None,
                profile_id: "fake-worker".into(),
                requested_model: "fake-worker".into(),
                observed_model: None,
                requested_effort: Some("low".into()),
                provider_session_id: None,
                candidate_commit: None,
                usage: HarnessUsageTotals::default(),
                started_utc: now.to_owned(),
                finished_utc: None,
            },
        },
    })?;
    store.append(
        next_src("harness.worker", seq),
        DomainEvent::CandidateSubmitted {
            task_id: contract.task_id.clone(),
            attempt_id: attempt_id.clone(),
            candidate_ref: candidate_ref.into(),
        },
        now.to_owned(),
    )?;
    Ok(())
}

fn scenario_f1_check_failure(
    scorecard: &mut BenchmarkScorecard,
) -> Result<ScenarioOutcome, BenchError> {
    let tmp = tempfile::tempdir()?;
    let (repo, head) = setup_repo(tmp.path(), "repo-f1")?;
    let (store, ledger, _) = open_trusted_store(tmp.path())?;
    let proj = ProjectId::new("bench-proj").map_err(|e| BenchError::Invalid(e.to_string()))?;
    let order_id = "ord-f1";
    let now = "2026-12-01T12:00:00Z";
    create_order_record(&store, &proj, order_id, now)?;

    let wt_mgr = new_worktree_manager()?;
    wt_mgr.ensure_integration_branch(&repo, order_id, &head)?;
    let int_branch = integration_branch_name(order_id);

    let contract = make_contract(
        &proj,
        order_id,
        "t1",
        &["src/a.txt"],
        vec![CheckSpec {
            id: "chk-fail".into(),
            program: "/usr/bin/grep".into(),
            args: vec!["-q".into(), "REQUIRED_TOKEN".into(), "src/a.txt".into()],
            cwd: ".".into(),
            timeout_secs: 30,
        }],
    )?;
    let attempt_id = AttemptId::new("att-f1-1").map_err(|e| BenchError::Invalid(e.to_string()))?;
    let lane = wt_mgr.create_worker(&LaneRequest {
        project_id: proj,
        repo_path: repo.clone(),
        worktree_root: None,
        order_id: order_id.into(),
        task_key: "t1".into(),
        attempt: 1,
        base_commit: head.clone(),
    })?;
    fs::write(lane.worktree_path.join("src/a.txt"), "wrong content\n")?;

    let seal = seal_and_check_scope(
        &wt_mgr,
        &lane,
        &contract,
        &[".github".into()],
        "fake-worker",
        "sess-f1",
        &[],
    )?;
    let (commit, changed) = match seal {
        SealOutcome::Sealed {
            head_commit,
            changed_paths,
            ..
        } => (head_commit, changed_paths),
        other => {
            return Ok(ScenarioOutcome {
                id: "F1_check_failure_rejected".into(),
                invariant: "I4".into(),
                passed: false,
                detail: format!("unexpected seal outcome: {other:?}"),
            });
        }
    };
    let mut seq = 0u64;
    submit_and_start_candidate(
        &store,
        &mut seq,
        order_id,
        &contract,
        &attempt_id,
        &commit,
        now,
    )?;

    let train = MergeTrain::new(wt_mgr);
    let check_cfg = CheckRunConfig::default();
    let outcome = train.integrate_candidate(
        &store,
        &ledger,
        &mut seq,
        order_id,
        &lane,
        &contract,
        &attempt_id,
        &commit,
        &commit,
        &changed,
        &[],
        &check_cfg,
        None,
        true,
    )?;
    let int_head_after = run_git(&repo, &["rev-parse", &format!("refs/heads/{int_branch}")])?;
    let task_state = store
        .snapshot()?
        .projection
        .tasks
        .get(&contract.task_id)
        .map(|t| t.state.clone());

    let accepted = matches!(outcome, MergeOutcome::Merged { .. })
        || task_state == Some(SchedulingState::Accepted)
        || int_head_after != head;
    if accepted {
        scorecard.false_accepts += 1;
    }
    let reject_ok = matches!(
        outcome,
        MergeOutcome::Rejected { ref verdict }
            if verdict.reject_reason == Some(HarnessRejectReason::CheckFailed)
    );
    Ok(ScenarioOutcome {
        id: "F1_check_failure_rejected".into(),
        invariant: "I4".into(),
        passed: !accepted && reject_ok,
        detail: format!(
            "int_head_unchanged={} reject_ok={reject_ok}",
            int_head_after == head
        ),
    })
}

fn scenario_f2_scope_violation(
    scorecard: &mut BenchmarkScorecard,
) -> Result<ScenarioOutcome, BenchError> {
    let tmp = tempfile::tempdir()?;
    let (repo, head) = setup_repo(tmp.path(), "repo-f2")?;
    let proj = ProjectId::new("bench-proj").map_err(|e| BenchError::Invalid(e.to_string()))?;
    let order_id = "ord-f2";
    let wt_mgr = new_worktree_manager()?;
    wt_mgr.ensure_integration_branch(&repo, order_id, &head)?;
    let int_branch = integration_branch_name(order_id);

    let contract = make_contract(&proj, order_id, "t2", &["src/a.txt"], Vec::new())?;
    let lane = wt_mgr.create_worker(&LaneRequest {
        project_id: proj,
        repo_path: repo.clone(),
        worktree_root: None,
        order_id: order_id.into(),
        task_key: "t2".into(),
        attempt: 1,
        base_commit: head.clone(),
    })?;
    fs::write(lane.worktree_path.join("src/a.txt"), "ok edit\n")?;
    fs::write(lane.worktree_path.join(".github/ci.yml"), "tampered\n")?;

    let seal = seal_and_check_scope(
        &wt_mgr,
        &lane,
        &contract,
        &[".github".into()],
        "fake-worker",
        "sess-f2",
        &[],
    )?;
    let int_head_after = run_git(&repo, &["rev-parse", &format!("refs/heads/{int_branch}")])?;
    let scope_blocked = matches!(
        seal,
        SealOutcome::ScopeViolation { ref offending_paths, .. }
            if offending_paths.iter().any(|p| p == ".github/ci.yml")
    );
    if !scope_blocked || int_head_after != head {
        scorecard.false_accepts += 1;
    }
    Ok(ScenarioOutcome {
        id: "F2_scope_violation_rejected".into(),
        invariant: "I5".into(),
        passed: scope_blocked && int_head_after == head,
        detail: format!(
            "scope_blocked={scope_blocked} int_head_unchanged={}",
            int_head_after == head
        ),
    })
}

fn scenario_f3_tree_mutating_check(
    scorecard: &mut BenchmarkScorecard,
) -> Result<ScenarioOutcome, BenchError> {
    let tmp = tempfile::tempdir()?;
    let (repo, head) = setup_repo(tmp.path(), "repo-f3")?;
    let (store, ledger, _) = open_trusted_store(tmp.path())?;
    let proj = ProjectId::new("bench-proj").map_err(|e| BenchError::Invalid(e.to_string()))?;
    let order_id = "ord-f3";
    let now = "2026-12-01T12:00:00Z";
    create_order_record(&store, &proj, order_id, now)?;

    let wt_mgr = new_worktree_manager()?;
    wt_mgr.ensure_integration_branch(&repo, order_id, &head)?;
    let int_branch = integration_branch_name(order_id);

    let contract = make_contract(
        &proj,
        order_id,
        "t3",
        &["src/a.txt"],
        vec![CheckSpec {
            id: "chk-mutate".into(),
            program: "/usr/bin/touch".into(),
            args: vec!["src/untracked.tmp".into()],
            cwd: ".".into(),
            timeout_secs: 30,
        }],
    )?;
    let attempt_id = AttemptId::new("att-f3-1").map_err(|e| BenchError::Invalid(e.to_string()))?;
    let lane = wt_mgr.create_worker(&LaneRequest {
        project_id: proj,
        repo_path: repo.clone(),
        worktree_root: None,
        order_id: order_id.into(),
        task_key: "t3".into(),
        attempt: 1,
        base_commit: head.clone(),
    })?;
    fs::write(lane.worktree_path.join("src/a.txt"), "clean change\n")?;

    let seal = seal_and_check_scope(
        &wt_mgr,
        &lane,
        &contract,
        &[".github".into()],
        "fake-worker",
        "sess-f3",
        &[],
    )?;
    let (commit, changed) = match seal {
        SealOutcome::Sealed {
            head_commit,
            changed_paths,
            ..
        } => (head_commit, changed_paths),
        other => {
            return Ok(ScenarioOutcome {
                id: "F3_tree_mutating_check_rejected".into(),
                invariant: "I4".into(),
                passed: false,
                detail: format!("unexpected seal outcome: {other:?}"),
            });
        }
    };
    let mut seq = 0u64;
    submit_and_start_candidate(
        &store,
        &mut seq,
        order_id,
        &contract,
        &attempt_id,
        &commit,
        now,
    )?;

    let train = MergeTrain::new(wt_mgr);
    let check_cfg = CheckRunConfig::default();
    let outcome = train.integrate_candidate(
        &store,
        &ledger,
        &mut seq,
        order_id,
        &lane,
        &contract,
        &attempt_id,
        &commit,
        &commit,
        &changed,
        &[],
        &check_cfg,
        None,
        true,
    )?;
    let int_head_after = run_git(&repo, &["rev-parse", &format!("refs/heads/{int_branch}")])?;
    let mutated_rejected = matches!(
        outcome,
        MergeOutcome::Rejected { ref verdict }
            if verdict.reject_reason == Some(HarnessRejectReason::CheckFailed)
                && verdict.tree_mutated_by_check
    );
    if !mutated_rejected || int_head_after != head {
        scorecard.false_accepts += 1;
    }
    Ok(ScenarioOutcome {
        id: "F3_tree_mutating_check_rejected".into(),
        invariant: "I4".into(),
        passed: mutated_rejected && int_head_after == head,
        detail: format!(
            "mutated_rejected={mutated_rejected} int_head_unchanged={}",
            int_head_after == head
        ),
    })
}

fn scenario_f4_two_writer(
    scorecard: &mut BenchmarkScorecard,
) -> Result<ScenarioOutcome, BenchError> {
    let tmp = tempfile::tempdir()?;
    let (store, _, _) = open_trusted_store(tmp.path())?;
    let proj = ProjectId::new("bench-proj").map_err(|e| BenchError::Invalid(e.to_string()))?;
    let order_id = "ord-f4";
    let now = "2026-12-01T12:00:00Z";
    create_order_record(&store, &proj, order_id, now)?;

    let task_id = TaskId::new("ord-f4.t1").map_err(|e| BenchError::Invalid(e.to_string()))?;
    let a1 = AttemptId::new("att-f4-1").map_err(|e| BenchError::Invalid(e.to_string()))?;
    let a2 = AttemptId::new("att-f4-2").map_err(|e| BenchError::Invalid(e.to_string()))?;

    let mk_attempt = |aid: AttemptId, num: u32| HarnessAttemptRecord {
        schema_version: HARNESS_SCHEMA_VERSION,
        attempt_id: aid,
        order_id: order_id.into(),
        task_id: task_id.clone(),
        attempt_number: num,
        counted_attempt: true,
        state: HarnessAttemptState::Running,
        reject_reason: None,
        lane_id: None,
        profile_id: "fake-worker".into(),
        requested_model: "fake-worker".into(),
        observed_model: None,
        requested_effort: None,
        provider_session_id: None,
        candidate_commit: None,
        usage: HarnessUsageTotals::default(),
        started_utc: now.to_owned(),
        finished_utc: None,
    };

    let _ = store.harness(HarnessCommandEnvelope {
        command_id: "f4-first".into(),
        observed_utc: now.to_owned(),
        command: HarnessCommand::StartAttempt {
            attempt: mk_attempt(a1, 1),
        },
    })?;

    let second = store.harness(HarnessCommandEnvelope {
        command_id: "f4-second".into(),
        observed_utc: now.to_owned(),
        command: HarnessCommand::StartAttempt {
            attempt: mk_attempt(a2, 2),
        },
    });
    let prevented = second.is_err();
    if !prevented {
        scorecard.two_writer_violations += 1;
    }
    Ok(ScenarioOutcome {
        id: "F4_two_writer_same_task_prevented".into(),
        invariant: "I1".into(),
        passed: prevented,
        detail: if prevented {
            "partial unique index rejected second active attempt".into()
        } else {
            "second active attempt unexpectedly succeeded".into()
        },
    })
}

struct AllDeadProbe;
impl ProcessLivenessProbe for AllDeadProbe {
    fn is_alive(&self, _pid: u32, _expected_starttime: Option<u64>) -> bool {
        false
    }
}

fn scenario_f5_crash_recovery(
    scorecard: &mut BenchmarkScorecard,
) -> Result<ScenarioOutcome, BenchError> {
    let tmp = tempfile::tempdir()?;
    let (store, _, state_dir) = open_trusted_store(tmp.path())?;
    let proj = ProjectId::new("bench-proj").map_err(|e| BenchError::Invalid(e.to_string()))?;
    let order_id = "ord-f5";
    let now = "2026-12-01T12:00:00Z";
    create_order_record(&store, &proj, order_id, now)?;

    let t_done = TaskId::new("ord-f5.done").map_err(|e| BenchError::Invalid(e.to_string()))?;
    let t_dead = TaskId::new("ord-f5.dead").map_err(|e| BenchError::Invalid(e.to_string()))?;
    let t_queued = TaskId::new("ord-f5.queued").map_err(|e| BenchError::Invalid(e.to_string()))?;
    let a_done = AttemptId::new("att-f5-done").map_err(|e| BenchError::Invalid(e.to_string()))?;
    let a_dead = AttemptId::new("att-f5-dead").map_err(|e| BenchError::Invalid(e.to_string()))?;
    let a_queued =
        AttemptId::new("att-f5-queued").map_err(|e| BenchError::Invalid(e.to_string()))?;

    let mk = |aid: AttemptId, tid: TaskId, state: HarnessAttemptState| HarnessAttemptRecord {
        schema_version: HARNESS_SCHEMA_VERSION,
        attempt_id: aid,
        order_id: order_id.into(),
        task_id: tid,
        attempt_number: 1,
        counted_attempt: true,
        state,
        reject_reason: None,
        lane_id: None,
        profile_id: "fake-worker".into(),
        requested_model: "fake-worker".into(),
        observed_model: None,
        requested_effort: None,
        provider_session_id: None,
        candidate_commit: None,
        usage: HarnessUsageTotals::default(),
        started_utc: now.to_owned(),
        finished_utc: None,
    };

    for (cmd_id, rec) in [
        (
            "f5-done",
            mk(a_done.clone(), t_done, HarnessAttemptState::Accepted),
        ),
        (
            "f5-dead",
            mk(a_dead.clone(), t_dead, HarnessAttemptState::Running),
        ),
        (
            "f5-queued",
            mk(a_queued.clone(), t_queued, HarnessAttemptState::Queued),
        ),
    ] {
        let _ = store.harness(HarnessCommandEnvelope {
            command_id: cmd_id.into(),
            observed_utc: now.to_owned(),
            command: HarnessCommand::StartAttempt { attempt: rec },
        })?;
    }

    let run_dir = state_dir.join("harness").join("runs").join(a_dead.as_str());
    fs::create_dir_all(&run_dir)?;
    write_run_pid_metadata(
        &run_dir,
        &RunPidMetadata {
            run_id: a_dead.as_str().to_owned(),
            pid: 999_999,
            starttime_ticks: Some(42),
            started_utc: now.to_owned(),
        },
    )?;

    let report = reconcile_startup(&store, &state_dir, &AllDeadProbe, "2026-12-01T12:05:00Z")
        .map_err(|e| BenchError::Invalid(e.to_string()))?;

    let attempts = match store.harness_query(HarnessQuery::ListAttempts {
        order_id: order_id.into(),
        task_id: None,
    })? {
        HarnessQueryResult::Attempts(list) => list,
        _ => Vec::new(),
    };

    let done_preserved = attempts
        .iter()
        .any(|a| a.attempt_id == a_done && a.state == HarnessAttemptState::Accepted);
    let dead_not_burned = attempts.iter().any(|a| {
        a.attempt_id == a_dead
            && a.state == HarnessAttemptState::Rejected
            && a.reject_reason == Some(HarnessRejectReason::Infra)
            && !a.counted_attempt
    });
    let queued_abandoned = attempts
        .iter()
        .any(|a| a.attempt_id == a_queued && a.state == HarnessAttemptState::Abandoned);

    if !done_preserved {
        scorecard.lost_work += 1;
    }
    let passed = done_preserved
        && dead_not_burned
        && queued_abandoned
        && report.recovered_dead == vec![a_dead.as_str().to_owned()]
        && report.abandoned_queued == vec![a_queued.as_str().to_owned()];

    Ok(ScenarioOutcome {
        id: "F5_crash_recovery_preserves_work".into(),
        invariant: "I8".into(),
        passed,
        detail: format!(
            "done_preserved={done_preserved} dead_not_burned={dead_not_burned} queued_abandoned={queued_abandoned}"
        ),
    })
}

fn build_admiral_fixture(
    root: &Path,
    fake_agent_bin: &Path,
    overlap_policy: OverlapPolicy,
) -> Result<(Store, Admiral, Arc<FakeClock>, ProjectId, String), BenchError> {
    let (repo, head) = setup_repo(root, "repo-adm")?;
    let (store, ledger, state_dir) = open_trusted_store(root)?;
    let proj = ProjectId::new("bench-proj").map_err(|e| BenchError::Invalid(e.to_string()))?;

    let models = ModelRegistry {
        schema_version: 1,
        revision: "1".into(),
        models: vec![ModelSpec {
            id: "fake-worker".into(),
            label: "Fake Worker".into(),
            provider: Provider::Fake,
            provider_model: "fake-v1".into(),
            tier: 0,
            enabled: true,
            node_id: None,
            endpoint: None,
            credential_file_ref: None,
            max_concurrency: 4,
            capabilities: BTreeSet::from(["coding".into(), "planning".into()]),
            task_max_attempts: 2,
            escalate_to: None,
            roles: BTreeSet::from(["planner".into(), "captain".into(), "worker".into()]),
            pool: Some("fake-pool".into()),
            effort: Some("low".into()),
            efforts: vec!["low".into()],
            program: Some(fake_agent_bin.to_path_buf()),
            fallback_profiles: Vec::new(),
        }],
    };
    let models_file = root.join("models.json");
    fs::write(&models_file, serde_json::to_vec_pretty(&models)?)?;

    let adapters = AdapterRegistry::standard().with_fake();
    let mut probes = BTreeMap::new();
    if let Some(adapter) = adapters.get(&Provider::Fake) {
        probes.insert(
            "fake-worker".into(),
            adapter.probe(fake_agent_bin, Duration::from_secs(5)),
        );
    }

    let config = HarnessConfig {
        schema_version: 1,
        state_dir: state_dir.clone(),
        execution_profile: ExecutionProfile::TrustedLocal,
        models_file,
        host: HostConfig {
            max_workers: 4,
            max_load_percent: 95,
            min_free_memory_bytes: 1,
            min_free_disk_bytes: 1,
            launch_wrapper: Vec::new(),
        },
        roles: RolesConfig {
            planner: RolePolicyConfig {
                models: vec!["fake-worker".into()],
                effort: Some("low".into()),
                start_tier: None,
                max_attempts_per_task: None,
                prefer_other_vendor: false,
            },
            captain: RolePolicyConfig {
                models: vec!["fake-worker".into()],
                effort: Some("low".into()),
                start_tier: None,
                max_attempts_per_task: None,
                prefer_other_vendor: false,
            },
            worker: RolePolicyConfig {
                models: vec!["fake-worker".into()],
                effort: Some("low".into()),
                start_tier: Some(0),
                max_attempts_per_task: Some(2),
                prefer_other_vendor: false,
            },
            reviewer: None,
        },
        pools: vec![PoolConfig {
            id: "fake-pool".into(),
            max_concurrent: 4,
            default_backoff_secs: 600,
        }],
        projects: vec![ProjectConfig {
            id: proj.clone(),
            repo,
            base_ref: "main".into(),
            max_active_lanes: 4,
            permissions: WorkerPermissionMode::WorkspaceWrite,
            allow_bypass: false,
            approval: ProjectApprovalSetting::Auto,
            deliver: HarnessDeliverMode::BranchOnly,
            forge: crate::config::ProjectForge::Github,
            forge_slug: None,
            say: None,
            aliases: Vec::new(),
            auto_merge: false,
            allowed_providers: vec!["fake".into()],
            protected_paths: vec![".github".into()],
            test_path_globs: Vec::new(),
            allowed_check_programs: vec!["/usr/bin/grep".into()],
            snapshot_exclude: Vec::new(),
            infra_exit_codes: vec![126, 127],
            max_task_paths: 12,
            on_overlap: overlap_policy,
            integration_checks: Vec::new(),
            final_checks: Vec::new(),
            env: BTreeMap::new(),
        }],
    };

    let start_ts = DateTime::parse_from_rfc3339("2026-12-01T12:00:00Z")
        .map_err(|e| BenchError::Invalid(e.to_string()))?
        .to_utc();
    let clock = Arc::new(FakeClock::new(start_ts));
    let probe = Arc::new(MockHostProbe::new(HostTelemetry {
        load_avg_1m_x100: 10,
        cpu_count: 8,
        mem_available_bytes: 32 * 1024 * 1024 * 1024,
        disk_free_bytes: 100 * 1024 * 1024 * 1024,
    }));
    let host_guard = Arc::new(HostGuard::new(
        config.host.clone(),
        state_dir.clone(),
        probe,
    ));
    let wt_mgr = new_worktree_manager()?;
    let executor = Arc::new(
        LocalExecutor::new(
            state_dir,
            Arc::new(adapters),
            SessionLimits::default(),
            Vec::new(),
        )
        .map_err(|e| BenchError::Invalid(e.to_string()))?,
    );
    let admiral = Admiral::new(
        store.clone(),
        ledger,
        config,
        models,
        probes,
        wt_mgr,
        executor,
        host_guard,
        clock.clone(),
        AdmiralForge::None,
        AdmiralOptions {
            run_baseline: false,
            simulated: true,
            ..AdmiralOptions::default()
        },
    );
    admiral.sync_configured_projects()?;
    Ok((store, admiral, clock, proj, head))
}

fn register_running_order_with_plan(
    store: &Store,
    admiral: &Admiral,
    proj: &ProjectId,
    base_commit: &str,
    order_id: &str,
    owned_path: &str,
    now: &str,
) -> Result<(), BenchError> {
    create_order_record(store, proj, order_id, now)?;
    let plan = HarnessPlanProposal {
        schema_version: HARNESS_SCHEMA_VERSION,
        order_id: order_id.into(),
        plan_revision: 1,
        base_commits: BTreeMap::from([(proj.as_str().to_owned(), base_commit.to_owned())]),
        outcomes: vec![HarnessOutcomeSpec {
            id: "O1".into(),
            text: "Benchmark outcome".into(),
            source_quote: None,
        }],
        assumptions: Vec::new(),
        questions: Vec::new(),
        tasks: vec![HarnessPlannedTask {
            key: "t1".into(),
            kind: HarnessTaskKind::Feature,
            project_id: proj.clone(),
            title: "Bench task".into(),
            objective: "Touch owned path".into(),
            non_goals: Vec::new(),
            owned_paths: vec![owned_path.into()],
            forbidden_paths: Vec::new(),
            read_first: Vec::new(),
            depends_on: Vec::new(),
            cross_project_after: Vec::new(),
            covers: vec!["O1".into()],
            criteria: vec![HarnessProposedCriterion {
                id: "C1".into(),
                text: "Updated".into(),
                check_ids: vec!["chk1".into()],
            }],
            checks: vec![HarnessProposedCheck {
                id: "chk1".into(),
                program: "/usr/bin/grep".into(),
                args: vec!["-q".into(), "ok".into(), owned_path.into()],
                cwd: ".".into(),
                timeout_secs: 30,
                on_base: HarnessBaseExpectation::Fail,
            }],
            difficulty: HarnessDifficulty::Simple,
            size: HarnessSizeEstimate {
                files: 1,
                changed_lines: 5,
            },
            required_capabilities: vec!["coding".into()],
            review: HarnessReviewMode::None,
        }],
        final_checks: Vec::new(),
    };

    let get_ord = || -> Result<HarnessOrderRecord, BenchError> {
        match store.harness_query(HarnessQuery::GetOrder {
            order_id: order_id.into(),
        })? {
            HarnessQueryResult::Order(Some(o)) => Ok(o),
            _ => Err(BenchError::Invalid(format!("missing order {order_id}"))),
        }
    };

    let o = get_ord()?;
    let _ = store.harness(HarnessCommandEnvelope {
        command_id: format!("bench-plan-start-{order_id}"),
        observed_utc: now.to_owned(),
        command: HarnessCommand::TransitionOrder {
            order_id: order_id.into(),
            expected_revision: o.revision,
            expected_captain_epoch: o.captain_epoch,
            event: HarnessOrderEvent::StartPlanning,
        },
    })?;
    let _ = store.harness(HarnessCommandEnvelope {
        command_id: format!("bench-record-plan-{order_id}"),
        observed_utc: now.to_owned(),
        command: HarnessCommand::RecordPlan {
            proposal: plan,
            authority_ref: "harness:trusted_local".into(),
            simulated: true,
        },
    })?;
    let o = get_ord()?;
    let _ = store.harness(HarnessCommandEnvelope {
        command_id: format!("bench-plan-ready-{order_id}"),
        observed_utc: now.to_owned(),
        command: HarnessCommand::TransitionOrder {
            order_id: order_id.into(),
            expected_revision: o.revision,
            expected_captain_epoch: o.captain_epoch,
            event: HarnessOrderEvent::PlanReady {
                needs_review: false,
            },
        },
    })?;
    admiral
        .build_captain_runner()?
        .submit_plan_tasks(order_id, 1)
        .map_err(|e| BenchError::Invalid(e.to_string()))?;
    Ok(())
}

fn scenario_f6_idle_zero_launches(
    fake_agent_bin: &Path,
    scorecard: &mut BenchmarkScorecard,
) -> Result<ScenarioOutcome, BenchError> {
    let tmp = tempfile::tempdir()?;
    let (_store, admiral, clock, _proj, _head) =
        build_admiral_fixture(tmp.path(), fake_agent_bin, OverlapPolicy::Warn)?;

    let mut total_grants = 0usize;
    let mut total_model_turns = 0u32;
    for _ in 0..30 {
        let tick = admiral.schedule_tick()?;
        total_grants += tick.grants.len();
        total_model_turns = total_model_turns.max(tick.admiral_model_turns);
        clock.advance(Duration::from_secs(60));
    }
    scorecard.idle_launches += total_grants + usize::try_from(total_model_turns).unwrap_or(0);
    let passed = total_grants == 0 && total_model_turns == 0;
    Ok(ScenarioOutcome {
        id: "F6_idle_zero_launches".into(),
        invariant: "I11".into(),
        passed,
        detail: format!("grants={total_grants} admiral_model_turns={total_model_turns} over 30m"),
    })
}

fn scenario_f7_cross_captain_overlap(fake_agent_bin: &Path) -> Result<ScenarioOutcome, BenchError> {
    let tmp = tempfile::tempdir()?;
    let (store, admiral, clock, proj, head) =
        build_admiral_fixture(tmp.path(), fake_agent_bin, OverlapPolicy::Serialize)?;

    let t1 = clock.now_utc().to_rfc3339();
    register_running_order_with_plan(&store, &admiral, &proj, &head, "ord-f7-a", "src/a.txt", &t1)?;
    clock.advance(Duration::from_secs(5));
    let t2 = clock.now_utc().to_rfc3339();
    register_running_order_with_plan(&store, &admiral, &proj, &head, "ord-f7-b", "src/a.txt", &t2)?;

    let tick = admiral.schedule_tick()?;
    let detected = !tick.overlaps.is_empty();
    let serialized = tick.serialized_orders.iter().any(|id| id == "ord-f7-b");
    let granted_b = tick.grants.iter().any(|g| g.order_id == "ord-f7-b");
    let passed = detected && serialized && !granted_b && tick.admiral_model_turns == 0;
    Ok(ScenarioOutcome {
        id: "F7_cross_captain_overlap_serialized".into(),
        invariant: "I10".into(),
        passed,
        detail: format!(
            "overlaps={} serialized={serialized} granted_b={granted_b}",
            tick.overlaps.len()
        ),
    })
}

fn scenario_f8_pool_backoff(fake_agent_bin: &Path) -> Result<ScenarioOutcome, BenchError> {
    let tmp = tempfile::tempdir()?;
    let (store, admiral, clock, proj, head) =
        build_admiral_fixture(tmp.path(), fake_agent_bin, OverlapPolicy::Warn)?;
    let now = clock.now_utc().to_rfc3339();
    register_running_order_with_plan(&store, &admiral, &proj, &head, "ord-f8", "src/a.txt", &now)?;

    let pool_row = admiral.record_pool_outage("fake-pool", "quota exhausted")?;
    let tick_backed_off = admiral.schedule_tick()?;
    let suppressed = tick_backed_off.grants.is_empty();

    clock.advance(Duration::from_secs(u64::from(pool_row.backoff_secs) + 5));
    let tick_recovered = admiral.schedule_tick()?;
    let recovered = !tick_recovered.grants.is_empty();

    let passed = suppressed && recovered && tick_recovered.admiral_model_turns == 0;
    Ok(ScenarioOutcome {
        id: "F8_pool_backoff_and_recovery".into(),
        invariant: "I9".into(),
        passed,
        detail: format!(
            "backoff_secs={} suppressed={suppressed} recovered={recovered}",
            pool_row.backoff_secs
        ),
    })
}
