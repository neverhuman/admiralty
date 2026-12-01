use crate::{
    AttemptId, ProjectId, TaskId,
    harness::{
        HARNESS_SCHEMA_VERSION, HarnessError, valid_git_ref, valid_readable, valid_safe_id,
        valid_single_line, valid_utc_timestamp,
    },
    interfaces::DecimalU64,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::fmt;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum HarnessLaneKind {
    Plan,
    Integration,
    Task,
    Verify,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum HarnessLaneState {
    Creating,
    Active,
    Sealed,
    Merged,
    Abandoned,
    Retired,
    Quarantined,
}

impl HarnessLaneState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Creating => "creating",
            Self::Active => "active",
            Self::Sealed => "sealed",
            Self::Merged => "merged",
            Self::Abandoned => "abandoned",
            Self::Retired => "retired",
            Self::Quarantined => "quarantined",
        }
    }

    pub fn holds_writer_lock(&self) -> bool {
        matches!(self, Self::Creating | Self::Active | Self::Sealed)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HarnessLaneRecord {
    pub schema_version: u32,
    pub lane_id: String,
    pub order_id: String,
    pub project_id: ProjectId,
    pub task_id: Option<TaskId>,
    pub attempt_number: u32,
    pub kind: HarnessLaneKind,
    pub state: HarnessLaneState,
    pub branch: String,
    pub worktree_path: String,
    pub base_commit: String,
    pub head_commit: Option<String>,
    pub created_utc: String,
    pub updated_utc: String,
}

impl HarnessLaneRecord {
    pub fn validate(&self) -> Result<(), HarnessError> {
        if self.schema_version != HARNESS_SCHEMA_VERSION {
            return Err(HarnessError::Invalid(
                "unsupported lane record schema_version".into(),
            ));
        }
        if !valid_safe_id(&self.lane_id)
            || !valid_safe_id(&self.order_id)
            || !valid_git_ref(&self.branch)
            || !valid_single_line(&self.worktree_path, 4096)
            || self.base_commit.len() < 40
            || !valid_utc_timestamp(&self.created_utc)
            || !valid_utc_timestamp(&self.updated_utc)
        {
            return Err(HarnessError::Invalid("invalid lane record fields".into()));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum HarnessAttemptState {
    Queued,
    Preparing,
    Running,
    Exited,
    Verifying,
    Accepted,
    Rejected,
    Abandoned,
    Stopped,
    OutcomeUnknown,
}

impl HarnessAttemptState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Preparing => "preparing",
            Self::Running => "running",
            Self::Exited => "exited",
            Self::Verifying => "verifying",
            Self::Accepted => "accepted",
            Self::Rejected => "rejected",
            Self::Abandoned => "abandoned",
            Self::Stopped => "stopped",
            Self::OutcomeUnknown => "outcome_unknown",
        }
    }

    pub fn is_active(&self) -> bool {
        matches!(
            self,
            Self::Queued | Self::Preparing | Self::Running | Self::Exited | Self::Verifying
        )
    }
}

impl fmt::Display for HarnessAttemptState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum HarnessRejectReason {
    CheckFailed,
    NoChanges,
    ScopeViolation,
    MergeConflict,
    Timeout,
    TooLarge,
    ContractWrong,
    BlockedQuestion,
    ProviderQuota,
    ProviderAuth,
    ProviderCrash,
    Infra,
}

impl HarnessRejectReason {
    /// Quota, auth, provider crash, infra, and merge conflict NEVER burn a task coding attempt.
    pub fn consumes_attempt(&self) -> bool {
        !matches!(
            self,
            Self::MergeConflict
                | Self::ProviderQuota
                | Self::ProviderAuth
                | Self::ProviderCrash
                | Self::Infra
        )
    }

    pub fn is_pool_outage(&self) -> bool {
        matches!(self, Self::ProviderQuota | Self::ProviderAuth)
    }
}

pub fn attempt_transition(
    current: HarnessAttemptState,
    next: HarnessAttemptState,
) -> Result<HarnessAttemptState, HarnessError> {
    let valid = matches!(
        (current, next),
        (
            HarnessAttemptState::Queued,
            HarnessAttemptState::Preparing
                | HarnessAttemptState::Abandoned
                | HarnessAttemptState::Stopped
        ) | (
            HarnessAttemptState::Preparing,
            HarnessAttemptState::Running
                | HarnessAttemptState::Rejected
                | HarnessAttemptState::Abandoned
                | HarnessAttemptState::Stopped
                | HarnessAttemptState::OutcomeUnknown
        ) | (
            HarnessAttemptState::Running,
            HarnessAttemptState::Exited
                | HarnessAttemptState::Rejected
                | HarnessAttemptState::Stopped
                | HarnessAttemptState::OutcomeUnknown
        ) | (
            HarnessAttemptState::Exited,
            HarnessAttemptState::Verifying
                | HarnessAttemptState::Rejected
                | HarnessAttemptState::OutcomeUnknown
        ) | (
            HarnessAttemptState::Verifying,
            HarnessAttemptState::Accepted
                | HarnessAttemptState::Rejected
                | HarnessAttemptState::OutcomeUnknown
        ) | (
            HarnessAttemptState::OutcomeUnknown,
            HarnessAttemptState::Rejected | HarnessAttemptState::Abandoned
        )
    );
    if valid {
        Ok(next)
    } else {
        Err(HarnessError::IllegalTransition {
            from: current.to_string(),
            event: next.to_string(),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HarnessUsageTotals {
    pub input_tokens: DecimalU64,
    pub cached_input_tokens: DecimalU64,
    pub output_tokens: DecimalU64,
    pub reasoning_output_tokens: DecimalU64,
    pub cost_microusd: Option<DecimalU64>,
    pub cost_known: bool,
}

impl Default for HarnessUsageTotals {
    fn default() -> Self {
        Self {
            input_tokens: DecimalU64::new(0),
            cached_input_tokens: DecimalU64::new(0),
            output_tokens: DecimalU64::new(0),
            reasoning_output_tokens: DecimalU64::new(0),
            cost_microusd: None,
            cost_known: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HarnessAttemptRecord {
    pub schema_version: u32,
    pub attempt_id: AttemptId,
    pub order_id: String,
    pub task_id: TaskId,
    #[schemars(range(min = 1))]
    pub attempt_number: u32,
    pub counted_attempt: bool,
    pub state: HarnessAttemptState,
    pub reject_reason: Option<HarnessRejectReason>,
    pub lane_id: Option<String>,
    pub profile_id: String,
    pub requested_model: String,
    pub observed_model: Option<String>,
    pub requested_effort: Option<String>,
    pub provider_session_id: Option<String>,
    pub candidate_commit: Option<String>,
    pub usage: HarnessUsageTotals,
    pub started_utc: String,
    pub finished_utc: Option<String>,
}

impl HarnessAttemptRecord {
    pub fn validate(&self) -> Result<(), HarnessError> {
        if self.schema_version != HARNESS_SCHEMA_VERSION {
            return Err(HarnessError::Invalid(
                "unsupported attempt record schema_version".into(),
            ));
        }
        if !valid_safe_id(&self.order_id)
            || !valid_safe_id(&self.profile_id)
            || self.attempt_number == 0
            || !valid_single_line(&self.requested_model, 256)
            || !valid_utc_timestamp(&self.started_utc)
        {
            return Err(HarnessError::Invalid(
                "invalid attempt record fields".into(),
            ));
        }
        if let Some(finished) = &self.finished_utc
            && !valid_utc_timestamp(finished)
        {
            return Err(HarnessError::Invalid("invalid attempt finished_utc".into()));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum HarnessAgentEventPayload {
    SessionStarted {
        provider_session_id: String,
        observed_model: Option<String>,
    },
    TextDelta {
        text: String,
    },
    ReasoningDelta {
        summary: String,
    },
    ToolStarted {
        tool_name: String,
        call_id: Option<String>,
    },
    ToolFinished {
        tool_name: String,
        call_id: Option<String>,
        ok: bool,
    },
    ApprovalRequested {
        description: String,
    },
    RateLimited {
        retry_after_secs: Option<u32>,
        detail: String,
    },
    UsageObserved {
        usage: HarnessUsageTotals,
        cumulative: bool,
    },
    Checkpoint {
        label: String,
    },
    Completed {
        ok: bool,
        summary: Option<String>,
    },
    Failed {
        reason: HarnessRejectReason,
        detail: String,
    },
    Cancelled {
        detail: String,
    },
    Raw {
        stream: String,
        line: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HarnessAgentEvent {
    pub schema_version: u32,
    pub seq: DecimalU64,
    pub run_id: String,
    pub observed_utc: String,
    pub payload: HarnessAgentEventPayload,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HarnessCheckResult {
    pub check_id: String,
    pub exit_code: Option<i32>,
    pub passed: bool,
    pub timed_out: bool,
    pub duration_ms: DecimalU64,
    pub output_digest: String,
    pub output_tail: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HarnessAttemptVerdict {
    pub schema_version: u32,
    pub verdict_id: String,
    pub order_id: String,
    pub task_id: TaskId,
    pub attempt_id: AttemptId,
    pub candidate_commit: String,
    pub accepted: bool,
    pub reject_reason: Option<HarnessRejectReason>,
    pub checks: Vec<HarnessCheckResult>,
    pub changed_paths: Vec<String>,
    pub out_of_scope_paths: Vec<String>,
    pub tree_mutated_by_check: bool,
    pub summary: String,
    pub decided_utc: String,
}

impl HarnessAttemptVerdict {
    pub fn validate(&self) -> Result<(), HarnessError> {
        if self.schema_version != HARNESS_SCHEMA_VERSION {
            return Err(HarnessError::Invalid(
                "unsupported verdict schema_version".into(),
            ));
        }
        if !valid_safe_id(&self.verdict_id)
            || !valid_safe_id(&self.order_id)
            || self.candidate_commit.len() < 40
            || !valid_readable(&self.summary, 4096)
            || !valid_utc_timestamp(&self.decided_utc)
        {
            return Err(HarnessError::Invalid("invalid verdict fields".into()));
        }
        if self.accepted
            && (self.reject_reason.is_some()
                || !self.out_of_scope_paths.is_empty()
                || self.tree_mutated_by_check
                || self.checks.is_empty()
                || !self.checks.iter().all(|check| check.passed))
        {
            return Err(HarnessError::Invalid(
                "accepted verdict requires passing checks, clean scope, and no check tree mutation"
                    .into(),
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum HarnessHandoffStatus {
    Done,
    ContractWrong,
    TooLarge,
    Blocked,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HarnessWorkerHandoff {
    pub schema_version: u32,
    pub task_id: TaskId,
    pub status: HarnessHandoffStatus,
    pub summary: String,
    pub changed_files: Vec<String>,
    pub assumptions: Vec<String>,
    pub blocking_question: Option<String>,
    pub notes: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum HarnessRetryDecision {
    RetrySameTier,
    Escalate { next_profile_id: String },
    WaitForPool { pool_id: String },
    SpawnConflictResolver,
    AskCaptain,
    NeedsAttention { reason: String },
}

/// Pure retry/escalation policy: quota/infra never consume attempts or escalate tier.
pub fn next_retry_action(
    reason: HarnessRejectReason,
    counted_attempts_used: u32,
    tier_attempts_used: u32,
    tier_attempt_cap: u32,
    max_attempts_per_task: u32,
    escalate_to: Option<&str>,
    pool_id: Option<&str>,
) -> HarnessRetryDecision {
    if reason.is_pool_outage() {
        return match pool_id {
            Some(pool) => HarnessRetryDecision::WaitForPool {
                pool_id: pool.to_owned(),
            },
            None => HarnessRetryDecision::NeedsAttention {
                reason: "provider quota/auth failure with no pool backoff target".into(),
            },
        };
    }
    if reason == HarnessRejectReason::MergeConflict {
        return HarnessRetryDecision::SpawnConflictResolver;
    }
    if matches!(
        reason,
        HarnessRejectReason::ProviderCrash | HarnessRejectReason::Infra
    ) {
        return HarnessRetryDecision::RetrySameTier;
    }
    if matches!(
        reason,
        HarnessRejectReason::ContractWrong
            | HarnessRejectReason::TooLarge
            | HarnessRejectReason::BlockedQuestion
    ) {
        return HarnessRetryDecision::AskCaptain;
    }
    if counted_attempts_used >= max_attempts_per_task {
        return HarnessRetryDecision::AskCaptain;
    }
    if tier_attempts_used < tier_attempt_cap {
        return HarnessRetryDecision::RetrySameTier;
    }
    if let Some(next_profile) = escalate_to {
        return HarnessRetryDecision::Escalate {
            next_profile_id: next_profile.to_owned(),
        };
    }
    HarnessRetryDecision::AskCaptain
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum HarnessAdapterProbeStatus {
    Ready,
    UnknownDialect,
    Unavailable,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HarnessAdapterSummary {
    pub profile_id: String,
    pub provider: String,
    pub status: HarnessAdapterProbeStatus,
    pub observed_version: Option<String>,
    pub detail: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HarnessSummary {
    pub schema_version: u32,
    pub execution_profile: String,
    pub runtime_enabled: bool,
    pub active_orders: u32,
    pub active_attempts: u32,
    pub active_lanes: u32,
    pub adapters: Vec<HarnessAdapterSummary>,
}
