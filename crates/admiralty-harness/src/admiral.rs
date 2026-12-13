//! Multi-order Admiral fleet supervisor.
//!
//! Coordinates concurrent Captains across one or more repositories with:
//! - Weighted deficit round-robin fair slot allocation + starvation aging
//! - Host resource guards (load, memory, disk)
//! - Cross-Captain owned-path overlap detection (`warn` | `serialize` | `ask`)
//! - Provider pool exponential backoff & clock-driven recovery
//! - Deduplicated operator attention aggregation
//! - Strictly **0 Admiral model turns when the fleet is healthy** (**I11**).

use crate::{
    authority::DecisionLedger,
    captain::{CaptainError, CaptainProjectContext, CaptainRunner, CaptainRuntimeConfig, Clock},
    config::{
        HarnessConfig, OverlapPolicy, ProjectApprovalSetting, ProjectCheckConfig, ProjectConfig,
        WorkerPermissionMode,
    },
    delivery::ProjectGate,
    executor::{Executor, LocalExecutor, RunStateSummary},
    host_guard::HostGuard,
    worker_tokens::WorkerTokenRegistry,
};
use admiralty_core::{
    CheckSpec, ProjectId,
    harness::{
        ActiveUsage, AllocationSkipReason, AllocatorConfig, DeficitState, HARNESS_SCHEMA_VERSION,
        HarnessActiveRunInfo, HarnessAdapterSummary, HarnessAgentsResponse, HarnessAttentionItem,
        HarnessAttentionKind, HarnessDecisionEntry, HarnessHostCapacity, HarnessLaneState,
        HarnessMergeQueueItem, HarnessOrderDetailResponse, HarnessOrderEvent, HarnessOrderRecord,
        HarnessOrderState, HarnessPathOverlap, HarnessPlanProposal, HarnessPoolStatus,
        HarnessProjectEntry, HarnessSummary, HarnessSummaryResponse, HarnessWorktreesResponse,
        OrderDemand, SlotGrant, allocate_slots, evaluate_order_readiness, paths_overlap,
        select_dispatchable_tasks,
    },
    interfaces::DecimalU64,
};
use admiralty_runtime::{
    contract_checks::CheckRunConfig,
    integration::publisher::{GhForge, LocalForge},
    models::{ModelRegistry, Provider, RegistryFile},
    providers::adapter::{AdapterRegistry, PermissionProfile, ProbeReport, resolve_program},
    session::SessionLimits,
    workspace::worktree::{WorktreeConfig, WorktreeManager},
};
use admiralty_store::{
    Store, StoreError,
    harness::{
        HarnessCommand, HarnessCommandEnvelope, HarnessPoolRow, HarnessProjectRow, HarnessQuery,
        HarnessQueryResult, HarnessSummaryCounts,
    },
};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU32, Ordering},
    },
    time::Duration,
};
use thiserror::Error;
use tokio::sync::watch;

const MAX_BACKOFF_MULTIPLIER: u32 = 8;

