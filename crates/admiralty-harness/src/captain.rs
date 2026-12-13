//! Event-driven Captain state machine driving one work order from submission
//! through planning, parallel worktree execution, retry/escalation, verification,
//! serialized merge train, and final delivery — with zero idle model turns (**I11**)
//! and full restart resumability from SQLite `Store`.

use crate::{
    authority::{DecisionLedger, HARNESS_CAPTAIN_PRODUCER},
    baseline::{BaselineProjectContext, PreflightOutcome, run_dispatch_preflight},
    briefs::render_worker_brief,
    config::ProjectForge,
    decisions::{
        CaptainDecision, DecisionError, DecisionJobConfig, MAX_DECISIONS_PER_TASK,
        run_captain_decision_job,
    },
    delivery::{
        DeliveryError, DeliveryOutcome, DeliveryTargetConfig, ProjectGate, deliver_order_target,
    },
    executor::{
        ExecError, Executor, LocalExecutor, StartRunRequest, provider_enforces_budget_cap,
        settle_usage_for_provider,
    },
    merge_train::{MergeOutcome, MergeTrain, MergeTrainError},
    planner::{
        PlannerConfig, PlannerError, PlannerTargetRepo, propose_plan, submit_approved_plan_tasks,
    },
    verifier::{SealOutcome, VerifyError, record_rejection_verdict, seal_and_check_scope},
};
use admiralty_core::{
    AttemptId, CheckSpec, DomainEvent, LifecycleAction, LifecycleCommand, PrincipalId, ProjectId,
    SchedulingState, SourceIdentity, TaskContract, TaskId, content_digest,
    harness::{
        HARNESS_SCHEMA_VERSION, HarnessApprovalMode, HarnessAttemptRecord, HarnessAttemptState,
        HarnessAttemptVerdict, HarnessDeliverMode, HarnessLaneKind, HarnessLaneRecord,
        HarnessLaneState, HarnessLintPolicy, HarnessOrderEvent, HarnessOrderRecord,
        HarnessOrderSpec, HarnessOrderState, HarnessPlanProposal, HarnessPlannedTask,
        HarnessRejectReason, HarnessRetryDecision, HarnessRole, HarnessTaskKind,
        HarnessUsageTotals, HarnessWorkerHandoff, next_retry_action, select_dispatchable_tasks,
    },
    interfaces::DecimalU64,
};
use admiralty_runtime::{
    contract_checks::CheckRunConfig,
    integration::publisher::Forge,
    models::{
        CapacitySnapshot, FailureReason, ModelRegistry, ModelSpec, SelectionOutcome,
        SelectionRequest,
    },
    providers::adapter::{PermissionProfile, ProbeReport, SessionMode},
    workspace::worktree::{LaneRequest, WorktreeError, WorktreeManager, integration_branch_name},
};
use admiralty_store::{
    Store, StoreError,
    harness::{HarnessCommand, HarnessCommandEnvelope, HarnessQuery, HarnessQueryResult},
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::PathBuf,
    process::{Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use thiserror::Error;

const WORKER_PRODUCER: &str = "harness.worker";
const HANDOFF_REL_PATH: &str = ".admiralty/out/handoff.json";

#[derive(Debug, Error)]
pub enum CaptainError {
    #[error("store error: {0}")]
    Store(#[from] StoreError),
    #[error("worktree error: {0}")]
    Worktree(#[from] WorktreeError),
    #[error("executor error: {0}")]
    Exec(#[from] ExecError),
    #[error("planner error: {0}")]
    Planner(#[from] PlannerError),
    #[error("verification error: {0}")]
    Verify(#[from] VerifyError),
    #[error("merge train error: {0}")]
    Merge(#[from] MergeTrainError),
    #[error("delivery error: {0}")]
    Delivery(#[from] DeliveryError),
    #[error("captain error: {0}")]
    Invalid(String),
}

/// Deterministic clock abstraction so idle tests can advance 30 simulated minutes
/// in milliseconds and prove zero model launches (**I11**).
pub trait Clock: Send + Sync {
    fn now_utc(&self) -> DateTime<Utc>;
}

#[derive(Clone, Copy, Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_utc(&self) -> DateTime<Utc> {
        Utc::now()
    }
}

/// Fake monotonic clock for deterministic idle/timeout tests.
#[derive(Clone, Debug)]
pub struct FakeClock {
    epoch_secs: Arc<AtomicU64>,
}

impl FakeClock {
    pub fn new(start: DateTime<Utc>) -> Self {
        let secs = u64::try_from(start.timestamp().max(0)).unwrap_or(0);
        Self::from_epoch_secs(secs)
    }

    pub fn from_epoch_secs(secs: u64) -> Self {
        Self {
            epoch_secs: Arc::new(AtomicU64::new(secs)),
        }
    }

    pub fn advance(&self, duration: Duration) {
        self.epoch_secs
            .fetch_add(duration.as_secs(), Ordering::SeqCst);
    }
}

impl Clock for FakeClock {
    fn now_utc(&self) -> DateTime<Utc> {
        let secs = i64::try_from(self.epoch_secs.load(Ordering::SeqCst)).unwrap_or(0);
        DateTime::<Utc>::from_timestamp(secs, 0).unwrap_or_else(Utc::now)
    }
}

#[derive(Clone, Debug)]
pub struct CaptainProjectContext {
    pub project_id: ProjectId,
    pub repo_path: PathBuf,
    pub forge: ProjectForge,
    pub repository_slug: String,
    pub remote_name: String,
    pub base_ref: String,
    pub worktree_root: Option<PathBuf>,
    pub permissions: PermissionProfile,
    pub allow_bypass: bool,
    pub protected_paths: Vec<String>,
    pub allowed_check_programs: Vec<String>,
    pub snapshot_exclude: Vec<String>,
    pub infra_exit_codes: BTreeSet<i32>,
    pub integration_checks: Vec<CheckSpec>,
    pub final_checks: Vec<CheckSpec>,
    pub check_config: CheckRunConfig,
    pub worker_env: BTreeMap<String, String>,
    pub auth_env_passthrough: Vec<String>,
    pub auto_merge: bool,
    pub worker_deadline: Duration,
}

#[derive(Clone, Debug)]
pub struct CaptainRuntimeConfig {
    pub models: ModelRegistry,
    pub probes: BTreeMap<String, ProbeReport>,
    pub planner_model_id: String,
    pub planner_effort: String,
    pub captain_model_id: Option<String>,
    pub captain_effort: String,
    pub worker_default_effort: String,
    pub lint_policy: HarnessLintPolicy,
    pub run_baseline: bool,
    pub max_plan_repairs: u8,
    pub max_attempts_per_task: u32,
    pub max_parallel_workers: usize,
    pub simulated: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CaptainRunReport {
    pub order_id: String,
    pub final_state: String,
    pub planner_runs: u32,
    pub worker_launches: u32,
    pub decision_runs: u32,
    pub tasks_accepted: usize,
    pub deliveries: Vec<DeliveryOutcome>,
}

/// Resumable Captain execution driver for one work order.
/// All durable state lives in `Store` and Git refs; dropping and recreating
/// `CaptainRunner` mid-order cleanly resumes without duplicating accepted work.
pub struct CaptainRunner {
    store: Store,
    ledger: Arc<DecisionLedger>,
    wt_mgr: WorktreeManager,
    executor: Arc<LocalExecutor>,
    merge_train: MergeTrain,
    project_gate: Arc<ProjectGate>,
    clock: Arc<dyn Clock>,
    config: CaptainRuntimeConfig,
    projects: BTreeMap<String, CaptainProjectContext>,
    captain_seq: Mutex<u64>,
    verifier_seq: Mutex<u64>,
    worker_seq: Mutex<u64>,
    operator_notes: Mutex<BTreeMap<String, Vec<String>>>,
    total_launches: Arc<AtomicU64>,
}

impl CaptainRunner {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        store: Store,
        ledger: Arc<DecisionLedger>,
        wt_mgr: WorktreeManager,
        executor: Arc<LocalExecutor>,
        project_gate: Arc<ProjectGate>,
        clock: Arc<dyn Clock>,
        config: CaptainRuntimeConfig,
        projects: Vec<CaptainProjectContext>,
    ) -> Result<Self, CaptainError> {
        let mut proj_map = BTreeMap::new();
        for p in projects {
            proj_map.insert(p.project_id.as_str().to_owned(), p);
        }
        // Recover monotonic producer sequence floor from the Store event log so restart never collides!
        let (cap_seq, ver_seq, wrk_seq) = recover_producer_sequences(&store)?;
        let merge_train = MergeTrain::new(wt_mgr.clone());
        Ok(Self {
            store,
            ledger,
            wt_mgr,
            executor,
            merge_train,
            project_gate,
            clock,
            config,
            projects: proj_map,
            captain_seq: Mutex::new(cap_seq),
            verifier_seq: Mutex::new(ver_seq),
            worker_seq: Mutex::new(wrk_seq),
            operator_notes: Mutex::new(BTreeMap::new()),
            total_launches: Arc::new(AtomicU64::new(0)),
        })
    }

    pub fn total_model_launches(&self) -> u64 {
        self.total_launches.load(Ordering::SeqCst)
    }

    /// Appends an operator steering note delivered in the next brief for `task_key`.
    pub fn add_task_note(&self, task_key: &str, note: String) {
        if let Ok(mut guard) = self.operator_notes.lock() {
            guard.entry(task_key.to_owned()).or_default().push(note);
        }
    }

    /// Idle watchdog tick — checks deadlines/state ONLY. Strictly performs ZERO model turns (**I11**).
    pub fn idle_tick(&self, order_id: &str) -> Result<HarnessOrderState, CaptainError> {
        let _now = self.clock.now_utc();
        let order = self.load_order(order_id)?;
        // Event-driven: healthy or waiting orders never launch a model on timer ticks.
        Ok(order.state)
    }

    /// Creates a new work order in `Draft` state.
    pub fn submit_order(&self, spec: HarnessOrderSpec) -> Result<HarnessOrderRecord, CaptainError> {
        let now = self.clock.now_utc().to_rfc3339();
        self.store.harness(HarnessCommandEnvelope {
            command_id: format!("create-order-{}", spec.order_id),
            observed_utc: now,
            command: HarnessCommand::CreateOrder { spec: spec.clone() },
        })?;
        self.load_order(&spec.order_id)
    }

    /// Plans an order (`Draft` -> `Planning` -> `PlanReview` or `Running` if `ApprovalMode::Auto`).
    pub fn plan_order(
        &self,
        order_id: &str,
    ) -> Result<(HarnessOrderRecord, HarnessPlanProposal, u32), CaptainError> {
        let mut order = self.load_order(order_id)?;
        if order.state == HarnessOrderState::Draft {
            order = self.transition_order(
                &order,
                format!("start-plan-{order_id}-r{}", order.revision.get()),
                HarnessOrderEvent::StartPlanning,
            )?;
        }
        if order.state != HarnessOrderState::Planning {
            return Err(CaptainError::Invalid(format!(
                "order {order_id} must be in Draft or Planning to plan, found {}",
                order.state
            )));
        }

        let planner_model_id = order
            .spec
            .requested_planner_profile
            .clone()
            .unwrap_or_else(|| self.config.planner_model_id.clone());
        let planner_model = self
            .config
            .models
            .models
            .iter()
            .find(|m| m.id == planner_model_id)
            .cloned()
            .ok_or_else(|| {
                CaptainError::Invalid(format!(
                    "planner model `{planner_model_id}` not in registry"
                ))
            })?;
        let planner_probe = self
            .config
            .probes
            .get(&planner_model_id)
            .cloned()
            .ok_or_else(|| {
                CaptainError::Invalid(format!("missing probe report for `{planner_model_id}`"))
            })?;

        let mut planner_targets = Vec::new();
        for target in &order.spec.targets {
            let proj = self.project_ctx(&target.project_id)?;
            let base_commit = resolve_git_commit(&proj.repo_path, &target.base_ref)?;
            // Initialize integration branch for this order at base_commit without touching main checkout.
            self.wt_mgr
                .ensure_integration_branch(&proj.repo_path, order_id, &base_commit)?;
            planner_targets.push(PlannerTargetRepo {
                project_id: proj.project_id.clone(),
                repo_path: proj.repo_path.clone(),
                worktree_root: proj.worktree_root.clone(),
                base_commit: base_commit.clone(),
                protected_paths: proj.protected_paths.clone(),
                allowed_check_programs: proj.allowed_check_programs.clone(),
                baseline_ctx: BaselineProjectContext {
                    project_id: proj.project_id.clone(),
                    repo_path: proj.repo_path.clone(),
                    worktree_root: proj.worktree_root.clone(),
                    base_commit,
                    check_config: proj.check_config.clone(),
                    infra_exit_codes: proj.infra_exit_codes.clone(),
                    worker_deadline_secs: u32::try_from(proj.worker_deadline.as_secs())
                        .unwrap_or(2700),
                },
            });
        }

        let planner_env = planner_targets
            .first()
            .and_then(|t| self.projects.get(t.project_id.as_str()))
            .map(|p| p.worker_env.clone())
            .unwrap_or_default();

        let planner_cfg = PlannerConfig {
            model: planner_model,
            effort: self.config.planner_effort.clone(),
            probe: planner_probe,
            max_repairs: self.config.max_plan_repairs,
            lint_policy: self.config.lint_policy.clone(),
            run_baseline: self.config.run_baseline,
            deadline: Duration::from_secs(600),
            project_env: planner_env,
            auth_env_passthrough: Vec::new(),
        };

        let outcome = match propose_plan(
            &self.store,
            &self.executor,
            &self.wt_mgr,
            &order,
            &planner_targets,
            &planner_cfg,
        ) {
            Ok(out) => {
                self.total_launches
                    .fetch_add(u64::from(out.planner_runs), Ordering::SeqCst);
                out
            }
            Err(err) => {
                let _ = self.transition_order(
                    &order,
                    format!("plan-block-{order_id}-r{}", order.revision.get()),
                    HarnessOrderEvent::Block {
                        reason: format!("planning failed: {err}"),
                    },
                );
                return Err(CaptainError::Planner(err));
            }
        };

        let needs_review = match &order.spec.approval {
            HarnessApprovalMode::Auto => false,
            HarnessApprovalMode::Review => true,
            HarnessApprovalMode::ReviewIf { max_tasks, .. } => {
                outcome.proposal.tasks.len() > usize::try_from(*max_tasks).unwrap_or(usize::MAX)
            }
        };

        if needs_review {
            // Persist proposal first, wait for explicit owner approval.
            let now = self.clock.now_utc().to_rfc3339();
            self.store.harness(HarnessCommandEnvelope {
                command_id: format!("record-plan-{order_id}-r{}", outcome.proposal.plan_revision),
                observed_utc: now,
                command: HarnessCommand::RecordPlan {
                    proposal: outcome.proposal.clone(),
                    authority_ref: "harness:trusted_local".into(),
                    simulated: self.config.simulated,
                },
            })?;
            order = self.transition_order(
                &order,
                format!("plan-ready-{order_id}-r{}", order.revision.get()),
                HarnessOrderEvent::PlanReady { needs_review: true },
            )?;
        } else {
            let mut cap_seq = self
                .captain_seq
                .lock()
                .map_err(|_| CaptainError::Invalid("captain_seq poisoned".into()))?;
            submit_approved_plan_tasks(
                &self.store,
                &order.spec,
                &outcome.proposal,
                &outcome.lint_report.topological_order,
                &mut cap_seq,
                "harness:trusted_local",
                self.config.simulated,
            )?;
            drop(cap_seq);
            let now = self.clock.now_utc().to_rfc3339();
            self.store.harness(HarnessCommandEnvelope {
                command_id: format!(
                    "approve-plan-{order_id}-r{}",
                    outcome.proposal.plan_revision
                ),
                observed_utc: now,
                command: HarnessCommand::ApprovePlan {
                    order_id: order_id.to_owned(),
                    plan_revision: outcome.proposal.plan_revision,
                    expected_revision: order.revision.clone(),
                    expected_captain_epoch: order.captain_epoch.clone(),
                },
            })?;
            order = self.load_order(order_id)?;
        }

        Ok((order, outcome.proposal, outcome.planner_runs))
    }

    /// Submits an approved plan revision's tasks into `Store` without recording the
    /// approval itself (for callers such as the HTTP route that record `ApprovePlan`).
    pub fn submit_plan_tasks(
        &self,
        order_id: &str,
        plan_revision: u32,
    ) -> Result<(), CaptainError> {
        let order = self.load_order(order_id)?;
        let proposal = self.load_plan(order_id, plan_revision)?;
        let lint =
            admiralty_core::harness::lint_plan(&order.spec, &proposal, &self.config.lint_policy);
        let mut cap_seq = self
            .captain_seq
            .lock()
            .map_err(|_| CaptainError::Invalid("captain_seq poisoned".into()))?;
        submit_approved_plan_tasks(
            &self.store,
            &order.spec,
            &proposal,
            &lint.topological_order,
            &mut cap_seq,
            "harness:trusted_local",
            self.config.simulated,
        )?;
        Ok(())
    }

    /// Approves a pending plan revision and submits its tasks into `Store`.
    pub fn approve_plan(
        &self,
        order_id: &str,
        plan_revision: u32,
    ) -> Result<HarnessOrderRecord, CaptainError> {
        let order = self.load_order(order_id)?;
        let proposal = self.load_plan(order_id, plan_revision)?;
        let lint =
            admiralty_core::harness::lint_plan(&order.spec, &proposal, &self.config.lint_policy);

        // Enforce order CAS (`expected_revision` / `captain_epoch`) and state
        // transition before submitting plan tasks into `Store`.
        let now = self.clock.now_utc().to_rfc3339();
        let receipt = self.store.harness(HarnessCommandEnvelope {
            command_id: format!("approve-plan-{order_id}-r{plan_revision}"),
            observed_utc: now,
            command: HarnessCommand::ApprovePlan {
                order_id: order_id.to_owned(),
                plan_revision,
                expected_revision: order.revision,
                expected_captain_epoch: order.captain_epoch,
            },
        })?;
        if !receipt.duplicate {
            let mut cap_seq = self
                .captain_seq
                .lock()
                .map_err(|_| CaptainError::Invalid("captain_seq poisoned".into()))?;
            submit_approved_plan_tasks(
                &self.store,
                &order.spec,
                &proposal,
                &lint.topological_order,
                &mut cap_seq,
                "harness:trusted_local",
                self.config.simulated,
            )?;
        }
        self.load_order(order_id)
    }

    pub fn pause_order(&self, order_id: &str) -> Result<HarnessOrderRecord, CaptainError> {
        let order = self.load_order(order_id)?;
        self.transition_order(
            &order,
            format!("pause-{order_id}-r{}", order.revision.get()),
            HarnessOrderEvent::Pause,
        )
    }

    pub fn resume_order(&self, order_id: &str) -> Result<HarnessOrderRecord, CaptainError> {
        let order = self.load_order(order_id)?;
        self.transition_order(
            &order,
            format!("resume-{order_id}-r{}", order.revision.get()),
            HarnessOrderEvent::Resume,
        )
    }

    /// Cancels an order while preserving all dirty/unmerged branches (never force-deletes).
    pub fn cancel_order(&self, order_id: &str) -> Result<HarnessOrderRecord, CaptainError> {
        let order = self.load_order(order_id)?;
        if order.state.is_terminal() {
            return Ok(order);
        }
        self.transition_order(
            &order,
            format!("cancel-{order_id}-r{}", order.revision.get()),
            HarnessOrderEvent::Cancel,
        )
    }

    /// Drives an approved `Running` (or `Integrating` / `Delivering`) order to completion.
    /// Completely resumable after a mid-run restart!
    pub fn run_to_completion<F: Forge>(
        &self,
        order_id: &str,
        mut forge: Option<&mut F>,
        max_steps: Option<usize>,
    ) -> Result<CaptainRunReport, CaptainError> {
        let mut report = CaptainRunReport {
            order_id: order_id.to_owned(),
            ..CaptainRunReport::default()
        };

        let mut steps_taken = 0_usize;
        let mut decision_counts: BTreeMap<String, u32> = BTreeMap::new();
        let mut task_last_verdict: BTreeMap<String, HarnessAttemptVerdict> = BTreeMap::new();
        let mut task_handoffs: BTreeMap<String, (String, String)> = BTreeMap::new(); // key -> (commit, summary)
        let mut task_current_model: BTreeMap<String, String> = BTreeMap::new();
        let mut task_last_failure: BTreeMap<String, FailureReason> = BTreeMap::new();
        let mut task_tier_attempts: BTreeMap<String, BTreeMap<i32, u16>> = BTreeMap::new();
        let mut task_counted_attempts: BTreeMap<String, u32> = BTreeMap::new();
        let mut task_attempt_seq: BTreeMap<String, u32> = BTreeMap::new();

        // Hydrate prior attempts & verdicts from SQLite Store for seamless mid-run restart recovery!
        if let HarnessQueryResult::Attempts(existing_attempts) =
            self.store.harness_query(HarnessQuery::ListAttempts {
                order_id: order_id.to_owned(),
                task_id: None,
            })?
        {
            for att in existing_attempts {
                let key = att
                    .task_id
                    .as_str()
                    .strip_prefix(&format!("{order_id}."))
                    .unwrap_or(att.task_id.as_str())
                    .to_owned();
                let entry_seq = task_attempt_seq.entry(key.clone()).or_insert(0);
                *entry_seq = (*entry_seq).max(att.attempt_number);
                if att.counted_attempt {
                    *task_counted_attempts.entry(key.clone()).or_insert(0) += 1;
                    if let Some(m) = self
                        .config
                        .models
                        .models
                        .iter()
                        .find(|m| m.id == att.profile_id)
                    {
                        *task_tier_attempts
                            .entry(key.clone())
                            .or_default()
                            .entry(m.tier)
                            .or_insert(0) += 1;
                    }
                    task_current_model.insert(key.clone(), att.profile_id);
                    if let Some(reason) = att.reject_reason {
                        task_last_failure.insert(
                            key,
                            match reason {
                                HarnessRejectReason::CheckFailed => FailureReason::TestFail,
                                _ => FailureReason::Failure,
                            },
                        );
                    }
                }
            }
        }
        if let HarnessQueryResult::RoleSpend(existing_role_runs) =
            self.store.harness_query(HarnessQuery::ListRoleSpend {
                order_id: order_id.to_owned(),
            })?
        {
            let cap_prefix = format!("capdec-{order_id}-");
            for run in existing_role_runs {
                if run.role == HarnessRole::Captain
                    && let Some(rest) = run.run_id.strip_prefix(&cap_prefix)
                    && let Some((task_key, ord_str)) = rest.rsplit_once("-d")
                    && let Ok(ord) = ord_str.parse::<u32>()
                {
                    let entry = decision_counts.entry(task_key.to_owned()).or_insert(0);
                    *entry = (*entry).max(ord);
                }
            }
        }
        if let HarnessQueryResult::Verdicts(verdicts) =
            self.store.harness_query(HarnessQuery::ListVerdicts {
                order_id: Some(order_id.to_owned()),
            })?
        {
            for v in verdicts {
                let key = v
                    .task_id
                    .as_str()
                    .strip_prefix(&format!("{order_id}."))
                    .unwrap_or(v.task_id.as_str())
                    .to_owned();
                if v.accepted {
                    task_handoffs.insert(key.clone(), (v.candidate_commit, v.summary));
                    task_last_verdict.remove(&key);
                } else {
                    task_last_verdict.insert(key, v);
                }
            }
        }

        loop {
            let order = self.load_order(order_id)?;
            report.final_state = order.state.as_str().to_owned();

            if order.state.is_terminal()
                || matches!(
                    order.state,
                    HarnessOrderState::Paused
                        | HarnessOrderState::Blocked
                        | HarnessOrderState::PlanReview
                        | HarnessOrderState::Draft
                )
            {
                let snap = self.store.snapshot()?;
                report.tasks_accepted = count_accepted_tasks(&snap, order_id);
                return Ok(report);
            }

            if let Some(limit) = max_steps
                && steps_taken >= limit
            {
                let snap = self.store.snapshot()?;
                report.tasks_accepted = count_accepted_tasks(&snap, order_id);
                return Ok(report);
            }

            let proposal = self.load_plan(order_id, order.active_plan_revision)?;

            if order.state == HarnessOrderState::Running {
                let snap = self.store.snapshot()?;
                // Find ready tasks whose cross_project_after predecessors are also Accepted.
                let ready_tasks = select_ready_tasks(&proposal, &snap, order_id);

                if ready_tasks.is_empty() {
                    let all_accepted = proposal.tasks.iter().all(|t| {
                        t.task_id_for_order(order_id)
                            .ok()
                            .and_then(|id| snap.projection.tasks.get(&id))
                            .is_some_and(|v| v.state == SchedulingState::Accepted)
                    });
                    if all_accepted {
                        let _ = self.transition_order(
                            &order,
                            format!("all-accepted-{order_id}-r{}", order.revision.get()),
                            HarnessOrderEvent::AllTasksAccepted,
                        )?;
                        continue;
                    }
                    // No ready tasks and not all accepted -> blocked.
                    let _ = self.transition_order(
                        &order,
                        format!("stalled-block-{order_id}-r{}", order.revision.get()),
                        HarnessOrderEvent::Block {
                            reason: "no schedulable tasks remaining before order completion".into(),
                        },
                    )?;
                    continue;
                }

                let HarnessQueryResult::Attempts(prior) =
                    self.store.harness_query(HarnessQuery::ListAttempts {
                        order_id: order_id.to_owned(),
                        task_id: None,
                    })?
                else {
                    return Err(CaptainError::Invalid("missing worker spend history".into()));
                };
                let HarnessQueryResult::RoleSpend(role_runs) =
                    self.store.harness_query(HarnessQuery::ListRoleSpend {
                        order_id: order_id.to_owned(),
                    })?
                else {
                    return Err(CaptainError::Invalid("missing role spend history".into()));
                };
                let Some(ceiling) = admiralty_store::harness::order_allowance(
                    &order,
                    &prior,
                    &role_runs,
                    HarnessRole::Worker,
                    None,
                ) else {
                    self.transition_order(
                        &order,
                        format!("budget-block-{order_id}-r{}", order.revision.get()),
                        HarnessOrderEvent::Block {
                            reason: "worker budget exhausted or previous cost unresolved".into(),
                        },
                    )?;
                    continue;
                };

                let task = ready_tasks[0];
                steps_taken += 1;

                let proj = self.project_ctx(&task.project_id)?;
                let int_branch = integration_branch_name(order_id);
                let int_ref = format!("refs/heads/{int_branch}");
                let base_commit = resolve_git_commit(&proj.repo_path, &int_ref)?;
                let order_base = proposal
                    .base_commits
                    .get(task.project_id.as_str())
                    .cloned()
                    .unwrap_or_else(|| base_commit.clone());

                let next_att_num = {
                    let entry = task_attempt_seq.entry(task.key.clone()).or_insert(0);
                    *entry += 1;
                    *entry
                };
                let task_id = task
                    .task_id_for_order(order_id)
                    .map_err(|e| CaptainError::Invalid(e.to_string()))?;
                let attempt_id =
                    AttemptId::new(format!("att-{order_id}-{}-a{next_att_num}", task.key))
                        .map_err(|e| CaptainError::Invalid(e.to_string()))?;

                // Select model profile via ModelRegistry::select!
                let model = self.select_worker_model(
                    &order.spec,
                    task,
                    task_current_model.get(&task.key).map(String::as_str),
                    task_last_failure.get(&task.key).copied(),
                    task_tier_attempts.get(&task.key),
                )?;
                let probe = self.config.probes.get(&model.id).cloned().ok_or_else(|| {
                    CaptainError::Invalid(format!("missing probe report for model `{}`", model.id))
                })?;
                if !provider_enforces_budget_cap(&model, &probe) {
                    self.transition_order(
                        &order,
                        format!("uncapped-{order_id}-r{}", order.revision.get()),
                        HarnessOrderEvent::Block {
                            reason: "worker provider cannot enforce the spending limit".into(),
                        },
                    )?;
                    continue;
                }
                let effort = model
                    .effort
                    .clone()
                    .unwrap_or_else(|| self.config.worker_default_effort.clone());

                // Create isolated worker lane at current integration head!
                let lane = self.wt_mgr.create_worker(&LaneRequest {
                    project_id: proj.project_id.clone(),
                    repo_path: proj.repo_path.clone(),
                    worktree_root: proj.worktree_root.clone(),
                    order_id: order_id.to_owned(),
                    task_key: task.key.clone(),
                    attempt: next_att_num,
                    base_commit: base_commit.clone(),
                })?;

                let lane_id = format!("lane-{order_id}-{}-a{next_att_num}", task.key);
                let now = self.clock.now_utc().to_rfc3339();
                self.store.harness(HarnessCommandEnvelope {
                    command_id: format!("reg-lane-{lane_id}"),
                    observed_utc: now.clone(),
                    command: HarnessCommand::RegisterLane {
                        lane: HarnessLaneRecord {
                            schema_version: HARNESS_SCHEMA_VERSION,
                            lane_id: lane_id.clone(),
                            order_id: order_id.to_owned(),
                            project_id: proj.project_id.clone(),
                            task_id: Some(task_id.clone()),
                            attempt_number: next_att_num,
                            kind: HarnessLaneKind::Task,
                            state: HarnessLaneState::Active,
                            branch: lane.branch.clone().unwrap_or_default(),
                            worktree_path: lane.worktree_path.to_string_lossy().into_owned(),
                            base_commit: base_commit.clone(),
                            head_commit: None,
                            created_utc: now.clone(),
                            updated_utc: now.clone(),
                        },
                    },
                })?;

                // Dispatch-time PB001 preflight when dependent task starts from a later commit.
                if base_commit != order_base
                    && self.config.run_baseline
                    && matches!(
                        run_dispatch_preflight(&lane.worktree_path, task, &proj.check_config),
                        Ok(PreflightOutcome::AlreadyPassingContractWrong)
                    )
                {
                    let _ = self.wt_mgr.retire(&lane, &[], &[]);
                    let _ = self.transition_order(
                        &order,
                        format!("preflight-block-{order_id}-r{}", order.revision.get()),
                        HarnessOrderEvent::Block {
                            reason: format!(
                                "dispatch preflight PB001 failed: checks for `{}` already pass at {base_commit}",
                                task.key
                            ),
                        },
                    );
                    continue;
                }

                // Transition core Store task: Ready -> Claimed -> Running.
                let contract = snap
                    .projection
                    .tasks
                    .get(&task_id)
                    .ok_or_else(|| {
                        CaptainError::Invalid(format!("task {task_id} not found in store"))
                    })?
                    .contract
                    .clone();
                self.claim_and_start_task(order_id, &contract, &attempt_id)?;

                let reservation = self.store.harness(HarnessCommandEnvelope {
                    command_id: format!("start-attempt-{}", attempt_id.as_str()),
                    observed_utc: self.clock.now_utc().to_rfc3339(),
                    command: HarnessCommand::ReserveWorker {
                        expected_revision: order.revision.clone(),
                        expected_captain_epoch: order.captain_epoch.clone(),
                        ceiling_microusd: DecimalU64::new(ceiling),
                        attempt: HarnessAttemptRecord {
                            schema_version: HARNESS_SCHEMA_VERSION,
                            attempt_id: attempt_id.clone(),
                            order_id: order_id.to_owned(),
                            task_id: task_id.clone(),
                            attempt_number: next_att_num,
                            counted_attempt: true,
                            state: HarnessAttemptState::Running,
                            reject_reason: None,
                            lane_id: Some(lane_id.clone()),
                            profile_id: model.id.clone(),
                            requested_model: model.provider_model.clone(),
                            observed_model: None,
                            requested_effort: Some(effort.clone()),
                            provider_session_id: None,
                            candidate_commit: None,
                            usage: HarnessUsageTotals::default(),
                            started_utc: self.clock.now_utc().to_rfc3339(),
                            finished_utc: None,
                        },
                    },
                })?;

                if reservation.duplicate {
                    return Err(CaptainError::Invalid(
                        "worker reservation already consumed".into(),
                    ));
                }

                // Build worker brief with accepted dependency handoffs, prior failure digest, and operator notes.
                let dep_handoffs: Vec<(String, String, String)> = task
                    .depends_on
                    .iter()
                    .chain(&task.cross_project_after)
                    .filter_map(|dk| {
                        task_handoffs
                            .get(dk)
                            .map(|(c, s)| (dk.clone(), c.clone(), s.clone()))
                    })
                    .collect();
                let notes = self
                    .operator_notes
                    .lock()
                    .ok()
                    .and_then(|g| g.get(&task.key).cloned())
                    .unwrap_or_default();
                let brief = render_worker_brief(
                    &contract,
                    next_att_num,
                    &dep_handoffs,
                    task_last_verdict.get(&task.key),
                    &notes,
                );

                let run_id = format!("wrk-{order_id}-{}-a{next_att_num}", task.key);
                let mut env = proj.worker_env.clone();
                env.insert("ADMIRALTY_TASK_KEY".into(), task.key.clone());
                env.insert("ADMIRALTY_ATTEMPT_NUMBER".into(), next_att_num.to_string());
                env.insert("ADMIRALTY_MODEL_ID".into(), model.id.clone());

                report.worker_launches += 1;
                self.total_launches.fetch_add(1, Ordering::SeqCst);

                let _handle = self.executor.start(StartRunRequest {
                    run_id: run_id.clone(),
                    role: HarnessRole::Worker,
                    model: model.clone(),
                    effort,
                    lane_root: lane.worktree_path.clone(),
                    cwd: lane.worktree_path.clone(),
                    brief_rel_path: ".admiralty/brief.md".into(),
                    brief_markdown: brief.markdown,
                    permissions: proj.permissions,
                    allow_bypass: proj.allow_bypass,
                    allow_unknown_dialect: true,
                    session: SessionMode::Fresh,
                    probe,
                    output_schema_path: None,
                    max_turns: None,
                    max_budget_microusd: Some(ceiling),
                    mcp_config: None,
                    extra_read_dirs: Vec::new(),
                    project_env: env,
                    auth_env_passthrough: proj.auth_env_passthrough.clone(),
                    deadline_override: Some(proj.worker_deadline),
                    stall_timeout_override: Some(Duration::from_secs(600)),
                })?;

                let exit_rec = self
                    .executor
                    .wait_for_exit(&run_id, proj.worker_deadline + Duration::from_secs(10))?;

                let usage = settle_usage_for_provider(&model.provider, &exit_rec.usage);
                self.store.harness(HarnessCommandEnvelope {
                    command_id: format!("usage-{attempt_id}"),
                    observed_utc: self.clock.now_utc().to_rfc3339(),
                    command: HarnessCommand::SettleWorker {
                        attempt_id: attempt_id.clone(),
                        usage,
                    },
                })?;

                let handoff = fs::read_to_string(lane.worktree_path.join(HANDOFF_REL_PATH))
                    .ok()
                    .and_then(|raw| serde_json::from_str::<HarnessWorkerHandoff>(&raw).ok());

                // Classify non-functional provider failures FIRST (I10: NEVER burn attempt or escalate tier!).
                if let Some(non_func_reason) = exit_rec.exit_class.to_reject_reason()
                    && !non_func_reason.consumes_attempt()
                {
                    if non_func_reason == HarnessRejectReason::ProviderQuota
                        && let Some(pool) = &model.pool
                    {
                        let _ = self.store.harness(HarnessCommandEnvelope {
                            command_id: format!("pool-backoff-{pool}-{}", attempt_id.as_str()),
                            observed_utc: self.clock.now_utc().to_rfc3339(),
                            command: HarnessCommand::SetPoolBackoff {
                                pool_id: pool.clone(),
                                exhausted_until_utc: Some(
                                    (self.clock.now_utc() + chrono::Duration::seconds(1800))
                                        .to_rfc3339(),
                                ),
                                backoff_secs: 1800,
                                failure_count: 1,
                                last_reason: Some("provider_quota".into()),
                            },
                        });
                    }
                    self.update_attempt_rejected(
                        &attempt_id,
                        non_func_reason,
                        exit_rec.summary.observed_model.clone(),
                        exit_rec.summary.provider_session_id.clone(),
                        None,
                    )?;
                    self.close_and_retry_task(
                        order_id,
                        &task_id,
                        &attempt_id,
                        &format!("provider outage ({non_func_reason:?}); attempt not consumed"),
                    )?;
                    let _ = self.wt_mgr.retire(&lane, &[], &proj.snapshot_exclude);
                    self.update_lane_state(&lane_id, HarnessLaneState::Abandoned, None)?;
                    // Note: intentionally DO NOT increment task_counted_attempts, task_tier_attempts,
                    // or set task_last_failure so the exact same tier retries cleanly!
                    continue;
                }

                // Seal candidate commit and verify path scope (I5).
                let seal = seal_and_check_scope(
                    &self.wt_mgr,
                    &lane,
                    &contract,
                    &proj.protected_paths,
                    &model.provider_model,
                    &run_id,
                    &proj.snapshot_exclude,
                )?;

                match seal {
                    SealOutcome::NoChanges => {
                        let verdict = record_rejection_verdict(
                            &self.store,
                            &self.ledger,
                            order_id,
                            &contract,
                            &attempt_id,
                            &base_commit,
                            HarnessRejectReason::NoChanges,
                            Vec::new(),
                            Vec::new(),
                            "worker exited without modifying any tracked files".into(),
                        )?;
                        task_last_verdict.insert(task.key.clone(), verdict);
                        self.handle_functional_rejection(
                            &order,
                            task,
                            &model,
                            &attempt_id,
                            &lane,
                            &lane_id,
                            HarnessRejectReason::NoChanges,
                            exit_rec.summary.observed_model,
                            exit_rec.summary.provider_session_id,
                            None,
                            handoff.as_ref(),
                            &mut task_current_model,
                            &mut task_last_failure,
                            &mut task_tier_attempts,
                            &mut task_counted_attempts,
                            &mut decision_counts,
                            &mut report.decision_runs,
                            false,
                        )?;
                        continue;
                    }
                    SealOutcome::ScopeViolation {
                        head_commit,
                        changed_paths,
                        offending_paths,
                    } => {
                        let verdict = record_rejection_verdict(
                            &self.store,
                            &self.ledger,
                            order_id,
                            &contract,
                            &attempt_id,
                            &head_commit,
                            HarnessRejectReason::ScopeViolation,
                            changed_paths,
                            offending_paths.clone(),
                            format!(
                                "out-of-scope paths modified: {}",
                                offending_paths.join(", ")
                            ),
                        )?;
                        task_last_verdict.insert(task.key.clone(), verdict);
                        self.handle_functional_rejection(
                            &order,
                            task,
                            &model,
                            &attempt_id,
                            &lane,
                            &lane_id,
                            HarnessRejectReason::ScopeViolation,
                            exit_rec.summary.observed_model,
                            exit_rec.summary.provider_session_id,
                            Some(head_commit),
                            handoff.as_ref(),
                            &mut task_current_model,
                            &mut task_last_failure,
                            &mut task_tier_attempts,
                            &mut task_counted_attempts,
                            &mut decision_counts,
                            &mut report.decision_runs,
                            false,
                        )?;
                        continue;
                    }
                    SealOutcome::Sealed {
                        head_commit,
                        changed_paths,
                        ..
                    } => {
                        self.update_lane_state(
                            &lane_id,
                            HarnessLaneState::Sealed,
                            Some(head_commit.clone()),
                        )?;
                        let candidate_ref = format!("harness:{lane_id}:{head_commit}");
                        self.submit_candidate(order_id, &task_id, &attempt_id, &candidate_ref)?;

                        let mut ver_seq = self
                            .verifier_seq
                            .lock()
                            .map_err(|_| CaptainError::Invalid("verifier_seq poisoned".into()))?;
                        let merge_res = self.merge_train.integrate_candidate(
                            &self.store,
                            &self.ledger,
                            &mut ver_seq,
                            order_id,
                            &lane,
                            &contract,
                            &attempt_id,
                            &head_commit,
                            &candidate_ref,
                            &changed_paths,
                            &proj.integration_checks,
                            &proj.check_config,
                            None,
                            true,
                        )?;
                        drop(ver_seq);

                        match merge_res {
                            MergeOutcome::Merged {
                                rebased_commit,
                                verdict,
                                retired_cleanly,
                                ..
                            } => {
                                self.update_attempt_accepted(
                                    &attempt_id,
                                    exit_rec.summary.observed_model,
                                    exit_rec.summary.provider_session_id,
                                    rebased_commit.clone(),
                                )?;
                                self.update_lane_state(
                                    &lane_id,
                                    if retired_cleanly {
                                        HarnessLaneState::Retired
                                    } else {
                                        HarnessLaneState::Merged
                                    },
                                    Some(rebased_commit.clone()),
                                )?;
                                let summary = handoff
                                    .map(|h| h.summary)
                                    .unwrap_or_else(|| verdict.summary.clone());
                                task_handoffs.insert(task.key.clone(), (rebased_commit, summary));
                                task_last_verdict.remove(&task.key);
                            }
                            MergeOutcome::Rejected { verdict } => {
                                let reason = verdict
                                    .reject_reason
                                    .unwrap_or(HarnessRejectReason::CheckFailed);
                                task_last_verdict.insert(task.key.clone(), verdict);
                                self.handle_functional_rejection(
                                    &order,
                                    task,
                                    &model,
                                    &attempt_id,
                                    &lane,
                                    &lane_id,
                                    reason,
                                    exit_rec.summary.observed_model,
                                    exit_rec.summary.provider_session_id,
                                    Some(head_commit),
                                    handoff.as_ref(),
                                    &mut task_current_model,
                                    &mut task_last_failure,
                                    &mut task_tier_attempts,
                                    &mut task_counted_attempts,
                                    &mut decision_counts,
                                    &mut report.decision_runs,
                                    true, // DecideCandidate(false) already closed task to Failed
                                )?;
                            }
                            MergeOutcome::Conflict { paths } => {
                                // MergeConflict does NOT consume a coding attempt (I10)!
                                self.update_attempt_rejected(
                                    &attempt_id,
                                    HarnessRejectReason::MergeConflict,
                                    exit_rec.summary.observed_model,
                                    exit_rec.summary.provider_session_id,
                                    Some(head_commit),
                                )?;
                                self.close_and_retry_task(
                                    order_id,
                                    &task_id,
                                    &attempt_id,
                                    &format!("rebase conflict on {}", paths.join(", ")),
                                )?;
                                let _ = self.wt_mgr.retire(&lane, &[], &proj.snapshot_exclude);
                                self.update_lane_state(
                                    &lane_id,
                                    HarnessLaneState::Abandoned,
                                    None,
                                )?;
                            }
                        }
                    }
                }
            } else if order.state == HarnessOrderState::Integrating {
                // Transition Integrating -> Delivering, then run ProjectGate delivery for each target.
                let delivering = self.transition_order(
                    &order,
                    format!("begin-deliver-{order_id}-r{}", order.revision.get()),
                    HarnessOrderEvent::IntegrationPassed,
                )?;
                let _ = delivering;
                continue;
            } else if order.state == HarnessOrderState::Delivering {
                let mut all_delivered = true;
                let mut conflict_or_fail_reason: Option<String> = None;

                for target in &order.spec.targets {
                    let proj = self.project_ctx(&target.project_id)?;
                    let original_base = proposal
                        .base_commits
                        .get(target.project_id.as_str())
                        .cloned()
                        .unwrap_or_else(|| {
                            resolve_git_commit(&proj.repo_path, &target.base_ref)
                                .unwrap_or_default()
                        });
                    let mut final_checks = proj.final_checks.clone();
                    final_checks.extend(proposal.final_checks.iter().map(|c| c.to_check_spec()));
                    let pr_body = format!(
                        "## Admiralty Work Order `{}` — {}\n\n- Accepted tasks: {}\n- Execution profile: `trusted_local`\n\nAdmiralty-Order: {}\n",
                        order.order_id,
                        order.spec.title,
                        proposal.tasks.len(),
                        order.order_id,
                    );
                    let dcfg = DeliveryTargetConfig {
                        project_id: proj.project_id.clone(),
                        repo_path: proj.repo_path.clone(),
                        forge: proj.forge,
                        repository_slug: proj.repository_slug.clone(),
                        remote_name: proj.remote_name.clone(),
                        base_ref: target.base_ref.clone(),
                        original_base_commit: original_base,
                        deliver_mode: target.deliver,
                        auto_merge: proj.auto_merge,
                        pr_ordinal: 1,
                        final_checks,
                        check_config: proj.check_config.clone(),
                        pr_body_markdown: pr_body,
                    };
                    let outcome = deliver_order_target(
                        &self.project_gate,
                        &self.wt_mgr,
                        forge.as_deref_mut(),
                        &order.spec,
                        &dcfg,
                    )?;
                    match &outcome {
                        DeliveryOutcome::RebaseConflict { paths } => {
                            all_delivered = false;
                            conflict_or_fail_reason = Some(format!(
                                "final gate rebase conflict on {}",
                                paths.join(", ")
                            ));
                        }
                        DeliveryOutcome::FinalChecksFailed { .. } => {
                            all_delivered = false;
                            conflict_or_fail_reason =
                                Some("final checks failed in delivery gate".into());
                        }
                        _ => {}
                    }
                    report.deliveries.push(outcome);
                }

                if all_delivered {
                    let _ = self.transition_order(
                        &order,
                        format!("delivered-{order_id}-r{}", order.revision.get()),
                        HarnessOrderEvent::DeliverCompleted,
                    )?;
                } else {
                    let _ = self.transition_order(
                        &order,
                        format!("deliver-block-{order_id}-r{}", order.revision.get()),
                        HarnessOrderEvent::Block {
                            reason: conflict_or_fail_reason
                                .unwrap_or_else(|| "delivery failed".into()),
                        },
                    )?;
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_functional_rejection(
        &self,
        order: &HarnessOrderRecord,
        task: &HarnessPlannedTask,
        model: &ModelSpec,
        attempt_id: &AttemptId,
        lane: &admiralty_runtime::workspace::worktree::ManagedLane,
        lane_id: &str,
        reason: HarnessRejectReason,
        observed_model: Option<String>,
        provider_session_id: Option<String>,
        candidate_commit: Option<String>,
        handoff: Option<&HarnessWorkerHandoff>,
        task_current_model: &mut BTreeMap<String, String>,
        task_last_failure: &mut BTreeMap<String, FailureReason>,
        task_tier_attempts: &mut BTreeMap<String, BTreeMap<i32, u16>>,
        task_counted_attempts: &mut BTreeMap<String, u32>,
        decision_counts: &mut BTreeMap<String, u32>,
        decision_runs: &mut u32,
        already_failed_in_store: bool,
    ) -> Result<(), CaptainError> {
        let task_id = task
            .task_id_for_order(&order.order_id)
            .map_err(|e| CaptainError::Invalid(e.to_string()))?;

        self.update_attempt_rejected(
            attempt_id,
            reason,
            observed_model,
            provider_session_id,
            candidate_commit,
        )?;

        let counted = task_counted_attempts.entry(task.key.clone()).or_insert(0);
        *counted += 1;
        let tier_map = task_tier_attempts.entry(task.key.clone()).or_default();
        let tier_used = tier_map.entry(model.tier).or_insert(0);
        *tier_used += 1;
        task_current_model.insert(task.key.clone(), model.id.clone());
        task_last_failure.insert(
            task.key.clone(),
            match reason {
                HarnessRejectReason::CheckFailed => FailureReason::TestFail,
                _ => FailureReason::Failure,
            },
        );

        let decision = next_retry_action(
            reason,
            *counted,
            u32::from(*tier_used),
            u32::from(model.task_max_attempts),
            self.config.max_attempts_per_task,
            model.escalate_to.as_deref(),
            model.pool.as_deref(),
        );

        match decision {
            HarnessRetryDecision::RetrySameTier | HarnessRetryDecision::Escalate { .. } => {
                if already_failed_in_store {
                    self.retry_failed_task(&order.order_id, &task_id, attempt_id)?;
                } else {
                    self.close_and_retry_task(
                        &order.order_id,
                        &task_id,
                        attempt_id,
                        &format!("retrying after {reason:?}"),
                    )?;
                }
                let proj = self.project_ctx(&task.project_id)?;
                let _ = self.wt_mgr.retire(lane, &[], &proj.snapshot_exclude);
                self.update_lane_state(lane_id, HarnessLaneState::Abandoned, None)?;
                Ok(())
            }
            HarnessRetryDecision::AskCaptain | HarnessRetryDecision::NeedsAttention { .. } => {
                // Attempt bounded read-only Captain decision job if configured and under cap.
                let mut block_reason =
                    format!("task `{}` exhausted retries ({reason:?})", task.key);
                if let Some(cap_model_id) = &self.config.captain_model_id
                    && let Some(cap_model) = self
                        .config
                        .models
                        .models
                        .iter()
                        .find(|m| &m.id == cap_model_id)
                        .cloned()
                    && let Some(cap_probe) = self.config.probes.get(cap_model_id).cloned()
                {
                    let dcount = decision_counts.entry(task.key.clone()).or_insert(0);
                    if *dcount < MAX_DECISIONS_PER_TASK {
                        let next_dcount = *dcount + 1;
                        let proj = self.project_ctx(&task.project_id)?;
                        match run_captain_decision_job(
                            &self.store,
                            &self.executor,
                            &lane.worktree_path,
                            order,
                            &task.key,
                            &task.objective,
                            *counted,
                            next_dcount,
                            None,
                            handoff,
                            &DecisionJobConfig {
                                model: cap_model,
                                effort: self.config.captain_effort.clone(),
                                probe: cap_probe,
                                project_env: proj.worker_env.clone(),
                                deadline: Duration::from_secs(180),
                            },
                        ) {
                            Ok(cap_dec) => {
                                *dcount = next_dcount;
                                *decision_runs += 1;
                                self.total_launches.fetch_add(1, Ordering::SeqCst);
                                let _ = self.store.harness(HarnessCommandEnvelope {
                                    command_id: format!(
                                        "capdec-{}-{}-d{}",
                                        order.order_id, task.key, *dcount
                                    ),
                                    observed_utc: self.clock.now_utc().to_rfc3339(),
                                    command: HarnessCommand::RecordDecision {
                                        decision_id: format!("dec-{}-d{}", task.key, *dcount),
                                        order_id: order.order_id.clone(),
                                        task_id: Some(task_id.clone()),
                                        decision_kind: "captain_exception".into(),
                                        payload_json: serde_json::to_string(&cap_dec)
                                            .unwrap_or_else(|_| "{}".into()),
                                    },
                                });
                                if let CaptainDecision::ReviseTask { extra_note, .. }
                                | CaptainDecision::AnswerQuestion {
                                    answer: extra_note, ..
                                } = cap_dec
                                {
                                    self.add_task_note(&task.key, extra_note);
                                    if already_failed_in_store {
                                        self.retry_failed_task(
                                            &order.order_id,
                                            &task_id,
                                            attempt_id,
                                        )?;
                                    } else {
                                        self.close_and_retry_task(
                                            &order.order_id,
                                            &task_id,
                                            attempt_id,
                                            "retrying with captain decision guidance",
                                        )?;
                                    }
                                    let _ = self.wt_mgr.retire(lane, &[], &proj.snapshot_exclude);
                                    self.update_lane_state(
                                        lane_id,
                                        HarnessLaneState::Abandoned,
                                        None,
                                    )?;
                                    return Ok(());
                                }
                            }
                            Err(DecisionError::BudgetBlocked(msg)) => {
                                block_reason = msg;
                            }
                            Err(_) => {
                                *dcount = next_dcount;
                                *decision_runs += 1;
                                self.total_launches.fetch_add(1, Ordering::SeqCst);
                            }
                        }
                    }
                }
                let _ = self.transition_order(
                    order,
                    format!(
                        "task-block-{}-{}-r{}",
                        order.order_id,
                        task.key,
                        order.revision.get()
                    ),
                    HarnessOrderEvent::Block {
                        reason: block_reason,
                    },
                )?;
                Ok(())
            }
            HarnessRetryDecision::WaitForPool { .. }
            | HarnessRetryDecision::SpawnConflictResolver => {
                if already_failed_in_store {
                    self.retry_failed_task(&order.order_id, &task_id, attempt_id)?;
                } else {
                    self.close_and_retry_task(
                        &order.order_id,
                        &task_id,
                        attempt_id,
                        "re-queued after non-coding condition",
                    )?;
                }
                Ok(())
            }
        }
    }

    fn select_worker_model(
        &self,
        spec: &HarnessOrderSpec,
        task: &HarnessPlannedTask,
        current_model: Option<&str>,
        last_failure: Option<FailureReason>,
        attempts_by_tier: Option<&BTreeMap<i32, u16>>,
    ) -> Result<ModelSpec, CaptainError> {
        let mut req_caps: BTreeSet<String> = task.required_capabilities.iter().cloned().collect();
        if req_caps.is_empty() {
            req_caps.insert("coding".into());
        }
        let req = SelectionRequest {
            required_capabilities: req_caps,
            pinned_model: spec.requested_worker_profile.clone(),
            current_model: current_model.map(str::to_owned),
            attempts_by_tier: attempts_by_tier.cloned().unwrap_or_default(),
            last_failure,
            allow_escalation: true,
            allow_capacity_fallback: true,
        };
        match self
            .config
            .models
            .select(&req, &CapacitySnapshot::default())
            .map_err(|e| CaptainError::Invalid(format!("model selection error: {e}")))?
        {
            SelectionOutcome::Selected { model_id, .. } => self
                .config
                .models
                .models
                .iter()
                .find(|m| m.id == model_id)
                .cloned()
                .ok_or_else(|| {
                    CaptainError::Invalid(format!("selected model `{model_id}` vanished"))
                }),
            SelectionOutcome::Waiting { reason, .. } => Err(CaptainError::Invalid(format!(
                "no runnable worker model available for `{}`: {reason:?}",
                task.key
            ))),
        }
    }

    fn load_order(&self, order_id: &str) -> Result<HarnessOrderRecord, CaptainError> {
        match self.store.harness_query(HarnessQuery::GetOrder {
            order_id: order_id.to_owned(),
        })? {
            HarnessQueryResult::Order(Some(rec)) => Ok(rec),
            _ => Err(CaptainError::Invalid(format!("unknown order `{order_id}`"))),
        }
    }

    fn load_plan(
        &self,
        order_id: &str,
        plan_revision: u32,
    ) -> Result<HarnessPlanProposal, CaptainError> {
        match self.store.harness_query(HarnessQuery::GetPlan {
            order_id: order_id.to_owned(),
            plan_revision,
        })? {
            HarnessQueryResult::Plan(Some((proposal, _))) => Ok(proposal),
            _ => Err(CaptainError::Invalid(format!(
                "plan revision {plan_revision} not found for order `{order_id}`"
            ))),
        }
    }

    fn project_ctx(&self, project_id: &ProjectId) -> Result<&CaptainProjectContext, CaptainError> {
        self.projects
            .get(project_id.as_str())
            .ok_or_else(|| CaptainError::Invalid(format!("unregistered project `{project_id}`")))
    }

    fn transition_order(
        &self,
        order: &HarnessOrderRecord,
        command_id: String,
        event: HarnessOrderEvent,
    ) -> Result<HarnessOrderRecord, CaptainError> {
        self.store.harness(HarnessCommandEnvelope {
            command_id,
            observed_utc: self.clock.now_utc().to_rfc3339(),
            command: HarnessCommand::TransitionOrder {
                order_id: order.order_id.clone(),
                expected_revision: order.revision.clone(),
                expected_captain_epoch: order.captain_epoch.clone(),
                event,
            },
        })?;
        self.load_order(&order.order_id)
    }

    fn claim_and_start_task(
        &self,
        order_id: &str,
        contract: &TaskContract,
        attempt_id: &AttemptId,
    ) -> Result<(), CaptainError> {
        let mut wseq = self
            .worker_seq
            .lock()
            .map_err(|_| CaptainError::Invalid("worker_seq poisoned".into()))?;
        let owner =
            PrincipalId::new(WORKER_PRODUCER).map_err(|e| CaptainError::Invalid(e.to_string()))?;
        let now = self.clock.now_utc().to_rfc3339();

        *wseq += 1;
        self.store.append(
            SourceIdentity {
                producer_id: WORKER_PRODUCER.into(),
                incarnation: format!("order-{order_id}"),
                sequence: wseq.to_string(),
            },
            DomainEvent::TaskClaimed {
                task_id: contract.task_id.clone(),
                revision: contract.revision,
                attempt_id: attempt_id.clone(),
                owner,
            },
            now.clone(),
        )?;

        *wseq += 1;
        self.store.append(
            SourceIdentity {
                producer_id: WORKER_PRODUCER.into(),
                incarnation: format!("order-{order_id}"),
                sequence: wseq.to_string(),
            },
            DomainEvent::TaskStarted {
                task_id: contract.task_id.clone(),
                attempt_id: attempt_id.clone(),
            },
            now,
        )?;
        Ok(())
    }

    fn submit_candidate(
        &self,
        order_id: &str,
        task_id: &TaskId,
        attempt_id: &AttemptId,
        candidate_ref: &str,
    ) -> Result<(), CaptainError> {
        let mut wseq = self
            .worker_seq
            .lock()
            .map_err(|_| CaptainError::Invalid("worker_seq poisoned".into()))?;
        *wseq += 1;
        self.store.append(
            SourceIdentity {
                producer_id: WORKER_PRODUCER.into(),
                incarnation: format!("order-{order_id}"),
                sequence: wseq.to_string(),
            },
            DomainEvent::CandidateSubmitted {
                task_id: task_id.clone(),
                attempt_id: attempt_id.clone(),
                candidate_ref: candidate_ref.to_owned(),
            },
            self.clock.now_utc().to_rfc3339(),
        )?;
        Ok(())
    }

    fn close_and_retry_task(
        &self,
        order_id: &str,
        task_id: &TaskId,
        attempt_id: &AttemptId,
        reason: &str,
    ) -> Result<(), CaptainError> {
        let closure_digest = content_digest(&(attempt_id.as_str(), reason))
            .map_err(|e| CaptainError::Invalid(format!("closure digest: {e}")))?;
        let mut cseq = self
            .captain_seq
            .lock()
            .map_err(|_| CaptainError::Invalid("captain_seq poisoned".into()))?;
        let actor = PrincipalId::new(HARNESS_CAPTAIN_PRODUCER)
            .map_err(|e| CaptainError::Invalid(e.to_string()))?;

        // Step 1: CloseAttempt -> Failed
        let snap1 = self.store.snapshot()?;
        let tv1 = snap1
            .projection
            .tasks
            .get(task_id)
            .ok_or_else(|| CaptainError::Invalid(format!("task {task_id} missing")))?;
        let digest1 =
            content_digest(tv1).map_err(|e| CaptainError::Invalid(format!("task digest: {e}")))?;
        *cseq += 1;
        self.store.execute_lifecycle(
            SourceIdentity {
                producer_id: HARNESS_CAPTAIN_PRODUCER.into(),
                incarnation: format!("order-{order_id}"),
                sequence: cseq.to_string(),
            },
            LifecycleCommand {
                protocol_version: 2,
                task_id: task_id.clone(),
                expected_task_digest: digest1,
                actor: actor.clone(),
                action: LifecycleAction::CloseAttempt {
                    attempt_id: attempt_id.clone(),
                    closure_digest: closure_digest.clone(),
                    reason: reason.chars().take(500).collect(),
                    cancelled: false,
                },
            },
            self.clock.now_utc().to_rfc3339(),
            None,
        )?;

        // Step 2: Retry -> Ready
        let snap2 = self.store.snapshot()?;
        let tv2 = snap2
            .projection
            .tasks
            .get(task_id)
            .ok_or_else(|| CaptainError::Invalid(format!("task {task_id} missing")))?;
        let digest2 =
            content_digest(tv2).map_err(|e| CaptainError::Invalid(format!("task digest: {e}")))?;
        *cseq += 1;
        self.store.execute_lifecycle(
            SourceIdentity {
                producer_id: HARNESS_CAPTAIN_PRODUCER.into(),
                incarnation: format!("order-{order_id}"),
                sequence: cseq.to_string(),
            },
            LifecycleCommand {
                protocol_version: 2,
                task_id: task_id.clone(),
                expected_task_digest: digest2,
                actor,
                action: LifecycleAction::Retry {
                    attempt_id: attempt_id.clone(),
                    closure_digest,
                },
            },
            self.clock.now_utc().to_rfc3339(),
            None,
        )?;
        Ok(())
    }

    fn retry_failed_task(
        &self,
        order_id: &str,
        task_id: &TaskId,
        attempt_id: &AttemptId,
    ) -> Result<(), CaptainError> {
        let snap = self.store.snapshot()?;
        let tv = snap
            .projection
            .tasks
            .get(task_id)
            .ok_or_else(|| CaptainError::Invalid(format!("task {task_id} missing")))?;
        let closure_digest = tv
            .lifecycle
            .as_ref()
            .and_then(|l| l.closure_digest.clone())
            .ok_or_else(|| CaptainError::Invalid("failed task missing closure_digest".into()))?;
        let expected_task_digest =
            content_digest(tv).map_err(|e| CaptainError::Invalid(format!("task digest: {e}")))?;

        let mut cseq = self
            .captain_seq
            .lock()
            .map_err(|_| CaptainError::Invalid("captain_seq poisoned".into()))?;
        *cseq += 1;
        self.store.execute_lifecycle(
            SourceIdentity {
                producer_id: HARNESS_CAPTAIN_PRODUCER.into(),
                incarnation: format!("order-{order_id}"),
                sequence: cseq.to_string(),
            },
            LifecycleCommand {
                protocol_version: 2,
                task_id: task_id.clone(),
                expected_task_digest,
                actor: PrincipalId::new(HARNESS_CAPTAIN_PRODUCER)
                    .map_err(|e| CaptainError::Invalid(e.to_string()))?,
                action: LifecycleAction::Retry {
                    attempt_id: attempt_id.clone(),
                    closure_digest,
                },
            },
            self.clock.now_utc().to_rfc3339(),
            None,
        )?;
        Ok(())
    }

    fn update_attempt_accepted(
        &self,
        attempt_id: &AttemptId,
        observed_model: Option<String>,
        provider_session_id: Option<String>,
        candidate_commit: String,
    ) -> Result<(), CaptainError> {
        let now = self.clock.now_utc().to_rfc3339();
        self.store.harness(HarnessCommandEnvelope {
            command_id: format!("att-exited-{}", attempt_id.as_str()),
            observed_utc: now.clone(),
            command: HarnessCommand::UpdateAttempt {
                attempt_id: attempt_id.clone(),
                state: HarnessAttemptState::Exited,
                reject_reason: None,
                observed_model: observed_model.clone(),
                provider_session_id: provider_session_id.clone(),
                candidate_commit: Some(candidate_commit.clone()),
                finished_utc: None,
            },
        })?;
        self.store.harness(HarnessCommandEnvelope {
            command_id: format!("att-verifying-{}", attempt_id.as_str()),
            observed_utc: now.clone(),
            command: HarnessCommand::UpdateAttempt {
                attempt_id: attempt_id.clone(),
                state: HarnessAttemptState::Verifying,
                reject_reason: None,
                observed_model: None,
                provider_session_id: None,
                candidate_commit: None,
                finished_utc: None,
            },
        })?;
        self.store.harness(HarnessCommandEnvelope {
            command_id: format!("att-accepted-{}", attempt_id.as_str()),
            observed_utc: now.clone(),
            command: HarnessCommand::UpdateAttempt {
                attempt_id: attempt_id.clone(),
                state: HarnessAttemptState::Accepted,
                reject_reason: None,
                observed_model: None,
                provider_session_id: None,
                candidate_commit: Some(candidate_commit),
                finished_utc: Some(now),
            },
        })?;
        Ok(())
    }

    fn update_attempt_rejected(
        &self,
        attempt_id: &AttemptId,
        reason: HarnessRejectReason,
        observed_model: Option<String>,
        provider_session_id: Option<String>,
        candidate_commit: Option<String>,
    ) -> Result<(), CaptainError> {
        let now = self.clock.now_utc().to_rfc3339();
        self.store.harness(HarnessCommandEnvelope {
            command_id: format!("att-rejected-{}", attempt_id.as_str()),
            observed_utc: now.clone(),
            command: HarnessCommand::UpdateAttempt {
                attempt_id: attempt_id.clone(),
                state: HarnessAttemptState::Rejected,
                reject_reason: Some(reason),
                observed_model,
                provider_session_id,
                candidate_commit,
                finished_utc: Some(now),
            },
        })?;
        Ok(())
    }

    fn update_lane_state(
        &self,
        lane_id: &str,
        state: HarnessLaneState,
        head_commit: Option<String>,
    ) -> Result<(), CaptainError> {
        let now = self.clock.now_utc().to_rfc3339();
        self.store.harness(HarnessCommandEnvelope {
            command_id: format!("lane-{lane_id}-{}", state.as_str()),
            observed_utc: now,
            command: HarnessCommand::UpdateLaneState {
                lane_id: lane_id.to_owned(),
                state,
                head_commit,
            },
        })?;
        Ok(())
    }
}

fn select_ready_tasks<'a>(
    proposal: &'a HarnessPlanProposal,
    snap: &admiralty_store::Snapshot,
    order_id: &str,
) -> Vec<&'a HarnessPlannedTask> {
    select_dispatchable_tasks(proposal, &snap.projection.tasks, order_id)
}

fn count_accepted_tasks(snap: &admiralty_store::Snapshot, order_id: &str) -> usize {
    let prefix = format!("{order_id}.");
    snap.projection
        .tasks
        .iter()
        .filter(|(id, view)| {
            id.as_str().starts_with(&prefix) && view.state == SchedulingState::Accepted
        })
        .count()
}

fn recover_producer_sequences(store: &Store) -> Result<(u64, u64, u64), CaptainError> {
    let snap = store.snapshot()?;
    let floor = snap.cursor.event_seq.parse::<u64>().unwrap_or(0);
    Ok((floor, floor, floor))
}

fn resolve_git_commit(repo_path: &std::path::Path, rev: &str) -> Result<String, CaptainError> {
    let git_bin = [
        "/usr/bin/git",
        "/bin/git",
        "/usr/local/bin/git",
        "/opt/homebrew/bin/git",
    ]
    .into_iter()
    .find(|p| std::path::Path::new(p).is_file())
    .ok_or_else(|| CaptainError::Invalid("git executable not found".into()))?;
    let target = format!("{rev}^{{commit}}");
    let out = Command::new(git_bin)
        .args(["rev-parse", "--verify", &target])
        .current_dir(repo_path)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| CaptainError::Invalid(e.to_string()))?;
    if !out.status.success() {
        return Err(CaptainError::Invalid(format!(
            "cannot resolve git ref `{rev}` in {}: {}",
            repo_path.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// Helper to create a valid default `HarnessOrderSpec` for simple single-repo CLI orders.
pub fn build_simple_order_spec(
    order_id: String,
    project_id: ProjectId,
    base_ref: String,
    deliver: HarnessDeliverMode,
    title: String,
    request_text: String,
    auto_approve: bool,
) -> Result<HarnessOrderSpec, CaptainError> {
    let root_id = admiralty_core::RootId::new(format!("root-{order_id}"))
        .map_err(|e| CaptainError::Invalid(e.to_string()))?;
    let spec = HarnessOrderSpec {
        schema_version: HARNESS_SCHEMA_VERSION,
        order_id,
        root_id,
        title,
        request_text: request_text.clone(),
        targets: vec![admiralty_core::harness::HarnessOrderTarget {
            project_id,
            base_ref,
            deliver,
        }],
        outcomes: vec![admiralty_core::harness::HarnessOutcomeSpec {
            id: "O1".into(),
            text: request_text
                .lines()
                .next()
                .unwrap_or("Complete work order")
                .chars()
                .take(200)
                .collect(),
            source_quote: None,
        }],
        budget: admiralty_core::harness::HarnessOrderBudget {
            max_cost_microusd: DecimalU64::new(50_000_000),
            max_input_tokens: DecimalU64::new(5_000_000),
            max_output_tokens: DecimalU64::new(1_000_000),
            max_wall_secs: 7_200,
            max_total_attempts: 40,
        },
        approval: if auto_approve {
            HarnessApprovalMode::Auto
        } else {
            HarnessApprovalMode::Review
        },
        requested_planner_profile: None,
        requested_worker_profile: None,
    };
    spec.validate()
        .map_err(|e| CaptainError::Invalid(e.to_string()))?;
    Ok(spec)
}

/// Helper verifying whether a task kind is a conflict/integration repair task.
pub fn is_repair_task_kind(kind: HarnessTaskKind) -> bool {
    matches!(
        kind,
        HarnessTaskKind::ConflictResolution | HarnessTaskKind::Integration
    )
}
