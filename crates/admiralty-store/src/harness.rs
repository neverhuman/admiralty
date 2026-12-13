//! Transactional persistence for the opt-in Admiralty harness.
//!
//! All mutations flow through the existing sole-writer SQLite `Store` via
//! [`HarnessCommandEnvelope`], enforcing idempotency (`command_id` + digest),
//! CAS on order revision & captain epoch, partial unique indexes for I1/I2,
//! and an append-only `harness_events` journal for SSE streaming.

use crate::{Result, StoreError};
use admiralty_core::{
    AttemptId, ProjectId, TaskId, content_digest,
    harness::{
        HARNESS_SCHEMA_VERSION, HarnessAttemptRecord, HarnessAttemptState, HarnessAttemptVerdict,
        HarnessLaneRecord, HarnessLaneState, HarnessOrderEvent, HarnessOrderRecord,
        HarnessOrderSpec, HarnessOrderState, HarnessPlanProposal, HarnessRejectReason, HarnessRole,
        HarnessUsageTotals, attempt_transition, order_transition,
    },
    interfaces::DecimalU64,
};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub const MAX_HARNESS_EVENTS_PAGE: usize = 256;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HarnessProjectRow {
    pub project_id: ProjectId,
    pub repo_path: String,
    pub base_ref: String,
    pub config_json: String,
    pub updated_utc: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HarnessMergeEntry {
    pub entry_id: String,
    pub order_id: String,
    pub project_id: ProjectId,
    pub task_id: TaskId,
    pub attempt_id: AttemptId,
    pub candidate_commit: String,
    pub state: String,
    pub position: u32,
    pub created_utc: String,
    pub updated_utc: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HarnessPoolRow {
    pub pool_id: String,
    pub exhausted_until_utc: Option<String>,
    pub backoff_secs: u32,
    pub failure_count: u32,
    pub last_reason: Option<String>,
    pub updated_utc: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HarnessDecisionRow {
    pub decision_id: String,
    pub order_id: String,
    pub task_id: Option<TaskId>,
    pub kind: String,
    pub payload_json: String,
    pub decided_utc: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HarnessEventRow {
    pub seq: DecimalU64,
    pub order_id: Option<String>,
    pub kind: String,
    pub payload_json: String,
    pub observed_utc: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HarnessRoleSpendState {
    Running,
    Settled,
}

impl HarnessRoleSpendState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Settled => "settled",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HarnessRoleSpendRow {
    pub run_id: String,
    pub order_id: String,
    pub role: HarnessRole,
    pub profile_id: String,
    pub state: HarnessRoleSpendState,
    pub ceiling_microusd: DecimalU64,
    pub usage: HarnessUsageTotals,
    pub started_utc: String,
    pub settled_utc: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HarnessSummaryCounts {
    pub active_orders: u32,
    pub active_attempts: u32,
    pub active_lanes: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum HarnessCommand {
    RegisterProject {
        project_id: ProjectId,
        repo_path: String,
        base_ref: String,
        config_json: String,
    },
    CreateOrder {
        spec: HarnessOrderSpec,
    },
    TransitionOrder {
        order_id: String,
        expected_revision: DecimalU64,
        expected_captain_epoch: DecimalU64,
        event: HarnessOrderEvent,
    },
    ReassignCaptain {
        order_id: String,
        expected_revision: DecimalU64,
        expected_captain_epoch: DecimalU64,
        reason: String,
    },
    RecordPlan {
        proposal: HarnessPlanProposal,
        authority_ref: String,
        simulated: bool,
    },
    ApprovePlan {
        order_id: String,
        plan_revision: u32,
        expected_revision: DecimalU64,
        expected_captain_epoch: DecimalU64,
    },
    RegisterLane {
        lane: HarnessLaneRecord,
    },
    UpdateLaneState {
        lane_id: String,
        state: HarnessLaneState,
        head_commit: Option<String>,
    },
    StartAttempt {
        attempt: HarnessAttemptRecord,
    },
    ReserveWorker {
        attempt: HarnessAttemptRecord,
        expected_revision: DecimalU64,
        expected_captain_epoch: DecimalU64,
        ceiling_microusd: DecimalU64,
    },
    SettleWorker {
        attempt_id: AttemptId,
        usage: HarnessUsageTotals,
    },
    ReserveRoleSpend {
        run_id: String,
        order_id: String,
        role: HarnessRole,
        profile_id: String,
        verifying_attempt_id: Option<AttemptId>,
        expected_revision: DecimalU64,
        expected_captain_epoch: DecimalU64,
        ceiling_microusd: DecimalU64,
    },
    SettleRoleSpend {
        run_id: String,
        usage: HarnessUsageTotals,
    },
    UpdateAttempt {
        attempt_id: AttemptId,
        state: HarnessAttemptState,
        reject_reason: Option<HarnessRejectReason>,
        observed_model: Option<String>,
        provider_session_id: Option<String>,
        candidate_commit: Option<String>,
        finished_utc: Option<String>,
    },
    RecordVerdict {
        verdict: HarnessAttemptVerdict,
    },
    EnqueueMerge {
        entry_id: String,
        order_id: String,
        project_id: ProjectId,
        task_id: TaskId,
        attempt_id: AttemptId,
        candidate_commit: String,
    },
    UpdateMergeEntry {
        entry_id: String,
        state: String,
    },
    SetPoolBackoff {
        pool_id: String,
        exhausted_until_utc: Option<String>,
        backoff_secs: u32,
        failure_count: u32,
        last_reason: Option<String>,
    },
    RequestLanding {
        order_id: String,
        expected_revision: DecimalU64,
        reason: Option<String>,
        origin: Option<admiralty_core::harness::CommandOrigin>,
    },
    RecordDecision {
        decision_id: String,
        order_id: String,
        task_id: Option<TaskId>,
        decision_kind: String,
        payload_json: String,
    },
    /// Executes an inner harness command and records its `command_origin`
    /// provenance decision inside the same SQLite transaction so both commit
    /// or roll back atomically.
    CommitWithOrigin {
        action: String,
        order_id: String,
        origin: admiralty_core::harness::CommandOrigin,
        inner: Box<HarnessCommand>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HarnessCommandEnvelope {
    pub command_id: String,
    pub observed_utc: String,
    pub command: HarnessCommand,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HarnessReceipt {
    pub command_id: String,
    pub request_digest: String,
    pub duplicate: bool,
    pub event_seq: DecimalU64,
    pub detail_json: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HarnessQuery {
    ListProjects,
    GetOrder {
        order_id: String,
    },
    ListOrders {
        state: Option<HarnessOrderState>,
        limit: usize,
    },
    GetPlan {
        order_id: String,
        plan_revision: u32,
    },
    GetLatestPlan {
        order_id: String,
    },
    ListLanes {
        order_id: Option<String>,
    },
    ListAttempts {
        order_id: String,
        task_id: Option<TaskId>,
    },
    ListRoleSpend {
        order_id: String,
    },
    ListActiveAttempts,
    ListRecentAttempts {
        limit: usize,
    },
    ListVerdicts {
        order_id: Option<String>,
    },
    ListMergeQueue {
        order_id: String,
    },
    GetPool {
        pool_id: String,
    },
    ListPools,
    ListDecisions {
        order_id: Option<String>,
    },
    ListEventsAfter {
        after_seq: u64,
        limit: usize,
    },
    LatestEventSeq,
    SummaryCounts,
    GetCommandReceipt {
        command_id: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HarnessQueryResult {
    Projects(Vec<HarnessProjectRow>),
    Order(Option<HarnessOrderRecord>),
    Orders(Vec<HarnessOrderRecord>),
    Plan(Option<(HarnessPlanProposal, bool)>),
    Lanes(Vec<HarnessLaneRecord>),
    Attempts(Vec<HarnessAttemptRecord>),
    RoleSpend(Vec<HarnessRoleSpendRow>),
    Verdicts(Vec<HarnessAttemptVerdict>),
    MergeQueue(Vec<HarnessMergeEntry>),
    Pool(Option<HarnessPoolRow>),
    Pools(Vec<HarnessPoolRow>),
    Decisions(Vec<HarnessDecisionRow>),
    Events(Vec<HarnessEventRow>),
    LatestEventSeq(DecimalU64),
    SummaryCounts(HarnessSummaryCounts),
    CommandReceipt(Option<HarnessReceipt>),
}

pub(crate) fn initialize_in_transaction(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch(include_str!("../migrations/0011_harness.sql"))?;
    Ok(())
}

fn append_harness_event(
    tx: &Transaction<'_>,
    order_id: Option<&str>,
    kind: &str,
    payload: &serde_json::Value,
    observed_utc: &str,
) -> Result<u64> {
    let payload_json = serde_json::to_string(payload)?;
    tx.execute(
        "INSERT INTO harness_events(order_id, kind, payload_json, observed_utc) VALUES(?1, ?2, ?3, ?4)",
        params![order_id, kind, payload_json, observed_utc],
    )?;
    let seq = tx.last_insert_rowid();
    u64::try_from(seq).map_err(|_| StoreError::Invalid("negative harness event seq".into()))
}

fn load_order_tx(tx: &Transaction<'_>, order_id: &str) -> Result<HarnessOrderRecord> {
    let json: Option<String> = tx
        .query_row(
            "SELECT record_json FROM harness_orders WHERE order_id = ?1",
            [order_id],
            |row| row.get(0),
        )
        .optional()?;
    let json =
        json.ok_or_else(|| StoreError::Invalid(format!("unknown harness order {order_id}")))?;
    serde_json::from_str(&json).map_err(StoreError::from)
}

fn save_order_tx(tx: &Transaction<'_>, record: &HarnessOrderRecord) -> Result<()> {
    let record_json = serde_json::to_string(record)?;
    let rev = i64::try_from(record.revision.get())
        .map_err(|_| StoreError::Invalid("order revision overflow".into()))?;
    let epoch = i64::try_from(record.captain_epoch.get())
        .map_err(|_| StoreError::Invalid("captain epoch overflow".into()))?;
    let updated = tx.execute(
        "UPDATE harness_orders
         SET revision = ?1, captain_epoch = ?2, state = ?3, previous_state = ?4,
             active_plan_revision = ?5, record_json = ?6, updated_utc = ?7
         WHERE order_id = ?8",
        params![
            rev,
            epoch,
            record.state.as_str(),
            record.previous_state.map(|s| s.as_str()),
            i64::from(record.active_plan_revision),
            record_json,
            &record.updated_utc,
            &record.order_id,
        ],
    )?;
    if updated != 1 {
        return Err(StoreError::Invalid("failed to update harness order".into()));
    }
    Ok(())
}

fn validate_command_id(id: &str) -> Result<()> {
    if id.is_empty()
        || id.len() > 128
        || id == "."
        || id == ".."
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-:".contains(&b))
    {
        return Err(StoreError::Invalid("invalid harness command_id".into()));
    }
    Ok(())
}

fn map_constraint_error(error: rusqlite::Error) -> StoreError {
    if let rusqlite::Error::SqliteFailure(code, Some(ref msg)) = error
        && code.code == rusqlite::ErrorCode::ConstraintViolation
    {
        return StoreError::Invalid(format!("harness invariant constraint violated: {msg}"));
    }
    StoreError::Sqlite(error)
}

/// Deterministic bounded `decision_id` (`<= 39` bytes) for `command_origin`
/// provenance records derived from any valid 1..=128-byte `command_id`.
pub fn bounded_origin_decision_id(command_id: &str) -> String {
    let digest =
        content_digest(&command_id).unwrap_or_else(|_| format!("sha256:{:032x}", command_id.len()));
    let hex_part = digest.strip_prefix("sha256:").unwrap_or(&digest);
    let suffix: String = hex_part
        .chars()
        .filter(|ch| ch.is_ascii_hexdigit())
        .take(32)
        .collect();
    format!("origin-{suffix}")
}

fn record_decision(
    tx: &Transaction<'_>,
    decision_id: &str,
    order_id: &str,
    task_id: Option<&TaskId>,
    decision_kind: &str,
    payload_json: &str,
    now: &str,
) -> Result<(u64, serde_json::Value)> {
    tx.execute(
        "INSERT INTO harness_decisions(decision_id, order_id, task_id, kind, payload_json, decided_utc)
         VALUES(?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            decision_id,
            order_id,
            task_id.map(TaskId::as_str),
            decision_kind,
            payload_json,
            now,
        ],
    )
    .map_err(map_constraint_error)?;
    let detail = serde_json::json!({
        "decision_id": decision_id,
        "order_id": order_id,
        "task_id": task_id.map(TaskId::as_str),
        "decision_kind": decision_kind,
    });
    let seq = append_harness_event(tx, Some(order_id), "decision_recorded", &detail, now)?;
    Ok((seq, detail))
}

pub(crate) fn apply_in_transaction(
    tx: &Transaction<'_>,
    envelope: &HarnessCommandEnvelope,
) -> Result<HarnessReceipt> {
    validate_command_id(&envelope.command_id)?;
    if envelope.observed_utc.trim().is_empty()
        || envelope.observed_utc.chars().any(char::is_control)
    {
        return Err(StoreError::Invalid("invalid observed_utc".into()));
    }
    let request_digest = content_digest(&envelope.command)?;
    if let Some((stored_digest, stored_response)) = tx
        .query_row(
            "SELECT request_digest, response_json FROM harness_commands WHERE command_id = ?1",
            [&envelope.command_id],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()?
    {
        if stored_digest != request_digest {
            return Err(StoreError::Invalid(format!(
                "harness command_id '{}' reused with different payload",
                envelope.command_id
            )));
        }
        let mut receipt: HarnessReceipt = serde_json::from_str(&stored_response)?;
        receipt.duplicate = true;
        return Ok(receipt);
    }

    let now = &envelope.observed_utc;
    let (event_seq, detail_value) =
        apply_command_tx(tx, &envelope.command_id, &envelope.command, now)?;

    let receipt = HarnessReceipt {
        command_id: envelope.command_id.clone(),
        request_digest: request_digest.clone(),
        duplicate: false,
        event_seq: DecimalU64::new(event_seq),
        detail_json: serde_json::to_string(&detail_value)?,
    };
    let response_json = serde_json::to_string(&receipt)?;
    tx.execute(
        "INSERT INTO harness_commands(command_id, request_digest, response_json, recorded_utc)
         VALUES(?1, ?2, ?3, ?4)",
        params![&envelope.command_id, &request_digest, response_json, now],
    )?;
    Ok(receipt)
}

fn role_as_str(role: HarnessRole) -> &'static str {
    match role {
        HarnessRole::Admiral => "admiral",
        HarnessRole::Planner => "planner",
        HarnessRole::Captain => "captain",
        HarnessRole::Worker => "worker",
        HarnessRole::Reviewer => "reviewer",
    }
}

fn load_role_spend_tx(tx: &Transaction<'_>, order_id: &str) -> Result<Vec<HarnessRoleSpendRow>> {
    let mut stmt = tx.prepare(
        "SELECT record_json FROM harness_role_spend WHERE order_id = ?1
         ORDER BY started_utc ASC, rowid ASC",
    )?;
    let mut runs = Vec::new();
    for row in stmt.query_map([order_id], |row| row.get::<_, String>(0))? {
        runs.push(serde_json::from_str(&row?)?);
    }
    Ok(runs)
}

/// Computes the exact remaining order spend ceiling (`microusd`) for a billable
/// role launch. Any active or unsettled launch, missing cost receipt, attempt
/// cap exhaustion, or arithmetic underflow returns `None` (fail-closed).
///
/// For [`HarnessRole::Reviewer`], `verifying_attempt_id` may identify the
/// worker attempt currently being verified, provided that worker attempt has
/// already settled its usage (`cost_known == true`).
pub fn order_allowance(
    order: &HarnessOrderRecord,
    attempts: &[HarnessAttemptRecord],
    role_runs: &[HarnessRoleSpendRow],
    role: HarnessRole,
    verifying_attempt_id: Option<&AttemptId>,
) -> Option<u64> {
    let state_ok = match role {
        HarnessRole::Planner => order.state == HarnessOrderState::Planning,
        HarnessRole::Worker | HarnessRole::Reviewer | HarnessRole::Captain => {
            order.state == HarnessOrderState::Running
        }
        HarnessRole::Admiral => false,
    };
    if !state_ok {
        return None;
    }
    if role == HarnessRole::Worker
        && attempts.len() >= order.spec.budget.max_total_attempts as usize
    {
        return None;
    }
    if role != HarnessRole::Reviewer && verifying_attempt_id.is_some() {
        return None;
    }
    let mut remaining = order.spec.budget.max_cost_microusd.get();
    for attempt in attempts {
        let allow_active = role == HarnessRole::Reviewer
            && verifying_attempt_id.is_some_and(|id| id == &attempt.attempt_id);
        if attempt.order_id != order.order_id
            || (attempt.state.is_active() && !allow_active)
            || !attempt.usage.cost_known
        {
            return None;
        }
        remaining = remaining.checked_sub(attempt.usage.cost_microusd.as_ref()?.get())?;
    }
    for run in role_runs {
        if run.order_id != order.order_id
            || run.state != HarnessRoleSpendState::Settled
            || !run.usage.cost_known
        {
            return None;
        }
        remaining = remaining.checked_sub(run.usage.cost_microusd.as_ref()?.get())?;
    }
    (remaining > 0).then_some(remaining)
}

/// A worker reserves the remaining order balance until a final cost is
/// observed. A crash, missing usage, or an active attempt holds the balance.
/// Count every launch, even if the provider failure does not consume a retry.
pub fn worker_allowance(
    order: &HarnessOrderRecord,
    attempts: &[HarnessAttemptRecord],
) -> Option<u64> {
    order_allowance(order, attempts, &[], HarnessRole::Worker, None)
}

fn apply_command_tx(
    tx: &Transaction<'_>,
    command_id: &str,
    command: &HarnessCommand,
    now_str: &str,
) -> Result<(u64, serde_json::Value)> {
    let now_owned = now_str.to_owned();
    let now = &now_owned;
    let (event_seq, detail_value) = match command {
        HarnessCommand::RegisterProject {
            project_id,
            repo_path,
            base_ref,
            config_json,
        } => {
            if repo_path.trim().is_empty() || base_ref.trim().is_empty() {
                return Err(StoreError::Invalid(
                    "project registration requires repo_path and base_ref".into(),
                ));
            }
            tx.execute(
                "INSERT INTO harness_projects(project_id, repo_path, base_ref, config_json, updated_utc)
                 VALUES(?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(project_id) DO UPDATE SET
                   repo_path = excluded.repo_path,
                   base_ref = excluded.base_ref,
                   config_json = excluded.config_json,
                   updated_utc = excluded.updated_utc",
                params![project_id.as_str(), repo_path, base_ref, config_json, now],
            )?;
            let detail = serde_json::json!({
                "project_id": project_id.as_str(),
                "repo_path": repo_path,
                "base_ref": base_ref,
            });
            let seq = append_harness_event(tx, None, "project_registered", &detail, now)?;
            (seq, detail)
        }
        HarnessCommand::CreateOrder { spec } => {
            spec.validate()
                .map_err(|error| StoreError::Invalid(error.to_string()))?;
            let record = HarnessOrderRecord {
                schema_version: HARNESS_SCHEMA_VERSION,
                order_id: spec.order_id.clone(),
                revision: DecimalU64::new(1),
                captain_epoch: DecimalU64::new(1),
                state: HarnessOrderState::Draft,
                previous_state: None,
                active_plan_revision: 0,
                spec: spec.clone(),
                blocked_reason: None,
                created_utc: now.clone(),
                updated_utc: now.clone(),
            };
            let record_json = serde_json::to_string(&record)?;
            tx.execute(
                "INSERT INTO harness_orders(
                    order_id, root_id, revision, captain_epoch, state, previous_state,
                    active_plan_revision, record_json, created_utc, updated_utc
                 ) VALUES(?1, ?2, 1, 1, 'draft', NULL, 0, ?3, ?4, ?4)",
                params![
                    &record.order_id,
                    record.spec.root_id.as_str(),
                    record_json,
                    now
                ],
            )
            .map_err(map_constraint_error)?;
            for target in &spec.targets {
                let deliver = serde_json::to_string(&target.deliver)?;
                tx.execute(
                    "INSERT INTO harness_order_targets(order_id, project_id, base_ref, deliver_mode)
                     VALUES(?1, ?2, ?3, ?4)",
                    params![&record.order_id, target.project_id.as_str(), &target.base_ref, deliver],
                )
                .map_err(map_constraint_error)?;
            }
            let detail = serde_json::to_value(&record)?;
            let seq =
                append_harness_event(tx, Some(&record.order_id), "order_created", &detail, now)?;
            (seq, detail)
        }
        HarnessCommand::TransitionOrder {
            order_id,
            expected_revision,
            expected_captain_epoch,
            event,
        } => {
            let mut record = load_order_tx(tx, order_id)?;
            if record.revision != *expected_revision
                || record.captain_epoch != *expected_captain_epoch
            {
                return Err(StoreError::Invalid(format!(
                    "stale order CAS for {order_id}: expected rev={} epoch={}, current rev={} epoch={}",
                    expected_revision.get(),
                    expected_captain_epoch.get(),
                    record.revision.get(),
                    record.captain_epoch.get()
                )));
            }
            let (next_state, next_prev) =
                order_transition(record.state, record.previous_state, event)
                    .map_err(|error| StoreError::Invalid(error.to_string()))?;
            record.state = next_state;
            record.previous_state = next_prev;
            record.blocked_reason = match event {
                HarnessOrderEvent::Block { reason } | HarnessOrderEvent::Fail { reason } => {
                    Some(reason.clone())
                }
                HarnessOrderEvent::Unblock | HarnessOrderEvent::Resume => None,
                _ => record.blocked_reason,
            };
            record.revision = DecimalU64::new(
                record
                    .revision
                    .get()
                    .checked_add(1)
                    .ok_or_else(|| StoreError::Invalid("order revision overflow".into()))?,
            );
            record.updated_utc = now.clone();
            save_order_tx(tx, &record)?;
            let detail = serde_json::json!({
                "order_id": record.order_id,
                "revision": record.revision,
                "captain_epoch": record.captain_epoch,
                "state": record.state,
                "event": event.name(),
            });
            let seq = append_harness_event(tx, Some(order_id), "order_transitioned", &detail, now)?;
            (seq, detail)
        }
        HarnessCommand::ReassignCaptain {
            order_id,
            expected_revision,
            expected_captain_epoch,
            reason,
        } => {
            let mut record = load_order_tx(tx, order_id)?;
            if record.revision != *expected_revision
                || record.captain_epoch != *expected_captain_epoch
            {
                return Err(StoreError::Invalid(
                    "stale captain epoch or order revision on reassignment".into(),
                ));
            }
            record.revision = DecimalU64::new(
                record
                    .revision
                    .get()
                    .checked_add(1)
                    .ok_or_else(|| StoreError::Invalid("order revision overflow".into()))?,
            );
            record.captain_epoch = DecimalU64::new(
                record
                    .captain_epoch
                    .get()
                    .checked_add(1)
                    .ok_or_else(|| StoreError::Invalid("captain epoch overflow".into()))?,
            );
            record.updated_utc = now.clone();
            save_order_tx(tx, &record)?;
            let detail = serde_json::json!({
                "order_id": record.order_id,
                "revision": record.revision,
                "captain_epoch": record.captain_epoch,
                "reason": reason,
            });
            let seq = append_harness_event(tx, Some(order_id), "captain_reassigned", &detail, now)?;
            (seq, detail)
        }
        HarnessCommand::RecordPlan {
            proposal,
            authority_ref,
            simulated,
        } => {
            proposal
                .validate_structure()
                .map_err(|error| StoreError::Invalid(error.to_string()))?;
            let order = load_order_tx(tx, &proposal.order_id)?;
            let proposal_digest = content_digest(proposal)?;
            let proposal_json = serde_json::to_string(proposal)?;
            tx.execute(
                "INSERT INTO harness_plans(
                    order_id, plan_revision, proposal_digest, proposal_json, approved, recorded_utc
                 ) VALUES(?1, ?2, ?3, ?4, 0, ?5)",
                params![
                    &proposal.order_id,
                    i64::from(proposal.plan_revision),
                    &proposal_digest,
                    proposal_json,
                    now,
                ],
            )
            .map_err(map_constraint_error)?;
            for task in &proposal.tasks {
                let contract = task
                    .to_contract(
                        &order.spec.root_id,
                        &order.order_id,
                        authority_ref,
                        *simulated,
                    )
                    .map_err(|error| StoreError::Invalid(error.to_string()))?;
                let contract_digest = content_digest(&contract)?;
                let contract_json = serde_json::to_string(&contract)?;
                let task_json = serde_json::to_string(task)?;
                tx.execute(
                    "INSERT INTO harness_plan_tasks(
                        order_id, plan_revision, task_key, task_id, project_id,
                        contract_digest, contract_json, task_json
                     ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    params![
                        &proposal.order_id,
                        i64::from(proposal.plan_revision),
                        &task.key,
                        contract.task_id.as_str(),
                        task.project_id.as_str(),
                        contract_digest,
                        contract_json,
                        task_json,
                    ],
                )
                .map_err(map_constraint_error)?;
            }
            let detail = serde_json::json!({
                "order_id": proposal.order_id,
                "plan_revision": proposal.plan_revision,
                "proposal_digest": proposal_digest,
                "task_count": proposal.tasks.len(),
            });
            let seq =
                append_harness_event(tx, Some(&proposal.order_id), "plan_recorded", &detail, now)?;
            (seq, detail)
        }
        HarnessCommand::ApprovePlan {
            order_id,
            plan_revision,
            expected_revision,
            expected_captain_epoch,
        } => {
            let mut order = load_order_tx(tx, order_id)?;
            if order.revision != *expected_revision
                || order.captain_epoch != *expected_captain_epoch
            {
                return Err(StoreError::Invalid(
                    "stale order CAS on plan approval".into(),
                ));
            }
            let updated = tx.execute(
                "UPDATE harness_plans SET approved = 1 WHERE order_id = ?1 AND plan_revision = ?2",
                params![order_id, i64::from(*plan_revision)],
            )?;
            if updated != 1 {
                return Err(StoreError::Invalid(format!(
                    "plan revision {plan_revision} not found for order {order_id}"
                )));
            }
            let (next_state, next_prev) = match order.state {
                HarnessOrderState::PlanReview => order_transition(
                    order.state,
                    order.previous_state,
                    &HarnessOrderEvent::ApprovePlan,
                ),
                HarnessOrderState::Planning => order_transition(
                    order.state,
                    order.previous_state,
                    &HarnessOrderEvent::PlanReady {
                        needs_review: false,
                    },
                ),
                other => Err(admiralty_core::harness::HarnessError::IllegalTransition {
                    from: other.to_string(),
                    event: "approve_plan".into(),
                }),
            }
            .map_err(|error| StoreError::Invalid(error.to_string()))?;
            order.state = next_state;
            order.previous_state = next_prev;
            order.active_plan_revision = *plan_revision;
            order.revision = DecimalU64::new(
                order
                    .revision
                    .get()
                    .checked_add(1)
                    .ok_or_else(|| StoreError::Invalid("order revision overflow".into()))?,
            );
            order.updated_utc = now.clone();
            save_order_tx(tx, &order)?;
            let detail = serde_json::json!({
                "order_id": order.order_id,
                "plan_revision": plan_revision,
                "revision": order.revision,
                "state": order.state,
            });
            let seq = append_harness_event(tx, Some(order_id), "plan_approved", &detail, now)?;
            (seq, detail)
        }
        HarnessCommand::RegisterLane { lane } => {
            lane.validate()
                .map_err(|error| StoreError::Invalid(error.to_string()))?;
            let kind = serde_json::to_string(&lane.kind)?;
            let record_json = serde_json::to_string(lane)?;
            tx.execute(
                "INSERT INTO harness_lanes(
                    lane_id, order_id, project_id, task_id, attempt_number, kind, state,
                    branch, worktree_path, base_commit, head_commit, record_json,
                    created_utc, updated_utc
                 ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
                params![
                    &lane.lane_id,
                    &lane.order_id,
                    lane.project_id.as_str(),
                    lane.task_id.as_ref().map(TaskId::as_str),
                    i64::from(lane.attempt_number),
                    kind,
                    lane.state.as_str(),
                    &lane.branch,
                    &lane.worktree_path,
                    &lane.base_commit,
                    lane.head_commit.as_deref(),
                    record_json,
                    &lane.created_utc,
                    &lane.updated_utc,
                ],
            )
            .map_err(map_constraint_error)?;
            let detail = serde_json::to_value(lane)?;
            let seq =
                append_harness_event(tx, Some(&lane.order_id), "lane_registered", &detail, now)?;
            (seq, detail)
        }
        HarnessCommand::UpdateLaneState {
            lane_id,
            state,
            head_commit,
        } => {
            let json: Option<String> = tx
                .query_row(
                    "SELECT record_json FROM harness_lanes WHERE lane_id = ?1",
                    [lane_id],
                    |row| row.get(0),
                )
                .optional()?;
            let mut lane: HarnessLaneRecord = serde_json::from_str(
                &json.ok_or_else(|| StoreError::Invalid(format!("unknown lane {lane_id}")))?,
            )?;
            lane.state = *state;
            if let Some(commit) = head_commit {
                lane.head_commit = Some(commit.clone());
            }
            lane.updated_utc = now.clone();
            let record_json = serde_json::to_string(&lane)?;
            tx.execute(
                "UPDATE harness_lanes SET state = ?1, head_commit = ?2, record_json = ?3, updated_utc = ?4
                 WHERE lane_id = ?5",
                params![
                    lane.state.as_str(),
                    lane.head_commit.as_deref(),
                    record_json,
                    now,
                    lane_id,
                ],
            )
            .map_err(map_constraint_error)?;
            let detail = serde_json::to_value(&lane)?;
            let seq = append_harness_event(tx, Some(&lane.order_id), "lane_updated", &detail, now)?;
            (seq, detail)
        }
        HarnessCommand::SettleWorker { attempt_id, usage } => {
            // Canonical command ID makes exact replay safe and conflicting totals an error.
            if command_id != format!("usage-{attempt_id}")
                || usage.cost_known != usage.cost_microusd.is_some()
            {
                return Err(StoreError::Invalid("invalid worker usage receipt".into()));
            }
            let raw: Option<String> = tx
                .query_row(
                    "SELECT record_json FROM harness_attempts WHERE attempt_id = ?1",
                    [attempt_id.as_str()],
                    |row| row.get(0),
                )
                .optional()?;
            let mut attempt: HarnessAttemptRecord =
                serde_json::from_str(&raw.ok_or_else(|| {
                    StoreError::Invalid(format!("unknown attempt {attempt_id}"))
                })?)?;
            if attempt.state != HarnessAttemptState::Running
                || attempt.usage != HarnessUsageTotals::default()
            {
                return Err(StoreError::Invalid("worker usage already closed".into()));
            }
            attempt.usage = usage.clone();
            tx.execute(
                "UPDATE harness_attempts SET record_json = ?1 WHERE attempt_id = ?2",
                params![serde_json::to_string(&attempt)?, attempt_id.as_str()],
            )?;
            let detail = serde_json::to_value(&attempt)?;
            let seq =
                append_harness_event(tx, Some(&attempt.order_id), "worker_usage", &detail, now)?;
            (seq, detail)
        }
        HarnessCommand::ReserveWorker {
            attempt,
            expected_revision,
            expected_captain_epoch,
            ceiling_microusd,
        } => {
            let order = load_order_tx(tx, &attempt.order_id)?;
            let mut stmt =
                tx.prepare("SELECT record_json FROM harness_attempts WHERE order_id = ?1")?;
            let mut prior = Vec::new();
            for row in stmt.query_map([&attempt.order_id], |row| row.get::<_, String>(0))? {
                prior.push(serde_json::from_str(&row?)?);
            }
            let role_runs = load_role_spend_tx(tx, &attempt.order_id)?;
            if order.revision != *expected_revision
                || order.captain_epoch != *expected_captain_epoch
                || attempt.state != HarnessAttemptState::Running
                || attempt.usage != HarnessUsageTotals::default()
                || order_allowance(&order, &prior, &role_runs, HarnessRole::Worker, None)
                    != Some(ceiling_microusd.get())
            {
                return Err(StoreError::Invalid(
                    "worker budget or order authority changed".into(),
                ));
            }
            // Same sole-writer transaction as the balance read. The running
            // attempt itself is the durable reservation.
            apply_command_tx(
                tx,
                command_id,
                &HarnessCommand::StartAttempt {
                    attempt: attempt.clone(),
                },
                now,
            )?
        }
        HarnessCommand::ReserveRoleSpend {
            run_id,
            order_id,
            role,
            profile_id,
            verifying_attempt_id,
            expected_revision,
            expected_captain_epoch,
            ceiling_microusd,
        } => {
            validate_command_id(run_id)?;
            if command_id != format!("reserve-role-{run_id}")
                || profile_id.trim().is_empty()
                || profile_id.chars().any(char::is_control)
                || !matches!(
                    role,
                    HarnessRole::Planner | HarnessRole::Reviewer | HarnessRole::Captain
                )
            {
                return Err(StoreError::Invalid("invalid role spend reservation".into()));
            }
            let order = load_order_tx(tx, order_id)?;
            let mut stmt =
                tx.prepare("SELECT record_json FROM harness_attempts WHERE order_id = ?1")?;
            let mut prior = Vec::new();
            for row in stmt.query_map([order_id], |row| row.get::<_, String>(0))? {
                prior.push(serde_json::from_str(&row?)?);
            }
            let role_runs = load_role_spend_tx(tx, order_id)?;
            if order.revision != *expected_revision
                || order.captain_epoch != *expected_captain_epoch
                || order_allowance(
                    &order,
                    &prior,
                    &role_runs,
                    *role,
                    verifying_attempt_id.as_ref(),
                ) != Some(ceiling_microusd.get())
            {
                return Err(StoreError::Invalid(
                    "role budget or order authority changed".into(),
                ));
            }
            let record = HarnessRoleSpendRow {
                run_id: run_id.clone(),
                order_id: order_id.clone(),
                role: *role,
                profile_id: profile_id.clone(),
                state: HarnessRoleSpendState::Running,
                ceiling_microusd: ceiling_microusd.clone(),
                usage: HarnessUsageTotals::default(),
                started_utc: now.clone(),
                settled_utc: None,
            };
            let record_json = serde_json::to_string(&record)?;
            tx.execute(
                "INSERT INTO harness_role_spend(
                    run_id, order_id, role, profile_id, state, record_json, started_utc, settled_utc
                 ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL)",
                params![
                    &record.run_id,
                    &record.order_id,
                    role_as_str(record.role),
                    &record.profile_id,
                    record.state.as_str(),
                    record_json,
                    &record.started_utc,
                ],
            )
            .map_err(map_constraint_error)?;
            let detail = serde_json::to_value(&record)?;
            let seq =
                append_harness_event(tx, Some(order_id), "role_spend_reserved", &detail, now)?;
            (seq, detail)
        }
        HarnessCommand::SettleRoleSpend { run_id, usage } => {
            if command_id != format!("usage-role-{run_id}")
                || usage.cost_known != usage.cost_microusd.is_some()
            {
                return Err(StoreError::Invalid("invalid role usage receipt".into()));
            }
            let raw: Option<String> = tx
                .query_row(
                    "SELECT record_json FROM harness_role_spend WHERE run_id = ?1",
                    [run_id],
                    |row| row.get(0),
                )
                .optional()?;
            let mut record: HarnessRoleSpendRow =
                serde_json::from_str(&raw.ok_or_else(|| {
                    StoreError::Invalid(format!("unknown role spend run {run_id}"))
                })?)?;
            if record.state != HarnessRoleSpendState::Running
                || record.usage != HarnessUsageTotals::default()
            {
                return Err(StoreError::Invalid("role usage already closed".into()));
            }
            record.state = HarnessRoleSpendState::Settled;
            record.usage = usage.clone();
            record.settled_utc = Some(now.clone());
            let record_json = serde_json::to_string(&record)?;
            tx.execute(
                "UPDATE harness_role_spend
                 SET state = ?1, record_json = ?2, settled_utc = ?3
                 WHERE run_id = ?4",
                params![
                    record.state.as_str(),
                    record_json,
                    record.settled_utc.as_deref(),
                    run_id,
                ],
            )?;
            let detail = serde_json::to_value(&record)?;
            let seq = append_harness_event(
                tx,
                Some(&record.order_id),
                "role_spend_settled",
                &detail,
                now,
            )?;
            (seq, detail)
        }
        HarnessCommand::StartAttempt { attempt } => {
            attempt
                .validate()
                .map_err(|error| StoreError::Invalid(error.to_string()))?;
            let reject_reason = attempt
                .reject_reason
                .map(|r| serde_json::to_string(&r))
                .transpose()?;
            let record_json = serde_json::to_string(attempt)?;
            tx.execute(
                "INSERT INTO harness_attempts(
                    attempt_id, order_id, task_id, attempt_number, counted_attempt, state,
                    reject_reason, lane_id, profile_id, record_json, started_utc, finished_utc
                 ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                params![
                    attempt.attempt_id.as_str(),
                    &attempt.order_id,
                    attempt.task_id.as_str(),
                    i64::from(attempt.attempt_number),
                    i64::from(attempt.counted_attempt),
                    attempt.state.as_str(),
                    reject_reason.as_deref(),
                    attempt.lane_id.as_deref(),
                    &attempt.profile_id,
                    record_json,
                    &attempt.started_utc,
                    attempt.finished_utc.as_deref(),
                ],
            )
            .map_err(map_constraint_error)?;
            let detail = serde_json::to_value(attempt)?;
            let seq =
                append_harness_event(tx, Some(&attempt.order_id), "attempt_started", &detail, now)?;
            (seq, detail)
        }
        HarnessCommand::UpdateAttempt {
            attempt_id,
            state,
            reject_reason,
            observed_model,
            provider_session_id,
            candidate_commit,
            finished_utc,
        } => {
            let json: Option<String> = tx
                .query_row(
                    "SELECT record_json FROM harness_attempts WHERE attempt_id = ?1",
                    [attempt_id.as_str()],
                    |row| row.get(0),
                )
                .optional()?;
            let mut attempt: HarnessAttemptRecord =
                serde_json::from_str(&json.ok_or_else(|| {
                    StoreError::Invalid(format!("unknown attempt {attempt_id}"))
                })?)?;
            let next_state = attempt_transition(attempt.state, *state)
                .map_err(|error| StoreError::Invalid(error.to_string()))?;
            attempt.state = next_state;
            if let Some(reason) = reject_reason {
                attempt.reject_reason = Some(*reason);
                if !reason.consumes_attempt() {
                    attempt.counted_attempt = false;
                }
            }
            if let Some(model) = observed_model {
                attempt.observed_model = Some(model.clone());
            }
            if let Some(session_id) = provider_session_id {
                attempt.provider_session_id = Some(session_id.clone());
            }
            if let Some(commit) = candidate_commit {
                attempt.candidate_commit = Some(commit.clone());
            }
            if let Some(finished) = finished_utc {
                attempt.finished_utc = Some(finished.clone());
            }
            let reject_json = attempt
                .reject_reason
                .map(|r| serde_json::to_string(&r))
                .transpose()?;
            let record_json = serde_json::to_string(&attempt)?;
            tx.execute(
                "UPDATE harness_attempts
                 SET state = ?1, counted_attempt = ?2, reject_reason = ?3,
                     record_json = ?4, finished_utc = ?5
                 WHERE attempt_id = ?6",
                params![
                    attempt.state.as_str(),
                    i64::from(attempt.counted_attempt),
                    reject_json.as_deref(),
                    record_json,
                    attempt.finished_utc.as_deref(),
                    attempt_id.as_str(),
                ],
            )
            .map_err(map_constraint_error)?;
            let detail = serde_json::to_value(&attempt)?;
            let seq =
                append_harness_event(tx, Some(&attempt.order_id), "attempt_updated", &detail, now)?;
            (seq, detail)
        }
        HarnessCommand::RecordVerdict { verdict } => {
            verdict
                .validate()
                .map_err(|error| StoreError::Invalid(error.to_string()))?;
            let verdict_json = serde_json::to_string(verdict)?;
            tx.execute(
                "INSERT INTO harness_verdicts(
                    verdict_id, order_id, task_id, attempt_id, candidate_commit,
                    accepted, verdict_json, decided_utc
                 ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    &verdict.verdict_id,
                    &verdict.order_id,
                    verdict.task_id.as_str(),
                    verdict.attempt_id.as_str(),
                    &verdict.candidate_commit,
                    i64::from(verdict.accepted),
                    verdict_json,
                    &verdict.decided_utc,
                ],
            )
            .map_err(map_constraint_error)?;
            let detail = serde_json::to_value(verdict)?;
            let seq = append_harness_event(
                tx,
                Some(&verdict.order_id),
                "verdict_recorded",
                &detail,
                now,
            )?;
            (seq, detail)
        }
        HarnessCommand::EnqueueMerge {
            entry_id,
            order_id,
            project_id,
            task_id,
            attempt_id,
            candidate_commit,
        } => {
            let max_pos: i64 = tx.query_row(
                "SELECT COALESCE(MAX(position), 0) FROM harness_merge_queue WHERE order_id = ?1 AND project_id = ?2",
                params![order_id, project_id.as_str()],
                |row| row.get(0),
            )?;
            let next_pos = max_pos + 1;
            tx.execute(
                "INSERT INTO harness_merge_queue(
                    entry_id, order_id, project_id, task_id, attempt_id, candidate_commit,
                    state, position, created_utc, updated_utc
                 ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, 'queued', ?7, ?8, ?8)",
                params![
                    entry_id,
                    order_id,
                    project_id.as_str(),
                    task_id.as_str(),
                    attempt_id.as_str(),
                    candidate_commit,
                    next_pos,
                    now,
                ],
            )
            .map_err(map_constraint_error)?;
            let detail = serde_json::json!({
                "entry_id": entry_id,
                "order_id": order_id,
                "project_id": project_id.as_str(),
                "task_id": task_id.as_str(),
                "position": next_pos,
            });
            let seq = append_harness_event(tx, Some(order_id), "merge_enqueued", &detail, now)?;
            (seq, detail)
        }
        HarnessCommand::UpdateMergeEntry { entry_id, state } => {
            let order_id: Option<String> = tx
                .query_row(
                    "SELECT order_id FROM harness_merge_queue WHERE entry_id = ?1",
                    [entry_id],
                    |row| row.get(0),
                )
                .optional()?;
            let order_id = order_id
                .ok_or_else(|| StoreError::Invalid(format!("unknown merge entry {entry_id}")))?;
            tx.execute(
                "UPDATE harness_merge_queue SET state = ?1, updated_utc = ?2 WHERE entry_id = ?3",
                params![state, now, entry_id],
            )?;
            let detail = serde_json::json!({ "entry_id": entry_id, "state": state });
            let seq = append_harness_event(tx, Some(&order_id), "merge_updated", &detail, now)?;
            (seq, detail)
        }
        HarnessCommand::SetPoolBackoff {
            pool_id,
            exhausted_until_utc,
            backoff_secs,
            failure_count,
            last_reason,
        } => {
            tx.execute(
                "INSERT INTO harness_pools(
                    pool_id, exhausted_until_utc, backoff_secs, failure_count, last_reason, updated_utc
                 ) VALUES(?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(pool_id) DO UPDATE SET
                   exhausted_until_utc = excluded.exhausted_until_utc,
                   backoff_secs = excluded.backoff_secs,
                   failure_count = excluded.failure_count,
                   last_reason = excluded.last_reason,
                   updated_utc = excluded.updated_utc",
                params![
                    pool_id,
                    exhausted_until_utc.as_deref(),
                    i64::from(*backoff_secs),
                    i64::from(*failure_count),
                    last_reason.as_deref(),
                    now,
                ],
            )?;
            let detail = serde_json::json!({
                "pool_id": pool_id,
                "exhausted_until_utc": exhausted_until_utc,
                "backoff_secs": backoff_secs,
                "failure_count": failure_count,
            });
            let seq = append_harness_event(tx, None, "pool_backoff_updated", &detail, now)?;
            (seq, detail)
        }
        HarnessCommand::RequestLanding {
            order_id,
            expected_revision,
            reason,
            origin,
        } => {
            // Receipt replay is handled before the state check, under the same transaction.
            let order = load_order_tx(tx, order_id)?;
            if order.revision != *expected_revision {
                return Err(StoreError::Invalid(format!(
                    "stale order CAS for {order_id}: expected rev={}, current rev={}",
                    expected_revision.get(),
                    order.revision.get()
                )));
            }
            if order.state != HarnessOrderState::Delivering {
                return Err(StoreError::Invalid(format!(
                    "illegal harness state transition for {order_id}: land from {}",
                    order.state
                )));
            }
            let payload_json = serde_json::json!({
                "requested_by": "operator",
                "reason": reason.as_deref().unwrap_or("operator requested landing"),
                "order_state_at_request": order.state.as_str(),
                "origin": origin,
            })
            .to_string();
            record_decision(
                tx,
                &format!("land-{command_id}"),
                order_id,
                None,
                "land_requested",
                &payload_json,
                now,
            )?
        }
        HarnessCommand::RecordDecision {
            decision_id,
            order_id,
            task_id,
            decision_kind,
            payload_json,
        } => record_decision(
            tx,
            decision_id,
            order_id,
            task_id.as_ref(),
            decision_kind,
            payload_json,
            now,
        )?,
        HarnessCommand::CommitWithOrigin {
            action,
            order_id,
            origin,
            inner,
        } => {
            if matches!(inner.as_ref(), HarnessCommand::CommitWithOrigin { .. }) {
                return Err(StoreError::Invalid(
                    "nested CommitWithOrigin is not allowed".into(),
                ));
            }
            let (primary_seq, primary_detail) = apply_command_tx(tx, command_id, inner, now)?;
            let origin_decision_id = bounded_origin_decision_id(command_id);
            let payload_json = serde_json::json!({
                "action": action,
                "command_id": command_id,
                "origin": origin,
            })
            .to_string();
            let _ = record_decision(
                tx,
                &origin_decision_id,
                order_id,
                None,
                "command_origin",
                &payload_json,
                now,
            )?;
            (primary_seq, primary_detail)
        }
    };
    Ok((event_seq, detail_value))
}

pub(crate) fn query(conn: &Connection, query: &HarnessQuery) -> Result<HarnessQueryResult> {
    match query {
        HarnessQuery::ListProjects => {
            let mut stmt = conn.prepare(
                "SELECT project_id, repo_path, base_ref, config_json, updated_utc
                 FROM harness_projects ORDER BY project_id ASC",
            )?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                    ))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            let mut projects = Vec::with_capacity(rows.len());
            for (pid, repo_path, base_ref, config_json, updated_utc) in rows {
                let project_id = ProjectId::new(pid)
                    .map_err(|_| StoreError::Invalid("invalid stored project_id".into()))?;
                projects.push(HarnessProjectRow {
                    project_id,
                    repo_path,
                    base_ref,
                    config_json,
                    updated_utc,
                });
            }
            Ok(HarnessQueryResult::Projects(projects))
        }
        HarnessQuery::GetOrder { order_id } => {
            let json: Option<String> = conn
                .query_row(
                    "SELECT record_json FROM harness_orders WHERE order_id = ?1",
                    [order_id],
                    |row| row.get(0),
                )
                .optional()?;
            let order = json.map(|s| serde_json::from_str(&s)).transpose()?;
            Ok(HarnessQueryResult::Order(order))
        }
        HarnessQuery::ListOrders { state, limit } => {
            let capped = i64::try_from((*limit).clamp(1, MAX_HARNESS_EVENTS_PAGE))
                .unwrap_or(MAX_HARNESS_EVENTS_PAGE as i64);
            let jsons: Vec<String> = match state {
                Some(st) => {
                    let mut stmt = conn.prepare(
                        "SELECT record_json FROM harness_orders WHERE state = ?1
                         ORDER BY updated_utc DESC, order_id ASC LIMIT ?2",
                    )?;
                    stmt.query_map(params![st.as_str(), capped], |row| row.get(0))?
                        .collect::<std::result::Result<Vec<_>, _>>()?
                }
                None => {
                    let mut stmt = conn.prepare(
                        "SELECT record_json FROM harness_orders
                         ORDER BY updated_utc DESC, order_id ASC LIMIT ?1",
                    )?;
                    stmt.query_map(params![capped], |row| row.get(0))?
                        .collect::<std::result::Result<Vec<_>, _>>()?
                }
            };
            let mut orders = Vec::with_capacity(jsons.len());
            for json in jsons {
                orders.push(serde_json::from_str(&json)?);
            }
            Ok(HarnessQueryResult::Orders(orders))
        }
        HarnessQuery::GetPlan {
            order_id,
            plan_revision,
        } => {
            let row: Option<(String, i64)> = conn
                .query_row(
                    "SELECT proposal_json, approved FROM harness_plans
                     WHERE order_id = ?1 AND plan_revision = ?2",
                    params![order_id, i64::from(*plan_revision)],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            let plan = match row {
                Some((json, approved)) => Some((serde_json::from_str(&json)?, approved != 0)),
                None => None,
            };
            Ok(HarnessQueryResult::Plan(plan))
        }
        HarnessQuery::GetLatestPlan { order_id } => {
            let row: Option<(String, i64)> = conn
                .query_row(
                    "SELECT proposal_json, approved FROM harness_plans
                     WHERE order_id = ?1 ORDER BY plan_revision DESC LIMIT 1",
                    [order_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            let plan = match row {
                Some((json, approved)) => Some((serde_json::from_str(&json)?, approved != 0)),
                None => None,
            };
            Ok(HarnessQueryResult::Plan(plan))
        }
        HarnessQuery::ListLanes { order_id } => {
            let jsons: Vec<String> = match order_id {
                Some(oid) => {
                    let mut stmt = conn.prepare(
                        "SELECT record_json FROM harness_lanes WHERE order_id = ?1 ORDER BY created_utc ASC, lane_id ASC",
                    )?;
                    stmt.query_map([oid], |row| row.get(0))?
                        .collect::<std::result::Result<Vec<_>, _>>()?
                }
                None => {
                    let mut stmt = conn.prepare(
                        "SELECT record_json FROM harness_lanes ORDER BY created_utc ASC, lane_id ASC",
                    )?;
                    stmt.query_map([], |row| row.get(0))?
                        .collect::<std::result::Result<Vec<_>, _>>()?
                }
            };
            let mut lanes = Vec::with_capacity(jsons.len());
            for json in jsons {
                lanes.push(serde_json::from_str(&json)?);
            }
            Ok(HarnessQueryResult::Lanes(lanes))
        }
        HarnessQuery::ListAttempts { order_id, task_id } => {
            let jsons: Vec<String> = match task_id {
                Some(tid) => {
                    let mut stmt = conn.prepare(
                        "SELECT record_json FROM harness_attempts WHERE order_id = ?1 AND task_id = ?2
                         ORDER BY attempt_number ASC, attempt_id ASC",
                    )?;
                    stmt.query_map(params![order_id, tid.as_str()], |row| row.get(0))?
                        .collect::<std::result::Result<Vec<_>, _>>()?
                }
                None => {
                    let mut stmt = conn.prepare(
                        "SELECT record_json FROM harness_attempts WHERE order_id = ?1
                         ORDER BY started_utc ASC, attempt_id ASC",
                    )?;
                    stmt.query_map([order_id], |row| row.get(0))?
                        .collect::<std::result::Result<Vec<_>, _>>()?
                }
            };
            let mut attempts = Vec::with_capacity(jsons.len());
            for json in jsons {
                attempts.push(serde_json::from_str(&json)?);
            }
            Ok(HarnessQueryResult::Attempts(attempts))
        }
        HarnessQuery::ListRoleSpend { order_id } => {
            let mut stmt = conn.prepare(
                "SELECT record_json FROM harness_role_spend WHERE order_id = ?1
                 ORDER BY started_utc ASC, rowid ASC",
            )?;
            let jsons: Vec<String> = stmt
                .query_map([order_id], |row| row.get(0))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            let mut runs = Vec::with_capacity(jsons.len());
            for json in jsons {
                runs.push(serde_json::from_str(&json)?);
            }
            Ok(HarnessQueryResult::RoleSpend(runs))
        }
        HarnessQuery::ListActiveAttempts => {
            let mut stmt = conn.prepare(
                "SELECT record_json FROM harness_attempts
                 WHERE state IN ('queued', 'preparing', 'running', 'exited', 'verifying')
                 ORDER BY started_utc ASC, attempt_id ASC",
            )?;
            let jsons: Vec<String> = stmt
                .query_map([], |row| row.get(0))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            let mut attempts = Vec::with_capacity(jsons.len());
            for json in jsons {
                attempts.push(serde_json::from_str(&json)?);
            }
            Ok(HarnessQueryResult::Attempts(attempts))
        }
        HarnessQuery::ListRecentAttempts { limit } => {
            let capped = i64::try_from((*limit).clamp(1, MAX_HARNESS_EVENTS_PAGE))
                .unwrap_or(MAX_HARNESS_EVENTS_PAGE as i64);
            let mut stmt = conn.prepare(
                "SELECT record_json FROM harness_attempts
                 ORDER BY started_utc DESC, attempt_id DESC LIMIT ?1",
            )?;
            let jsons: Vec<String> = stmt
                .query_map(params![capped], |row| row.get(0))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            let mut attempts = Vec::with_capacity(jsons.len());
            for json in jsons {
                attempts.push(serde_json::from_str(&json)?);
            }
            Ok(HarnessQueryResult::Attempts(attempts))
        }
        HarnessQuery::ListVerdicts { order_id } => {
            let jsons: Vec<String> = match order_id {
                Some(oid) => {
                    let mut stmt = conn.prepare(
                        "SELECT verdict_json FROM harness_verdicts WHERE order_id = ?1
                         ORDER BY decided_utc ASC, verdict_id ASC",
                    )?;
                    stmt.query_map([oid], |row| row.get(0))?
                        .collect::<std::result::Result<Vec<_>, _>>()?
                }
                None => {
                    let mut stmt = conn.prepare(
                        "SELECT verdict_json FROM harness_verdicts ORDER BY decided_utc ASC, verdict_id ASC",
                    )?;
                    stmt.query_map([], |row| row.get(0))?
                        .collect::<std::result::Result<Vec<_>, _>>()?
                }
            };
            let mut verdicts = Vec::with_capacity(jsons.len());
            for json in jsons {
                verdicts.push(serde_json::from_str(&json)?);
            }
            Ok(HarnessQueryResult::Verdicts(verdicts))
        }
        HarnessQuery::ListMergeQueue { order_id } => {
            let mut stmt = conn.prepare(
                "SELECT entry_id, order_id, project_id, task_id, attempt_id, candidate_commit,
                        state, position, created_utc, updated_utc
                 FROM harness_merge_queue WHERE order_id = ?1 ORDER BY position ASC",
            )?;
            let rows = stmt
                .query_map([order_id], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, String>(5)?,
                        row.get::<_, String>(6)?,
                        row.get::<_, i64>(7)?,
                        row.get::<_, String>(8)?,
                        row.get::<_, String>(9)?,
                    ))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            let mut entries = Vec::with_capacity(rows.len());
            for (entry_id, oid, pid, tid, aid, commit, state, pos, created_utc, updated_utc) in rows
            {
                entries.push(HarnessMergeEntry {
                    entry_id,
                    order_id: oid,
                    project_id: ProjectId::new(pid)
                        .map_err(|_| StoreError::Invalid("invalid merge project_id".into()))?,
                    task_id: TaskId::new(tid)
                        .map_err(|_| StoreError::Invalid("invalid merge task_id".into()))?,
                    attempt_id: AttemptId::new(aid)
                        .map_err(|_| StoreError::Invalid("invalid merge attempt_id".into()))?,
                    candidate_commit: commit,
                    state,
                    position: u32::try_from(pos)
                        .map_err(|_| StoreError::Invalid("invalid merge position".into()))?,
                    created_utc,
                    updated_utc,
                });
            }
            Ok(HarnessQueryResult::MergeQueue(entries))
        }
        HarnessQuery::GetPool { pool_id } => {
            type PoolTuple = (String, Option<String>, i64, i64, Option<String>, String);
            let row: Option<PoolTuple> = conn
                .query_row(
                    "SELECT pool_id, exhausted_until_utc, backoff_secs, failure_count, last_reason, updated_utc
                     FROM harness_pools WHERE pool_id = ?1",
                    [pool_id],
                    |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                            row.get(5)?,
                        ))
                    },
                )
                .optional()?;
            let pool = match row {
                Some((
                    pool_id,
                    exhausted_until_utc,
                    backoff_secs,
                    failure_count,
                    last_reason,
                    updated_utc,
                )) => Some(HarnessPoolRow {
                    pool_id,
                    exhausted_until_utc,
                    backoff_secs: u32::try_from(backoff_secs)
                        .map_err(|_| StoreError::Invalid("invalid backoff_secs".into()))?,
                    failure_count: u32::try_from(failure_count)
                        .map_err(|_| StoreError::Invalid("invalid failure_count".into()))?,
                    last_reason,
                    updated_utc,
                }),
                None => None,
            };
            Ok(HarnessQueryResult::Pool(pool))
        }
        HarnessQuery::ListPools => {
            type PoolTuple = (String, Option<String>, i64, i64, Option<String>, String);
            let mut stmt = conn.prepare(
                "SELECT pool_id, exhausted_until_utc, backoff_secs, failure_count, last_reason, updated_utc
                 FROM harness_pools ORDER BY pool_id ASC",
            )?;
            let rows: Vec<PoolTuple> = stmt
                .query_map([], |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            let mut pools = Vec::with_capacity(rows.len());
            for (
                pool_id,
                exhausted_until_utc,
                backoff_secs,
                failure_count,
                last_reason,
                updated_utc,
            ) in rows
            {
                pools.push(HarnessPoolRow {
                    pool_id,
                    exhausted_until_utc,
                    backoff_secs: u32::try_from(backoff_secs)
                        .map_err(|_| StoreError::Invalid("invalid backoff_secs".into()))?,
                    failure_count: u32::try_from(failure_count)
                        .map_err(|_| StoreError::Invalid("invalid failure_count".into()))?,
                    last_reason,
                    updated_utc,
                });
            }
            Ok(HarnessQueryResult::Pools(pools))
        }
        HarnessQuery::ListDecisions { order_id } => {
            type DecisionTuple = (String, String, Option<String>, String, String, String);
            let rows: Vec<DecisionTuple> = match order_id {
                Some(oid) => {
                    let mut stmt = conn.prepare(
                        "SELECT decision_id, order_id, task_id, kind, payload_json, decided_utc
                         FROM harness_decisions WHERE order_id = ?1
                         ORDER BY decided_utc ASC, decision_id ASC",
                    )?;
                    stmt.query_map([oid], |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                            row.get(5)?,
                        ))
                    })?
                    .collect::<std::result::Result<Vec<_>, _>>()?
                }
                None => {
                    let mut stmt = conn.prepare(
                        "SELECT decision_id, order_id, task_id, kind, payload_json, decided_utc
                         FROM harness_decisions ORDER BY decided_utc ASC, decision_id ASC",
                    )?;
                    stmt.query_map([], |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2)?,
                            row.get(3)?,
                            row.get(4)?,
                            row.get(5)?,
                        ))
                    })?
                    .collect::<std::result::Result<Vec<_>, _>>()?
                }
            };
            let mut decisions = Vec::with_capacity(rows.len());
            for (decision_id, oid, tid, kind, payload_json, decided_utc) in rows {
                let task_id = tid
                    .map(|raw| {
                        TaskId::new(raw)
                            .map_err(|_| StoreError::Invalid("invalid decision task_id".into()))
                    })
                    .transpose()?;
                decisions.push(HarnessDecisionRow {
                    decision_id,
                    order_id: oid,
                    task_id,
                    kind,
                    payload_json,
                    decided_utc,
                });
            }
            Ok(HarnessQueryResult::Decisions(decisions))
        }
        HarnessQuery::LatestEventSeq => {
            let max_seq: i64 = conn.query_row(
                "SELECT COALESCE(MAX(seq), 0) FROM harness_events",
                [],
                |r| r.get(0),
            )?;
            let seq = u64::try_from(max_seq)
                .map_err(|_| StoreError::Invalid("negative harness event seq".into()))?;
            Ok(HarnessQueryResult::LatestEventSeq(DecimalU64::new(seq)))
        }
        HarnessQuery::ListEventsAfter { after_seq, limit } => {
            let after = i64::try_from(*after_seq)
                .map_err(|_| StoreError::Invalid("after_seq overflow".into()))?;
            let capped = i64::try_from((*limit).clamp(1, MAX_HARNESS_EVENTS_PAGE))
                .unwrap_or(MAX_HARNESS_EVENTS_PAGE as i64);
            let mut stmt = conn.prepare(
                "SELECT seq, order_id, kind, payload_json, observed_utc
                 FROM harness_events WHERE seq > ?1 ORDER BY seq ASC LIMIT ?2",
            )?;
            let rows = stmt
                .query_map(params![after, capped], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                    ))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            let mut events = Vec::with_capacity(rows.len());
            for (seq, order_id, kind, payload_json, observed_utc) in rows {
                let seq = u64::try_from(seq)
                    .map_err(|_| StoreError::Invalid("negative event seq".into()))?;
                events.push(HarnessEventRow {
                    seq: DecimalU64::new(seq),
                    order_id,
                    kind,
                    payload_json,
                    observed_utc,
                });
            }
            Ok(HarnessQueryResult::Events(events))
        }
        HarnessQuery::SummaryCounts => {
            let active_orders: i64 = conn.query_row(
                "SELECT COUNT(*) FROM harness_orders WHERE state NOT IN ('delivered', 'cancelled', 'failed')",
                [],
                |row| row.get(0),
            )?;
            let active_attempts: i64 = conn.query_row(
                "SELECT COUNT(*) FROM harness_attempts WHERE state IN ('queued', 'preparing', 'running', 'exited', 'verifying')",
                [],
                |row| row.get(0),
            )?;
            let active_lanes: i64 = conn.query_row(
                "SELECT COUNT(*) FROM harness_lanes WHERE state IN ('creating', 'active', 'sealed')",
                [],
                |row| row.get(0),
            )?;
            Ok(HarnessQueryResult::SummaryCounts(HarnessSummaryCounts {
                active_orders: u32::try_from(active_orders).unwrap_or(u32::MAX),
                active_attempts: u32::try_from(active_attempts).unwrap_or(u32::MAX),
                active_lanes: u32::try_from(active_lanes).unwrap_or(u32::MAX),
            }))
        }
        HarnessQuery::GetCommandReceipt { command_id } => {
            let stored: Option<String> = conn
                .query_row(
                    "SELECT response_json FROM harness_commands WHERE command_id = ?1",
                    params![command_id],
                    |row| row.get(0),
                )
                .optional()?;
            let receipt = match stored {
                Some(raw) => {
                    let parsed: HarnessReceipt = serde_json::from_str(&raw)?;
                    Some(parsed)
                }
                None => None,
            };
            Ok(HarnessQueryResult::CommandReceipt(receipt))
        }
    }
}

/// Helper to load all persisted verdicts keyed by `(TaskId, AttemptId)` for startup recovery.
pub fn verdicts_by_attempt(
    verdicts: Vec<HarnessAttemptVerdict>,
) -> BTreeMap<(TaskId, AttemptId), HarnessAttemptVerdict> {
    verdicts
        .into_iter()
        .map(|verdict| {
            (
                (verdict.task_id.clone(), verdict.attempt_id.clone()),
                verdict,
            )
        })
        .collect()
}