#[derive(Debug, Error)]
pub enum AdmiralError {
    #[error("store error: {0}")]
    Store(#[from] StoreError),
    #[error("captain error: {0}")]
    Captain(#[from] CaptainError),
    #[error("config error: {0}")]
    Config(String),
    #[error("invalid admiral operation: {0}")]
    Invalid(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdmiralTickReport {
    pub host: HarnessHostCapacity,
    pub delayed_by_host_guard: bool,
    pub overlaps: Vec<HarnessPathOverlap>,
    pub serialized_orders: Vec<String>,
    pub grants: Vec<SlotGrant>,
    pub skipped: BTreeMap<String, AllocationSkipReason>,
    pub attention: Vec<HarnessAttentionItem>,
    pub admiral_model_turns: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShadowOrderReadinessDiff {
    pub order_id: String,
    pub admiral_ready_tasks: u16,
    pub captain_dispatchable_tasks: u16,
    pub parity: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShadowReadinessComparison {
    pub delayed_by_host_guard: bool,
    pub serialized_orders: Vec<String>,
    pub per_order: Vec<ShadowOrderReadinessDiff>,
    pub scheduler_grants: Vec<SlotGrant>,
    pub what_if_baseline_grants: Vec<SlotGrant>,
    pub all_orders_match: bool,
    pub grants_match: bool,
}

#[derive(Clone, Debug)]
pub struct AdmiralOptions {
    pub run_baseline: bool,
    pub simulated: bool,
    pub aging_secs: u64,
    pub worker_deadline: Duration,
}

impl Default for AdmiralOptions {
    fn default() -> Self {
        Self {
            run_baseline: true,
            simulated: false,
            aging_secs: admiralty_core::harness::DEFAULT_STARVATION_AGING_SECS,
            worker_deadline: Duration::from_secs(2700),
        }
    }
}

#[derive(Clone)]
pub enum AdmiralForge {
    None,
    Gh,
    Local(Arc<Mutex<LocalForge>>),
}

pub struct Admiral {
    store: Store,
    ledger: Arc<DecisionLedger>,
    config: HarnessConfig,
    models: ModelRegistry,
    probes: BTreeMap<String, ProbeReport>,
    wt_mgr: WorktreeManager,
    executor: Arc<LocalExecutor>,
    project_gate: Arc<ProjectGate>,
    host_guard: Arc<HostGuard>,
    clock: Arc<dyn Clock>,
    forge: AdmiralForge,
    worker_tokens: Arc<WorkerTokenRegistry>,
    options: AdmiralOptions,
    deficit_state: Mutex<DeficitState>,
    order_priorities: Mutex<BTreeMap<String, u8>>,
    running_orders: Mutex<BTreeSet<String>>,
    admiral_model_turns: AtomicU32,
}

impl Admiral {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        store: Store,
        ledger: Arc<DecisionLedger>,
        config: HarnessConfig,
        models: ModelRegistry,
        probes: BTreeMap<String, ProbeReport>,
        wt_mgr: WorktreeManager,
        executor: Arc<LocalExecutor>,
        host_guard: Arc<HostGuard>,
        clock: Arc<dyn Clock>,
        forge: AdmiralForge,
        options: AdmiralOptions,
    ) -> Self {
        Self {
            store,
            ledger,
            config,
            models,
            probes,
            wt_mgr,
            executor,
            project_gate: Arc::new(ProjectGate::new()),
            host_guard,
            clock,
            forge,
            worker_tokens: Arc::new(WorkerTokenRegistry::new()),
            options,
            deficit_state: Mutex::new(DeficitState::default()),
            order_priorities: Mutex::new(BTreeMap::new()),
            running_orders: Mutex::new(BTreeSet::new()),
            admiral_model_turns: AtomicU32::new(0),
        }
    }

    /// Builds a production `Admiral` instance from a validated private [`HarnessConfig`].
    pub fn from_config(
        store: Store,
        ledger: Arc<DecisionLedger>,
        config: HarnessConfig,
        host_guard: Arc<HostGuard>,
        clock: Arc<dyn Clock>,
        forge: AdmiralForge,
        options: AdmiralOptions,
    ) -> Result<Self, AdmiralError> {
        let models = load_models_file(&config.models_file)?;
        let mut reg = AdapterRegistry::standard();
        if models.models.iter().any(|m| m.provider == Provider::Fake) {
            reg = reg.with_fake();
        }
        let adapters = Arc::new(reg);
        let mut probes = BTreeMap::new();
        for model in &models.models {
            if let Some(adapter) = adapters.get(&model.provider)
                && let Some(program) = resolve_program(model, adapter.default_program())
            {
                let report = adapter.probe(&program, Duration::from_secs(10));
                probes.insert(model.id.clone(), report);
            }
        }
        let max_lanes = config
            .projects
            .iter()
            .map(|p| p.max_active_lanes)
            .max()
            .unwrap_or(8);
        let wt_mgr = WorktreeManager::new(WorktreeConfig {
            min_free_disk_bytes: config.host.min_free_disk_bytes,
            max_active_lanes_per_project: max_lanes,
            git_timeout: Duration::from_secs(60),
        })
        .map_err(|err| AdmiralError::Config(err.to_string()))?;
        let executor = Arc::new(
            LocalExecutor::new(
                config.state_dir.clone(),
                adapters,
                SessionLimits::harness_default(),
                config.host.launch_wrapper.clone(),
            )
            .map_err(|err| AdmiralError::Config(err.to_string()))?,
        );
        Ok(Self::new(
            store, ledger, config, models, probes, wt_mgr, executor, host_guard, clock, forge,
            options,
        ))
    }

    pub fn store(&self) -> &Store {
        &self.store
    }

    pub fn config(&self) -> &HarnessConfig {
        &self.config
    }

    pub fn models(&self) -> &ModelRegistry {
        &self.models
    }

    pub fn probes(&self) -> &BTreeMap<String, ProbeReport> {
        &self.probes
    }

    pub fn executor(&self) -> &Arc<LocalExecutor> {
        &self.executor
    }

    pub fn worktree_manager(&self) -> &WorktreeManager {
        &self.wt_mgr
    }

    pub fn host_guard(&self) -> &Arc<HostGuard> {
        &self.host_guard
    }

    pub fn clock(&self) -> &Arc<dyn Clock> {
        &self.clock
    }

    pub fn worker_tokens(&self) -> &Arc<WorkerTokenRegistry> {
        &self.worker_tokens
    }

    pub fn admiral_model_turns(&self) -> u32 {
        self.admiral_model_turns.load(Ordering::SeqCst)
    }

    pub fn set_order_priority(&self, order_id: &str, priority: u8) {
        if let Ok(mut guard) = self.order_priorities.lock() {
            guard.insert(order_id.to_owned(), priority);
        }
    }

    /// Registers all configured projects into SQLite `harness_projects` idempotently.
    pub fn sync_configured_projects(&self) -> Result<(), AdmiralError> {
        let now = self.clock.now_utc().to_rfc3339();
        for project in &self.config.projects {
            let config_json = serde_json::to_string(project)
                .map_err(|err| AdmiralError::Config(err.to_string()))?;
            let digest = admiralty_core::content_digest(project)
                .map_err(|err| AdmiralError::Config(err.to_string()))?;
            let short = &digest[digest.len().saturating_sub(12)..];
            let _ = self.store.harness(HarnessCommandEnvelope {
                command_id: format!("sync-project-{}-{}", project.id.as_str(), short),
                observed_utc: now.clone(),
                command: HarnessCommand::RegisterProject {
                    project_id: project.id.clone(),
                    repo_path: project.repo.to_string_lossy().into_owned(),
                    base_ref: project.base_ref.clone(),
                    config_json,
                },
            })?;
        }
        Ok(())
    }

    /// Records a provider pool outage with exponential backoff in `harness_pools`.
    pub fn record_pool_outage(
        &self,
        pool_id: &str,
        reason: &str,
    ) -> Result<HarnessPoolRow, AdmiralError> {
        let existing = match self.store.harness_query(HarnessQuery::GetPool {
            pool_id: pool_id.to_owned(),
        })? {
            HarnessQueryResult::Pool(row) => row,
            _ => None,
        };
        let base_backoff = self
            .config
            .pools
            .iter()
            .find(|p| p.id == pool_id)
            .map(|p| p.default_backoff_secs)
            .unwrap_or(1_800);
        let failure_count = existing.as_ref().map(|r| r.failure_count).unwrap_or(0) + 1;
        let multiplier = 1u32
            .checked_shl(failure_count.saturating_sub(1).min(3))
            .unwrap_or(MAX_BACKOFF_MULTIPLIER)
            .min(MAX_BACKOFF_MULTIPLIER);
        let backoff_secs = base_backoff.saturating_mul(multiplier);
        let now = self.clock.now_utc();
        let until = (now + ChronoDuration::seconds(i64::from(backoff_secs))).to_rfc3339();
        let now_str = now.to_rfc3339();
        let _ = self.store.harness(HarnessCommandEnvelope {
            command_id: format!("pool-outage-{pool_id}-{failure_count}-{}", now.timestamp()),
            observed_utc: now_str.clone(),
            command: HarnessCommand::SetPoolBackoff {
                pool_id: pool_id.to_owned(),
                exhausted_until_utc: Some(until.clone()),
                backoff_secs,
                failure_count,
                last_reason: Some(reason.to_owned()),
            },
        })?;
        Ok(HarnessPoolRow {
            pool_id: pool_id.to_owned(),
            exhausted_until_utc: Some(until),
            backoff_secs,
            failure_count,
            last_reason: Some(reason.to_owned()),
            updated_utc: now_str,
        })
    }

    /// Clears a provider pool's backoff once recovered.
    pub fn clear_pool_outage(&self, pool_id: &str) -> Result<(), AdmiralError> {
        let now = self.clock.now_utc();
        let _ = self.store.harness(HarnessCommandEnvelope {
            command_id: format!("pool-clear-{pool_id}-{}", now.timestamp()),
            observed_utc: now.to_rfc3339(),
            command: HarnessCommand::SetPoolBackoff {
                pool_id: pool_id.to_owned(),
                exhausted_until_utc: None,
                backoff_secs: 0,
                failure_count: 0,
                last_reason: None,
            },
        })?;
        Ok(())
    }

    /// Automatically recovers any pools whose `exhausted_until_utc <= clock.now_utc()`.
    pub fn expire_pool_backoffs(&self) -> Result<Vec<String>, AdmiralError> {
        let now = self.clock.now_utc();
        let pools = self.query_pools()?;
        let mut recovered = Vec::new();
        for pool in pools {
            if let Some(until_raw) = &pool.exhausted_until_utc
                && let Ok(until) = DateTime::parse_from_rfc3339(until_raw)
                && now >= until.with_timezone(&Utc)
            {
                self.clear_pool_outage(&pool.pool_id)?;
                recovered.push(pool.pool_id);
            }
        }
        Ok(recovered)
    }

    /// Detects cross-Captain owned-path overlaps across active orders targeting the same project.
    pub fn detect_overlaps(&self) -> Result<Vec<HarnessPathOverlap>, AdmiralError> {
        let mut active = Vec::new();
        for state in [
            HarnessOrderState::Planning,
            HarnessOrderState::PlanReview,
            HarnessOrderState::Running,
            HarnessOrderState::Integrating,
            HarnessOrderState::Delivering,
        ] {
            active.extend(self.query_orders(Some(state), 256)?);
        }

        let mut plans: Vec<(HarnessOrderRecord, HarnessPlanProposal)> = Vec::new();
        for order in active {
            if let Some((plan, _)) = self.query_order_plan(&order)? {
                plans.push((order, plan));
            }
        }
        // Sort deterministically by (created_utc, order_id) so order_a is always the older order.
        plans.sort_by(|(a, _), (b, _)| {
            a.created_utc
                .cmp(&b.created_utc)
                .then_with(|| a.order_id.cmp(&b.order_id))
        });

        let mut overlaps = Vec::new();
        for i in 0..plans.len() {
            for j in (i + 1)..plans.len() {
                let (ord_a, plan_a) = &plans[i];
                let (ord_b, plan_b) = &plans[j];
                for task_a in &plan_a.tasks {
                    for task_b in &plan_b.tasks {
                        if task_a.project_id != task_b.project_id {
                            continue;
                        }
                        let mut matching = BTreeSet::new();
                        for pa in &task_a.owned_paths {
                            for pb in &task_b.owned_paths {
                                if paths_overlap(pa, pb) {
                                    matching.insert(pa.clone());
                                    matching.insert(pb.clone());
                                }
                            }
                        }
                        if !matching.is_empty() {
                            let policy = self.project_overlap_policy(&task_a.project_id);
                            overlaps.push(HarnessPathOverlap {
                                project_id: task_a.project_id.clone(),
                                order_a: ord_a.order_id.clone(),
                                task_a: task_a.task_id_for_order(&ord_a.order_id).unwrap_or_else(
                                    |_| {
                                        admiralty_core::TaskId::new(format!(
                                            "{}-{}",
                                            ord_a.order_id, task_a.key
                                        ))
                                        .expect("fallback task id")
                                    },
                                ),
                                order_b: ord_b.order_id.clone(),
                                task_b: task_b.task_id_for_order(&ord_b.order_id).unwrap_or_else(
                                    |_| {
                                        admiralty_core::TaskId::new(format!(
                                            "{}-{}",
                                            ord_b.order_id, task_b.key
                                        ))
                                        .expect("fallback task id")
                                    },
                                ),
                                overlapping_paths: matching.into_iter().collect(),
                                policy: overlap_policy_str(policy).to_owned(),
                            });
                        }
                    }
                }
            }
        }
        Ok(overlaps)
    }

    /// Aggregates deduplicated operator attention items from durable SQLite & host state (0 LLM turns).
    pub fn collect_attention(
        &self,
        host: &HarnessHostCapacity,
        overlaps: &[HarnessPathOverlap],
        pools: &[HarnessPoolStatus],
    ) -> Result<Vec<HarnessAttentionItem>, AdmiralError> {
        let now_utc = self.clock.now_utc();
        let now_str = now_utc.to_rfc3339();
        let mut items = Vec::new();
        let mut seen = BTreeSet::new();
        let mut push_unique = |item: HarnessAttentionItem| {
            if seen.insert(item.attention_id.clone()) {
                items.push(item);
            }
        };

        if !host.healthy {
            push_unique(HarnessAttentionItem {
                attention_id: "host-guard:degraded".into(),
                kind: HarnessAttentionKind::HostGuard,
                order_id: None,
                task_id: None,
                project_id: None,
                title: "Host guard delaying new launches".into(),
                detail: host.degraded_reasons.join("; "),
                created_utc: now_str.clone(),
                actions: vec!["inspect_host".into()],
            });
        }

        for pool in pools {
            if let Some(until) = &pool.exhausted_until_utc {
                let still_exhausted = DateTime::parse_from_rfc3339(until)
                    .map(|ts| ts.with_timezone(&Utc) > now_utc)
                    .unwrap_or(true);
                if !still_exhausted {
                    continue;
                }
                push_unique(HarnessAttentionItem {
                    attention_id: format!("pool-outage:{}", pool.pool_id),
                    kind: HarnessAttentionKind::PoolOutage,
                    order_id: None,
                    task_id: None,
                    project_id: None,
                    title: format!("Provider pool '{}' in backoff", pool.pool_id),
                    detail: format!(
                        "Backed off until {until} (failures={}): {}",
                        pool.failure_count,
                        pool.last_reason.as_deref().unwrap_or("quota/auth error")
                    ),
                    created_utc: pool.updated_utc.clone().unwrap_or_else(|| now_str.clone()),
                    actions: vec!["wait".into()],
                });
            }
        }

        for order in self.query_orders(Some(HarnessOrderState::PlanReview), 256)? {
            push_unique(HarnessAttentionItem {
                attention_id: format!("plan-review:{}:{}", order.order_id, order.revision.get()),
                kind: HarnessAttentionKind::PlanReview,
                order_id: Some(order.order_id.clone()),
                task_id: None,
                project_id: order.spec.targets.first().map(|t| t.project_id.clone()),
                title: format!("Plan awaiting approval: {}", order.spec.title),
                detail: format!(
                    "Order '{}' is in plan_review; approve or reject to proceed.",
                    order.order_id
                ),
                created_utc: order.updated_utc.clone(),
                actions: vec!["approve".into(), "reject".into()],
            });
        }
        for order in self.query_orders(Some(HarnessOrderState::Blocked), 256)? {
            push_unique(HarnessAttentionItem {
                attention_id: format!("blocked:{}:{}", order.order_id, order.revision.get()),
                kind: HarnessAttentionKind::TaskEscalation,
                order_id: Some(order.order_id.clone()),
                task_id: None,
                project_id: order.spec.targets.first().map(|t| t.project_id.clone()),
                title: format!("Order blocked: {}", order.spec.title),
                detail: order
                    .blocked_reason
                    .clone()
                    .unwrap_or_else(|| "Order requires operator attention".into()),
                created_utc: order.updated_utc.clone(),
                actions: vec!["resume".into(), "note".into(), "cancel".into()],
            });
        }

        for ov in overlaps {
            let aid = format!(
                "overlap:{}:{}:{}",
                ov.project_id.as_str(),
                ov.order_a,
                ov.order_b
            );
            let stable_created = self
                .query_order(&ov.order_b)?
                .map(|o| o.updated_utc)
                .unwrap_or_else(|| now_str.clone());
            push_unique(HarnessAttentionItem {
                attention_id: aid,
                kind: HarnessAttentionKind::OverlapWarning,
                order_id: Some(ov.order_b.clone()),
                task_id: Some(ov.task_b.clone()),
                project_id: Some(ov.project_id.clone()),
                title: format!(
                    "Cross-Captain path overlap on '{}' ({})",
                    ov.project_id.as_str(),
                    ov.policy
                ),
                detail: format!(
                    "Orders '{}' and '{}' overlap on {}",
                    ov.order_a,
                    ov.order_b,
                    ov.overlapping_paths.join(", ")
                ),
                created_utc: stable_created,
                actions: vec!["pause".into(), "resume".into()],
            });
        }

        // Surface unanswered blocking worker questions recorded via MCP `question_ask`.
        let decisions = match self
            .store
            .harness_query(HarnessQuery::ListDecisions { order_id: None })?
        {
            HarnessQueryResult::Decisions(rows) => rows,
            _ => Vec::new(),
        };
        for row in decisions {
            if row.kind != "worker_question" {
                continue;
            }
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&row.payload_json) {
                let blocking = val
                    .get("blocking")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let answered = val
                    .get("answered")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                if blocking && !answered {
                    let question = val
                        .get("question")
                        .and_then(|v| v.as_str())
                        .unwrap_or("Worker asked a blocking question");
                    push_unique(HarnessAttentionItem {
                        attention_id: format!("question:{}", row.decision_id),
                        kind: HarnessAttentionKind::BlockingQuestion,
                        order_id: Some(row.order_id.clone()),
                        task_id: row.task_id.clone(),
                        project_id: None,
                        title: format!("Blocking worker question in '{}'", row.order_id),
                        detail: question.to_owned(),
                        created_utc: row.decided_utc,
                        actions: vec!["note".into(), "resume".into()],
                    });
                }
            }
        }

        Ok(items)
    }

    /// Runs one deterministic Admiral scheduling tick (0 model turns when healthy).
    pub fn schedule_tick(&self) -> Result<AdmiralTickReport, AdmiralError> {
        let _ = self.expire_pool_backoffs()?;

        let active_attempts = match self.store.harness_query(HarnessQuery::ListActiveAttempts)? {
            HarnessQueryResult::Attempts(list) => list,
            _ => Vec::new(),
        };
        let active_lanes = match self
            .store
            .harness_query(HarnessQuery::ListLanes { order_id: None })?
        {
            HarnessQueryResult::Lanes(list) => list,
            _ => Vec::new(),
        };

        let host_active = u16::try_from(active_attempts.len()).unwrap_or(u16::MAX);
        let host = self.host_guard.evaluate(host_active);
        let overlaps = self.detect_overlaps()?;
        let pools = self.build_pool_statuses(&active_attempts)?;
        let attention = self.collect_attention(&host, &overlaps, &pools)?;

        // Under `OverlapPolicy::Ask`, transition newer overlapping running orders to Blocked once.
        let now_utc = self.clock.now_utc();
        let now_str = now_utc.to_rfc3339();
        let serialized_orders = self.compute_serialized_orders(&overlaps);
        for ov in &overlaps {
            if self.project_overlap_policy(&ov.project_id) == OverlapPolicy::Ask
                && let Some(order) = self.query_order(&ov.order_b)?
                && order.state == HarnessOrderState::Running
            {
                let _ = self.store.harness(HarnessCommandEnvelope {
                    command_id: format!(
                        "admiral:overlap-ask:{}:{}",
                        order.order_id,
                        order.revision.get()
                    ),
                    observed_utc: now_str.clone(),
                    command: HarnessCommand::TransitionOrder {
                        order_id: order.order_id.clone(),
                        expected_revision: order.revision,
                        expected_captain_epoch: order.captain_epoch,
                        event: HarnessOrderEvent::Block {
                            reason: format!(
                                "cross-captain overlap with '{}' on {}",
                                ov.order_a,
                                ov.overlapping_paths.join(", ")
                            ),
                        },
                    },
                });
            }
        }

        if !host.healthy {
            return Ok(AdmiralTickReport {
                host,
                delayed_by_host_guard: true,
                overlaps,
                serialized_orders: serialized_orders.into_iter().collect(),
                grants: Vec::new(),
                skipped: BTreeMap::new(),
                attention,
                admiral_model_turns: self.admiral_model_turns(),
            });
        }

        let (active_usage, allocator_cfg) = self.build_active_usage_and_allocator_cfg(
            &active_attempts,
            &active_lanes,
            &pools,
            host_active,
            now_utc,
        );
        let running_orders = self.query_orders(Some(HarnessOrderState::Running), 256)?;
        let snap = self.store.snapshot()?;
        let demands = self.build_running_demands(
            &running_orders,
            &active_attempts,
            &serialized_orders,
            &snap,
            now_utc,
        )?;

        let allocation = {
            let mut deficit = self
                .deficit_state
                .lock()
                .map_err(|_| AdmiralError::Invalid("deficit state mutex poisoned".into()))?;
            allocate_slots(&demands, &active_usage, &allocator_cfg, &mut deficit)
        };

        Ok(AdmiralTickReport {
            host,
            delayed_by_host_guard: false,
            overlaps,
            serialized_orders: serialized_orders.into_iter().collect(),
            grants: allocation.grants,
            skipped: allocation.skipped,
            attention,
            admiral_model_turns: self.admiral_model_turns(),
        })
    }

    /// Evaluates a read-only, non-preemptive capacity what-if preview without mutating
    /// deficit state, blocking orders, or launching any model turns.
    pub fn portfolio_what_if(
        &self,
        input: &crate::portfolio::CapacityWhatIfInput,
    ) -> Result<crate::portfolio::CapacityWhatIfPreview, AdmiralError> {
        let active_attempts = match self.store.harness_query(HarnessQuery::ListActiveAttempts)? {
            HarnessQueryResult::Attempts(list) => list,
            _ => Vec::new(),
        };
        let active_lanes = match self
            .store
            .harness_query(HarnessQuery::ListLanes { order_id: None })?
        {
            HarnessQueryResult::Lanes(list) => list,
            _ => Vec::new(),
        };
        let host_active = u16::try_from(active_attempts.len()).unwrap_or(u16::MAX);
        let host = self.host_guard.evaluate(host_active);
        let overlaps = self.detect_overlaps()?;
        let pools = self.build_pool_statuses(&active_attempts)?;
        let attention = self.collect_attention(&host, &overlaps, &pools)?;
        let now_utc = self.clock.now_utc();
        let serialized_orders = self.compute_serialized_orders(&overlaps);
        let running_orders = self.query_orders(Some(HarnessOrderState::Running), 256)?;
        let blocked_orders = self.query_orders(Some(HarnessOrderState::Blocked), 256)?;

        let (active_usage, allocator_cfg) = self.build_active_usage_and_allocator_cfg(
            &active_attempts,
            &active_lanes,
            &pools,
            host_active,
            now_utc,
        );
        let snap = self.store.snapshot()?;
        let demands = self.build_running_demands(
            &running_orders,
            &active_attempts,
            &serialized_orders,
            &snap,
            now_utc,
        )?;

        let base_deficit = self
            .deficit_state
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        Ok(crate::portfolio::preview_capacity_what_if(
            &demands,
            &active_usage,
            &allocator_cfg,
            &base_deficit,
            input,
            &attention,
            &blocked_orders,
            !host.healthy,
            serialized_orders.into_iter().collect(),
        ))
    }

    /// Runs a strictly read-only shadow comparison verifying parity between
    /// `Admiral::estimate_ready_tasks`, `CaptainRunner::select_ready_tasks`
    /// (`select_dispatchable_tasks`), the scheduler grant path, and `portfolio_what_if`
    /// against one consistent `Store` snapshot.
    pub fn shadow_compare_readiness(&self) -> Result<ShadowReadinessComparison, AdmiralError> {
        let active_attempts = match self.store.harness_query(HarnessQuery::ListActiveAttempts)? {
            HarnessQueryResult::Attempts(list) => list,
            _ => Vec::new(),
        };
        let active_lanes = match self
            .store
            .harness_query(HarnessQuery::ListLanes { order_id: None })?
        {
            HarnessQueryResult::Lanes(list) => list,
            _ => Vec::new(),
        };
        let host_active = u16::try_from(active_attempts.len()).unwrap_or(u16::MAX);
        let host = self.host_guard.evaluate(host_active);
        let overlaps = self.detect_overlaps()?;
        let pools = self.build_pool_statuses(&active_attempts)?;
        let attention = self.collect_attention(&host, &overlaps, &pools)?;
        let now_utc = self.clock.now_utc();
        let serialized_orders = self.compute_serialized_orders(&overlaps);
        let running_orders = self.query_orders(Some(HarnessOrderState::Running), 256)?;
        let blocked_orders = self.query_orders(Some(HarnessOrderState::Blocked), 256)?;
        let snap = self.store.snapshot()?;

        let mut per_order = Vec::with_capacity(running_orders.len());
        for order in &running_orders {
            let admiral_ready_tasks = self.estimate_ready_tasks(order, &snap)?;
            let captain_dispatchable_tasks = match self.query_order_plan(order)? {
                Some((plan, _)) => {
                    let count =
                        select_dispatchable_tasks(&plan, &snap.projection.tasks, &order.order_id)
                            .len();
                    u16::try_from(count).unwrap_or(u16::MAX)
                }
                None => 0,
            };
            per_order.push(ShadowOrderReadinessDiff {
                order_id: order.order_id.clone(),
                admiral_ready_tasks,
                captain_dispatchable_tasks,
                parity: admiral_ready_tasks == captain_dispatchable_tasks,
            });
        }

        let (active_usage, allocator_cfg) = self.build_active_usage_and_allocator_cfg(
            &active_attempts,
            &active_lanes,
            &pools,
            host_active,
            now_utc,
        );
        let demands = self.build_running_demands(
            &running_orders,
            &active_attempts,
            &serialized_orders,
            &snap,
            now_utc,
        )?;
        let base_deficit = self
            .deficit_state
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        let delayed_by_host_guard = !host.healthy;
        let serialized_vec: Vec<String> = serialized_orders.into_iter().collect();

        let scheduler_grants = if delayed_by_host_guard {
            Vec::new()
        } else {
            let mut shadow_deficit = base_deficit.clone();
            allocate_slots(&demands, &active_usage, &allocator_cfg, &mut shadow_deficit).grants
        };
        let what_if = crate::portfolio::preview_capacity_what_if(
            &demands,
            &active_usage,
            &allocator_cfg,
            &base_deficit,
            &crate::portfolio::CapacityWhatIfInput {
                target_order_id: None,
                extra_order: None,
                boost_priority: None,
                override_max_workers: None,
            },
            &attention,
            &blocked_orders,
            delayed_by_host_guard,
            serialized_vec.clone(),
        );
        let what_if_baseline_grants = what_if.baseline.grants;
        let all_orders_match = per_order.iter().all(|row| row.parity);
        let grants_match = scheduler_grants == what_if_baseline_grants;

        Ok(ShadowReadinessComparison {
            delayed_by_host_guard,
            serialized_orders: serialized_vec,
            per_order,
            scheduler_grants,
            what_if_baseline_grants,
            all_orders_match,
            grants_match,
        })
    }

    /// Builds the `/v2/harness/summary` response DTO.
    pub fn summary(&self) -> Result<HarnessSummaryResponse, AdmiralError> {
        let _ = self.expire_pool_backoffs()?;
        let counts = self.query_summary_counts()?;
        let active_attempts = match self.store.harness_query(HarnessQuery::ListActiveAttempts)? {
            HarnessQueryResult::Attempts(list) => list,
            _ => Vec::new(),
        };
        let host = self
            .host_guard
            .evaluate(u16::try_from(active_attempts.len()).unwrap_or(u16::MAX));
        let pools = self.build_pool_statuses(&active_attempts)?;
        let overlaps = self.detect_overlaps()?;
        let attention = self.collect_attention(&host, &overlaps, &pools)?;
        let (recovery_generation, last_event_seq) = self.cursor_pair()?;

        let summary = HarnessSummary {
            schema_version: HARNESS_SCHEMA_VERSION,
            execution_profile: self.config.execution_profile.as_str().to_owned(),
            runtime_enabled: true,
            active_orders: counts.active_orders,
            active_attempts: counts.active_attempts,
            active_lanes: counts.active_lanes,
            adapters: self.adapter_summaries(),
        };

        Ok(HarnessSummaryResponse {
            schema_version: HARNESS_SCHEMA_VERSION,
            summary,
            recovery_generation,
            last_event_seq,
            host,
            pools,
            attention_count: u32::try_from(attention.len()).unwrap_or(u32::MAX),
            overlaps,
            attention,
            admiral_model_turns: self.admiral_model_turns(),
        })
    }

    pub fn adapter_summaries(&self) -> Vec<HarnessAdapterSummary> {
        self.models
            .models
            .iter()
            .map(|model| {
                let provider = provider_label(&model.provider);
                if let Some(probe) = self.probes.get(&model.id) {
                    HarnessAdapterSummary {
                        profile_id: model.id.clone(),
                        provider,
                        status: probe.status.to_harness_status(),
                        observed_version: probe.observed_version.clone(),
                        detail: probe.notes.first().cloned(),
                    }
                } else {
                    HarnessAdapterSummary {
                        profile_id: model.id.clone(),
                        provider,
                        status: admiralty_core::harness::HarnessAdapterProbeStatus::Unavailable,
                        observed_version: None,
                        detail: Some("not probed".into()),
                    }
                }
            })
            .collect()
    }

    pub fn projects_list(&self) -> Result<Vec<HarnessProjectEntry>, AdmiralError> {
        let rows = match self.store.harness_query(HarnessQuery::ListProjects)? {
            HarnessQueryResult::Projects(list) => list,
            _ => Vec::new(),
        };
        let lanes = match self
            .store
            .harness_query(HarnessQuery::ListLanes { order_id: None })?
        {
            HarnessQueryResult::Lanes(list) => list,
            _ => Vec::new(),
        };
        let mut active_by_project: BTreeMap<String, u32> = BTreeMap::new();
        for lane in &lanes {
            if lane.state.holds_writer_lock() {
                *active_by_project
                    .entry(lane.project_id.as_str().to_owned())
                    .or_default() += 1;
            }
        }
        let mut entries = Vec::with_capacity(rows.len());
        for row in rows {
            entries.push(self.project_row_to_entry(row, &active_by_project));
        }
        Ok(entries)
    }

    pub fn project_worktrees(
        &self,
        project_id: &ProjectId,
    ) -> Result<HarnessWorktreesResponse, AdmiralError> {
        let all_lanes = match self
            .store
            .harness_query(HarnessQuery::ListLanes { order_id: None })?
        {
            HarnessQueryResult::Lanes(list) => list,
            _ => Vec::new(),
        };
        let lanes: Vec<_> = all_lanes
            .into_iter()
            .filter(|lane| &lane.project_id == project_id)
            .collect();
        let quarantined_count = u32::try_from(
            lanes
                .iter()
                .filter(|l| l.state == HarnessLaneState::Quarantined)
                .count(),
        )
        .unwrap_or(u32::MAX);
        let disk_free_bytes = self
            .config
            .projects
            .iter()
            .find(|p| &p.id == project_id)
            .and_then(|p| self.host_guard.disk_free_bytes(&p.repo))
            .map(DecimalU64::new);
        let overlaps = self
            .detect_overlaps()?
            .into_iter()
            .filter(|ov| &ov.project_id == project_id)
            .collect();
        Ok(HarnessWorktreesResponse {
            schema_version: HARNESS_SCHEMA_VERSION,
            project_id: project_id.clone(),
            lanes,
            disk_free_bytes,
            quarantined_count,
            overlaps,
        })
    }

    pub fn order_detail(
        &self,
        order_id: &str,
    ) -> Result<Option<HarnessOrderDetailResponse>, AdmiralError> {
        let Some(order) = self.query_order(order_id)? else {
            return Ok(None);
        };
        let (plan, plan_approved) = match self.query_order_plan(&order)? {
            Some((p, approved)) => (Some(p), approved),
            None => (None, false),
        };
        let lanes = match self.store.harness_query(HarnessQuery::ListLanes {
            order_id: Some(order_id.to_owned()),
        })? {
            HarnessQueryResult::Lanes(list) => list,
            _ => Vec::new(),
        };
        let attempts = match self.store.harness_query(HarnessQuery::ListAttempts {
            order_id: order_id.to_owned(),
            task_id: None,
        })? {
            HarnessQueryResult::Attempts(list) => list,
            _ => Vec::new(),
        };
        let verdicts = match self.store.harness_query(HarnessQuery::ListVerdicts {
            order_id: Some(order_id.to_owned()),
        })? {
            HarnessQueryResult::Verdicts(list) => list,
            _ => Vec::new(),
        };
        let merge_queue = match self.store.harness_query(HarnessQuery::ListMergeQueue {
            order_id: order_id.to_owned(),
        })? {
            HarnessQueryResult::MergeQueue(list) => list
                .into_iter()
                .map(|e| HarnessMergeQueueItem {
                    entry_id: e.entry_id,
                    order_id: e.order_id,
                    project_id: e.project_id,
                    task_id: e.task_id,
                    attempt_id: e.attempt_id,
                    candidate_commit: e.candidate_commit,
                    state: e.state,
                    position: e.position,
                    created_utc: e.created_utc,
                    updated_utc: e.updated_utc,
                })
                .collect(),
            _ => Vec::new(),
        };
        let decisions = match self.store.harness_query(HarnessQuery::ListDecisions {
            order_id: Some(order_id.to_owned()),
        })? {
            HarnessQueryResult::Decisions(list) => list
                .into_iter()
                .map(|d| HarnessDecisionEntry {
                    decision_id: d.decision_id,
                    order_id: d.order_id,
                    task_id: d.task_id,
                    kind: d.kind,
                    payload: serde_json::from_str(&d.payload_json)
                        .unwrap_or(serde_json::Value::String(d.payload_json)),
                    decided_utc: d.decided_utc,
                })
                .collect(),
            _ => Vec::new(),
        };
        let overlaps = self
            .detect_overlaps()?
            .into_iter()
            .filter(|ov| ov.order_a == order_id || ov.order_b == order_id)
            .collect();
        let (recovery_generation, last_event_seq) = self.cursor_pair()?;

        Ok(Some(HarnessOrderDetailResponse {
            schema_version: HARNESS_SCHEMA_VERSION,
            order,
            plan,
            plan_approved,
            lanes,
            attempts,
            verdicts,
            merge_queue,
            decisions,
            overlaps,
            recovery_generation,
            last_event_seq,
        }))
    }

    pub fn agents_overview(&self) -> Result<HarnessAgentsResponse, AdmiralError> {
        let active_attempts = match self.store.harness_query(HarnessQuery::ListActiveAttempts)? {
            HarnessQueryResult::Attempts(list) => list,
            _ => Vec::new(),
        };
        let recent_attempts = match self
            .store
            .harness_query(HarnessQuery::ListRecentAttempts { limit: 64 })?
        {
            HarnessQueryResult::Attempts(list) => list,
            _ => Vec::new(),
        };
        let pools = self.build_pool_statuses(&active_attempts)?;
        let active_runs = active_attempts
            .iter()
            .map(|att| {
                let run_id = att.attempt_id.as_str().to_owned();
                let stalled = matches!(
                    self.executor.status(&run_id),
                    Ok(RunStateSummary::Running { stalled: true, .. })
                );
                HarnessActiveRunInfo {
                    run_id,
                    order_id: att.order_id.clone(),
                    task_id: att.task_id.clone(),
                    attempt_id: att.attempt_id.clone(),
                    profile_id: att.profile_id.clone(),
                    requested_model: att.requested_model.clone(),
                    observed_model: att.observed_model.clone(),
                    state: att.state.as_str().to_owned(),
                    stalled,
                    started_utc: att.started_utc.clone(),
                }
            })
            .collect();
        Ok(HarnessAgentsResponse {
            schema_version: HARNESS_SCHEMA_VERSION,
            adapters: self.adapter_summaries(),
            pools,
            active_runs,
            recent_attempts,
        })
    }

    /// Constructs a [`CaptainRunner`] sharing this Admiral's Store, ledger, executor, worktree manager, and clock.
    pub fn build_captain_runner(&self) -> Result<CaptainRunner, AdmiralError> {
        let planner_model_id = self
            .config
            .roles
            .planner
            .models
            .first()
            .cloned()
            .or_else(|| self.models.models.first().map(|m| m.id.clone()))
            .ok_or_else(|| AdmiralError::Config("no planner model configured".into()))?;
        let runtime_cfg = CaptainRuntimeConfig {
            models: self.models.clone(),
            probes: self.probes.clone(),
            planner_model_id,
            planner_effort: self
                .config
                .roles
                .planner
                .effort
                .clone()
                .unwrap_or_else(|| "medium".into()),
            captain_model_id: self.config.roles.captain.models.first().cloned(),
            captain_effort: self
                .config
                .roles
                .captain
                .effort
                .clone()
                .unwrap_or_else(|| "medium".into()),
            worker_default_effort: self
                .config
                .roles
                .worker
                .effort
                .clone()
                .unwrap_or_else(|| "medium".into()),
            lint_policy: self.config.to_lint_policy(),
            run_baseline: self.options.run_baseline,
            max_plan_repairs: 2,
            max_attempts_per_task: u32::from(
                self.config.roles.worker.max_attempts_per_task.unwrap_or(4),
            ),
            max_parallel_workers: usize::from(self.config.host.max_workers),
            simulated: self.options.simulated,
        };
        let projects = self
            .config
            .projects
            .iter()
            .map(|p| project_config_to_captain_context(p, self.options.worker_deadline))
            .collect();
        Ok(CaptainRunner::new(
            self.store.clone(),
            Arc::clone(&self.ledger),
            self.wt_mgr.clone(),
            Arc::clone(&self.executor),
            Arc::clone(&self.project_gate),
            Arc::clone(&self.clock),
            runtime_cfg,
            projects,
        )?)
    }

    /// Drives one order asynchronously on a dedicated background task if not already running.
    pub fn spawn_order_driver(self: &Arc<Self>, order_id: String) -> bool {
        {
            let Ok(mut guard) = self.running_orders.lock() else {
                return false;
            };
            if !guard.insert(order_id.clone()) {
                return false;
            }
        }
        let admiral = Arc::clone(self);
        tokio::spawn(async move {
            let oid = order_id.clone();
            let adm_blocking = Arc::clone(&admiral);
            let _ = tokio::task::spawn_blocking(move || {
                let Ok(captain) = adm_blocking.build_captain_runner() else {
                    return;
                };
                let Ok(Some(order)) = adm_blocking.query_order(&oid) else {
                    return;
                };
                match order.state {
                    HarnessOrderState::Planning => {
                        if let Err(e) = captain.plan_order(&oid) {
                            eprintln!("harness.driver order={oid} phase=plan error={e}");
                        }
                    }
                    HarnessOrderState::Running
                    | HarnessOrderState::Integrating
                    | HarnessOrderState::Delivering => match &adm_blocking.forge {
                        AdmiralForge::None => {
                            if let Err(e) = captain.run_to_completion::<GhForge>(&oid, None, None) {
                                eprintln!("harness.driver order={oid} phase=run error={e}");
                            }
                        }
                        AdmiralForge::Gh => {
                            let work_dir = order
                                .spec
                                .targets
                                .first()
                                .and_then(|t| {
                                    adm_blocking
                                        .config
                                        .projects
                                        .iter()
                                        .find(|p| p.id == t.project_id)
                                        .map(|p| p.repo.clone())
                                })
                                .unwrap_or_else(|| adm_blocking.config.state_dir.clone());
                            let mut gh = GhForge::new(work_dir);
                            if let Err(e) = captain.run_to_completion(&oid, Some(&mut gh), None) {
                                eprintln!("harness.driver order={oid} phase=run error={e}");
                            }
                        }
                        AdmiralForge::Local(local) => {
                            if let Ok(mut guard) = local.lock()
                                && let Err(e) =
                                    captain.run_to_completion(&oid, Some(&mut *guard), None)
                            {
                                eprintln!("harness.driver order={oid} phase=run error={e}");
                            }
                        }
                    },
                    _ => {}
                }
            })
            .await;
            if let Ok(mut guard) = admiral.running_orders.lock() {
                guard.remove(&order_id);
            }
        });
        true
    }

    /// Event-driven Admiral supervisor loop: wakes strictly on SQLite store change hints
    /// (plus a 30s pool-recovery timer) and executes ZERO LLM calls when idle (**I11**).
    pub fn spawn_supervisor(
        self: Arc<Self>,
        mut shutdown: watch::Receiver<bool>,
    ) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut changes = self.store.subscribe_changes();
            let mut pool_timer = tokio::time::interval(Duration::from_secs(30));
            pool_timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                if *shutdown.borrow() {
                    break;
                }
                let adm = Arc::clone(&self);
                let _ = tokio::task::spawn_blocking(move || {
                    if let Ok(tick) = adm.schedule_tick()
                        && !tick.delayed_by_host_guard
                    {
                        for grant in &tick.grants {
                            adm.spawn_order_driver(grant.order_id.clone());
                        }
                    }
                    // Also trigger background planning for any orders in Planning state.
                    if let Ok(planning) = adm.query_orders(Some(HarnessOrderState::Planning), 32) {
                        for order in planning {
                            if adm.host_guard.can_launch(0) {
                                adm.spawn_order_driver(order.order_id);
                            }
                        }
                    }
                })
                .await;

                tokio::select! {
                    biased;
                    changed = shutdown.changed() => {
                        if changed.is_err() || *shutdown.borrow() {
                            break;
                        }
                    }
                    res = changes.changed() => {
                        if res.is_err() {
                            break;
                        }
                    }
                    _ = pool_timer.tick() => {}
                }
            }
        })
    }

