use crate::{
    ProjectId, RootId,
    harness::{
        HARNESS_SCHEMA_VERSION, HarnessError, MAX_HARNESS_ITEMS, MAX_HARNESS_TEXT_BYTES,
        valid_git_ref, valid_readable, valid_safe_id, valid_single_line, valid_utc_timestamp,
    },
    interfaces::DecimalU64,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fmt;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum HarnessDeliverMode {
    PullRequest,
    BranchOnly,
    LocalFastForward,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum HarnessApprovalMode {
    Auto,
    Review,
    ReviewIf {
        #[schemars(range(min = 1))]
        max_tasks: u32,
        max_cost_microusd: DecimalU64,
        touches_protected: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HarnessOrderTarget {
    pub project_id: ProjectId,
    pub base_ref: String,
    pub deliver: HarnessDeliverMode,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HarnessOutcomeSpec {
    pub id: String,
    pub text: String,
    pub source_quote: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HarnessOrderBudget {
    pub max_cost_microusd: DecimalU64,
    pub max_input_tokens: DecimalU64,
    pub max_output_tokens: DecimalU64,
    #[schemars(range(min = 1))]
    pub max_wall_secs: u32,
    #[schemars(range(min = 1))]
    pub max_total_attempts: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HarnessOrderSpec {
    pub schema_version: u32,
    pub order_id: String,
    pub root_id: RootId,
    pub title: String,
    pub request_text: String,
    pub targets: Vec<HarnessOrderTarget>,
    pub outcomes: Vec<HarnessOutcomeSpec>,
    pub budget: HarnessOrderBudget,
    pub approval: HarnessApprovalMode,
    pub requested_planner_profile: Option<String>,
    pub requested_worker_profile: Option<String>,
}

impl HarnessOrderSpec {
    pub fn validate(&self) -> Result<(), HarnessError> {
        let fail = |msg: &str| HarnessError::Invalid(msg.to_owned());
        if self.schema_version != HARNESS_SCHEMA_VERSION {
            return Err(fail("unsupported harness order schema_version"));
        }
        if !valid_safe_id(&self.order_id) {
            return Err(fail("invalid order_id"));
        }
        if !valid_single_line(&self.title, 256) {
            return Err(fail("order title must be readable single-line text"));
        }
        if !valid_readable(&self.request_text, MAX_HARNESS_TEXT_BYTES) {
            return Err(fail("order request_text is empty or exceeds bounds"));
        }
        if self.targets.is_empty() || self.targets.len() > 32 {
            return Err(fail("order requires 1..=32 target repositories"));
        }
        let mut projects = BTreeSet::new();
        for target in &self.targets {
            if !projects.insert(target.project_id.as_str()) {
                return Err(fail("duplicate project_id in order targets"));
            }
            if !valid_git_ref(&target.base_ref) {
                return Err(fail("invalid git base_ref in order target"));
            }
        }
        if self.outcomes.is_empty() || self.outcomes.len() > MAX_HARNESS_ITEMS {
            return Err(fail("order requires 1..=256 outcomes"));
        }
        let mut outcome_ids = BTreeSet::new();
        for outcome in &self.outcomes {
            if !valid_safe_id(&outcome.id) || !outcome_ids.insert(outcome.id.as_str()) {
                return Err(fail("outcome IDs must be unique safe identifiers"));
            }
            if !valid_readable(&outcome.text, 2048) {
                return Err(fail("outcome text must be non-empty readable text"));
            }
            if let Some(quote) = &outcome.source_quote
                && (quote.trim().is_empty() || !self.request_text.contains(quote.as_str()))
            {
                return Err(fail(
                    "outcome source_quote must appear verbatim inside request_text",
                ));
            }
        }
        if self.budget.max_wall_secs == 0 || self.budget.max_total_attempts == 0 {
            return Err(fail(
                "order budget wall clock and attempt cap must be positive",
            ));
        }
        if let HarnessApprovalMode::ReviewIf { max_tasks, .. } = &self.approval
            && *max_tasks == 0
        {
            return Err(fail("review_if max_tasks must be positive"));
        }
        if let Some(profile) = &self.requested_planner_profile
            && !valid_safe_id(profile)
        {
            return Err(fail("invalid requested_planner_profile"));
        }
        if let Some(profile) = &self.requested_worker_profile
            && !valid_safe_id(profile)
        {
            return Err(fail("invalid requested_worker_profile"));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum HarnessOrderState {
    Draft,
    Planning,
    PlanReview,
    Running,
    Integrating,
    Delivering,
    Delivered,
    Blocked,
    Paused,
    Cancelled,
    Failed,
}

impl HarnessOrderState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Draft => "draft",
            Self::Planning => "planning",
            Self::PlanReview => "plan_review",
            Self::Running => "running",
            Self::Integrating => "integrating",
            Self::Delivering => "delivering",
            Self::Delivered => "delivered",
            Self::Blocked => "blocked",
            Self::Paused => "paused",
            Self::Cancelled => "cancelled",
            Self::Failed => "failed",
        }
    }

    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Delivered | Self::Cancelled | Self::Failed)
    }
}

impl fmt::Display for HarnessOrderState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum HarnessOrderEvent {
    StartPlanning,
    PlanReady { needs_review: bool },
    ApprovePlan,
    RejectPlan,
    Block { reason: String },
    Unblock,
    Pause,
    Resume,
    AllTasksAccepted,
    IntegrationPassed,
    IntegrationRepairNeeded,
    DeliverCompleted,
    Fail { reason: String },
    Cancel,
}

impl HarnessOrderEvent {
    pub fn name(&self) -> &'static str {
        match self {
            Self::StartPlanning => "start_planning",
            Self::PlanReady { .. } => "plan_ready",
            Self::ApprovePlan => "approve_plan",
            Self::RejectPlan => "reject_plan",
            Self::Block { .. } => "block",
            Self::Unblock => "unblock",
            Self::Pause => "pause",
            Self::Resume => "resume",
            Self::AllTasksAccepted => "all_tasks_accepted",
            Self::IntegrationPassed => "integration_passed",
            Self::IntegrationRepairNeeded => "integration_repair_needed",
            Self::DeliverCompleted => "deliver_completed",
            Self::Fail { .. } => "fail",
            Self::Cancel => "cancel",
        }
    }
}

/// Pure, deterministic order state transition.
///
/// Returns `(next_state, next_previous_state)` where `previous_state` remembers
/// the state paused/blocked from so `Resume`/`Unblock` restore accurately.
pub fn order_transition(
    current: HarnessOrderState,
    previous: Option<HarnessOrderState>,
    event: &HarnessOrderEvent,
) -> Result<(HarnessOrderState, Option<HarnessOrderState>), HarnessError> {
    let illegal = || HarnessError::IllegalTransition {
        from: current.to_string(),
        event: event.name().to_owned(),
    };
    if current.is_terminal() {
        return Err(illegal());
    }
    match (current, event) {
        (HarnessOrderState::Draft, HarnessOrderEvent::StartPlanning) => {
            Ok((HarnessOrderState::Planning, None))
        }
        (HarnessOrderState::Planning, HarnessOrderEvent::PlanReady { needs_review: true }) => {
            Ok((HarnessOrderState::PlanReview, None))
        }
        (
            HarnessOrderState::Planning,
            HarnessOrderEvent::PlanReady {
                needs_review: false,
            },
        ) => Ok((HarnessOrderState::Running, None)),
        (HarnessOrderState::PlanReview, HarnessOrderEvent::ApprovePlan) => {
            Ok((HarnessOrderState::Running, None))
        }
        (HarnessOrderState::PlanReview, HarnessOrderEvent::RejectPlan) => {
            Ok((HarnessOrderState::Planning, None))
        }
        (HarnessOrderState::Running, HarnessOrderEvent::AllTasksAccepted) => {
            Ok((HarnessOrderState::Integrating, None))
        }
        (HarnessOrderState::Integrating, HarnessOrderEvent::IntegrationPassed) => {
            Ok((HarnessOrderState::Delivering, None))
        }
        (HarnessOrderState::Integrating, HarnessOrderEvent::IntegrationRepairNeeded) => {
            Ok((HarnessOrderState::Running, None))
        }
        (HarnessOrderState::Delivering, HarnessOrderEvent::DeliverCompleted) => {
            Ok((HarnessOrderState::Delivered, None))
        }
        (state, HarnessOrderEvent::Block { reason })
            if !matches!(
                state,
                HarnessOrderState::Blocked | HarnessOrderState::Paused
            ) =>
        {
            if !valid_readable(reason, 2048) {
                return Err(HarnessError::Invalid("block reason is required".into()));
            }
            Ok((HarnessOrderState::Blocked, Some(state)))
        }
        (HarnessOrderState::Blocked, HarnessOrderEvent::Unblock) => {
            let target = previous.ok_or_else(illegal)?;
            Ok((target, None))
        }
        (state, HarnessOrderEvent::Pause)
            if !matches!(
                state,
                HarnessOrderState::Paused | HarnessOrderState::Blocked
            ) =>
        {
            Ok((HarnessOrderState::Paused, Some(state)))
        }
        (HarnessOrderState::Paused, HarnessOrderEvent::Resume) => {
            let target = previous.ok_or_else(illegal)?;
            Ok((target, None))
        }
        (_, HarnessOrderEvent::Fail { reason }) => {
            if !valid_readable(reason, 2048) {
                return Err(HarnessError::Invalid("failure reason is required".into()));
            }
            Ok((HarnessOrderState::Failed, None))
        }
        (_, HarnessOrderEvent::Cancel) => Ok((HarnessOrderState::Cancelled, None)),
        _ => Err(illegal()),
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HarnessOrderRecord {
    pub schema_version: u32,
    pub order_id: String,
    pub revision: DecimalU64,
    pub captain_epoch: DecimalU64,
    pub state: HarnessOrderState,
    pub previous_state: Option<HarnessOrderState>,
    pub active_plan_revision: u32,
    pub spec: HarnessOrderSpec,
    pub blocked_reason: Option<String>,
    pub created_utc: String,
    pub updated_utc: String,
}

impl HarnessOrderRecord {
    pub fn validate(&self) -> Result<(), HarnessError> {
        if self.schema_version != HARNESS_SCHEMA_VERSION {
            return Err(HarnessError::Invalid(
                "unsupported order record schema_version".into(),
            ));
        }
        if self.order_id != self.spec.order_id {
            return Err(HarnessError::Invalid(
                "order record order_id must match spec.order_id".into(),
            ));
        }
        if self.revision.get() == 0 || self.captain_epoch.get() == 0 {
            return Err(HarnessError::Invalid(
                "order revision and captain_epoch must be >= 1".into(),
            ));
        }
        self.spec.validate()?;
        if !valid_utc_timestamp(&self.created_utc) || !valid_utc_timestamp(&self.updated_utc) {
            return Err(HarnessError::Invalid(
                "order timestamps must be RFC 3339 UTC strings".into(),
            ));
        }
        Ok(())
    }
}
