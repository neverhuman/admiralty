//! Versioned HTTP/SSE request and response DTOs for `/v2/harness/*`.
//!
//! Composes the generated public contract types ([`HarnessSummary`],
//! [`HarnessOrderSpec`], [`HarnessOrderRecord`], [`HarnessPlanProposal`],
//! [`HarnessLaneRecord`], [`HarnessAttemptRecord`], [`HarnessAttemptVerdict`],
//! [`HarnessAgentEvent`], [`HarnessWorkerHandoff`]) without modifying any
//! frozen schema root.

use crate::{
    AttemptId, ProjectId, TaskId,
    harness::{
        HarnessAdapterSummary, HarnessAgentEvent, HarnessAttemptRecord, HarnessAttemptVerdict,
        HarnessLaneRecord, HarnessOrderRecord, HarnessOrderSpec, HarnessPlanProposal,
        HarnessSummary,
    },
    interfaces::DecimalU64,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HarnessHostCapacity {
    pub max_workers: u16,
    pub active_workers: u16,
    /// 1-minute load average multiplied by 100 (integer for exact JSON determinism).
    pub load_avg_1m_x100: u32,
    pub cpu_count: u16,
    pub max_load_percent: u16,
    pub mem_available_bytes: DecimalU64,
    pub min_free_memory_bytes: DecimalU64,
    pub disk_free_bytes: DecimalU64,
    pub min_free_disk_bytes: DecimalU64,
    pub healthy: bool,
    pub degraded_reasons: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HarnessPoolStatus {
    pub pool_id: String,
    pub max_concurrent: u16,
    pub active: u16,
    pub exhausted_until_utc: Option<String>,
    pub backoff_secs: u32,
    pub failure_count: u32,
    pub last_reason: Option<String>,
    pub updated_utc: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HarnessPathOverlap {
    pub project_id: ProjectId,
    pub order_a: String,
    pub task_a: TaskId,
    pub order_b: String,
    pub task_b: TaskId,
    pub overlapping_paths: Vec<String>,
    pub policy: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum HarnessAttentionKind {
    PlanReview,
    BlockingQuestion,
    TaskEscalation,
    DeliveryApproval,
    OverlapWarning,
    PoolOutage,
    HostGuard,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HarnessAttentionItem {
    pub attention_id: String,
    pub kind: HarnessAttentionKind,
    pub order_id: Option<String>,
    pub task_id: Option<TaskId>,
    pub project_id: Option<ProjectId>,
    pub title: String,
    pub detail: String,
    pub created_utc: String,
    pub actions: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HarnessSummaryResponse {
    pub schema_version: u32,
    pub summary: HarnessSummary,
    pub recovery_generation: String,
    pub last_event_seq: DecimalU64,
    pub host: HarnessHostCapacity,
    pub pools: Vec<HarnessPoolStatus>,
    pub attention_count: u32,
    pub overlaps: Vec<HarnessPathOverlap>,
    pub attention: Vec<HarnessAttentionItem>,
    pub admiral_model_turns: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HarnessProjectEntry {
    pub project_id: ProjectId,
    pub repo_path: String,
    pub base_ref: String,
    pub max_active_lanes: u16,
    pub active_lanes: u32,
    pub permissions: String,
    pub approval: String,
    pub deliver: String,
    pub auto_merge: bool,
    pub on_overlap: String,
    pub updated_utc: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HarnessProjectsResponse {
    pub schema_version: u32,
    pub projects: Vec<HarnessProjectEntry>,
}

/// Optional voice/client provenance attached to owner harness commands.
/// Evidence only — never grants authority on its own.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CommandOrigin {
    /// Origin channel (`isr-voice` | `isr-typed` | `console` | `cli`).
    pub channel: String,
    /// Optional opaque caller-side event reference (e.g., ISR tape sequence).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
    /// Optional SHA-256 digest of the cited utterance/event.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// Optional digest of the feed/attention item the owner was told about ("approve only what you heard").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject_digest: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HarnessRegisterProjectRequest {
    pub command_id: String,
    pub project_id: ProjectId,
    pub repo_path: String,
    pub base_ref: String,
    pub max_active_lanes: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<CommandOrigin>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HarnessWorktreesResponse {
    pub schema_version: u32,
    pub project_id: ProjectId,
    pub lanes: Vec<HarnessLaneRecord>,
    pub disk_free_bytes: Option<DecimalU64>,
    pub quarantined_count: u32,
    pub overlaps: Vec<HarnessPathOverlap>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HarnessOrdersListResponse {
    pub schema_version: u32,
    pub orders: Vec<HarnessOrderRecord>,
    pub recovery_generation: String,
    pub last_event_seq: DecimalU64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HarnessCreateOrderRequest {
    pub command_id: String,
    pub spec: HarnessOrderSpec,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<CommandOrigin>,
}

/// Voice/text order draft request: server fills budget/base_ref/deliver from project config
/// and forces `HarnessApprovalMode::Review` (never `Auto`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HarnessCreateOrderFromTextRequest {
    pub command_id: String,
    pub project_id: ProjectId,
    pub title: String,
    pub request_text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_quote: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<CommandOrigin>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HarnessOrderCommandRequest {
    pub command_id: String,
    pub expected_revision: Option<DecimalU64>,
    pub plan_revision: Option<u32>,
    pub reason: Option<String>,
    pub note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<CommandOrigin>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HarnessTaskRetryRequest {
    pub command_id: String,
    pub order_id: String,
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<CommandOrigin>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HarnessCommandReceiptResponse {
    pub schema_version: u32,
    pub command_id: String,
    pub request_digest: String,
    pub duplicate: bool,
    pub event_seq: DecimalU64,
    pub observed_state: Option<String>,
    pub detail: serde_json::Value,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HarnessMergeQueueItem {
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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HarnessDecisionEntry {
    pub decision_id: String,
    pub order_id: String,
    pub task_id: Option<TaskId>,
    pub kind: String,
    pub payload: serde_json::Value,
    pub decided_utc: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HarnessOrderDetailResponse {
    pub schema_version: u32,
    pub order: HarnessOrderRecord,
    pub plan: Option<HarnessPlanProposal>,
    pub plan_approved: bool,
    pub lanes: Vec<HarnessLaneRecord>,
    pub attempts: Vec<HarnessAttemptRecord>,
    pub verdicts: Vec<HarnessAttemptVerdict>,
    pub merge_queue: Vec<HarnessMergeQueueItem>,
    pub decisions: Vec<HarnessDecisionEntry>,
    pub overlaps: Vec<HarnessPathOverlap>,
    pub recovery_generation: String,
    pub last_event_seq: DecimalU64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HarnessPlanResponse {
    pub schema_version: u32,
    pub order_id: String,
    pub plan_revision: u32,
    pub approved: bool,
    pub proposal: HarnessPlanProposal,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HarnessActiveRunInfo {
    pub run_id: String,
    pub order_id: String,
    pub task_id: TaskId,
    pub attempt_id: AttemptId,
    pub profile_id: String,
    pub requested_model: String,
    pub observed_model: Option<String>,
    pub state: String,
    pub stalled: bool,
    pub started_utc: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HarnessAgentsResponse {
    pub schema_version: u32,
    pub adapters: Vec<HarnessAdapterSummary>,
    pub pools: Vec<HarnessPoolStatus>,
    pub active_runs: Vec<HarnessActiveRunInfo>,
    pub recent_attempts: Vec<HarnessAttemptRecord>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HarnessRunEventsResponse {
    pub schema_version: u32,
    pub run_id: String,
    pub events: Vec<HarnessAgentEvent>,
    pub next_seq: DecimalU64,
    pub has_more: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HarnessSseEventPayload {
    pub seq: DecimalU64,
    pub recovery_generation: String,
    pub order_id: Option<String>,
    pub kind: String,
    pub payload: serde_json::Value,
    pub observed_utc: String,
}