    pub fn cursor_pair(&self) -> Result<(String, DecimalU64), AdmiralError> {
        let snap = self.store.snapshot()?;
        let last_seq = match self.store.harness_query(HarnessQuery::LatestEventSeq)? {
            HarnessQueryResult::LatestEventSeq(seq) => seq,
            _ => DecimalU64::new(0),
        };
        Ok((snap.cursor.recovery_generation, last_seq))
    }

    pub fn query_order(&self, order_id: &str) -> Result<Option<HarnessOrderRecord>, AdmiralError> {
        match self.store.harness_query(HarnessQuery::GetOrder {
            order_id: order_id.to_owned(),
        })? {
            HarnessQueryResult::Order(order) => Ok(order),
            _ => Ok(None),
        }
    }

    pub fn query_orders(
        &self,
        state: Option<HarnessOrderState>,
        limit: usize,
    ) -> Result<Vec<HarnessOrderRecord>, AdmiralError> {
        match self
            .store
            .harness_query(HarnessQuery::ListOrders { state, limit })?
        {
            HarnessQueryResult::Orders(list) => Ok(list),
            _ => Ok(Vec::new()),
        }
    }

    fn query_order_plan(
        &self,
        order: &HarnessOrderRecord,
    ) -> Result<Option<(HarnessPlanProposal, bool)>, AdmiralError> {
        let query = if order.active_plan_revision > 0 {
            HarnessQuery::GetPlan {
                order_id: order.order_id.clone(),
                plan_revision: order.active_plan_revision,
            }
        } else {
            HarnessQuery::GetLatestPlan {
                order_id: order.order_id.clone(),
            }
        };
        match self.store.harness_query(query)? {
            HarnessQueryResult::Plan(plan) => Ok(plan),
            _ => Ok(None),
        }
    }

    fn query_pools(&self) -> Result<Vec<HarnessPoolRow>, AdmiralError> {
        match self.store.harness_query(HarnessQuery::ListPools)? {
            HarnessQueryResult::Pools(list) => Ok(list),
            _ => Ok(Vec::new()),
        }
    }

    fn query_summary_counts(&self) -> Result<HarnessSummaryCounts, AdmiralError> {
        match self.store.harness_query(HarnessQuery::SummaryCounts)? {
            HarnessQueryResult::SummaryCounts(counts) => Ok(counts),
            _ => Ok(HarnessSummaryCounts {
                active_orders: 0,
                active_attempts: 0,
                active_lanes: 0,
            }),
        }
    }

    fn build_pool_statuses(
        &self,
        active_attempts: &[admiralty_core::harness::HarnessAttemptRecord],
    ) -> Result<Vec<HarnessPoolStatus>, AdmiralError> {
        let rows: BTreeMap<String, HarnessPoolRow> = self
            .query_pools()?
            .into_iter()
            .map(|r| (r.pool_id.clone(), r))
            .collect();
        let mut active_by_pool: BTreeMap<String, u16> = BTreeMap::new();
        for att in active_attempts {
            if let Some(pool) = self.pool_for_profile(&att.profile_id) {
                *active_by_pool.entry(pool).or_default() += 1;
            }
        }

        let mut all_ids = BTreeSet::new();
        for cfg_pool in &self.config.pools {
            all_ids.insert(cfg_pool.id.clone());
        }
        for id in rows.keys() {
            all_ids.insert(id.clone());
        }

        let mut statuses = Vec::with_capacity(all_ids.len());
        for pool_id in all_ids {
            let max_concurrent = self
                .config
                .pools
                .iter()
                .find(|p| p.id == pool_id)
                .map(|p| p.max_concurrent)
                .unwrap_or(self.config.host.max_workers);
            let row = rows.get(&pool_id);
            statuses.push(HarnessPoolStatus {
                pool_id: pool_id.clone(),
                max_concurrent,
                active: active_by_pool.get(&pool_id).copied().unwrap_or(0),
                exhausted_until_utc: row.and_then(|r| r.exhausted_until_utc.clone()),
                backoff_secs: row.map(|r| r.backoff_secs).unwrap_or(0),
                failure_count: row.map(|r| r.failure_count).unwrap_or(0),
                last_reason: row.and_then(|r| r.last_reason.clone()),
                updated_utc: row.map(|r| r.updated_utc.clone()),
            });
        }
        Ok(statuses)
    }

    fn pool_for_profile(&self, profile_id: &str) -> Option<String> {
        self.models
            .models
            .iter()
            .find(|m| m.id == profile_id)
            .and_then(|m| m.pool.clone())
    }

    fn project_overlap_policy(&self, project_id: &ProjectId) -> OverlapPolicy {
        self.config
            .projects
            .iter()
            .find(|p| &p.id == project_id)
            .map(|p| p.on_overlap)
            .unwrap_or(OverlapPolicy::Warn)
    }

    fn compute_serialized_orders(&self, overlaps: &[HarnessPathOverlap]) -> BTreeSet<String> {
        let mut serialized_orders = BTreeSet::new();
        for ov in overlaps {
            match self.project_overlap_policy(&ov.project_id) {
                OverlapPolicy::Serialize | OverlapPolicy::Ask => {
                    serialized_orders.insert(ov.order_b.clone());
                }
                OverlapPolicy::Warn => {}
            }
        }
        serialized_orders
    }

    fn build_active_usage_and_allocator_cfg(
        &self,
        active_attempts: &[admiralty_core::harness::HarnessAttemptRecord],
        active_lanes: &[admiralty_core::harness::HarnessLaneRecord],
        pools: &[HarnessPoolStatus],
        host_active: u16,
        now_utc: DateTime<Utc>,
    ) -> (ActiveUsage, AllocatorConfig) {
        let mut active_usage = ActiveUsage {
            host_active_workers: host_active,
            ..ActiveUsage::default()
        };
        for lane in active_lanes {
            if lane.state.holds_writer_lock() {
                *active_usage
                    .project_active_lanes
                    .entry(lane.project_id.clone())
                    .or_default() += 1;
            }
        }
        for att in active_attempts {
            if let Some(pool) = self.pool_for_profile(&att.profile_id) {
                *active_usage.pool_active_workers.entry(pool).or_default() += 1;
            }
        }
        for pool in pools {
            if let Some(until) = &pool.exhausted_until_utc {
                let still_exhausted = DateTime::parse_from_rfc3339(until)
                    .map(|ts| ts.with_timezone(&Utc) > now_utc)
                    .unwrap_or(true);
                if still_exhausted {
                    active_usage.exhausted_pools.insert(pool.pool_id.clone());
                }
            }
        }

        let mut allocator_cfg = AllocatorConfig {
            host_max_workers: self.config.host.max_workers,
            aging_secs: self.options.aging_secs,
            project_max_lanes: BTreeMap::new(),
            pool_max_concurrent: BTreeMap::new(),
        };
        for proj in &self.config.projects {
            allocator_cfg
                .project_max_lanes
                .insert(proj.id.clone(), proj.max_active_lanes);
        }
        for pool in &self.config.pools {
            allocator_cfg
                .pool_max_concurrent
                .insert(pool.id.clone(), pool.max_concurrent);
        }
        (active_usage, allocator_cfg)
    }

    fn build_running_demands(
        &self,
        running_orders: &[HarnessOrderRecord],
        active_attempts: &[admiralty_core::harness::HarnessAttemptRecord],
        serialized_orders: &BTreeSet<String>,
        snap: &admiralty_store::Snapshot,
        now_utc: DateTime<Utc>,
    ) -> Result<Vec<OrderDemand>, AdmiralError> {
        let priorities = self
            .order_priorities
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();

        let mut demands = Vec::new();
        for order in running_orders {
            if serialized_orders.contains(&order.order_id) {
                continue;
            }
            let Some(primary_target) = order.spec.targets.first() else {
                continue;
            };
            let active_for_order = active_attempts
                .iter()
                .filter(|a| a.order_id == order.order_id)
                .count();
            let ready_estimate = self.estimate_ready_tasks(order, snap)?;
            let age_secs = DateTime::parse_from_rfc3339(&order.updated_utc)
                .map(|ts| {
                    now_utc
                        .signed_duration_since(ts.with_timezone(&Utc))
                        .num_seconds()
                        .max(0) as u64
                })
                .unwrap_or(0);
            let default_profile = order
                .spec
                .requested_worker_profile
                .as_deref()
                .or_else(|| self.config.roles.worker.models.first().map(String::as_str));
            let pool_id = default_profile.and_then(|p| self.pool_for_profile(p));

            demands.push(OrderDemand {
                order_id: order.order_id.clone(),
                project_id: primary_target.project_id.clone(),
                pool_id,
                priority: priorities.get(&order.order_id).copied().unwrap_or(0),
                ready_tasks: ready_estimate,
                active_workers: u16::try_from(active_for_order).unwrap_or(u16::MAX),
                oldest_waiting_secs: age_secs,
            });
        }
        Ok(demands)
    }

    fn estimate_ready_tasks(
        &self,
        order: &HarnessOrderRecord,
        snap: &admiralty_store::Snapshot,
    ) -> Result<u16, AdmiralError> {
        let plan = self.query_order_plan(order)?.map(|(plan, _)| plan);
        let report =
            evaluate_order_readiness(&order.order_id, plan.as_ref(), &snap.projection.tasks);
        Ok(report.dispatchable_u16())
    }

    fn project_row_to_entry(
        &self,
        row: HarnessProjectRow,
        active_by_project: &BTreeMap<String, u32>,
    ) -> HarnessProjectEntry {
        let cfg = self
            .config
            .projects
            .iter()
            .find(|p| p.id == row.project_id)
            .cloned()
            .or_else(|| serde_json::from_str::<ProjectConfig>(&row.config_json).ok());
        let (max_active_lanes, permissions, approval, deliver, auto_merge, on_overlap) =
            if let Some(c) = cfg {
                (
                    c.max_active_lanes,
                    match c.permissions {
                        WorkerPermissionMode::ReadOnly => "read_only",
                        WorkerPermissionMode::WorkspaceWrite => "workspace_write",
                        WorkerPermissionMode::Bypass => "bypass",
                    }
                    .to_owned(),
                    match c.approval {
                        ProjectApprovalSetting::Review => "review",
                        ProjectApprovalSetting::Auto => "auto",
                    }
                    .to_owned(),
                    serde_json::to_string(&c.deliver)
                        .unwrap_or_else(|_| "\"branch_only\"".into())
                        .trim_matches('"')
                        .to_owned(),
                    c.auto_merge,
                    overlap_policy_str(c.on_overlap).to_owned(),
                )
            } else {
                (
                    8,
                    "workspace_write".into(),
                    "review".into(),
                    "branch_only".into(),
                    false,
                    "warn".into(),
                )
            };
        let active_lanes = active_by_project
            .get(row.project_id.as_str())
            .copied()
            .unwrap_or(0);
        HarnessProjectEntry {
            project_id: row.project_id,
            repo_path: row.repo_path,
            base_ref: row.base_ref,
            max_active_lanes,
            active_lanes,
            permissions,
            approval,
            deliver,
            auto_merge,
            on_overlap,
            updated_utc: row.updated_utc,
        }
    }
}

fn provider_label(provider: &Provider) -> String {
    serde_json::to_value(provider)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_else(|| format!("{provider:?}").to_lowercase())
}

fn overlap_policy_str(policy: OverlapPolicy) -> &'static str {
    match policy {
        OverlapPolicy::Warn => "warn",
        OverlapPolicy::Serialize => "serialize",
        OverlapPolicy::Ask => "ask",
    }
}

fn load_models_file(path: &Path) -> Result<ModelRegistry, AdmiralError> {
    if let Ok(rf) = RegistryFile::new(path)
        && let Ok(reg) = rf.read()
    {
        return Ok(reg);
    }
    let raw = fs::read_to_string(path).map_err(|err| AdmiralError::Config(err.to_string()))?;
    let reg: ModelRegistry =
        serde_json::from_str(&raw).map_err(|err| AdmiralError::Config(err.to_string()))?;
    reg.validate()
        .map_err(|err| AdmiralError::Config(err.to_string()))?;
    Ok(reg)
}

pub fn project_config_to_captain_context(
    p: &ProjectConfig,
    worker_deadline: Duration,
) -> CaptainProjectContext {
    let permissions = match p.permissions {
        WorkerPermissionMode::ReadOnly => PermissionProfile::ReadOnly,
        WorkerPermissionMode::WorkspaceWrite => PermissionProfile::WorkspaceWrite,
        WorkerPermissionMode::Bypass => PermissionProfile::Bypass,
    };
    let to_check = |c: &ProjectCheckConfig| CheckSpec {
        id: c.id.clone(),
        program: c.program.clone(),
        args: c.args.clone(),
        cwd: c.cwd.clone(),
        timeout_secs: c.timeout_secs,
    };
    CaptainProjectContext {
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
        worker_deadline,
    }
}
