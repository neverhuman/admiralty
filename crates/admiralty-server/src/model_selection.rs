//! Own-model selection, bounded attempt escalation, strategy candidate comparison,
//! inference slot + budget reservation proposal wiring, and runtime execution
//! admission + post-run accounting composition.
//!
//! This module connects `admiralty_runtime::models` (own-model configuration and
//! Ornith -> Luna fallback policy), `admiralty_runtime::strategies` (parallel
//! variants and synthesis fallback), `admiralty_runtime::reservations`
//! (conservative budget reservation and settlement), and `admiralty_runtime::execution`
//! (fail-closed execution admission and post-run evidence accounting) to
//! `admiralty_core` task/lifecycle contracts while keeping general native execution
//! (`MANAGED_EXECUTION_QUALIFIED == false`) explicitly honest.
//!
//! # Native Execution Integration Bindings & Upstream Dependencies
//!
//! 1. **Dual / Linked Inference-Slot and Kernel-Resource Reservation Authorities**:
//!    - [`propose_model_slot_reservation`] binds `ReservationScope.resource_claims_digest`
//!      on the inference-slot [`Reservation`] to `content_digest(&InferenceSlotClaim)`.
//!    - `NativeExecutor::validate_bindings` (`crates/admiralty-server/src/services/native_executor.rs`)
//!      requires `plan.reservation.scope.resource_claims_digest` to equal
//!      [`native_resource_claims_digest`]`(&plan.permit_claims)`.
//!    - Passing the inference-slot [`Reservation`] directly as `NativeExecutionPlan.reservation`
//!      fails closed. Instead, [`propose_linked_kernel_resource_reservation`],
//!      [`CompositeResourceAndInferenceClaims`], and [`LinkedExecutionReservations`] pair the
//!      inference-slot [`Reservation`] (`content_digest(&InferenceSlotClaim)`) with a distinct
//!      linked kernel-resource [`Reservation`] (`native_resource_claims_digest(&ResourcePermitClaims)`)
//!      on the same [`ReservationLedger`], and [`ModelExecutionAdmissionGate::with_linked_reservations`]
//!      validates BOTH digests without conflating or relaxing either equality check.
//! 2. **Opaque `PreparedWorkspace` Custody Retention Across `PendingRun` / `ClosedExecution`**:
//!    - `NativeExecutor` consumes `PreparedWorkspace` inside `NativeExecutionPlan` at launch and
//!      currently does not retain its opaque `PreparedWorkspace` custody token inside `PendingRun`
//!      or `ClosedExecution` (`ClosedExecution` exposes `receipt()`, `closure()`, and `output()`
//!      transcript bytes only).
//!    - Downstream source-candidate publication (`publish_candidate_from_prepared_workspace`)
//!      requires the original opaque `PreparedWorkspace` custody token and must never invent or
//!      re-open a raw filesystem path.
//! 3. **Transcript Digest vs. Real Source Candidate & Lifecycle Events**:
//!    - `ClosedExecution::output()` and `RuntimeEvidence::stdout()` / `stderr()` are bounded
//!      process transcript captures, NOT git source/tree candidate artifacts (`CandidateRef`).
//!    - Upstream controller completion must record authoritative `TaskStarted` and
//!      `CandidateSubmitted` lifecycle events and compose a real git source candidate verified
//!      through [`TrustedCustodyVerifierAdapter`] / [`AttestedCandidateCustody`], never relabeling
//!      transcript digests as changed source.
//! 4. **Production Provider / Decision Authority Startup & `native_execution_qualified = false`**:
//!    - Live production coding-provider and decision-authority startup wiring is not yet composed;
//!      all admission and accounting surfaces in this module preserve
//!      `native_execution_qualified: false` (`MANAGED_EXECUTION_QUALIFIED == false`).

use crate::models::ModelsApiError;
pub use crate::services::native_executor::native_resource_claims_digest;
use admiralty_core::{
    AttemptId, CandidateDecisionEvidence, PrincipalId, ProjectId, RootId, SchedulingState,
    TaskContract, TaskId, TaskView, content_digest,
};
use admiralty_runtime::{
    MANAGED_EXECUTION_QUALIFIED,
    models::{
        CapacitySnapshot, FailureReason, ModelRegistry, ModelSpec, Provider, RegistryError,
        RegistryFile, SelectionOutcome, SelectionRequest, UsageCost, WaitReason,
    },
    reservations::{
        AccountId, CurrencyUnit, FinalEvidence, MinorUnits, ReconciliationEvidence, Reservation,
        ReservationBinding, ReservationError, ReservationEvent, ReservationLedger,
        ReservationScope, reduce_reservation,
    },
    strategies::{
        ArtifactRef, BestOfConfig, BestOfPlan, CandidateRef, PlanDecision,
        QualifiedSynthesisFailure, StrategyCapacity, StrategyError, StrategyWait, StrategyWorkUnit,
        SynthesisDecision, VariantOutcome, VariantReport, plan_synthesis, plan_synthesis_fallback,
        plan_variants,
    },
};
pub use admiralty_runtime::{
    execution::{
        ExecutionAdapter, ExecutionAdmissionValidator, ExecutionError, ExecutionIdentity,
        ExecutionOutcome, ExecutionRequest, PreparedCommand, RuntimeEvidence,
    },
    resource_gate::{
        AdmissionIdentity, ResourcePermitAuthority, ResourcePermitClaims, VerifiedResourcePermit,
    },
    workspace::registry::{ValidatedWorkspace, WorkspaceSpec},
};
use axum::{Json, http::StatusCode};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    sync::Arc,
};

pub const MAX_ATTEMPT_HISTORY: usize = 64;

/// Canonical snake_case identifier for a [`Provider`] matching `ModelSpec` serde representation.
pub const fn provider_snake_case(provider: &Provider) -> &'static str {
    match provider {
        Provider::OpenaiCompatible => "openai_compatible",
        Provider::OpencodeSsh => "opencode_ssh",
        Provider::CodexCli => "codex_cli",
        Provider::ClaudeCli => "claude_cli",
        Provider::AgyCli => "agy_cli",
        Provider::GrokCli => "grok_cli",
        Provider::OpencodeLocal => "opencode_local",
        Provider::Fake => "fake",
    }
}

/// Verified digest of a `ModelSpec`'s routing and concurrency configuration.
/// Ensures slot reservations bind the exact observed model/provider/node tuple.
pub fn model_config_digest(spec: &ModelSpec) -> Result<String, ModelSelectionError> {
    content_digest(&(
        &spec.id,
        &spec.provider,
        &spec.provider_model,
        spec.tier,
        spec.enabled,
        &spec.node_id,
        &spec.endpoint,
        &spec.credential_file_ref,
        spec.max_concurrency,
        &spec.capabilities,
        spec.task_max_attempts,
        &spec.escalate_to,
    ))
    .map_err(|e| ModelSelectionError::Invalid(format!("model digest failed: {e}")))
}

/// Observed model slot utilization and configuration attestation at a bounded tick.
/// Missing or `None` slot counts remain explicitly unknown and never default to zero.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ObservedModelSlotState {
    pub registry_revision: String,
    pub snapshot_revision: String,
    pub observed_tick: u64,
    pub valid_through_tick: u64,
    #[serde(default)]
    pub in_use: BTreeMap<String, Option<u16>>,
    #[serde(default)]
    pub unavailable: BTreeSet<String>,
    /// Maps `model_id` to `model_config_digest(spec)` observed on the target host/runner.
    #[serde(default)]
    pub observed_model_digests: BTreeMap<String, String>,
}

impl ObservedModelSlotState {
    fn validate_structure(&self, registry: &ModelRegistry) -> Result<(), ModelSelectionError> {
        if self.snapshot_revision.trim().is_empty()
            || self.snapshot_revision.len() > 128
            || self.snapshot_revision.chars().any(char::is_control)
        {
            return Err(ModelSelectionError::Invalid(
                "snapshot_revision must be a non-empty bounded identifier".into(),
            ));
        }
        if self.valid_through_tick < self.observed_tick {
            return Err(ModelSelectionError::Invalid(
                "valid_through_tick cannot precede observed_tick".into(),
            ));
        }
        let known_ids: BTreeSet<&str> = registry.models.iter().map(|m| m.id.as_str()).collect();
        for id in self
            .in_use
            .keys()
            .chain(self.unavailable.iter())
            .chain(self.observed_model_digests.keys())
        {
            if !known_ids.contains(id.as_str()) {
                return Err(ModelSelectionError::Invalid(format!(
                    "observation references unknown model {id}"
                )));
            }
        }
        Ok(())
    }

    fn validate_revision_and_freshness(
        &self,
        registry: &ModelRegistry,
        now_tick: u64,
    ) -> Result<(), ModelSelectionError> {
        if self.registry_revision != registry.revision {
            return Err(ModelSelectionError::RegistryRevisionMismatch {
                expected: registry.revision.clone(),
                observed: self.registry_revision.clone(),
            });
        }
        if self.observed_tick > now_tick
            || self.valid_through_tick < now_tick
            || self.valid_through_tick < self.observed_tick
        {
            return Err(ModelSelectionError::StaleObservation {
                observed_tick: self.observed_tick,
                valid_through_tick: self.valid_through_tick,
                now_tick,
            });
        }
        Ok(())
    }

    /// Validate observation freshness and convert to a conservative `CapacitySnapshot`
    /// for single-model selection. Any model lacking a known `in_use` count or a matching
    /// `observed_model_digests` entry is marked unavailable so unverified hosts/models
    /// cannot be silently selected.
    pub fn to_verified_capacity(
        &self,
        registry: &ModelRegistry,
        now_tick: u64,
    ) -> Result<CapacitySnapshot, ModelSelectionError> {
        registry.validate()?;
        self.validate_revision_and_freshness(registry, now_tick)?;
        self.validate_structure(registry)?;

        let mut snapshot = CapacitySnapshot {
            in_use: BTreeMap::new(),
            unavailable: self.unavailable.clone(),
        };

        for spec in &registry.models {
            let expected_digest = model_config_digest(spec)?;
            let digest_matches = self
                .observed_model_digests
                .get(&spec.id)
                .is_some_and(|observed| observed == &expected_digest);
            if !digest_matches {
                snapshot.unavailable.insert(spec.id.clone());
                continue;
            }
            match self.in_use.get(&spec.id) {
                Some(Some(used)) => {
                    if *used > spec.max_concurrency {
                        return Err(ModelSelectionError::Invalid(format!(
                            "observed in_use ({used}) exceeds max_concurrency ({}) for model {}",
                            spec.max_concurrency, spec.id
                        )));
                    }
                    snapshot.in_use.insert(spec.id.clone(), *used);
                }
                Some(None) | None => {
                    snapshot.unavailable.insert(spec.id.clone());
                }
            }
        }
        Ok(snapshot)
    }

    /// Convert to `StrategyCapacity` for parallel variant + synthesis planning.
    /// Validates `snapshot_revision`, tick ordering, and known model IDs.
    /// Models that are unavailable, have unknown `in_use`, or lack a verified config
    /// digest receive `None` (unknown free slots) rather than `Some(0)`.
    pub fn to_strategy_capacity(
        &self,
        registry: &ModelRegistry,
    ) -> Result<StrategyCapacity, ModelSelectionError> {
        registry.validate()?;
        self.validate_structure(registry)?;
        let mut free_slots = BTreeMap::new();
        for spec in &registry.models {
            let expected_digest = model_config_digest(spec)?;
            let digest_matches = self
                .observed_model_digests
                .get(&spec.id)
                .is_some_and(|observed| observed == &expected_digest);
            if !digest_matches || self.unavailable.contains(&spec.id) {
                free_slots.insert(spec.id.clone(), None);
                continue;
            }
            match self.in_use.get(&spec.id) {
                Some(Some(used)) => {
                    if *used > spec.max_concurrency {
                        return Err(ModelSelectionError::Invalid(format!(
                            "observed in_use ({used}) exceeds max_concurrency ({}) for model {}",
                            spec.max_concurrency, spec.id
                        )));
                    }
                    free_slots.insert(spec.id.clone(), Some(spec.max_concurrency - *used));
                }
                Some(None) | None => {
                    free_slots.insert(spec.id.clone(), None);
                }
            }
        }
        Ok(StrategyCapacity {
            registry_revision: self.registry_revision.clone(),
            snapshot_revision: self.snapshot_revision.clone(),
            observed_tick: self.observed_tick,
            valid_through_tick: self.valid_through_tick,
            free_slots,
        })
    }

    /// Convert to `StrategyCapacity` after strictly enforcing both `registry_revision`
    /// match and `now_tick` freshness window for direct callers outside `admiralty_runtime::strategies`.
    pub fn to_verified_strategy_capacity(
        &self,
        registry: &ModelRegistry,
        now_tick: u64,
    ) -> Result<StrategyCapacity, ModelSelectionError> {
        registry.validate()?;
        self.validate_revision_and_freshness(registry, now_tick)?;
        self.to_strategy_capacity(registry)
    }
}

/// Classified execution/provider failure categories.
/// Setup, authentication, unknown-model, and transport failures require operator/environment
/// repair (`FailureReason::SetupError`) and never authorize stronger-spend model escalation.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TaskExecutionFailureKind {
    TaskExecutionFailed,
    TaskCheckFailed,
    ContextWindowExhausted,
    ProviderUnavailable,
    SetupError,
    AuthenticationError,
    UnknownModelError,
    TransportError,
    BlockedOnOperatorInput,
}

impl TaskExecutionFailureKind {
    pub const fn to_registry_failure_reason(self) -> FailureReason {
        match self {
            Self::TaskExecutionFailed => FailureReason::Failure,
            Self::TaskCheckFailed => FailureReason::TestFail,
            Self::ContextWindowExhausted => FailureReason::ContextExhausted,
            Self::ProviderUnavailable => FailureReason::ProviderUnavailable,
            Self::SetupError
            | Self::AuthenticationError
            | Self::UnknownModelError
            | Self::TransportError => FailureReason::SetupError,
            Self::BlockedOnOperatorInput => FailureReason::BlockedInput,
        }
    }
}

/// Qualified failure evidence from a prior attempt required before retrying or escalating.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AttemptFailureEvidence {
    pub reason: FailureReason,
    pub qualified: bool,
    pub diagnostic_artifact: ArtifactRef,
    pub closure_digest: String,
}

impl AttemptFailureEvidence {
    pub fn from_classified(
        kind: TaskExecutionFailureKind,
        qualified: bool,
        diagnostic_artifact: ArtifactRef,
        closure_digest: String,
    ) -> Self {
        Self {
            reason: kind.to_registry_failure_reason(),
            qualified,
            diagnostic_artifact,
            closure_digest,
        }
    }
}

/// Immutable record of a prior model attempt on a task.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ModelAttemptRecord {
    pub attempt_id: AttemptId,
    pub model_id: String,
    pub tier: i32,
    pub reservation_id: String,
    pub contract_revision: u32,
    pub contract_digest: String,
    pub failure: Option<AttemptFailureEvidence>,
}

/// Complete per-task model attempt lineage for a specific contract revision.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct TaskModelAttemptHistory {
    pub attempts: Vec<ModelAttemptRecord>,
}

/// Policy and budget parameters for proposing a model slot + budget reservation.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ModelEscalationPolicy {
    pub required_capabilities: BTreeSet<String>,
    pub pinned_model: Option<String>,
    pub allow_escalation: bool,
    pub allow_capacity_fallback: bool,
    pub account_id: AccountId,
    pub unit: CurrencyUnit,
    /// Per-attempt budget reservation required for each model ID.
    pub model_attempt_budgets: BTreeMap<String, MinorUnits>,
    pub owner: PrincipalId,
    pub incarnation: String,
    pub next_attempt_id: AttemptId,
    pub reservation_id: String,
    pub reservation_event_id: String,
    pub correlation_id: String,
}

/// Bound inference slot claim whose digest becomes `ReservationScope::resource_claims_digest`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct InferenceSlotClaim {
    pub project_id: ProjectId,
    pub root_id: RootId,
    pub task_id: TaskId,
    pub attempt_id: AttemptId,
    pub contract_revision: u32,
    pub contract_digest: String,
    pub model_id: String,
    pub provider: Provider,
    pub provider_model: String,
    pub tier: i32,
    pub node_id: Option<String>,
    pub slots_reserved: u16,
    pub registry_revision: String,
    pub snapshot_revision: String,
    pub model_config_digest: String,
}

/// Complete proposal binding a selected model, its inference slot claim, and an atomic
/// budget reservation on the `ReservationLedger`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelSlotReservationProposal {
    pub selected_model_id: String,
    pub selected_model_spec: ModelSpec,
    pub provider: Provider,
    pub provider_model: String,
    pub tier: i32,
    pub node_id: Option<String>,
    pub attempt_number: u16,
    pub tier_attempt_number: u16,
    pub escalated_from: Option<String>,
    pub usage_cost: UsageCost,
    pub selection_request: SelectionRequest,
    pub slot_claim: InferenceSlotClaim,
    pub resource_claims_digest: String,
    pub reservation_scope: ReservationScope,
    pub reservation_event: ReservationEvent,
    pub next_ledger: ReservationLedger,
    pub pre_reservation_capacity: CapacitySnapshot,
    pub updated_capacity: CapacitySnapshot,
    /// Pure proposal state; single-writer serialization and atomic commit are required
    /// for real admission.
    pub proposal_only: bool,
    pub writer_atomicity_required: bool,
    /// Proposals never self-authorize execution; callers must commit the reservation
    /// and pass `ExecutionAdmissionValidator` before launching a session.
    pub execution_granted: bool,
}

/// Alias for [`ModelSlotReservationProposal`] used by runtime execution admission gates.
pub type SlotReservationProposal = ModelSlotReservationProposal;

impl ModelSlotReservationProposal {
    pub fn model_id(&self) -> &str {
        &self.slot_claim.model_id
    }

    pub fn model_config_digest(&self) -> &str {
        &self.slot_claim.model_config_digest
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ModelSelectionWait {
    RegistryWait(WaitReason),
    TaskAttemptLimitReached {
        used: u16,
        max_attempts: u16,
    },
    UnresolvedPriorAttempt {
        attempt_id: AttemptId,
        reservation_id: String,
    },
    UnqualifiedFailureEvidence {
        attempt_id: AttemptId,
    },
    TaskNotSchedulable {
        state: SchedulingState,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ModelSlotDecision {
    Ready {
        proposal: Box<ModelSlotReservationProposal>,
    },
    Waiting {
        model_id: Option<String>,
        reason: ModelSelectionWait,
    },
}

#[derive(Debug)]
pub enum ModelSelectionError {
    Invalid(String),
    Registry(RegistryError),
    Reservation(ReservationError),
    Strategy(StrategyError),
    RegistryRevisionMismatch {
        expected: String,
        observed: String,
    },
    StaleObservation {
        observed_tick: u64,
        valid_through_tick: u64,
        now_tick: u64,
    },
}

impl fmt::Display for ModelSelectionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(msg) => write!(f, "invalid model selection input: {msg}"),
            Self::Registry(err) => write!(f, "model registry error: {err}"),
            Self::Reservation(err) => write!(f, "budget reservation error: {err}"),
            Self::Strategy(err) => write!(f, "strategy error: {err}"),
            Self::RegistryRevisionMismatch { expected, observed } => write!(
                f,
                "registry revision mismatch: expected {expected}, observed {observed}"
            ),
            Self::StaleObservation {
                observed_tick,
                valid_through_tick,
                now_tick,
            } => write!(
                f,
                "stale model slot observation: observed_tick={observed_tick}, valid_through_tick={valid_through_tick}, now_tick={now_tick}"
            ),
        }
    }
}

impl std::error::Error for ModelSelectionError {}

impl From<RegistryError> for ModelSelectionError {
    fn from(value: RegistryError) -> Self {
        Self::Registry(value)
    }
}

impl From<ReservationError> for ModelSelectionError {
    fn from(value: ReservationError) -> Self {
        Self::Reservation(value)
    }
}

impl From<StrategyError> for ModelSelectionError {
    fn from(value: StrategyError) -> Self {
        Self::Strategy(value)
    }
}

fn valid_sha256_digest(value: &str) -> bool {
    value.strip_prefix("sha256:").is_some_and(|hex| {
        hex.len() == 64
            && hex
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    })
}

/// Validate task state, derive verified attempt counts per tier, and propose an
/// own-model or escalated model selection wired to an inference slot claim and an
/// atomic budget reservation on `ReservationLedger`.
pub fn propose_model_slot_reservation(
    registry: &ModelRegistry,
    task: &TaskView,
    history: &TaskModelAttemptHistory,
    policy: &ModelEscalationPolicy,
    observed: &ObservedModelSlotState,
    ledger: &ReservationLedger,
    now_tick: u64,
) -> Result<ModelSlotDecision, ModelSelectionError> {
    registry.validate()?;
    task.contract
        .validate()
        .map_err(|e| ModelSelectionError::Invalid(format!("invalid task contract: {e}")))?;

    match &task.state {
        SchedulingState::Ready => {
            if task.attempt_id.is_some() || task.owner.is_some() {
                return Err(ModelSelectionError::Invalid(
                    "ready task must not carry an active attempt_id or owner claim".into(),
                ));
            }
        }
        SchedulingState::Claimed => {
            if task.attempt_id.as_ref() != Some(&policy.next_attempt_id) {
                return Err(ModelSelectionError::Invalid(
                    "claimed task attempt_id does not match policy.next_attempt_id".into(),
                ));
            }
            if task.owner.as_ref() != Some(&policy.owner) {
                return Err(ModelSelectionError::Invalid(
                    "claimed task owner does not match policy.owner".into(),
                ));
            }
        }
        other => {
            return Ok(ModelSlotDecision::Waiting {
                model_id: None,
                reason: ModelSelectionWait::TaskNotSchedulable {
                    state: other.clone(),
                },
            });
        }
    }

    if history.attempts.len() > MAX_ATTEMPT_HISTORY {
        return Err(ModelSelectionError::Invalid(
            "attempt history exceeds MAX_ATTEMPT_HISTORY".into(),
        ));
    }

    let contract_digest = content_digest(&task.contract)
        .map_err(|e| ModelSelectionError::Invalid(format!("contract digest failed: {e}")))?;

    let by_id: BTreeMap<&str, &ModelSpec> =
        registry.models.iter().map(|m| (m.id.as_str(), m)).collect();

    let mut seen_attempts = BTreeSet::new();
    let mut seen_reservations = BTreeSet::new();
    let mut attempts_by_tier: BTreeMap<i32, u16> = BTreeMap::new();

    for record in &history.attempts {
        if !seen_attempts.insert(record.attempt_id.clone()) {
            return Err(ModelSelectionError::Invalid(format!(
                "duplicate attempt_id {} in history",
                record.attempt_id
            )));
        }
        if !seen_reservations.insert(record.reservation_id.clone()) {
            return Err(ModelSelectionError::Invalid(format!(
                "duplicate reservation_id {} in history",
                record.reservation_id
            )));
        }
        if record.contract_revision != task.contract.revision
            || record.contract_digest != contract_digest
        {
            return Err(ModelSelectionError::Invalid(
                "attempt history record does not bind current task contract revision and digest"
                    .into(),
            ));
        }
        let spec = by_id.get(record.model_id.as_str()).ok_or_else(|| {
            ModelSelectionError::Invalid(format!(
                "attempt history references unknown model {}",
                record.model_id
            ))
        })?;
        if spec.tier != record.tier {
            return Err(ModelSelectionError::Invalid(format!(
                "attempt history tier {} does not match registry tier {} for model {}",
                record.tier, spec.tier, record.model_id
            )));
        }

        // Prior reservation must exist in ledger and be settled (not outstanding).
        let prior_res = ledger
            .reservations
            .get(&record.reservation_id)
            .ok_or_else(|| {
                ModelSelectionError::Invalid(format!(
                    "prior attempt reservation {} missing from ledger",
                    record.reservation_id
                ))
            })?;
        if prior_res.scope.project_id != task.contract.project_id
            || prior_res.scope.root_id != task.contract.root_id
            || prior_res.scope.task_id != task.contract.task_id
            || prior_res.scope.attempt_id != record.attempt_id
            || prior_res.scope.contract_revision != task.contract.revision
            || prior_res.scope.contract_digest != contract_digest
        {
            return Err(ModelSelectionError::Invalid(
                "prior reservation scope does not match task attempt record".into(),
            ));
        }
        if let Some(lifecycle) = &task.lifecycle {
            let Some(lifecycle_owner) = lifecycle.attempts.get(&record.attempt_id) else {
                return Err(ModelSelectionError::Invalid(format!(
                    "task lifecycle missing historical attempt_id {}",
                    record.attempt_id
                )));
            };
            if lifecycle_owner != &prior_res.scope.owner {
                return Err(ModelSelectionError::Invalid(format!(
                    "task lifecycle owner for attempt {} does not match reservation owner",
                    record.attempt_id
                )));
            }
        }
        if prior_res.outstanding {
            return Ok(ModelSlotDecision::Waiting {
                model_id: Some(record.model_id.clone()),
                reason: ModelSelectionWait::UnresolvedPriorAttempt {
                    attempt_id: record.attempt_id.clone(),
                    reservation_id: record.reservation_id.clone(),
                },
            });
        }

        let Some(failure) = &record.failure else {
            return Ok(ModelSlotDecision::Waiting {
                model_id: Some(record.model_id.clone()),
                reason: ModelSelectionWait::UnresolvedPriorAttempt {
                    attempt_id: record.attempt_id.clone(),
                    reservation_id: record.reservation_id.clone(),
                },
            });
        };
        if !valid_sha256_digest(&failure.diagnostic_artifact.sha256)
            || !valid_sha256_digest(&failure.closure_digest)
        {
            return Err(ModelSelectionError::Invalid(
                "prior attempt failure requires valid sha256 diagnostic and closure digests".into(),
            ));
        }
        if !failure.qualified {
            return Ok(ModelSlotDecision::Waiting {
                model_id: Some(record.model_id.clone()),
                reason: ModelSelectionWait::UnqualifiedFailureEvidence {
                    attempt_id: record.attempt_id.clone(),
                },
            });
        }

        let count = attempts_by_tier.entry(record.tier).or_insert(0);
        *count = count
            .checked_add(1)
            .ok_or_else(|| ModelSelectionError::Invalid("tier attempt counter overflow".into()))?;
    }

    if seen_attempts.contains(&policy.next_attempt_id) {
        return Err(ModelSelectionError::Invalid(
            "next_attempt_id collides with a prior attempt in history".into(),
        ));
    }
    if let Some(lifecycle) = &task.lifecycle {
        match task.state {
            SchedulingState::Ready if lifecycle.attempts.len() != history.attempts.len() => {
                return Err(ModelSelectionError::Invalid(
                    "ready task lifecycle attempts do not match supplied model attempt history"
                        .into(),
                ));
            }
            SchedulingState::Claimed
                if lifecycle.attempts.get(&policy.next_attempt_id) != Some(&policy.owner)
                    || lifecycle.attempts.len() != history.attempts.len() + 1 =>
            {
                return Err(ModelSelectionError::Invalid(
                    "claimed task lifecycle attempts must bind next_attempt_id to policy.owner and match history".into(),
                ));
            }
            _ => {}
        }
    }

    let used_attempts = u16::try_from(history.attempts.len())
        .map_err(|_| ModelSelectionError::Invalid("attempt count overflow".into()))?;
    if used_attempts >= task.contract.max_attempts {
        return Ok(ModelSlotDecision::Waiting {
            model_id: history.attempts.last().map(|a| a.model_id.clone()),
            reason: ModelSelectionWait::TaskAttemptLimitReached {
                used: used_attempts,
                max_attempts: task.contract.max_attempts,
            },
        });
    }

    let capacity = observed.to_verified_capacity(registry, now_tick)?;
    let last_attempt = history.attempts.last();
    let current_model = last_attempt.map(|a| a.model_id.clone());
    let last_failure = last_attempt.and_then(|a| a.failure.as_ref().map(|f| f.reason));

    let selection_request = SelectionRequest {
        required_capabilities: policy.required_capabilities.clone(),
        pinned_model: policy.pinned_model.clone(),
        current_model: current_model.clone(),
        attempts_by_tier: attempts_by_tier.clone(),
        last_failure,
        allow_escalation: policy.allow_escalation,
        allow_capacity_fallback: policy.allow_capacity_fallback,
    };

    match registry.select(&selection_request, &capacity)? {
        SelectionOutcome::Waiting { model_id, reason } => Ok(ModelSlotDecision::Waiting {
            model_id,
            reason: ModelSelectionWait::RegistryWait(reason),
        }),
        SelectionOutcome::Selected {
            model_id,
            usage_cost,
        } => {
            let spec = by_id.get(model_id.as_str()).ok_or_else(|| {
                ModelSelectionError::Invalid(format!("selected unknown model {model_id}"))
            })?;
            let amount = policy
                .model_attempt_budgets
                .get(&model_id)
                .cloned()
                .ok_or_else(|| {
                    ModelSelectionError::Invalid(format!(
                        "missing per-attempt budget configuration for selected model {model_id}"
                    ))
                })?;

            let spec_digest = model_config_digest(spec)?;
            let slot_claim = InferenceSlotClaim {
                project_id: task.contract.project_id.clone(),
                root_id: task.contract.root_id.clone(),
                task_id: task.contract.task_id.clone(),
                attempt_id: policy.next_attempt_id.clone(),
                contract_revision: task.contract.revision,
                contract_digest: contract_digest.clone(),
                model_id: spec.id.clone(),
                provider: spec.provider.clone(),
                provider_model: spec.provider_model.clone(),
                tier: spec.tier,
                node_id: spec.node_id.clone(),
                slots_reserved: 1,
                registry_revision: registry.revision.clone(),
                snapshot_revision: observed.snapshot_revision.clone(),
                model_config_digest: spec_digest,
            };
            let resource_claims_digest = content_digest(&slot_claim).map_err(|e| {
                ModelSelectionError::Invalid(format!("slot claim digest failed: {e}"))
            })?;

            let reservation_scope = ReservationScope {
                project_id: task.contract.project_id.clone(),
                root_id: task.contract.root_id.clone(),
                task_id: task.contract.task_id.clone(),
                attempt_id: policy.next_attempt_id.clone(),
                owner: policy.owner.clone(),
                incarnation: policy.incarnation.clone(),
                contract_revision: task.contract.revision,
                contract_digest,
                authority_ref: task.contract.authority_ref.clone(),
                resource_claims_digest: resource_claims_digest.clone(),
                account_id: policy.account_id.clone(),
                unit: policy.unit.clone(),
            };

            let reservation_event = ReservationEvent::Reserve {
                event_id: policy.reservation_event_id.clone(),
                reservation_id: policy.reservation_id.clone(),
                scope: reservation_scope.clone(),
                correlation_id: policy.correlation_id.clone(),
                amount,
            };

            let next_ledger = reduce_reservation(ledger, reservation_event.clone())?;
            let pre_reservation_capacity = capacity.clone();
            let mut updated_capacity = capacity;
            let in_use = updated_capacity.in_use.entry(spec.id.clone()).or_insert(0);
            *in_use = in_use.checked_add(1).ok_or_else(|| {
                ModelSelectionError::Invalid("in_use slot counter overflow".into())
            })?;

            let tier_attempt_number = attempts_by_tier
                .get(&spec.tier)
                .copied()
                .unwrap_or(0)
                .checked_add(1)
                .ok_or_else(|| ModelSelectionError::Invalid("tier attempt overflow".into()))?;
            let escalated_from = current_model.filter(|prev| prev != &spec.id);

            Ok(ModelSlotDecision::Ready {
                proposal: Box::new(ModelSlotReservationProposal {
                    selected_model_id: spec.id.clone(),
                    selected_model_spec: (*spec).clone(),
                    provider: spec.provider.clone(),
                    provider_model: spec.provider_model.clone(),
                    tier: spec.tier,
                    node_id: spec.node_id.clone(),
                    attempt_number: used_attempts + 1,
                    tier_attempt_number,
                    escalated_from,
                    usage_cost,
                    selection_request,
                    slot_claim,
                    resource_claims_digest,
                    reservation_scope,
                    reservation_event,
                    next_ledger,
                    pre_reservation_capacity,
                    updated_capacity,
                    proposal_only: true,
                    writer_atomicity_required: true,
                    execution_granted: false,
                }),
            })
        }
    }
}

/// Explicit disposition reported for an attempt's resource/budget usage.
/// Zero measured spend is NEVER automatically converted to `ConfirmedNoUsage`;
/// a trusted closure verifier must explicitly attest `ConfirmedNoUsage` vs `SettledAndTerminated`.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum UsageDisposition {
    ConfirmedNoUsage,
    SettledAndTerminated,
    IncompleteOrUnknown,
}

/// Raw usage and reconciliation report submitted for settlement evaluation.
/// Deserializing this struct grants no settlement or slot-release authority; it must be
/// validated by a [`UsageClosureVerifier`] to produce a non-deserializable [`VerifiedUsageClosure`].
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct UsageReconciliationReport {
    pub reservation_id: String,
    pub attempt_id: AttemptId,
    pub model_id: String,
    pub measured_amount: Option<MinorUnits>,
    pub disposition: UsageDisposition,
    pub usage_complete: Option<bool>,
    pub effects_reconciled: Option<bool>,
    pub resource_claims_reconciled: Option<bool>,
    pub scope_digest: String,
    pub resource_claims_digest: String,
    pub evidence_ref: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VerifiedUsageOutcome {
    /// All usage, effects, and resource claims were verified complete by a trusted adapter;
    /// terminal `FinalEvidence` may close the reservation and release the slot on first settlement.
    Terminal {
        settled_amount: MinorUnits,
        final_evidence: FinalEvidence,
    },
    /// Usage or reconciliation is missing, incomplete, or unauthenticated; optional interim
    /// spend may be recorded, but the reservation and inference slot MUST remain held.
    HeldIncomplete {
        interim_amount: Option<MinorUnits>,
        reason: String,
    },
}

/// Non-deserializable token proving that a [`UsageClosureVerifier`] adapter authenticated
/// the usage and closure reconciliation for a specific reservation and `InferenceSlotClaim`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedUsageClosure {
    reservation_id: String,
    attempt_id: AttemptId,
    model_id: String,
    expected_revision: Option<u64>,
    prior_settled_amount: Option<MinorUnits>,
    scope_digest: String,
    resource_claims_digest: String,
    trusted_closure_verified: bool,
    outcome: VerifiedUsageOutcome,
}

fn validate_reservation_claim_report_bindings(
    reservation: &Reservation,
    slot_claim: &InferenceSlotClaim,
    report: &UsageReconciliationReport,
) -> Result<(String, String), ModelSelectionError> {
    let expected_claims_digest = content_digest(slot_claim)
        .map_err(|e| ModelSelectionError::Invalid(format!("slot claim digest failed: {e}")))?;
    let expected_scope_digest = content_digest(&reservation.scope)
        .map_err(|e| ModelSelectionError::Invalid(format!("scope digest failed: {e}")))?;

    if reservation.id != report.reservation_id
        || slot_claim.attempt_id != report.attempt_id
        || slot_claim.model_id != report.model_id
        || reservation.scope.resource_claims_digest != expected_claims_digest
        || reservation.scope.project_id != slot_claim.project_id
        || reservation.scope.root_id != slot_claim.root_id
        || reservation.scope.task_id != slot_claim.task_id
        || reservation.scope.attempt_id != slot_claim.attempt_id
        || reservation.scope.contract_revision != slot_claim.contract_revision
        || reservation.scope.contract_digest != slot_claim.contract_digest
        || report.resource_claims_digest != expected_claims_digest
        || report.scope_digest != expected_scope_digest
    {
        return Err(ModelSelectionError::Reservation(
            ReservationError::BindingMismatch,
        ));
    }

    Ok((expected_scope_digest, expected_claims_digest))
}

impl VerifiedUsageClosure {
    /// Construct an unauthenticated held `VerifiedUsageClosure` after checking reservation
    /// and slot claim digest bindings. Never mutates ledger state or releases a slot.
    pub fn unauthenticated_held(
        reservation: &Reservation,
        slot_claim: &InferenceSlotClaim,
        report: &UsageReconciliationReport,
    ) -> Result<Self, ModelSelectionError> {
        let (expected_scope_digest, expected_claims_digest) =
            validate_reservation_claim_report_bindings(reservation, slot_claim, report)?;

        Ok(Self {
            reservation_id: reservation.id.clone(),
            attempt_id: slot_claim.attempt_id.clone(),
            model_id: slot_claim.model_id.clone(),
            expected_revision: None,
            prior_settled_amount: None,
            scope_digest: expected_scope_digest,
            resource_claims_digest: expected_claims_digest,
            trusted_closure_verified: false,
            outcome: VerifiedUsageOutcome::HeldIncomplete {
                interim_amount: None,
                reason: "untrusted_or_unauthenticated_closure".into(),
            },
        })
    }

    /// Construct an authenticated `VerifiedUsageClosure` from a protected
    /// [`AuthenticatedClosureReceipt`], rejecting any contradictory raw claims in `report`.
    pub fn from_authenticated_receipt(
        reservation: &Reservation,
        slot_claim: &InferenceSlotClaim,
        settlement_event_id: &str,
        report: &UsageReconciliationReport,
        receipt: &AuthenticatedClosureReceipt,
    ) -> Result<Self, ModelSelectionError> {
        let (expected_scope_digest, expected_claims_digest) =
            validate_reservation_claim_report_bindings(reservation, slot_claim, report)?;

        if receipt.reservation_id != reservation.id
            || receipt.attempt_id != slot_claim.attempt_id
            || receipt.model_id != slot_claim.model_id
            || receipt.scope_digest != expected_scope_digest
            || receipt.resource_claims_digest != expected_claims_digest
        {
            return Err(ModelSelectionError::Reservation(
                ReservationError::BindingMismatch,
            ));
        }

        if receipt.settlement_event_id != settlement_event_id
            || receipt.expected_revision == 0
            || receipt.evidence_ref.trim().is_empty()
            || report.measured_amount != receipt.measured_amount
            || report.disposition != receipt.disposition
            || report.usage_complete != receipt.usage_complete
            || report.effects_reconciled != receipt.effects_reconciled
            || report.resource_claims_reconciled != receipt.resource_claims_reconciled
            || report.scope_digest != receipt.scope_digest
            || report.resource_claims_digest != receipt.resource_claims_digest
            || report.evidence_ref != receipt.evidence_ref
        {
            return Err(ModelSelectionError::Reservation(
                ReservationError::InvalidSettlement,
            ));
        }

        let Some(measured_amount) = receipt.measured_amount.clone() else {
            return Ok(Self {
                reservation_id: reservation.id.clone(),
                attempt_id: slot_claim.attempt_id.clone(),
                model_id: slot_claim.model_id.clone(),
                expected_revision: Some(receipt.expected_revision),
                prior_settled_amount: Some(receipt.prior_settled_amount.clone()),
                scope_digest: expected_scope_digest,
                resource_claims_digest: expected_claims_digest,
                trusted_closure_verified: true,
                outcome: VerifiedUsageOutcome::HeldIncomplete {
                    interim_amount: None,
                    reason: "missing_or_unknown_usage_amount".into(),
                },
            });
        };

        if measured_amount.get() < receipt.prior_settled_amount.get() {
            return Err(ModelSelectionError::Reservation(
                ReservationError::InvalidSettlement,
            ));
        }

        if receipt.disposition == UsageDisposition::IncompleteOrUnknown
            || receipt.usage_complete != Some(true)
            || receipt.effects_reconciled != Some(true)
            || receipt.resource_claims_reconciled != Some(true)
        {
            return Ok(Self {
                reservation_id: reservation.id.clone(),
                attempt_id: slot_claim.attempt_id.clone(),
                model_id: slot_claim.model_id.clone(),
                expected_revision: Some(receipt.expected_revision),
                prior_settled_amount: Some(receipt.prior_settled_amount.clone()),
                scope_digest: expected_scope_digest,
                resource_claims_digest: expected_claims_digest,
                trusted_closure_verified: true,
                outcome: VerifiedUsageOutcome::HeldIncomplete {
                    interim_amount: Some(measured_amount),
                    reason: "incomplete_usage_or_reconciliation_flags".into(),
                },
            });
        }

        let reconciliation = ReconciliationEvidence {
            scope_digest: receipt.scope_digest.clone(),
            resource_claims_digest: receipt.resource_claims_digest.clone(),
            usage_complete: receipt.usage_complete,
            effects_reconciled: receipt.effects_reconciled,
            resource_claims_reconciled: receipt.resource_claims_reconciled,
        };

        let final_evidence = match receipt.disposition {
            UsageDisposition::ConfirmedNoUsage => {
                if measured_amount.get() != 0
                    || receipt.prior_settled_amount.get() != 0
                    || (reservation.outstanding && reservation.settled.get() != 0)
                {
                    return Err(ModelSelectionError::Reservation(
                        ReservationError::InvalidSettlement,
                    ));
                }
                FinalEvidence::ConfirmedNoUsage {
                    evidence_ref: receipt.evidence_ref.clone(),
                    reconciliation,
                }
            }
            UsageDisposition::SettledAndTerminated => FinalEvidence::SettledAndTerminated {
                evidence_ref: receipt.evidence_ref.clone(),
                reconciliation,
            },
            UsageDisposition::IncompleteOrUnknown => unreachable!(),
        };

        Ok(Self {
            reservation_id: reservation.id.clone(),
            attempt_id: slot_claim.attempt_id.clone(),
            model_id: slot_claim.model_id.clone(),
            expected_revision: Some(receipt.expected_revision),
            prior_settled_amount: Some(receipt.prior_settled_amount.clone()),
            scope_digest: expected_scope_digest,
            resource_claims_digest: expected_claims_digest,
            trusted_closure_verified: true,
            outcome: VerifiedUsageOutcome::Terminal {
                settled_amount: measured_amount,
                final_evidence,
            },
        })
    }
}

/// Adapter trait required before terminal slot/budget settlement can close a reservation
/// or release an occupied inference slot.
pub trait UsageClosureVerifier {
    fn verify_usage_closure(
        &self,
        reservation: &Reservation,
        slot_claim: &InferenceSlotClaim,
        settlement_event_id: &str,
        report: &UsageReconciliationReport,
    ) -> Result<VerifiedUsageClosure, ModelSelectionError>;
}

/// Authenticated closure receipt registered with [`AuthenticatedUsageVerifier`].
/// Binds the exact `settlement_event_id`, `expected_revision`, `prior_settled_amount`,
/// `scope_digest`, `resource_claims_digest`, cumulative `measured_amount`, `disposition`,
/// and all three reconciliation flags so exact replay never guesses or brute-forces deltas.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthenticatedClosureReceipt {
    pub settlement_event_id: String,
    pub reservation_id: String,
    pub attempt_id: AttemptId,
    pub model_id: String,
    pub expected_revision: u64,
    pub prior_settled_amount: MinorUnits,
    pub measured_amount: Option<MinorUnits>,
    pub disposition: UsageDisposition,
    pub usage_complete: Option<bool>,
    pub effects_reconciled: Option<bool>,
    pub resource_claims_reconciled: Option<bool>,
    pub scope_digest: String,
    pub resource_claims_digest: String,
    pub evidence_ref: String,
}

/// Concrete trusted [`UsageClosureVerifier`] backed by authenticated runtime/verifier receipts.
#[derive(Clone, Debug, Default)]
pub struct AuthenticatedUsageVerifier {
    receipts: BTreeMap<String, Vec<AuthenticatedClosureReceipt>>,
}

impl AuthenticatedUsageVerifier {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_receipt(mut self, receipt: AuthenticatedClosureReceipt) -> Self {
        self.insert_receipt(receipt);
        self
    }

    pub fn insert_receipt(&mut self, receipt: AuthenticatedClosureReceipt) {
        let entries = self
            .receipts
            .entry(receipt.reservation_id.clone())
            .or_default();
        if let Some(existing) = entries
            .iter_mut()
            .find(|r| r.settlement_event_id == receipt.settlement_event_id)
        {
            *existing = receipt;
        } else {
            entries.push(receipt);
        }
    }
}

impl UsageClosureVerifier for AuthenticatedUsageVerifier {
    fn verify_usage_closure(
        &self,
        reservation: &Reservation,
        slot_claim: &InferenceSlotClaim,
        settlement_event_id: &str,
        report: &UsageReconciliationReport,
    ) -> Result<VerifiedUsageClosure, ModelSelectionError> {
        validate_reservation_claim_report_bindings(reservation, slot_claim, report)?;
        let Some(entries) = self.receipts.get(&reservation.id) else {
            return VerifiedUsageClosure::unauthenticated_held(reservation, slot_claim, report);
        };
        let Some(receipt) = entries
            .iter()
            .find(|r| r.settlement_event_id == settlement_event_id)
        else {
            return Err(ModelSelectionError::Reservation(
                ReservationError::InvalidSettlement,
            ));
        };
        VerifiedUsageClosure::from_authenticated_receipt(
            reservation,
            slot_claim,
            settlement_event_id,
            report,
            receipt,
        )
    }
}

/// Explicit untrusted adapter that never authenticates closure reports; produces
/// held proposals (`trusted_closure_verified: false`, `slot_released: false`) without
/// mutating the ledger or releasing inference slots.
#[derive(Clone, Copy, Debug, Default)]
pub struct UntrustedProposalUsageAdapter;

impl UsageClosureVerifier for UntrustedProposalUsageAdapter {
    fn verify_usage_closure(
        &self,
        reservation: &Reservation,
        slot_claim: &InferenceSlotClaim,
        _settlement_event_id: &str,
        report: &UsageReconciliationReport,
    ) -> Result<VerifiedUsageClosure, ModelSelectionError> {
        VerifiedUsageClosure::unauthenticated_held(reservation, slot_claim, report)
    }
}

/// Durable audit metadata for an applied or replayed settlement event that the
/// single-writer commit path must persist alongside `ReservationLedger`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SettlementEventAuditRecord {
    pub settlement_event_id: String,
    pub settlement_event_digest: String,
    pub reservation_id: String,
    pub expected_revision: u64,
    pub prior_settled_amount: MinorUnits,
    pub delta_amount: MinorUnits,
    pub cumulative_settled_amount: MinorUnits,
    pub scope_digest: String,
    pub resource_claims_digest: String,
    pub terminal: bool,
}

/// Settlement proposal state returned by [`settle_model_slot_attempt`].
/// Single-writer serialization and atomic commit are required before real admission.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelSlotSettlementProposal {
    pub reservation_id: String,
    pub attempt_id: AttemptId,
    pub model_id: String,
    pub settlement_event: Option<ReservationEvent>,
    pub settlement_audit: Option<SettlementEventAuditRecord>,
    pub proposed_ledger: ReservationLedger,
    pub proposed_capacity: CapacitySnapshot,
    /// True only on the first legitimate terminal transition (`outstanding: true -> false`).
    /// Always `false` on idempotent replay or when usage/reconciliation is incomplete or untrusted.
    pub slot_released: bool,
    /// True when `settlement_event_id` was already recorded in `processed_events` with
    /// an identical event digest.
    pub idempotent_replay: bool,
    pub trusted_closure_verified: bool,
    pub proposal_only: bool,
    pub writer_atomicity_required: bool,
}

#[allow(clippy::too_many_arguments)]
fn resolve_settlement_event_for_ledger(
    ledger: &ReservationLedger,
    existing: &Reservation,
    event_id: String,
    reservation_id: String,
    expected_revision: Option<u64>,
    prior_settled_amount: Option<MinorUnits>,
    cumulative_amount: MinorUnits,
    final_evidence: Option<FinalEvidence>,
    scope_digest: &str,
    resource_claims_digest: &str,
    is_terminal: bool,
) -> Result<(ReservationEvent, SettlementEventAuditRecord, bool), ModelSelectionError> {
    let (Some(expected_rev), Some(prior_settled)) = (expected_revision, prior_settled_amount)
    else {
        return Err(ModelSelectionError::Reservation(
            ReservationError::InvalidSettlement,
        ));
    };
    if expected_rev == 0 || cumulative_amount.get() < prior_settled.get() {
        return Err(ModelSelectionError::Reservation(
            ReservationError::InvalidSettlement,
        ));
    }

    let delta_amount = MinorUnits::new(cumulative_amount.get() - prior_settled.get());
    let candidate = ReservationEvent::Settle {
        event_id: event_id.clone(),
        reservation_id: reservation_id.clone(),
        binding: ReservationBinding {
            scope: existing.scope.clone(),
            correlation_id: existing.correlation_id.clone(),
            expected_revision: expected_rev,
        },
        amount: delta_amount.clone(),
        final_evidence,
    };
    let event_digest = content_digest(&candidate).map_err(|_| ReservationError::TooLarge)?;
    let audit = SettlementEventAuditRecord {
        settlement_event_id: event_id.clone(),
        settlement_event_digest: event_digest.clone(),
        reservation_id,
        expected_revision: expected_rev,
        prior_settled_amount: prior_settled.clone(),
        delta_amount: delta_amount.clone(),
        cumulative_settled_amount: cumulative_amount.clone(),
        scope_digest: scope_digest.to_owned(),
        resource_claims_digest: resource_claims_digest.to_owned(),
        terminal: is_terminal,
    };

    if let Some(prior_digest) = ledger.processed_events.get(&event_id) {
        if &event_digest != prior_digest {
            return Err(ModelSelectionError::Reservation(
                ReservationError::EventCollision,
            ));
        }
        let no_subsequent_revision_after_event =
            existing.revision == expected_rev.saturating_add(1);
        if existing.revision <= expected_rev
            || (is_terminal && existing.outstanding)
            || (existing.outstanding && existing.settled.get() < cumulative_amount.get())
            || (no_subsequent_revision_after_event
                && (existing.outstanding == is_terminal || existing.settled != cumulative_amount))
        {
            return Err(ModelSelectionError::Reservation(
                ReservationError::InvalidSettlement,
            ));
        }
        return Ok((candidate, audit, true));
    }

    if !existing.outstanding
        || existing.revision != expected_rev
        || existing.settled != prior_settled
    {
        return Err(ModelSelectionError::Reservation(
            ReservationError::InvalidSettlement,
        ));
    }
    if !is_terminal && delta_amount.get() == 0 && existing.revision > 1 {
        return Err(ModelSelectionError::Reservation(
            ReservationError::InvalidSettlement,
        ));
    }

    Ok((candidate, audit, false))
}

/// Propose settlement of an inference slot and budget reservation after an attempt,
/// requiring a [`UsageClosureVerifier`] adapter.
///
/// - Never fabricates `usage_complete`, `effects_reconciled`, `resource_claims_reconciled`,
///   or `ConfirmedNoUsage` from raw caller strings/amounts.
/// - Treats `measured_amount` as cumulative usage for the reservation and charges only the
///   exact authenticated delta `measured_amount - prior_settled_amount` bound in the receipt
///   (zero digest guessing or brute-force loops).
/// - Wrong, missing, unknown, or untrusted usage keeps the reservation and slot held.
/// - Mutates `proposed_capacity` ONLY on the first legitimate terminal settlement
///   (`outstanding: true -> false`), never on idempotent replay of `settlement_event_id`.
pub fn settle_model_slot_attempt<V: UsageClosureVerifier + ?Sized>(
    ledger: &ReservationLedger,
    capacity: &CapacitySnapshot,
    slot_claim: &InferenceSlotClaim,
    reservation_id: &str,
    settlement_event_id: impl Into<String>,
    report: &UsageReconciliationReport,
    verifier: &V,
) -> Result<ModelSlotSettlementProposal, ModelSelectionError> {
    if slot_claim.slots_reserved == 0 {
        return Err(ModelSelectionError::Invalid(
            "slot_claim.slots_reserved must be at least 1".into(),
        ));
    }
    let existing = ledger
        .reservations
        .get(reservation_id)
        .ok_or_else(|| ReservationError::UnknownReservation(reservation_id.to_owned()))?;

    let event_id = settlement_event_id.into();
    let closure = match verifier.verify_usage_closure(existing, slot_claim, &event_id, report) {
        Ok(closure) => closure,
        Err(ModelSelectionError::Reservation(ReservationError::InvalidSettlement))
            if ledger.processed_events.contains_key(&event_id) =>
        {
            return Err(ModelSelectionError::Reservation(
                ReservationError::EventCollision,
            ));
        }
        Err(err) => return Err(err),
    };

    match closure.outcome {
        VerifiedUsageOutcome::HeldIncomplete { interim_amount, .. } => {
            if !closure.trusted_closure_verified || interim_amount.is_none() {
                if ledger.processed_events.contains_key(&event_id) {
                    return Err(ModelSelectionError::Reservation(
                        ReservationError::EventCollision,
                    ));
                }
                return Ok(ModelSlotSettlementProposal {
                    reservation_id: existing.id.clone(),
                    attempt_id: slot_claim.attempt_id.clone(),
                    model_id: slot_claim.model_id.clone(),
                    settlement_event: None,
                    settlement_audit: None,
                    proposed_ledger: ledger.clone(),
                    proposed_capacity: capacity.clone(),
                    slot_released: false,
                    idempotent_replay: false,
                    trusted_closure_verified: closure.trusted_closure_verified,
                    proposal_only: true,
                    writer_atomicity_required: true,
                });
            }

            let cumulative_amount = interim_amount.expect("checked Some above");
            let (event, audit, is_replay) = resolve_settlement_event_for_ledger(
                ledger,
                existing,
                event_id,
                reservation_id.to_owned(),
                closure.expected_revision,
                closure.prior_settled_amount,
                cumulative_amount,
                None,
                &closure.scope_digest,
                &closure.resource_claims_digest,
                false,
            )?;
            let next_ledger = reduce_reservation(ledger, event.clone())?;
            Ok(ModelSlotSettlementProposal {
                reservation_id: existing.id.clone(),
                attempt_id: slot_claim.attempt_id.clone(),
                model_id: slot_claim.model_id.clone(),
                settlement_event: Some(event),
                settlement_audit: Some(audit),
                proposed_ledger: next_ledger,
                proposed_capacity: capacity.clone(),
                slot_released: false,
                idempotent_replay: is_replay,
                trusted_closure_verified: true,
                proposal_only: true,
                writer_atomicity_required: true,
            })
        }
        VerifiedUsageOutcome::Terminal {
            settled_amount,
            final_evidence,
        } => {
            let was_outstanding = existing.outstanding;
            let (event, audit, is_replay) = resolve_settlement_event_for_ledger(
                ledger,
                existing,
                event_id,
                reservation_id.to_owned(),
                closure.expected_revision,
                closure.prior_settled_amount,
                settled_amount,
                Some(final_evidence),
                &closure.scope_digest,
                &closure.resource_claims_digest,
                true,
            )?;
            let next_ledger = reduce_reservation(ledger, event.clone())?;
            let settled_now = next_ledger
                .reservations
                .get(reservation_id)
                .is_some_and(|r| !r.outstanding);
            let first_legitimate_settlement = !is_replay
                && was_outstanding
                && settled_now
                && next_ledger.revision > ledger.revision;

            let mut proposed_capacity = capacity.clone();
            if first_legitimate_settlement {
                if let Some(in_use) = proposed_capacity.in_use.get_mut(&slot_claim.model_id) {
                    *in_use = in_use
                        .checked_sub(slot_claim.slots_reserved)
                        .ok_or_else(|| {
                            ModelSelectionError::Invalid(
                                "cannot release more inference slots than currently in_use".into(),
                            )
                        })?;
                } else {
                    return Err(ModelSelectionError::Invalid(format!(
                        "cannot release slot for model {} not tracked in CapacitySnapshot",
                        slot_claim.model_id
                    )));
                }
            }

            Ok(ModelSlotSettlementProposal {
                reservation_id: existing.id.clone(),
                attempt_id: slot_claim.attempt_id.clone(),
                model_id: slot_claim.model_id.clone(),
                settlement_event: Some(event),
                settlement_audit: Some(audit),
                proposed_ledger: next_ledger,
                proposed_capacity,
                slot_released: first_legitimate_settlement,
                idempotent_replay: is_replay,
                trusted_closure_verified: true,
                proposal_only: true,
                writer_atomicity_required: true,
            })
        }
    }
}

/// Budget and identity parameters for reserving all slots of a parallel `BestOfConfig`
/// strategy plan (variants + synthesis reserve).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct StrategyReservationRequest {
    pub run_id: String,
    pub contract_digest: String,
    pub baseline_sha: String,
    pub oracle_digest: String,
    pub owner: PrincipalId,
    pub incarnation: String,
    pub attempt_id: AttemptId,
    pub account_id: AccountId,
    pub unit: CurrencyUnit,
    pub per_unit_budgets: BTreeMap<String, MinorUnits>,
    pub reservation_id: String,
    pub reservation_event_id: String,
    pub correlation_id: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StrategyReservationProposal {
    pub plan: BestOfPlan,
    pub resource_claims_digest: String,
    pub reservation_scope: ReservationScope,
    pub reservation_event: ReservationEvent,
    pub next_ledger: ReservationLedger,
    pub proposal_only: bool,
    pub writer_atomicity_required: bool,
    pub execution_granted: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum StrategySlotDecision {
    Ready {
        proposal: Box<StrategyReservationProposal>,
    },
    Waiting {
        reason: StrategyWait,
    },
}

/// Wire parallel-candidate (`BestOfConfig`) planning to verified `ObservedModelSlotState`
/// and atomic budget reservation across all reserved variant + synthesis slots.
pub fn propose_strategy_slot_reservations(
    config: &BestOfConfig,
    contract: &TaskContract,
    request: &StrategyReservationRequest,
    registry: &ModelRegistry,
    observed: &ObservedModelSlotState,
    ledger: &ReservationLedger,
    now_tick: u64,
) -> Result<StrategySlotDecision, ModelSelectionError> {
    let strategy_capacity = observed.to_strategy_capacity(registry)?;
    let decision = plan_variants(
        config,
        contract,
        &request.contract_digest,
        &request.baseline_sha,
        &request.oracle_digest,
        &request.run_id,
        registry,
        &strategy_capacity,
        now_tick,
    )?;

    match decision {
        PlanDecision::Waiting { reason } => Ok(StrategySlotDecision::Waiting { reason }),
        PlanDecision::Ready { plan } => {
            let mut total_budget = 0_u64;
            for (model_id, slots) in &plan.reserved_slots {
                let unit_budget = request.per_unit_budgets.get(model_id).ok_or_else(|| {
                    ModelSelectionError::Invalid(format!(
                        "missing per-unit budget for strategy model {model_id}"
                    ))
                })?;
                let model_total = unit_budget
                    .get()
                    .checked_mul(u64::from(*slots))
                    .ok_or(ReservationError::Overflow)?;
                total_budget = total_budget
                    .checked_add(model_total)
                    .ok_or(ReservationError::Overflow)?;
            }

            let resource_claims_digest = content_digest(&(
                &plan.run_digest,
                &plan.registry_revision,
                &observed.snapshot_revision,
                &plan.reserved_slots,
            ))
            .map_err(|e| {
                ModelSelectionError::Invalid(format!("strategy claims digest failed: {e}"))
            })?;

            let reservation_scope = ReservationScope {
                project_id: contract.project_id.clone(),
                root_id: contract.root_id.clone(),
                task_id: contract.task_id.clone(),
                attempt_id: request.attempt_id.clone(),
                owner: request.owner.clone(),
                incarnation: request.incarnation.clone(),
                contract_revision: contract.revision,
                contract_digest: request.contract_digest.clone(),
                authority_ref: contract.authority_ref.clone(),
                resource_claims_digest: resource_claims_digest.clone(),
                account_id: request.account_id.clone(),
                unit: request.unit.clone(),
            };

            let reservation_event = ReservationEvent::Reserve {
                event_id: request.reservation_event_id.clone(),
                reservation_id: request.reservation_id.clone(),
                scope: reservation_scope.clone(),
                correlation_id: request.correlation_id.clone(),
                amount: MinorUnits::new(total_budget),
            };
            let next_ledger = reduce_reservation(ledger, reservation_event.clone())?;

            Ok(StrategySlotDecision::Ready {
                proposal: Box::new(StrategyReservationProposal {
                    plan: *plan,
                    resource_claims_digest,
                    reservation_scope,
                    reservation_event,
                    next_ledger,
                    proposal_only: true,
                    writer_atomicity_required: true,
                    execution_granted: false,
                }),
            })
        }
    }
}

/// Raw, unverified variant candidate submission for comparison prior to synthesis.
/// Deserializing this struct never confers verification trust; a [`CandidateCustodyVerifier`]
/// must authenticate custody, authoritative task/attempt ownership, check verdict, policy digest,
/// and independent verification before any candidate can enter synthesis.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VariantCandidateSubmission {
    pub unit_id: String,
    pub attempt_id: AttemptId,
    pub worker_principal: PrincipalId,
    pub report: VariantReport,
    pub claimed_verification: Option<CandidateDecisionEvidence>,
    pub claimed_checks_passed: bool,
}

/// Non-deserializable token proving that a [`CandidateCustodyVerifier`] adapter
/// authenticated independent verifier custody, authoritative worker ownership, policy digest,
/// and check-pass verdict for a variant candidate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttestedCandidateCustody {
    unit_id: String,
    attempt_id: AttemptId,
    worker_principal: PrincipalId,
    verification_policy_digest: String,
    commit_sha: String,
    tree_sha: String,
    verifier: PrincipalId,
}

fn verify_authoritative_task_attempt_owner(
    task: &TaskView,
    attempt_id: &AttemptId,
    worker_principal: &PrincipalId,
) -> Result<(), ModelSelectionError> {
    if let Some(lifecycle) = &task.lifecycle {
        if lifecycle.attempts.get(attempt_id) != Some(worker_principal) {
            return Err(ModelSelectionError::Invalid(format!(
                "candidate worker_principal {} is not bound to attempt {} in task.lifecycle.attempts",
                worker_principal, attempt_id
            )));
        }
    } else if task.attempt_id.as_ref() != Some(attempt_id)
        || task.owner.as_ref() != Some(worker_principal)
    {
        return Err(ModelSelectionError::Invalid(format!(
            "candidate worker_principal {} and attempt {} do not match authoritative task.owner / task.attempt_id",
            worker_principal, attempt_id
        )));
    }
    Ok(())
}

impl AttestedCandidateCustody {
    /// Construct an `AttestedCandidateCustody` from an [`AuthenticatedCandidateReceipt`],
    /// verifying authoritative `TaskView` attempt ownership, independent verifier identity
    /// (`receipt.verifier != receipt.worker_principal`), and exact agreement with `submission`.
    pub fn from_authenticated_receipt(
        plan: &BestOfPlan,
        task: &TaskView,
        submission: &VariantCandidateSubmission,
        candidate: &CandidateRef,
        receipt: &AuthenticatedCandidateReceipt,
    ) -> Result<Option<Self>, ModelSelectionError> {
        verify_authoritative_task_attempt_owner(
            task,
            &receipt.attempt_id,
            &receipt.worker_principal,
        )?;

        if receipt.verifier == receipt.worker_principal {
            return Err(ModelSelectionError::Invalid(
                "authenticated candidate receipt verifier cannot equal receipt.worker_principal"
                    .into(),
            ));
        }

        if !plan.variants.iter().any(|v| v.id == receipt.unit_id)
            || receipt.unit_id != submission.unit_id
            || receipt.attempt_id != submission.attempt_id
            || receipt.worker_principal != submission.worker_principal
            || receipt.checks_passed != submission.claimed_checks_passed
            || receipt.contract_digest != plan.original.contract_digest
            || receipt.commit_sha != candidate.commit_sha
            || receipt.tree_sha != candidate.tree_sha
            || !valid_sha256_digest(&receipt.verification_policy_digest)
            || !valid_sha256_digest(&receipt.receipt_digest)
            || !valid_sha256_digest(&receipt.custody_digest)
            || !valid_sha256_digest(&receipt.closure_digest)
        {
            return Err(ModelSelectionError::Invalid(
                "candidate submission contradicts authenticated candidate receipt".into(),
            ));
        }

        let Some(ev) = submission.claimed_verification.as_ref() else {
            return Err(ModelSelectionError::Invalid(
                "candidate submission missing claimed_verification for authenticated receipt"
                    .into(),
            ));
        };

        if ev.contract_digest != receipt.contract_digest
            || ev.verification_policy_digest != receipt.verification_policy_digest
            || ev.receipt_digest != receipt.receipt_digest
            || ev.custody_digest != receipt.custody_digest
            || ev.closure_digest != receipt.closure_digest
            || ev.source_commit_sha != receipt.commit_sha
            || ev.source_tree_sha != receipt.tree_sha
            || ev.verifier != receipt.verifier
        {
            return Err(ModelSelectionError::Invalid(
                "candidate verification evidence contradicts authenticated candidate receipt"
                    .into(),
            ));
        }

        if !receipt.checks_passed {
            return Ok(None);
        }

        Ok(Some(Self {
            unit_id: receipt.unit_id.clone(),
            attempt_id: receipt.attempt_id.clone(),
            worker_principal: receipt.worker_principal.clone(),
            verification_policy_digest: receipt.verification_policy_digest.clone(),
            commit_sha: receipt.commit_sha.clone(),
            tree_sha: receipt.tree_sha.clone(),
            verifier: receipt.verifier.clone(),
        }))
    }
}

/// Non-deserializable verifier/custody adapter required to attest candidate outputs
/// before synthesis planning.
pub trait CandidateCustodyVerifier {
    fn verify_candidate_custody(
        &self,
        plan: &BestOfPlan,
        task: &TaskView,
        submission: &VariantCandidateSubmission,
        candidate: &CandidateRef,
    ) -> Result<Option<AttestedCandidateCustody>, ModelSelectionError>;
}

/// Authenticated custody & oracle receipt registered with [`TrustedCustodyVerifierAdapter`].
/// Binds authoritative `attempt_id`, `worker_principal`, `checks_passed` verdict,
/// `verification_policy_digest`, contract/commit/tree/receipt/custody/closure digests,
/// and independent `verifier`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthenticatedCandidateReceipt {
    pub unit_id: String,
    pub attempt_id: AttemptId,
    pub worker_principal: PrincipalId,
    pub checks_passed: bool,
    pub contract_digest: String,
    pub verification_policy_digest: String,
    pub commit_sha: String,
    pub tree_sha: String,
    pub receipt_digest: String,
    pub custody_digest: String,
    pub closure_digest: String,
    pub verifier: PrincipalId,
}

/// Concrete [`CandidateCustodyVerifier`] that requires an explicit authenticated receipt
/// matching the candidate's worker principal, attempt ownership, check verdict, policy digest,
/// commit, tree, custody, receipt, closure digests, and independent verifier identity.
/// Arbitrary deserialized JSON without a registered receipt is downgraded to `ReconciledFailure`;
/// any submission that contradicts a registered receipt or authoritative task ownership is rejected.
#[derive(Clone, Debug, Default)]
pub struct TrustedCustodyVerifierAdapter {
    receipts: BTreeMap<String, AuthenticatedCandidateReceipt>,
}

impl TrustedCustodyVerifierAdapter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_receipt(mut self, receipt: AuthenticatedCandidateReceipt) -> Self {
        self.receipts.insert(receipt.unit_id.clone(), receipt);
        self
    }

    pub fn insert_receipt(&mut self, receipt: AuthenticatedCandidateReceipt) {
        self.receipts.insert(receipt.unit_id.clone(), receipt);
    }
}

impl CandidateCustodyVerifier for TrustedCustodyVerifierAdapter {
    fn verify_candidate_custody(
        &self,
        plan: &BestOfPlan,
        task: &TaskView,
        submission: &VariantCandidateSubmission,
        candidate: &CandidateRef,
    ) -> Result<Option<AttestedCandidateCustody>, ModelSelectionError> {
        let Some(receipt) = self.receipts.get(&submission.unit_id) else {
            return Ok(None);
        };
        AttestedCandidateCustody::from_authenticated_receipt(
            plan, task, submission, candidate, receipt,
        )
    }
}

/// Explicit untrusted comparison adapter that never attests candidate custody; all
/// candidate claims are downgraded to `ReconciledFailure` so untrusted JSON cannot
/// enter synthesis as a valid candidate.
#[derive(Clone, Copy, Debug, Default)]
pub struct UntrustedProposalCustodyAdapter;

impl CandidateCustodyVerifier for UntrustedProposalCustodyAdapter {
    fn verify_candidate_custody(
        &self,
        _plan: &BestOfPlan,
        _task: &TaskView,
        _submission: &VariantCandidateSubmission,
        _candidate: &CandidateRef,
    ) -> Result<Option<AttestedCandidateCustody>, ModelSelectionError> {
        Ok(None)
    }
}

/// Proposal-only comparison summary produced alongside `SynthesisDecision`.
/// Never grants candidate acceptance or execution authority.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct CandidateComparisonProposal {
    pub custody_attested_units: Vec<String>,
    pub downgraded_to_failure_units: Vec<String>,
    pub synthesis_decision_digest: String,
    pub proposal_only: bool,
    pub acceptance_granted: bool,
    pub execution_granted: bool,
}

/// Compare parallel variant candidates through a non-deserializable [`CandidateCustodyVerifier`]
/// adapter (enforcing authenticated custody receipts, authoritative `TaskView` attempt ownership,
/// `verifier != receipt.worker_principal`, check-pass verdict, and matching contract/policy/commit/tree
/// digests), downgrade unattested or failed candidates to `ReconciledFailure`, and produce an
/// explicit non-accepting synthesis proposal.
pub fn compare_candidates_and_plan_synthesis<V: CandidateCustodyVerifier + ?Sized>(
    plan: &BestOfPlan,
    task: &TaskView,
    entries: &[VariantCandidateSubmission],
    verifier: &V,
    registry: &ModelRegistry,
    observed: &ObservedModelSlotState,
    now_tick: u64,
) -> Result<(SynthesisDecision, CandidateComparisonProposal), ModelSelectionError> {
    if task.contract.project_id != plan.contract.project_id
        || task.contract.root_id != plan.contract.root_id
        || task.contract.task_id != plan.contract.task_id
        || task.contract.revision != plan.contract.revision
    {
        return Err(ModelSelectionError::Invalid(
            "task contract identity or revision does not match BestOfPlan.contract".into(),
        ));
    }

    let mut reconciled_reports = Vec::with_capacity(entries.len());
    let mut custody_attested_units = Vec::new();
    let mut downgraded_to_failure_units = Vec::new();
    let mut seen_units = BTreeSet::new();
    let mut seen_attempts = BTreeSet::new();

    for entry in entries {
        if entry.unit_id != entry.report.unit_id {
            return Err(ModelSelectionError::Invalid(
                "entry unit_id does not match VariantReport.unit_id".into(),
            ));
        }
        if !seen_units.insert(entry.unit_id.clone()) {
            return Err(ModelSelectionError::Invalid(format!(
                "duplicate variant unit_id {} in candidate submissions",
                entry.unit_id
            )));
        }
        if !seen_attempts.insert(entry.attempt_id.clone()) {
            return Err(ModelSelectionError::Invalid(format!(
                "duplicate variant attempt_id {} in candidate submissions",
                entry.attempt_id
            )));
        }
        match &entry.report.outcome {
            VariantOutcome::Unresolved | VariantOutcome::ReconciledFailure { .. } => {
                reconciled_reports.push(entry.report.clone());
            }
            VariantOutcome::Candidate {
                candidate,
                diagnostic,
            } => {
                if verifier
                    .verify_candidate_custody(plan, task, entry, candidate)?
                    .is_some()
                {
                    custody_attested_units.push(entry.unit_id.clone());
                    reconciled_reports.push(entry.report.clone());
                } else {
                    downgraded_to_failure_units.push(entry.unit_id.clone());
                    reconciled_reports.push(VariantReport {
                        unit_id: entry.report.unit_id.clone(),
                        original: entry.report.original.clone(),
                        outcome: VariantOutcome::ReconciledFailure {
                            diagnostic: diagnostic.clone(),
                        },
                    });
                }
            }
        }
    }

    custody_attested_units.sort();
    downgraded_to_failure_units.sort();

    let strategy_capacity = observed.to_strategy_capacity(registry)?;
    let decision = plan_synthesis(
        plan,
        &reconciled_reports,
        registry,
        &strategy_capacity,
        now_tick,
    )?;
    let synthesis_decision_digest = content_digest(&decision).map_err(|e| {
        ModelSelectionError::Invalid(format!("synthesis decision digest failed: {e}"))
    })?;

    Ok((
        decision,
        CandidateComparisonProposal {
            custody_attested_units,
            downgraded_to_failure_units,
            synthesis_decision_digest,
            proposal_only: true,
            acceptance_granted: false,
            execution_granted: false,
        },
    ))
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SynthesisFallbackReservationProposal {
    pub unit: StrategyWorkUnit,
    pub slot_claim: InferenceSlotClaim,
    pub resource_claims_digest: String,
    pub reservation_scope: ReservationScope,
    pub reservation_event: ReservationEvent,
    pub next_ledger: ReservationLedger,
    pub updated_capacity: CapacitySnapshot,
    pub proposal_only: bool,
    pub writer_atomicity_required: bool,
    pub execution_granted: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum SynthesisFallbackSlotDecision {
    Ready {
        proposal: Box<SynthesisFallbackReservationProposal>,
    },
    Waiting {
        reason: StrategyWait,
    },
}

/// Wire `plan_synthesis_fallback` (e.g., Ornith synthesis failure escalating to Luna)
/// to an explicit inference slot claim and atomic budget reservation on `ReservationLedger`.
#[allow(clippy::too_many_arguments)]
pub fn propose_synthesis_fallback_reservation(
    plan: &BestOfPlan,
    synthesis_unit: &StrategyWorkUnit,
    failure: &QualifiedSynthesisFailure,
    registry: &ModelRegistry,
    observed: &ObservedModelSlotState,
    ledger: &ReservationLedger,
    owner: PrincipalId,
    incarnation: String,
    attempt_id: AttemptId,
    account_id: AccountId,
    unit: CurrencyUnit,
    fallback_budget: MinorUnits,
    reservation_id: String,
    reservation_event_id: String,
    correlation_id: String,
    now_tick: u64,
) -> Result<SynthesisFallbackSlotDecision, ModelSelectionError> {
    let strategy_capacity = observed.to_strategy_capacity(registry)?;
    let decision = plan_synthesis_fallback(
        plan,
        synthesis_unit,
        failure,
        registry,
        &strategy_capacity,
        now_tick,
    )?;

    match decision {
        SynthesisDecision::Waiting { reason } => {
            Ok(SynthesisFallbackSlotDecision::Waiting { reason })
        }
        SynthesisDecision::DiagnosticProposal { .. } => {
            Ok(SynthesisFallbackSlotDecision::Waiting {
                reason: StrategyWait::RegistryRouteRequired,
            })
        }
        SynthesisDecision::Ready {
            unit: fallback_unit,
        } => {
            let capacity = observed.to_verified_capacity(registry, now_tick)?;
            let spec = registry
                .models
                .iter()
                .find(|m| m.id == fallback_unit.model_id)
                .ok_or_else(|| {
                    ModelSelectionError::Invalid(format!(
                        "fallback model {} missing from registry",
                        fallback_unit.model_id
                    ))
                })?;
            let spec_digest = model_config_digest(spec)?;
            let slot_claim = InferenceSlotClaim {
                project_id: plan.contract.project_id.clone(),
                root_id: plan.contract.root_id.clone(),
                task_id: plan.contract.task_id.clone(),
                attempt_id: attempt_id.clone(),
                contract_revision: plan.contract.revision,
                contract_digest: plan.original.contract_digest.clone(),
                model_id: spec.id.clone(),
                provider: spec.provider.clone(),
                provider_model: spec.provider_model.clone(),
                tier: spec.tier,
                node_id: spec.node_id.clone(),
                slots_reserved: 1,
                registry_revision: registry.revision.clone(),
                snapshot_revision: observed.snapshot_revision.clone(),
                model_config_digest: spec_digest,
            };
            let resource_claims_digest = content_digest(&slot_claim).map_err(|e| {
                ModelSelectionError::Invalid(format!("fallback slot claim digest failed: {e}"))
            })?;

            let reservation_scope = ReservationScope {
                project_id: plan.contract.project_id.clone(),
                root_id: plan.contract.root_id.clone(),
                task_id: plan.contract.task_id.clone(),
                attempt_id,
                owner,
                incarnation,
                contract_revision: plan.contract.revision,
                contract_digest: plan.original.contract_digest.clone(),
                authority_ref: plan.contract.authority_ref.clone(),
                resource_claims_digest: resource_claims_digest.clone(),
                account_id,
                unit,
            };

            let reservation_event = ReservationEvent::Reserve {
                event_id: reservation_event_id,
                reservation_id,
                scope: reservation_scope.clone(),
                correlation_id,
                amount: fallback_budget,
            };
            let next_ledger = reduce_reservation(ledger, reservation_event.clone())?;

            let mut updated_capacity = capacity;
            let in_use = updated_capacity.in_use.entry(spec.id.clone()).or_insert(0);
            *in_use = in_use.checked_add(1).ok_or_else(|| {
                ModelSelectionError::Invalid("fallback in_use slot counter overflow".into())
            })?;

            Ok(SynthesisFallbackSlotDecision::Ready {
                proposal: Box::new(SynthesisFallbackReservationProposal {
                    unit: *fallback_unit,
                    slot_claim,
                    resource_claims_digest,
                    reservation_scope,
                    reservation_event,
                    next_ledger,
                    updated_capacity,
                    proposal_only: true,
                    writer_atomicity_required: true,
                    execution_granted: false,
                }),
            })
        }
    }
}

/// Async server helper that reads the private `RegistryFile` and evaluates
/// `propose_model_slot_reservation` off the async runtime thread pool.
pub async fn select_and_propose_model_slot(
    registry_file: RegistryFile,
    task: TaskView,
    history: TaskModelAttemptHistory,
    policy: ModelEscalationPolicy,
    observed: ObservedModelSlotState,
    ledger: ReservationLedger,
    now_tick: u64,
) -> Result<Json<ModelSlotDecision>, ModelsApiError> {
    let result = tokio::task::spawn_blocking(move || {
        let registry = registry_file.read()?;
        propose_model_slot_reservation(
            &registry, &task, &history, &policy, &observed, &ledger, now_tick,
        )
    })
    .await
    .map_err(|_| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({"error":"model_selection_worker_unavailable"})),
        )
    })?;

    result.map(Json).map_err(|err| match err {
        ModelSelectionError::Registry(RegistryError::Busy) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({"error":"model_registry_busy","retry_after_s":1})),
        ),
        ModelSelectionError::Registry(RegistryError::Io(_) | RegistryError::Json(_)) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({"error":"model_registry_unavailable"})),
        ),
        other => (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(serde_json::json!({
                "error": "model_selection_rejected",
                "detail": other.to_string(),
            })),
        ),
    })
}

/// Propose usage settlement for an inference slot and budget reservation attempt.
/// Delegates to [`settle_model_slot_attempt`], enforcing authenticated closure receipts,
/// exact non-negative delta calculation, and single-release slot accounting.
pub fn propose_usage_settlement<V: UsageClosureVerifier + ?Sized>(
    ledger: &ReservationLedger,
    capacity: &CapacitySnapshot,
    slot_claim: &InferenceSlotClaim,
    reservation_id: &str,
    settlement_event_id: impl Into<String>,
    report: &UsageReconciliationReport,
    verifier: &V,
) -> Result<ModelSlotSettlementProposal, ModelSelectionError> {
    settle_model_slot_attempt(
        ledger,
        capacity,
        slot_claim,
        reservation_id,
        settlement_event_id,
        report,
        verifier,
    )
}

/// Explicit composite claim binding preserving BOTH the inference-slot capacity claim
/// (`inference_claims_digest == content_digest(&InferenceSlotClaim)`) and the Linux
/// user-systemd kernel resource permit claim
/// (`kernel_resource_claims_digest == native_resource_claims_digest(&ResourcePermitClaims)`)
/// as distinct, non-conflated SHA-256 digests.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompositeResourceAndInferenceClaims {
    pub inference_slot_claim: InferenceSlotClaim,
    pub inference_claims_digest: String,
    pub inference_reservation_id: String,
    pub kernel_permit_id: String,
    pub kernel_reservation_id: String,
    pub kernel_host_incarnation: String,
    pub kernel_resource_claims_digest: String,
    pub composite_binding_digest: String,
}

/// Explicit dual-reservation binding pairing the inference-slot [`Reservation`]
/// (whose `scope.resource_claims_digest == content_digest(&InferenceSlotClaim)`) with a
/// distinct linked kernel-resource [`Reservation`] and [`ResourcePermitClaims`]
/// (whose `scope.resource_claims_digest == native_resource_claims_digest(&ResourcePermitClaims)`),
/// satisfying `NativeExecutor::validate_bindings` without relaxing or conflating either
/// `resource_claims_digest` equality check.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkedExecutionReservations {
    pub inference_reservation: Reservation,
    pub kernel_reservation: Reservation,
    pub permit_claims: ResourcePermitClaims,
    pub composite_claims: CompositeResourceAndInferenceClaims,
    pub kernel_reservation_event: ReservationEvent,
    pub next_ledger: ReservationLedger,
}

fn system_now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(u64::MAX)
}

fn is_valid_sha256_hex(s: &str) -> bool {
    let hex = s.strip_prefix("sha256:").unwrap_or(s);
    hex.len() == 64
        && hex
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn validate_kernel_permit_claims_liveness(
    permit_claims: &ResourcePermitClaims,
    current_unix_ms: u64,
) -> Result<(), String> {
    if permit_claims.issuer_ref.trim().is_empty()
        || permit_claims.permit_id.trim().is_empty()
        || permit_claims.reservation_ref.trim().is_empty()
        || permit_claims.host_incarnation.trim().is_empty()
        || permit_claims.identity.project_id.as_str().trim().is_empty()
        || permit_claims.identity.task_id.as_str().trim().is_empty()
        || permit_claims.identity.attempt_id.as_str().trim().is_empty()
        || permit_claims.identity.node_id.as_str().trim().is_empty()
        || permit_claims.identity.lease_id.trim().is_empty()
    {
        return Err(
            "kernel permit_claims must carry non-empty issuer, permit_id, reservation_ref, host_incarnation, and identity fields"
                .into(),
        );
    }
    if permit_claims.expires_at_unix_ms == 0
        || permit_claims.lease_expires_at_unix_ms == 0
        || current_unix_ms >= permit_claims.expires_at_unix_ms
        || current_unix_ms >= permit_claims.lease_expires_at_unix_ms
    {
        return Err(format!(
            "kernel permit_claims expired or missing expiry (now_ms={current_unix_ms}, expires_at_ms={}, lease_expires_at_ms={})",
            permit_claims.expires_at_unix_ms, permit_claims.lease_expires_at_unix_ms
        ));
    }
    if permit_claims.cpu_set.is_empty()
        || permit_claims.registered_cpu_scope.is_empty()
        || !permit_claims
            .cpu_set
            .is_subset(&permit_claims.registered_cpu_scope)
        || permit_claims.memory_max_bytes == 0
        || permit_claims.max_tasks == 0
        || permit_claims.max_concurrency == 0
    {
        return Err(
            "kernel permit_claims has invalid CPU scope, memory_max_bytes, max_tasks, or max_concurrency"
                .into(),
        );
    }
    if !is_valid_sha256_hex(&permit_claims.launch_spec_digest)
        || !is_valid_sha256_hex(&permit_claims.worker_environment_digest)
        || !is_valid_sha256_hex(&permit_claims.backend_config_digest)
    {
        return Err("kernel permit_claims digests must be valid 64-char SHA-256 hex".into());
    }
    Ok(())
}

impl LinkedExecutionReservations {
    /// Validate that both the inference-slot reservation and the kernel-resource reservation
    /// are active in `ledger`, that `permit_claims` is live/unexpired against current wall-clock
    /// time, and that each reservation's `scope.resource_claims_digest` equals its respective
    /// authoritative claim digest without conflation or relaxation.
    pub fn validate_against_ledger(
        &self,
        slot_proposal: &SlotReservationProposal,
        ledger: &ReservationLedger,
    ) -> Result<(), String> {
        self.validate_against_ledger_at(slot_proposal, ledger, system_now_unix_ms())
    }

    /// Validate against `ledger` at `current_unix_ms` (clamped at or above current system time
    /// so callers cannot rewind wall-clock time to bypass permit or lease expiry).
    pub fn validate_against_ledger_at(
        &self,
        slot_proposal: &SlotReservationProposal,
        ledger: &ReservationLedger,
        current_unix_ms: u64,
    ) -> Result<(), String> {
        let effective_now_ms = current_unix_ms.max(system_now_unix_ms());
        validate_kernel_permit_claims_liveness(&self.permit_claims, effective_now_ms)?;

        let expected_inference_digest = content_digest(&slot_proposal.slot_claim)
            .map_err(|e| format!("inference slot_claim digest failed: {e}"))?;
        let expected_kernel_digest = native_resource_claims_digest(&self.permit_claims)
            .map_err(|e| format!("kernel resource_claims_digest failed: {e}"))?;
        let expected_composite_digest = content_digest(&(
            "admiralty.composite_resource_and_inference_claims.v1",
            &expected_inference_digest,
            &self.inference_reservation.id,
            &self.permit_claims.permit_id,
            &self.kernel_reservation.id,
            &self.permit_claims.host_incarnation,
            &expected_kernel_digest,
        ))
        .map_err(|e| format!("composite binding digest failed: {e}"))?;

        if self.inference_reservation.id == self.kernel_reservation.id
            || expected_inference_digest == expected_kernel_digest
            || self.composite_claims.inference_slot_claim != slot_proposal.slot_claim
            || self.composite_claims.inference_claims_digest != expected_inference_digest
            || self.composite_claims.inference_reservation_id != self.inference_reservation.id
            || self.composite_claims.kernel_permit_id != self.permit_claims.permit_id
            || self.composite_claims.kernel_reservation_id != self.kernel_reservation.id
            || self.composite_claims.kernel_host_incarnation != self.permit_claims.host_incarnation
            || self.composite_claims.kernel_resource_claims_digest != expected_kernel_digest
            || self.composite_claims.composite_binding_digest != expected_composite_digest
            || slot_proposal.resource_claims_digest != expected_inference_digest
            || self.permit_claims.reservation_ref != self.kernel_reservation.id
        {
            return Err(
                "composite inference + kernel resource claim digest or identity binding mismatch"
                    .into(),
            );
        }

        let ledger_inference = ledger
            .reservations
            .get(&self.inference_reservation.id)
            .ok_or_else(|| {
                format!(
                    "linked inference reservation {} missing from active ledger",
                    self.inference_reservation.id
                )
            })?;
        let ledger_kernel = ledger
            .reservations
            .get(&self.kernel_reservation.id)
            .ok_or_else(|| {
                format!(
                    "linked kernel reservation {} missing from active ledger",
                    self.kernel_reservation.id
                )
            })?;

        if ledger_inference != &self.inference_reservation
            || ledger_inference.revision == 0
            || ledger_inference.revision > ledger.revision
            || ledger_inference.scope != slot_proposal.reservation_scope
            || ledger_inference.scope.resource_claims_digest != expected_inference_digest
            || !ledger_inference.outstanding
            || ledger_inference.stop_requested
            || ledger_inference.original.get() == 0
            || ledger_inference.settled.get() >= ledger_inference.original.get()
        {
            return Err(
                "linked inference reservation binding or active exposure check failed".into(),
            );
        }

        if ledger_kernel != &self.kernel_reservation
            || ledger_kernel.revision == 0
            || ledger_kernel.revision > ledger.revision
            || ledger_kernel.scope.project_id != ledger_inference.scope.project_id
            || ledger_kernel.scope.root_id != ledger_inference.scope.root_id
            || ledger_kernel.scope.task_id != ledger_inference.scope.task_id
            || ledger_kernel.scope.attempt_id != ledger_inference.scope.attempt_id
            || ledger_kernel.scope.owner != ledger_inference.scope.owner
            || ledger_kernel.scope.contract_revision != ledger_inference.scope.contract_revision
            || ledger_kernel.scope.contract_digest != ledger_inference.scope.contract_digest
            || ledger_kernel.scope.authority_ref != ledger_inference.scope.authority_ref
            || ledger_kernel.scope.incarnation != self.permit_claims.host_incarnation
            || ledger_kernel.scope.resource_claims_digest != expected_kernel_digest
            || self.permit_claims.identity.project_id != ledger_inference.scope.project_id
            || self.permit_claims.identity.task_id != ledger_inference.scope.task_id
            || self.permit_claims.identity.attempt_id != ledger_inference.scope.attempt_id
            || !ledger_kernel.outstanding
            || ledger_kernel.stop_requested
            || ledger_kernel.original.get() == 0
            || ledger_kernel.settled.get() >= ledger_kernel.original.get()
        {
            return Err("linked kernel reservation binding or active exposure check failed".into());
        }

        if let Some(ref expected_node) = slot_proposal.slot_claim.node_id
            && self.permit_claims.identity.node_id.as_str() != expected_node
        {
            return Err(format!(
                "kernel permit node_id ({}) does not match inference slot node_id ({expected_node})",
                self.permit_claims.identity.node_id.as_str()
            ));
        }

        Ok(())
    }
}

/// Propose a linked kernel-resource [`Reservation`] paired with an existing inference-slot
/// [`SlotReservationProposal`] on the same [`ReservationLedger`].
///
/// The resulting [`LinkedExecutionReservations`] preserves:
/// - `inference_reservation.scope.resource_claims_digest == content_digest(&InferenceSlotClaim)`
/// - `kernel_reservation.scope.resource_claims_digest == native_resource_claims_digest(&ResourcePermitClaims)`
///   (the exact binding required by `NativeExecutor::validate_bindings` for `NativeExecutionPlan.reservation`).
pub fn propose_linked_kernel_resource_reservation(
    slot_proposal: &SlotReservationProposal,
    ledger_with_inference: &ReservationLedger,
    permit_claims: &ResourcePermitClaims,
    kernel_reservation_event_id: impl Into<String>,
    kernel_correlation_id: impl Into<String>,
    kernel_budget: MinorUnits,
) -> Result<LinkedExecutionReservations, ModelSelectionError> {
    let inference_reservation_id = match &slot_proposal.reservation_event {
        ReservationEvent::Reserve { reservation_id, .. } => reservation_id.clone(),
        _ => {
            return Err(ModelSelectionError::Invalid(
                "slot_proposal.reservation_event must be a Reserve event".into(),
            ));
        }
    };
    validate_kernel_permit_claims_liveness(permit_claims, system_now_unix_ms())
        .map_err(ModelSelectionError::Invalid)?;
    if permit_claims.reservation_ref == inference_reservation_id {
        return Err(ModelSelectionError::Invalid(
            "kernel reservation_ref must be distinct from inference_reservation_id".into(),
        ));
    }

    let inference_claims_digest = content_digest(&slot_proposal.slot_claim).map_err(|e| {
        ModelSelectionError::Invalid(format!("inference slot_claim digest failed: {e}"))
    })?;
    if slot_proposal.resource_claims_digest != inference_claims_digest {
        return Err(ModelSelectionError::Reservation(
            ReservationError::BindingMismatch,
        ));
    }
    let inference_reservation = ledger_with_inference
        .reservations
        .get(&inference_reservation_id)
        .ok_or_else(|| ReservationError::UnknownReservation(inference_reservation_id.clone()))?
        .clone();
    if inference_reservation.scope != slot_proposal.reservation_scope
        || inference_reservation.scope.resource_claims_digest != inference_claims_digest
        || !inference_reservation.outstanding
        || inference_reservation.stop_requested
    {
        return Err(ModelSelectionError::Reservation(
            ReservationError::BindingMismatch,
        ));
    }

    if permit_claims.identity.project_id != slot_proposal.slot_claim.project_id
        || permit_claims.identity.task_id != slot_proposal.slot_claim.task_id
        || permit_claims.identity.attempt_id != slot_proposal.slot_claim.attempt_id
    {
        return Err(ModelSelectionError::Reservation(
            ReservationError::BindingMismatch,
        ));
    }
    if let Some(ref expected_node) = slot_proposal.slot_claim.node_id
        && permit_claims.identity.node_id.as_str() != expected_node
    {
        return Err(ModelSelectionError::Reservation(
            ReservationError::BindingMismatch,
        ));
    }

    let kernel_resource_claims_digest =
        native_resource_claims_digest(permit_claims).map_err(|e| {
            ModelSelectionError::Invalid(format!("kernel resource_claims_digest failed: {e}"))
        })?;
    let kernel_scope = ReservationScope {
        project_id: inference_reservation.scope.project_id.clone(),
        root_id: inference_reservation.scope.root_id.clone(),
        task_id: inference_reservation.scope.task_id.clone(),
        attempt_id: inference_reservation.scope.attempt_id.clone(),
        owner: inference_reservation.scope.owner.clone(),
        incarnation: permit_claims.host_incarnation.clone(),
        contract_revision: inference_reservation.scope.contract_revision,
        contract_digest: inference_reservation.scope.contract_digest.clone(),
        authority_ref: inference_reservation.scope.authority_ref.clone(),
        resource_claims_digest: kernel_resource_claims_digest.clone(),
        account_id: inference_reservation.scope.account_id.clone(),
        unit: inference_reservation.scope.unit.clone(),
    };
    let kernel_reservation_event = ReservationEvent::Reserve {
        event_id: kernel_reservation_event_id.into(),
        reservation_id: permit_claims.reservation_ref.clone(),
        scope: kernel_scope,
        correlation_id: kernel_correlation_id.into(),
        amount: kernel_budget,
    };
    let next_ledger = reduce_reservation(ledger_with_inference, kernel_reservation_event.clone())?;
    let kernel_reservation = next_ledger
        .reservations
        .get(&permit_claims.reservation_ref)
        .ok_or_else(|| ReservationError::UnknownReservation(permit_claims.reservation_ref.clone()))?
        .clone();
    let composite_binding_digest = content_digest(&(
        "admiralty.composite_resource_and_inference_claims.v1",
        &inference_claims_digest,
        &inference_reservation.id,
        &permit_claims.permit_id,
        &kernel_reservation.id,
        &permit_claims.host_incarnation,
        &kernel_resource_claims_digest,
    ))
    .map_err(|e| ModelSelectionError::Invalid(format!("composite binding digest failed: {e}")))?;

    let composite_claims = CompositeResourceAndInferenceClaims {
        inference_slot_claim: slot_proposal.slot_claim.clone(),
        inference_claims_digest,
        inference_reservation_id: inference_reservation.id.clone(),
        kernel_permit_id: permit_claims.permit_id.clone(),
        kernel_reservation_id: kernel_reservation.id.clone(),
        kernel_host_incarnation: permit_claims.host_incarnation.clone(),
        kernel_resource_claims_digest,
        composite_binding_digest,
    };

    let linked = LinkedExecutionReservations {
        inference_reservation,
        kernel_reservation,
        permit_claims: permit_claims.clone(),
        composite_claims,
        kernel_reservation_event,
        next_ledger,
    };
    linked
        .validate_against_ledger(slot_proposal, &linked.next_ledger)
        .map_err(ModelSelectionError::Invalid)?;
    Ok(linked)
}

/// Fail-closed runtime execution admission validator binding [`ModelRegistry`],
/// [`ObservedModelSlotState`], [`SlotReservationProposal`], [`ReservationLedger`],
/// optional [`LinkedExecutionReservations`], and live [`ResourcePermitAuthority`] to
/// [`admiralty_runtime::execution::ExecutionAdapter`].
#[derive(Clone)]
pub struct ModelExecutionAdmissionGate {
    pub registry: ModelRegistry,
    pub observed_slots: ObservedModelSlotState,
    pub slot_proposal: SlotReservationProposal,
    pub ledger: ReservationLedger,
    pub current_tick: u64,
    pub current_unix_ms: Option<u64>,
    pub expected_resource_permit_ref: Option<String>,
    pub linked_reservations: Option<LinkedExecutionReservations>,
    pub permit_authority: Option<Arc<dyn ResourcePermitAuthority>>,
}

impl std::fmt::Debug for ModelExecutionAdmissionGate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ModelExecutionAdmissionGate")
            .field("registry", &self.registry)
            .field("observed_slots", &self.observed_slots)
            .field("slot_proposal", &self.slot_proposal)
            .field("ledger", &self.ledger)
            .field("current_tick", &self.current_tick)
            .field("current_unix_ms", &self.current_unix_ms)
            .field(
                "expected_resource_permit_ref",
                &self.expected_resource_permit_ref,
            )
            .field("linked_reservations", &self.linked_reservations)
            .field("has_permit_authority", &self.permit_authority.is_some())
            .finish()
    }
}

impl ModelExecutionAdmissionGate {
    pub fn new(
        registry: ModelRegistry,
        observed_slots: ObservedModelSlotState,
        slot_proposal: SlotReservationProposal,
        ledger: ReservationLedger,
        current_tick: u64,
    ) -> Self {
        Self {
            registry,
            observed_slots,
            slot_proposal,
            ledger,
            current_tick,
            current_unix_ms: None,
            expected_resource_permit_ref: None,
            linked_reservations: None,
            permit_authority: None,
        }
    }

    pub fn with_expected_resource_permit_ref(mut self, permit_ref: impl Into<String>) -> Self {
        self.expected_resource_permit_ref = Some(permit_ref.into());
        self
    }

    /// Configure the trusted current wall-clock timestamp (in Unix milliseconds) used to
    /// enforce kernel permit and node lease expiry at launch admission.
    pub fn with_current_unix_ms(mut self, current_unix_ms: u64) -> Self {
        self.current_unix_ms = Some(current_unix_ms);
        self
    }

    /// Configure the live [`ResourcePermitAuthority`] required to verify that
    /// [`LinkedExecutionReservations::permit_claims`] is currently valid and unrevoked.
    pub fn with_permit_authority(mut self, authority: Arc<dyn ResourcePermitAuthority>) -> Self {
        self.permit_authority = Some(authority);
        self
    }

    /// Configure an explicit [`LinkedExecutionReservations`] dual-authority binding so
    /// `validate_current` verifies BOTH the inference-slot reservation
    /// (`content_digest(&InferenceSlotClaim)`) and the kernel-resource reservation
    /// (`native_resource_claims_digest(&ResourcePermitClaims)`) in `self.ledger`, as well as
    /// permit/lease liveness and live [`ResourcePermitAuthority`] currency.
    pub fn with_linked_reservations(mut self, linked: LinkedExecutionReservations) -> Self {
        self.expected_resource_permit_ref = Some(linked.permit_claims.permit_id.clone());
        self.linked_reservations = Some(linked);
        self
    }

    /// Configure both [`LinkedExecutionReservations`] and its live [`ResourcePermitAuthority`].
    pub fn with_linked_reservations_and_authority(
        mut self,
        linked: LinkedExecutionReservations,
        authority: Arc<dyn ResourcePermitAuthority>,
    ) -> Self {
        self.expected_resource_permit_ref = Some(linked.permit_claims.permit_id.clone());
        self.linked_reservations = Some(linked);
        self.permit_authority = Some(authority);
        self
    }

    fn validate_registry_and_slot_capacity(
        &self,
        request: &ExecutionRequest<'_>,
    ) -> Result<(), String> {
        self.registry
            .validate()
            .map_err(|e| format!("invalid model registry: {e}"))?;
        if self.slot_proposal.slot_claim.registry_revision != self.registry.revision {
            return Err(format!(
                "slot proposal registry_revision ({}) does not match current registry ({})",
                self.slot_proposal.slot_claim.registry_revision, self.registry.revision
            ));
        }
        let verified_capacity = self
            .observed_slots
            .to_verified_capacity(&self.registry, self.current_tick)
            .map_err(|e| e.to_string())?;
        let spec = self
            .registry
            .models
            .iter()
            .find(|m| m.id == self.slot_proposal.selected_model_id)
            .ok_or_else(|| {
                format!(
                    "model {} not found in current registry",
                    self.slot_proposal.selected_model_id
                )
            })?;
        if !spec.enabled {
            return Err(format!("model {} is disabled in current registry", spec.id));
        }
        let spec_digest = model_config_digest(spec).map_err(|e| e.to_string())?;
        if spec_digest != self.slot_proposal.model_config_digest() {
            return Err(format!(
                "model config digest drift for {}: expected {}, got {}",
                spec.id,
                self.slot_proposal.model_config_digest(),
                spec_digest
            ));
        }
        let expected_provider = provider_snake_case(&spec.provider);
        let identity = request.command.identity();
        if identity.provider != expected_provider || spec.provider != self.slot_proposal.provider {
            return Err(format!(
                "provider mismatch: command={}, proposal={:?}, spec={expected_provider}",
                identity.provider, self.slot_proposal.provider
            ));
        }
        if identity.model != spec.id
            || identity.model != self.slot_proposal.selected_model_id
            || identity.model != self.slot_proposal.slot_claim.model_id
        {
            return Err(format!(
                "model identity mismatch: command={}, spec={}, slot_claim={}",
                identity.model, spec.id, self.slot_proposal.slot_claim.model_id
            ));
        }
        let Some(in_use_before) = verified_capacity.in_use.get(&spec.id).copied() else {
            return Err(format!("model {} has no verified slot capacity", spec.id));
        };
        let slots_reserved = self.slot_proposal.slot_claim.slots_reserved;
        if slots_reserved == 0
            || in_use_before >= spec.max_concurrency
            || in_use_before.saturating_add(slots_reserved) > spec.max_concurrency
        {
            return Err(format!(
                "insufficient slot capacity for {}: in_use={in_use_before}, max={}",
                spec.id, spec.max_concurrency
            ));
        }
        Ok(())
    }
}

impl ExecutionAdmissionValidator for ModelExecutionAdmissionGate {
    fn validate_current(&self, request: &ExecutionRequest<'_>) -> Result<(), String> {
        self.validate_registry_and_slot_capacity(request)?;

        let identity = request.command.identity();
        let claim = &self.slot_proposal.slot_claim;
        let expected_claims_digest =
            content_digest(claim).map_err(|e| format!("slot_claim digest failed: {e}"))?;
        if claim.project_id != identity.project_id
            || claim.root_id != identity.root_id
            || claim.task_id != identity.task_id
            || claim.attempt_id != identity.attempt_id
            || claim.contract_digest != identity.contract_digest
            || self.slot_proposal.resource_claims_digest != expected_claims_digest
        {
            return Err("slot proposal identity or claims digest mismatch".into());
        }
        if let Some(ref expected_node) = claim.node_id
            && request.workspace.node_id.as_str() != expected_node
        {
            return Err(format!(
                "workspace node_id ({}) does not match model node_id ({expected_node})",
                request.workspace.node_id.as_str()
            ));
        }
        if request.workspace.project_id != identity.project_id
            || request.workspace.root_id != identity.root_id
            || request.workspace.workspace != identity.workspace
            || request.command.launch_spec().cwd != request.workspace.workspace
        {
            return Err("workspace identity or canonical path mismatch".into());
        }
        if identity.resource_permit_ref.trim().is_empty() {
            return Err("resource_permit_ref must not be empty".into());
        }
        if let Some(ref expected_permit) = self.expected_resource_permit_ref
            && &identity.resource_permit_ref != expected_permit
        {
            return Err("resource_permit_ref does not match expected permit".into());
        }

        if let Some(ref linked) = self.linked_reservations {
            let effective_now_ms = self.current_unix_ms.unwrap_or(0).max(system_now_unix_ms());
            linked.validate_against_ledger_at(
                &self.slot_proposal,
                &self.ledger,
                effective_now_ms,
            )?;
            let authority = self.permit_authority.as_ref().ok_or_else(|| {
                "linked kernel resource reservation requires a live ResourcePermitAuthority for current permit verification"
                    .to_owned()
            })?;
            let _verified_permit = VerifiedResourcePermit::verify_current(
                linked.permit_claims.clone(),
                Arc::clone(authority),
            )
            .map_err(|e| format!("kernel resource permit verification failed: {e}"))?;
            if identity.resource_permit_ref != linked.permit_claims.permit_id
                || request.workspace.node_id.as_str()
                    != linked.permit_claims.identity.node_id.as_str()
            {
                return Err("execution request permit_ref or workspace node_id does not match linked kernel permit_claims".into());
            }
            if request.reservation != &linked.kernel_reservation
                && request.reservation != &linked.inference_reservation
            {
                return Err(
                    "execution request reservation does not match linked kernel or inference reservation"
                        .into(),
                );
            }
            let ledger_req = self
                .ledger
                .reservations
                .get(&request.reservation.id)
                .ok_or_else(|| {
                    format!(
                        "request reservation {} missing from active ledger",
                        request.reservation.id
                    )
                })?;
            if ledger_req != request.reservation
                || !ledger_req.outstanding
                || ledger_req.stop_requested
                || ledger_req.original.get() == 0
                || ledger_req.settled.get() >= ledger_req.original.get()
            {
                return Err(
                    "request reservation is not active and un-stopped in current ledger".into(),
                );
            }
            return Ok(());
        }

        let ledger_res = self
            .ledger
            .reservations
            .get(&request.reservation.id)
            .ok_or_else(|| {
                format!(
                    "reservation {} missing from active ledger",
                    request.reservation.id
                )
            })?;
        if ledger_res != request.reservation
            || ledger_res.revision == 0
            || ledger_res.revision > self.ledger.revision
            || ledger_res.scope != self.slot_proposal.reservation_scope
            || ledger_res.scope.resource_claims_digest != expected_claims_digest
            || !ledger_res.outstanding
            || ledger_res.stop_requested
            || ledger_res.original.get() == 0
            || ledger_res.settled.get() >= ledger_res.original.get()
        {
            return Err("reservation ledger binding or active exposure check failed".into());
        }
        Ok(())
    }
}

/// Declared post-run usage observation supplied to [`settle_runtime_execution_evidence`].
///
/// This type derives `Deserialize` and represents a caller-declared observation only;
/// it NEVER confers settlement or slot-release authority on its own. Releasing reserved
/// budget or inference slot capacity requires an independent [`PostRunClosureVerifier`]
/// backed by a non-deserializable [`AuthenticatedPostRunClosureReceipt`] bound to the
/// run, reservation, attempt, model/provider, and both inference and kernel claim digests.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ObservedPostRunUsage {
    Measured {
        cumulative_amount: MinorUnits,
        disposition: UsageDisposition,
        usage_complete: Option<bool>,
        effects_reconciled: Option<bool>,
        resource_claims_reconciled: Option<bool>,
        evidence_ref: String,
    },
    Unknown {
        reason: String,
        evidence_ref: String,
    },
    Unpriced {
        reason: String,
        evidence_ref: String,
    },
}

/// Non-deserializable, independently authenticated post-run closure receipt.
///
/// Binds the actual runtime execution (`run_id`, `provider`, `model_id`),
/// inference-slot reservation (`reservation_id`, `expected_revision`, `prior_settled_amount`),
/// kernel resource permit (`kernel_reservation_id`, `kernel_permit_id`),
/// task attempt (`attempt_id`), and BOTH authoritative claim digests
/// (`inference_claims_digest == content_digest(&InferenceSlotClaim)` and
/// `kernel_resource_claims_digest == native_resource_claims_digest(&ResourcePermitClaims)`),
/// together with `composite_binding_digest` and authenticated metering/reconciliation flags.
///
/// Deserializable [`ObservedPostRunUsage`] payloads can NEVER mint this receipt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthenticatedPostRunClosureReceipt {
    pub run_id: String,
    pub settlement_event_id: String,
    pub reservation_id: String,
    pub kernel_reservation_id: String,
    pub kernel_permit_id: String,
    pub attempt_id: AttemptId,
    pub model_id: String,
    pub provider: String,
    pub expected_revision: u64,
    pub prior_settled_amount: MinorUnits,
    pub inference_scope_digest: String,
    pub inference_claims_digest: String,
    pub kernel_resource_claims_digest: String,
    pub composite_binding_digest: String,
    pub measured_amount: Option<MinorUnits>,
    pub disposition: UsageDisposition,
    pub usage_complete: Option<bool>,
    pub effects_reconciled: Option<bool>,
    pub resource_claims_reconciled: Option<bool>,
    pub evidence_ref: String,
}

impl AuthenticatedPostRunClosureReceipt {
    /// Construct a non-deserializable [`AuthenticatedPostRunClosureReceipt`] from an
    /// independent metering/closure authority bound to `evidence`, `slot_proposal`,
    /// `linked`, and `existing_inference`.
    #[allow(clippy::too_many_arguments)]
    pub fn for_post_run_evidence(
        evidence: &RuntimeEvidence,
        slot_proposal: &SlotReservationProposal,
        linked: &LinkedExecutionReservations,
        existing_inference: &Reservation,
        settlement_event_id: impl Into<String>,
        measured_amount: MinorUnits,
        disposition: UsageDisposition,
        usage_complete: Option<bool>,
        effects_reconciled: Option<bool>,
        resource_claims_reconciled: Option<bool>,
        evidence_ref: impl Into<String>,
    ) -> Result<Self, ModelSelectionError> {
        let bindings = verify_post_run_dual_bindings(
            evidence.identity(),
            slot_proposal,
            linked,
            existing_inference,
            &linked.next_ledger,
        )?;
        Ok(Self {
            run_id: evidence.identity().run_id.clone(),
            settlement_event_id: settlement_event_id.into(),
            reservation_id: existing_inference.id.clone(),
            kernel_reservation_id: linked.kernel_reservation.id.clone(),
            kernel_permit_id: linked.permit_claims.permit_id.clone(),
            attempt_id: evidence.identity().attempt_id.clone(),
            model_id: evidence.identity().model.clone(),
            provider: evidence.identity().provider.clone(),
            expected_revision: existing_inference.revision,
            prior_settled_amount: existing_inference.settled.clone(),
            inference_scope_digest: bindings.inference_scope_digest,
            inference_claims_digest: bindings.inference_claims_digest,
            kernel_resource_claims_digest: bindings.kernel_resource_claims_digest,
            composite_binding_digest: bindings.composite_binding_digest,
            measured_amount: Some(measured_amount),
            disposition,
            usage_complete,
            effects_reconciled,
            resource_claims_reconciled,
            evidence_ref: evidence_ref.into(),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct VerifiedPostRunDualBindings {
    inference_scope_digest: String,
    inference_claims_digest: String,
    kernel_resource_claims_digest: String,
    composite_binding_digest: String,
}

fn verify_post_run_dual_bindings(
    identity: &ExecutionIdentity,
    slot_proposal: &SlotReservationProposal,
    linked: &LinkedExecutionReservations,
    existing_inference: &Reservation,
    ledger: &ReservationLedger,
) -> Result<VerifiedPostRunDualBindings, ModelSelectionError> {
    let claim = &slot_proposal.slot_claim;
    let expected_provider = provider_snake_case(&slot_proposal.provider);
    let expected_scope_digest = content_digest(&existing_inference.scope)
        .map_err(|e| ModelSelectionError::Invalid(format!("scope digest failed: {e}")))?;
    let expected_inference_digest = content_digest(claim)
        .map_err(|e| ModelSelectionError::Invalid(format!("slot_claim digest failed: {e}")))?;
    let expected_kernel_digest = native_resource_claims_digest(&linked.permit_claims)
        .map_err(|e| ModelSelectionError::Invalid(format!("kernel claims digest failed: {e}")))?;
    let expected_composite_digest = content_digest(&(
        "admiralty.composite_resource_and_inference_claims.v1",
        &expected_inference_digest,
        &linked.inference_reservation.id,
        &linked.permit_claims.permit_id,
        &linked.kernel_reservation.id,
        &linked.permit_claims.host_incarnation,
        &expected_kernel_digest,
    ))
    .map_err(|e| ModelSelectionError::Invalid(format!("composite digest failed: {e}")))?;

    let Some(ledger_kernel) = ledger.reservations.get(&linked.kernel_reservation.id) else {
        return Err(ModelSelectionError::Reservation(
            ReservationError::UnknownReservation(linked.kernel_reservation.id.clone()),
        ));
    };

    if identity.project_id != existing_inference.scope.project_id
        || identity.project_id != claim.project_id
        || identity.root_id != existing_inference.scope.root_id
        || identity.root_id != claim.root_id
        || identity.task_id != existing_inference.scope.task_id
        || identity.task_id != claim.task_id
        || identity.attempt_id != existing_inference.scope.attempt_id
        || identity.attempt_id != claim.attempt_id
        || identity.contract_digest != existing_inference.scope.contract_digest
        || identity.contract_digest != claim.contract_digest
        || identity.model != slot_proposal.selected_model_id
        || identity.model != claim.model_id
        || identity.provider != expected_provider
        || identity.run_id.trim().is_empty()
        || identity.resource_permit_ref.trim().is_empty()
        || identity.resource_permit_ref != linked.permit_claims.permit_id
        || existing_inference.id != linked.inference_reservation.id
        || existing_inference.id == linked.kernel_reservation.id
        || expected_inference_digest == expected_kernel_digest
        || existing_inference.scope != slot_proposal.reservation_scope
        || existing_inference.scope.resource_claims_digest != expected_inference_digest
        || slot_proposal.resource_claims_digest != expected_inference_digest
        || linked.composite_claims.inference_slot_claim != *claim
        || linked.composite_claims.inference_claims_digest != expected_inference_digest
        || linked.composite_claims.inference_reservation_id != existing_inference.id
        || linked.composite_claims.kernel_permit_id != linked.permit_claims.permit_id
        || linked.composite_claims.kernel_reservation_id != linked.kernel_reservation.id
        || linked.composite_claims.kernel_host_incarnation != linked.permit_claims.host_incarnation
        || linked.composite_claims.kernel_resource_claims_digest != expected_kernel_digest
        || linked.composite_claims.composite_binding_digest != expected_composite_digest
        || linked.permit_claims.reservation_ref != linked.kernel_reservation.id
        || ledger_kernel.scope != linked.kernel_reservation.scope
        || ledger_kernel.scope.project_id != existing_inference.scope.project_id
        || ledger_kernel.scope.root_id != existing_inference.scope.root_id
        || ledger_kernel.scope.task_id != existing_inference.scope.task_id
        || ledger_kernel.scope.attempt_id != existing_inference.scope.attempt_id
        || ledger_kernel.scope.owner != existing_inference.scope.owner
        || ledger_kernel.scope.contract_revision != existing_inference.scope.contract_revision
        || ledger_kernel.scope.contract_digest != existing_inference.scope.contract_digest
        || ledger_kernel.scope.authority_ref != existing_inference.scope.authority_ref
        || ledger_kernel.scope.incarnation != linked.permit_claims.host_incarnation
        || ledger_kernel.scope.resource_claims_digest != expected_kernel_digest
    {
        return Err(ModelSelectionError::Reservation(
            ReservationError::BindingMismatch,
        ));
    }

    if let Some(ref expected_node) = claim.node_id
        && linked.permit_claims.identity.node_id.as_str() != expected_node
    {
        return Err(ModelSelectionError::Reservation(
            ReservationError::BindingMismatch,
        ));
    }

    Ok(VerifiedPostRunDualBindings {
        inference_scope_digest: expected_scope_digest,
        inference_claims_digest: expected_inference_digest,
        kernel_resource_claims_digest: expected_kernel_digest,
        composite_binding_digest: expected_composite_digest,
    })
}

fn build_untrusted_report_from_observed_usage(
    outcome: &ExecutionOutcome,
    slot_proposal: &SlotReservationProposal,
    reservation_id: &str,
    bindings: &VerifiedPostRunDualBindings,
    observed_usage: &ObservedPostRunUsage,
) -> Result<UsageReconciliationReport, ModelSelectionError> {
    let (
        measured_amount,
        disposition,
        usage_complete,
        effects_reconciled,
        resource_claims_reconciled,
        evidence_ref,
    ) = match (outcome, observed_usage) {
        (
            ExecutionOutcome::Unknown { .. },
            ObservedPostRunUsage::Measured {
                disposition: UsageDisposition::ConfirmedNoUsage,
                ..
            },
        ) => {
            return Err(ModelSelectionError::Reservation(
                ReservationError::InvalidSettlement,
            ));
        }
        (
            ExecutionOutcome::Unknown { .. },
            ObservedPostRunUsage::Measured {
                cumulative_amount,
                evidence_ref,
                ..
            },
        ) => {
            if cumulative_amount.get() == 0 {
                (
                    None,
                    UsageDisposition::IncompleteOrUnknown,
                    Some(false),
                    Some(false),
                    Some(false),
                    evidence_ref.clone(),
                )
            } else {
                (
                    Some(cumulative_amount.clone()),
                    UsageDisposition::IncompleteOrUnknown,
                    Some(false),
                    Some(false),
                    Some(false),
                    evidence_ref.clone(),
                )
            }
        }
        (
            _,
            ObservedPostRunUsage::Unknown { evidence_ref, .. }
            | ObservedPostRunUsage::Unpriced { evidence_ref, .. },
        ) => (
            None,
            UsageDisposition::IncompleteOrUnknown,
            Some(false),
            Some(false),
            Some(false),
            evidence_ref.clone(),
        ),
        (
            ExecutionOutcome::CandidateSuccess { .. } | ExecutionOutcome::Failed { .. },
            ObservedPostRunUsage::Measured {
                cumulative_amount,
                disposition,
                usage_complete,
                effects_reconciled,
                resource_claims_reconciled,
                evidence_ref,
            },
        ) => (
            Some(cumulative_amount.clone()),
            *disposition,
            *usage_complete,
            *effects_reconciled,
            *resource_claims_reconciled,
            evidence_ref.clone(),
        ),
    };

    Ok(UsageReconciliationReport {
        reservation_id: reservation_id.to_owned(),
        attempt_id: slot_proposal.slot_claim.attempt_id.clone(),
        model_id: slot_proposal.slot_claim.model_id.clone(),
        measured_amount,
        disposition,
        usage_complete,
        effects_reconciled,
        resource_claims_reconciled,
        scope_digest: bindings.inference_scope_digest.clone(),
        resource_claims_digest: bindings.inference_claims_digest.clone(),
        evidence_ref,
    })
}

/// Authority adapter separating caller-declared [`ObservedPostRunUsage`] (`Deserialize`)
/// from independently authenticated closure/metering/resource reconciliation authority.
pub trait PostRunClosureVerifier {
    #[allow(clippy::too_many_arguments)]
    fn verify_post_run_closure(
        &self,
        evidence: &RuntimeEvidence,
        slot_proposal: &SlotReservationProposal,
        linked: &LinkedExecutionReservations,
        existing_inference: &Reservation,
        ledger: &ReservationLedger,
        reservation_id: &str,
        settlement_event_id: &str,
        observed_usage: &ObservedPostRunUsage,
    ) -> Result<(UsageReconciliationReport, Box<dyn UsageClosureVerifier>), ModelSelectionError>;
}

/// Conservative default post-run verifier used until a live production metering and
/// kernel-closure authority boundary is wired.
///
/// Never mints an [`AuthenticatedClosureReceipt`]: even if a caller supplies a
/// `CandidateSuccess` or `Failed` process together with `ConfirmedNoUsage` or `MinorUnits(0)`
/// and all `true` reconciliation booleans in [`ObservedPostRunUsage`], the reservation and
/// inference slot remain conservatively held (`outstanding == true`, `slot_released == false`).
#[derive(Clone, Copy, Debug, Default)]
pub struct UnauthenticatedPostRunUsageVerifier;

impl PostRunClosureVerifier for UnauthenticatedPostRunUsageVerifier {
    fn verify_post_run_closure(
        &self,
        evidence: &RuntimeEvidence,
        slot_proposal: &SlotReservationProposal,
        linked: &LinkedExecutionReservations,
        existing_inference: &Reservation,
        ledger: &ReservationLedger,
        reservation_id: &str,
        _settlement_event_id: &str,
        observed_usage: &ObservedPostRunUsage,
    ) -> Result<(UsageReconciliationReport, Box<dyn UsageClosureVerifier>), ModelSelectionError>
    {
        let bindings = verify_post_run_dual_bindings(
            evidence.identity(),
            slot_proposal,
            linked,
            existing_inference,
            ledger,
        )?;
        let report = build_untrusted_report_from_observed_usage(
            evidence.outcome(),
            slot_proposal,
            reservation_id,
            &bindings,
            observed_usage,
        )?;
        Ok((report, Box::new(UntrustedProposalUsageAdapter)))
    }
}

/// Concrete trusted [`PostRunClosureVerifier`] backed by non-deserializable
/// [`AuthenticatedPostRunClosureReceipt`] records.
///
/// - Requires an explicitly registered receipt matching `run_id`, `settlement_event_id`,
///   `reservation_id`, `kernel_reservation_id`, `kernel_permit_id`, `attempt_id`,
///   `model_id`, `provider`, `inference_scope_digest`, `inference_claims_digest`,
///   `kernel_resource_claims_digest`, and `composite_binding_digest`.
/// - Rejects any `ObservedPostRunUsage` that contradicts a registered receipt.
/// - When no receipt is registered for `(reservation_id, settlement_event_id)`,
///   `Unknown` / `Unpriced` observations remain conservatively held, and any
///   unauthenticated `ObservedPostRunUsage::Measured` claim is rejected so forged
///   caller booleans can never release budget or slot capacity.
#[derive(Clone, Debug, Default)]
pub struct AuthenticatedPostRunUsageVerifier {
    receipts: BTreeMap<(String, String), AuthenticatedPostRunClosureReceipt>,
}

impl AuthenticatedPostRunUsageVerifier {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_receipt(mut self, receipt: AuthenticatedPostRunClosureReceipt) -> Self {
        self.insert_receipt(receipt);
        self
    }

    pub fn insert_receipt(&mut self, receipt: AuthenticatedPostRunClosureReceipt) {
        self.receipts.insert(
            (
                receipt.reservation_id.clone(),
                receipt.settlement_event_id.clone(),
            ),
            receipt,
        );
    }
}

impl PostRunClosureVerifier for AuthenticatedPostRunUsageVerifier {
    fn verify_post_run_closure(
        &self,
        evidence: &RuntimeEvidence,
        slot_proposal: &SlotReservationProposal,
        linked: &LinkedExecutionReservations,
        existing_inference: &Reservation,
        ledger: &ReservationLedger,
        reservation_id: &str,
        settlement_event_id: &str,
        observed_usage: &ObservedPostRunUsage,
    ) -> Result<(UsageReconciliationReport, Box<dyn UsageClosureVerifier>), ModelSelectionError>
    {
        let bindings = verify_post_run_dual_bindings(
            evidence.identity(),
            slot_proposal,
            linked,
            existing_inference,
            ledger,
        )?;
        let report = build_untrusted_report_from_observed_usage(
            evidence.outcome(),
            slot_proposal,
            reservation_id,
            &bindings,
            observed_usage,
        )?;

        let Some(receipt) = self
            .receipts
            .get(&(reservation_id.to_owned(), settlement_event_id.to_owned()))
        else {
            return match observed_usage {
                ObservedPostRunUsage::Unknown { .. } | ObservedPostRunUsage::Unpriced { .. } => {
                    Ok((report, Box::new(UntrustedProposalUsageAdapter)))
                }
                ObservedPostRunUsage::Measured { .. } => Err(ModelSelectionError::Reservation(
                    ReservationError::InvalidSettlement,
                )),
            };
        };

        let identity = evidence.identity();
        if receipt.run_id != identity.run_id
            || receipt.settlement_event_id != settlement_event_id
            || receipt.reservation_id != reservation_id
            || receipt.reservation_id != existing_inference.id
            || receipt.kernel_reservation_id != linked.kernel_reservation.id
            || receipt.kernel_permit_id != linked.permit_claims.permit_id
            || receipt.kernel_permit_id != identity.resource_permit_ref
            || receipt.attempt_id != identity.attempt_id
            || receipt.model_id != identity.model
            || receipt.provider != identity.provider
            || receipt.inference_scope_digest != bindings.inference_scope_digest
            || receipt.inference_claims_digest != bindings.inference_claims_digest
            || receipt.kernel_resource_claims_digest != bindings.kernel_resource_claims_digest
            || receipt.composite_binding_digest != bindings.composite_binding_digest
        {
            return Err(ModelSelectionError::Reservation(
                ReservationError::BindingMismatch,
            ));
        }

        if matches!(evidence.outcome(), ExecutionOutcome::Unknown { .. })
            && (receipt.disposition != UsageDisposition::IncompleteOrUnknown
                || receipt.usage_complete == Some(true)
                || receipt.effects_reconciled == Some(true)
                || receipt.resource_claims_reconciled == Some(true))
        {
            return Err(ModelSelectionError::Reservation(
                ReservationError::InvalidSettlement,
            ));
        }

        if report.measured_amount != receipt.measured_amount
            || report.disposition != receipt.disposition
            || report.usage_complete != receipt.usage_complete
            || report.effects_reconciled != receipt.effects_reconciled
            || report.resource_claims_reconciled != receipt.resource_claims_reconciled
            || report.evidence_ref != receipt.evidence_ref
        {
            return Err(ModelSelectionError::Reservation(
                ReservationError::InvalidSettlement,
            ));
        }

        let closure_receipt = AuthenticatedClosureReceipt {
            settlement_event_id: receipt.settlement_event_id.clone(),
            reservation_id: receipt.reservation_id.clone(),
            attempt_id: receipt.attempt_id.clone(),
            model_id: receipt.model_id.clone(),
            expected_revision: receipt.expected_revision,
            prior_settled_amount: receipt.prior_settled_amount.clone(),
            measured_amount: receipt.measured_amount.clone(),
            disposition: receipt.disposition,
            usage_complete: receipt.usage_complete,
            effects_reconciled: receipt.effects_reconciled,
            resource_claims_reconciled: receipt.resource_claims_reconciled,
            scope_digest: receipt.inference_scope_digest.clone(),
            resource_claims_digest: receipt.inference_claims_digest.clone(),
            evidence_ref: receipt.evidence_ref.clone(),
        };
        Ok((
            report,
            Box::new(AuthenticatedUsageVerifier::new().with_receipt(closure_receipt)),
        ))
    }
}

/// Result of post-run runtime execution accounting via [`settle_runtime_execution_evidence`].
///
/// `committed_ledger` and `committed_capacity` represent pure in-memory reducer transitions
/// (`in_memory_reducer_only == true`, `durable_store_committed == false`). They do NOT claim
/// durable `Store` atomic admission or native user-systemd execution qualification
/// (`native_execution_qualified == false`).
#[derive(Clone, Debug)]
pub struct RuntimeExecutionAccountingResult {
    pub run_id: String,
    pub reservation_id: String,
    pub attempt_id: AttemptId,
    pub model_id: String,
    pub provider: String,
    pub outcome: ExecutionOutcome,
    pub settlement_proposal: ModelSlotSettlementProposal,
    pub committed_ledger: ReservationLedger,
    pub committed_capacity: CapacitySnapshot,
    pub in_memory_reducer_only: bool,
    pub durable_store_committed: bool,
    pub native_execution_qualified: bool,
}

/// Settle completed [`RuntimeEvidence`] from [`ExecutionAdapter::finish`] against the
/// admitted [`SlotReservationProposal`], [`LinkedExecutionReservations`], [`ReservationLedger`],
/// and [`CapacitySnapshot`] through an explicit [`PostRunClosureVerifier`].
///
/// - Keeps declared [`ObservedPostRunUsage`] (`Deserialize`) and authenticated settlement
///   authority ([`PostRunClosureVerifier`] / [`AuthenticatedPostRunClosureReceipt`]) separate;
///   never internally mints authenticated receipts from deserialized reports.
/// - Verifies `ExecutionIdentity`, `inference_claims_digest == content_digest(&InferenceSlotClaim)`,
///   and `kernel_resource_claims_digest == native_resource_claims_digest(&ResourcePermitClaims)`.
/// - Under [`UnauthenticatedPostRunUsageVerifier`] (or missing/unknown evidence), retains
///   liability and slot capacity conservatively (`outstanding == true`, `slot_released == false`).
/// - Returns pure in-memory reducer state (`in_memory_reducer_only: true`,
///   `durable_store_committed: false`) and preserves `native_execution_qualified: false`
///   (`MANAGED_EXECUTION_QUALIFIED == false`).
#[allow(clippy::too_many_arguments)]
pub fn settle_runtime_execution_evidence<V: PostRunClosureVerifier + ?Sized>(
    evidence: &RuntimeEvidence,
    slot_proposal: &SlotReservationProposal,
    linked: &LinkedExecutionReservations,
    ledger: &ReservationLedger,
    capacity: &CapacitySnapshot,
    reservation_id: &str,
    settlement_event_id: impl Into<String>,
    observed_usage: &ObservedPostRunUsage,
    verifier: &V,
) -> Result<RuntimeExecutionAccountingResult, ModelSelectionError> {
    let existing = ledger
        .reservations
        .get(reservation_id)
        .ok_or_else(|| ReservationError::UnknownReservation(reservation_id.to_owned()))?;

    let event_id = settlement_event_id.into();
    let (report, usage_verifier) = verifier.verify_post_run_closure(
        evidence,
        slot_proposal,
        linked,
        existing,
        ledger,
        reservation_id,
        &event_id,
        observed_usage,
    )?;
    let settlement_proposal = propose_usage_settlement(
        ledger,
        capacity,
        &slot_proposal.slot_claim,
        reservation_id,
        event_id,
        &report,
        usage_verifier.as_ref(),
    )?;
    let committed_ledger = match &settlement_proposal.settlement_event {
        Some(event) => reduce_reservation(ledger, event.clone())?,
        None => ledger.clone(),
    };
    debug_assert_eq!(committed_ledger, settlement_proposal.proposed_ledger);

    Ok(RuntimeExecutionAccountingResult {
        run_id: evidence.identity().run_id.clone(),
        reservation_id: existing.id.clone(),
        attempt_id: evidence.identity().attempt_id.clone(),
        model_id: evidence.identity().model.clone(),
        provider: evidence.identity().provider.clone(),
        outcome: evidence.outcome().clone(),
        committed_capacity: settlement_proposal.proposed_capacity.clone(),
        committed_ledger,
        settlement_proposal,
        in_memory_reducer_only: true,
        durable_store_committed: false,
        native_execution_qualified: MANAGED_EXECUTION_QUALIFIED,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use admiralty_core::{AcceptanceCriterion, CheckSpec, TaskLifecycleView};
    use admiralty_runtime::reservations::ScopeLimits;
    use admiralty_runtime::strategies::{CandidateRef, SynthesisFallback};

    fn ornith_luna_registry() -> ModelRegistry {
        let mut reg: ModelRegistry =
            serde_json::from_str(include_str!("../../../configs/examples/models.json"))
                .expect("valid example models.json");
        reg.revision = "1".into();
        reg.validate().expect("registry validates");
        reg
    }

    fn sample_contract(max_attempts: u16) -> TaskContract {
        TaskContract {
            schema_version: 1,
            project_id: ProjectId::new("project-alpha").expect("valid project_id"),
            root_id: RootId::new("root-main").expect("valid root_id"),
            task_id: TaskId::new("task-gate4").expect("valid task_id"),
            revision: 1,
            title: "Wire own-model selection and escalation".into(),
            objective: "Connect Ornith->Luna fallback and slot reservation proposals".into(),
            non_goals: vec!["No direct launch".into()],
            owned_paths: vec!["crates/admiralty-server/src/model_selection.rs".into()],
            forbidden_paths: vec!["crates/admiralty-core/**".into()],
            read_first: vec!["docs/plans/admiralty-v2/REMAINING_AUDIT_2026-10-18.md".into()],
            dependencies: vec![],
            criteria: vec![AcceptanceCriterion {
                id: "bounded-fallback".into(),
                text: "Ornith retries within tier cap then escalates to Luna with slot+budget reservation".into(),
                check_ids: vec!["unit-test".into()],
            }],
            checks: vec![CheckSpec {
                id: "unit-test".into(),
                program: "cargo".into(),
                args: vec!["test".into()],
                cwd: ".".into(),
                timeout_secs: 60,
            }],
            authority_ref: "authority-gate4-v1".into(),
            max_attempts,
            simulated: true,
        }
    }

    fn ready_task(max_attempts: u16) -> TaskView {
        TaskView {
            contract: sample_contract(max_attempts),
            state: SchedulingState::Ready,
            attempt_id: None,
            owner: None,
            candidate_ref: None,
            lifecycle: None,
        }
    }

    fn observed_slots(
        registry: &ModelRegistry,
        ornith_in_use: Option<u16>,
        luna_in_use: Option<u16>,
    ) -> ObservedModelSlotState {
        let mut digests = BTreeMap::new();
        for spec in &registry.models {
            digests.insert(
                spec.id.clone(),
                model_config_digest(spec).expect("model digest"),
            );
        }
        ObservedModelSlotState {
            registry_revision: registry.revision.clone(),
            snapshot_revision: "obs-snap-1".into(),
            observed_tick: 100,
            valid_through_tick: 120,
            in_use: BTreeMap::from([
                ("ornith".into(), ornith_in_use),
                ("gpt-6-luna".into(), luna_in_use),
            ]),
            unavailable: BTreeSet::new(),
            observed_model_digests: digests,
        }
    }

    fn funded_ledger(limit: u64) -> ReservationLedger {
        let account_id = AccountId::new("acct-inference").expect("account_id");
        let unit = CurrencyUnit::new("USD", 4).expect("unit");
        reduce_reservation(
            &ReservationLedger::new(),
            ReservationEvent::SetLimits {
                event_id: "evt-limits-1".into(),
                account_id,
                limits: ScopeLimits {
                    unit,
                    account: Some(MinorUnits::new(limit)),
                    project: Some(MinorUnits::new(limit)),
                    root: Some(MinorUnits::new(limit)),
                },
            },
        )
        .expect("funded ledger")
    }

    fn base_policy(attempt_num: usize, allow_escalation: bool) -> ModelEscalationPolicy {
        ModelEscalationPolicy {
            required_capabilities: BTreeSet::from(["coding".into(), "tool_calls".into()]),
            pinned_model: None,
            allow_escalation,
            allow_capacity_fallback: false,
            account_id: AccountId::new("acct-inference").expect("account_id"),
            unit: CurrencyUnit::new("USD", 4).expect("unit"),
            model_attempt_budgets: BTreeMap::from([
                ("ornith".into(), MinorUnits::new(10)),
                ("gpt-6-luna".into(), MinorUnits::new(250)),
            ]),
            owner: PrincipalId::new("worker-1").expect("owner"),
            incarnation: "inc-1".into(),
            next_attempt_id: AttemptId::new(format!("attempt-{attempt_num}")).expect("attempt_id"),
            reservation_id: format!("res-{attempt_num}"),
            reservation_event_id: format!("evt-res-{attempt_num}"),
            correlation_id: format!("corr-{attempt_num}"),
        }
    }

    fn diagnostic_ref(tag: char) -> ArtifactRef {
        ArtifactRef {
            sha256: format!("sha256:{}", tag.to_string().repeat(64)),
        }
    }

    fn sha256_tag(tag: char) -> String {
        format!("sha256:{}", tag.to_string().repeat(64))
    }

    fn build_authenticated_settlement(
        ledger: &ReservationLedger,
        slot_claim: &InferenceSlotClaim,
        reservation_id: &str,
        settlement_event_id: &str,
        amount: MinorUnits,
        disposition: UsageDisposition,
        evidence_ref: &str,
    ) -> (UsageReconciliationReport, AuthenticatedUsageVerifier) {
        let existing = ledger
            .reservations
            .get(reservation_id)
            .expect("existing reservation");
        let scope_digest = content_digest(&existing.scope).expect("scope digest");
        let resource_claims_digest = content_digest(slot_claim).expect("slot claim digest");
        let report = UsageReconciliationReport {
            reservation_id: reservation_id.into(),
            attempt_id: slot_claim.attempt_id.clone(),
            model_id: slot_claim.model_id.clone(),
            measured_amount: Some(amount.clone()),
            disposition,
            usage_complete: Some(true),
            effects_reconciled: Some(true),
            resource_claims_reconciled: Some(true),
            scope_digest: scope_digest.clone(),
            resource_claims_digest: resource_claims_digest.clone(),
            evidence_ref: evidence_ref.into(),
        };
        let verifier =
            AuthenticatedUsageVerifier::new().with_receipt(AuthenticatedClosureReceipt {
                settlement_event_id: settlement_event_id.into(),
                reservation_id: reservation_id.into(),
                attempt_id: slot_claim.attempt_id.clone(),
                model_id: slot_claim.model_id.clone(),
                expected_revision: existing.revision,
                prior_settled_amount: existing.settled.clone(),
                measured_amount: Some(amount),
                disposition,
                usage_complete: Some(true),
                effects_reconciled: Some(true),
                resource_claims_reconciled: Some(true),
                scope_digest,
                resource_claims_digest,
                evidence_ref: evidence_ref.into(),
            });
        (report, verifier)
    }

    #[test]
    fn ornith_to_luna_bounded_attempts_settlement_and_escalation_lifecycle() {
        let registry = ornith_luna_registry();
        let task = ready_task(4);
        let observed = observed_slots(&registry, Some(2), Some(1));
        let mut ledger = funded_ledger(1_000);
        let mut history = TaskModelAttemptHistory::default();

        // Attempt 1: selects tier-0 own-model `ornith`, reserves 1 slot and 10 minor units.
        let decision1 = propose_model_slot_reservation(
            &registry,
            &task,
            &history,
            &base_policy(1, true),
            &observed,
            &ledger,
            105,
        )
        .expect("attempt 1 proposal");
        let proposal1 = match decision1 {
            ModelSlotDecision::Ready { proposal } => *proposal,
            other => panic!("expected Ready for attempt 1, got {other:?}"),
        };
        assert_eq!(proposal1.selected_model_id, "ornith");
        assert_eq!(proposal1.tier, 0);
        assert_eq!(proposal1.attempt_number, 1);
        assert_eq!(proposal1.tier_attempt_number, 1);
        assert_eq!(proposal1.escalated_from, None);
        assert!(proposal1.proposal_only);
        assert!(proposal1.writer_atomicity_required);
        assert!(!proposal1.execution_granted);
        assert_eq!(proposal1.updated_capacity.in_use["ornith"], 3);
        ledger = proposal1.next_ledger;

        // While attempt 1 reservation is still outstanding, proposing attempt 2 must wait!
        history.attempts.push(ModelAttemptRecord {
            attempt_id: AttemptId::new("attempt-1").expect("attempt_id"),
            model_id: "ornith".into(),
            tier: 0,
            reservation_id: "res-1".into(),
            contract_revision: task.contract.revision,
            contract_digest: proposal1.slot_claim.contract_digest.clone(),
            failure: Some(AttemptFailureEvidence {
                reason: FailureReason::TestFail,
                qualified: true,
                diagnostic_artifact: diagnostic_ref('a'),
                closure_digest: sha256_tag('b'),
            }),
        });
        let blocked_unsettled = propose_model_slot_reservation(
            &registry,
            &task,
            &history,
            &base_policy(2, true),
            &observed,
            &ledger,
            106,
        )
        .expect("unsettled check");
        assert!(matches!(
            blocked_unsettled,
            ModelSlotDecision::Waiting {
                reason: ModelSelectionWait::UnresolvedPriorAttempt { .. },
                ..
            }
        ));

        // Settle attempt 1 reservation with authenticated closure verifier and release the slot.
        let (report1, verifier1) = build_authenticated_settlement(
            &ledger,
            &proposal1.slot_claim,
            "res-1",
            "evt-settle-1",
            MinorUnits::new(8),
            UsageDisposition::SettledAndTerminated,
            "receipt:attempt-1",
        );
        let settled1 = settle_model_slot_attempt(
            &ledger,
            &proposal1.updated_capacity,
            &proposal1.slot_claim,
            "res-1",
            "evt-settle-1",
            &report1,
            &verifier1,
        )
        .expect("settle attempt 1");
        assert!(settled1.slot_released);
        assert!(!settled1.idempotent_replay);
        assert!(settled1.trusted_closure_verified);
        assert!(settled1.proposal_only);
        assert!(settled1.writer_atomicity_required);
        assert_eq!(settled1.proposed_capacity.in_use["ornith"], 2);
        ledger = settled1.proposed_ledger;

        // Attempt 2: ornith has task_max_attempts = 2, so after 1 TestFail it retries ornith (tier 0, attempt 2).
        let decision2 = propose_model_slot_reservation(
            &registry,
            &task,
            &history,
            &base_policy(2, true),
            &observed,
            &ledger,
            107,
        )
        .expect("attempt 2 proposal");
        let proposal2 = match decision2 {
            ModelSlotDecision::Ready { proposal } => *proposal,
            other => panic!("expected Ready on ornith retry, got {other:?}"),
        };
        assert_eq!(proposal2.selected_model_id, "ornith");
        assert_eq!(proposal2.attempt_number, 2);
        assert_eq!(proposal2.tier_attempt_number, 2);
        assert_eq!(proposal2.escalated_from, None);
        ledger = proposal2.next_ledger;

        // Settle attempt 2 with another qualified TestFail.
        let (report2, verifier2) = build_authenticated_settlement(
            &ledger,
            &proposal2.slot_claim,
            "res-2",
            "evt-settle-2",
            MinorUnits::new(10),
            UsageDisposition::SettledAndTerminated,
            "receipt:attempt-2",
        );
        let settled2 = settle_model_slot_attempt(
            &ledger,
            &proposal2.updated_capacity,
            &proposal2.slot_claim,
            "res-2",
            "evt-settle-2",
            &report2,
            &verifier2,
        )
        .expect("settle attempt 2");
        assert!(settled2.slot_released);
        ledger = settled2.proposed_ledger;
        history.attempts.push(ModelAttemptRecord {
            attempt_id: AttemptId::new("attempt-2").expect("attempt_id"),
            model_id: "ornith".into(),
            tier: 0,
            reservation_id: "res-2".into(),
            contract_revision: task.contract.revision,
            contract_digest: proposal2.slot_claim.contract_digest.clone(),
            failure: Some(AttemptFailureEvidence {
                reason: FailureReason::TestFail,
                qualified: true,
                diagnostic_artifact: diagnostic_ref('c'),
                closure_digest: sha256_tag('d'),
            }),
        });

        // Without escalation authorization, attempt 3 waits with EscalationNotAuthorized.
        let denied_escalation = propose_model_slot_reservation(
            &registry,
            &task,
            &history,
            &base_policy(3, false),
            &observed,
            &ledger,
            108,
        )
        .expect("denied escalation");
        assert!(matches!(
            denied_escalation,
            ModelSlotDecision::Waiting {
                model_id: Some(ref id),
                reason: ModelSelectionWait::RegistryWait(WaitReason::EscalationNotAuthorized),
            } if id == "ornith"
        ));

        // With allow_escalation = true, attempt 3 escalates from ornith (tier 0) to gpt-6-luna (tier 1)!
        let decision3 = propose_model_slot_reservation(
            &registry,
            &task,
            &history,
            &base_policy(3, true),
            &observed,
            &ledger,
            108,
        )
        .expect("attempt 3 escalation to Luna");
        let proposal3 = match decision3 {
            ModelSlotDecision::Ready { proposal } => *proposal,
            other => panic!("expected Ready on Luna escalation, got {other:?}"),
        };
        assert_eq!(proposal3.selected_model_id, "gpt-6-luna");
        assert_eq!(proposal3.provider, Provider::CodexCli);
        assert_eq!(proposal3.tier, 1);
        assert_eq!(proposal3.attempt_number, 3);
        assert_eq!(proposal3.tier_attempt_number, 1);
        assert_eq!(proposal3.escalated_from.as_deref(), Some("ornith"));
        assert_eq!(proposal3.updated_capacity.in_use["gpt-6-luna"], 2);
        assert_eq!(
            proposal3
                .next_ledger
                .reservations
                .get("res-3")
                .expect("res-3")
                .original,
            MinorUnits::new(250)
        );
    }

    #[test]
    fn settlement_replay_with_two_occupied_slots_never_releases_second_worker_slot_and_untrusted_or_incomplete_usage_stays_held()
     {
        let registry = ornith_luna_registry();
        let task1 = ready_task(4);
        let mut task2 = ready_task(4);
        task2.contract.task_id = TaskId::new("task-gate4-worker2").expect("task_id 2");

        let observed0 = observed_slots(&registry, Some(0), Some(0));
        let ledger0 = funded_ledger(1_000);

        // Worker 1 reserves slot 1 on ornith (in_use: 0 -> 1).
        let proposal1 = match propose_model_slot_reservation(
            &registry,
            &task1,
            &TaskModelAttemptHistory::default(),
            &base_policy(1, true),
            &observed0,
            &ledger0,
            100,
        )
        .expect("worker 1 reserve")
        {
            ModelSlotDecision::Ready { proposal } => *proposal,
            other => panic!("expected Ready for worker 1, got {other:?}"),
        };
        assert_eq!(proposal1.updated_capacity.in_use["ornith"], 1);

        // Worker 2 reserves slot 2 on ornith (in_use: 1 -> 2).
        let observed1 = observed_slots(&registry, Some(1), Some(0));
        let mut policy2 = base_policy(2, true);
        policy2.owner = PrincipalId::new("worker-2").expect("worker-2");
        let proposal2 = match propose_model_slot_reservation(
            &registry,
            &task2,
            &TaskModelAttemptHistory::default(),
            &policy2,
            &observed1,
            &proposal1.next_ledger,
            101,
        )
        .expect("worker 2 reserve")
        {
            ModelSlotDecision::Ready { proposal } => *proposal,
            other => panic!("expected Ready for worker 2, got {other:?}"),
        };
        let ledger_both = proposal2.next_ledger;
        let capacity_both = proposal2.updated_capacity;
        assert_eq!(capacity_both.in_use["ornith"], 2);

        // 1. Cross-attempt / wrong-claim binding is rejected and never releases any slot.
        let (mut report1, verifier1) = build_authenticated_settlement(
            &ledger_both,
            &proposal1.slot_claim,
            "res-1",
            "evt-settle-w1",
            MinorUnits::new(6),
            UsageDisposition::SettledAndTerminated,
            "receipt:worker-1-close",
        );
        let wrong_claim_err = settle_model_slot_attempt(
            &ledger_both,
            &capacity_both,
            &proposal2.slot_claim,
            "res-1",
            "evt-settle-w1",
            &report1,
            &verifier1,
        )
        .expect_err("wrong slot_claim for res-1 must fail");
        assert!(matches!(
            wrong_claim_err,
            ModelSelectionError::Reservation(ReservationError::BindingMismatch)
        ));

        // 2. Untrusted usage adapter keeps reservation outstanding and never releases a slot.
        let untrusted_proposal = settle_model_slot_attempt(
            &ledger_both,
            &capacity_both,
            &proposal1.slot_claim,
            "res-1",
            "evt-settle-w1-untrusted",
            &report1,
            &UntrustedProposalUsageAdapter,
        )
        .expect("untrusted adapter returns held proposal");
        assert!(!untrusted_proposal.trusted_closure_verified);
        assert!(!untrusted_proposal.slot_released);
        assert_eq!(untrusted_proposal.proposed_capacity.in_use["ornith"], 2);
        assert!(untrusted_proposal.proposed_ledger.reservations["res-1"].outstanding);

        // 3. Missing usage amount (None) or incomplete reconciliation flags stay held (in_use remains 2).
        let mut missing_amount_report = report1.clone();
        missing_amount_report.measured_amount = None;
        missing_amount_report.disposition = UsageDisposition::IncompleteOrUnknown;
        missing_amount_report.usage_complete = Some(false);
        let missing_verifier =
            AuthenticatedUsageVerifier::new().with_receipt(AuthenticatedClosureReceipt {
                settlement_event_id: "evt-settle-w1-missing".into(),
                reservation_id: "res-1".into(),
                attempt_id: proposal1.slot_claim.attempt_id.clone(),
                model_id: "ornith".into(),
                expected_revision: ledger_both.reservations["res-1"].revision,
                prior_settled_amount: MinorUnits::new(0),
                measured_amount: None,
                disposition: UsageDisposition::IncompleteOrUnknown,
                usage_complete: Some(false),
                effects_reconciled: Some(true),
                resource_claims_reconciled: Some(true),
                scope_digest: missing_amount_report.scope_digest.clone(),
                resource_claims_digest: missing_amount_report.resource_claims_digest.clone(),
                evidence_ref: missing_amount_report.evidence_ref.clone(),
            });
        let held_missing = settle_model_slot_attempt(
            &ledger_both,
            &capacity_both,
            &proposal1.slot_claim,
            "res-1",
            "evt-settle-w1-missing",
            &missing_amount_report,
            &missing_verifier,
        )
        .expect("missing usage stays held");
        assert!(!held_missing.slot_released);
        assert_eq!(held_missing.proposed_capacity.in_use["ornith"], 2);
        assert!(held_missing.proposed_ledger.reservations["res-1"].outstanding);

        let mut unreconciled_report = report1.clone();
        unreconciled_report.effects_reconciled = Some(false);
        let interim_verifier =
            AuthenticatedUsageVerifier::new().with_receipt(AuthenticatedClosureReceipt {
                settlement_event_id: "evt-settle-w1-unreconciled".into(),
                reservation_id: "res-1".into(),
                attempt_id: proposal1.slot_claim.attempt_id.clone(),
                model_id: "ornith".into(),
                expected_revision: ledger_both.reservations["res-1"].revision,
                prior_settled_amount: MinorUnits::new(0),
                measured_amount: Some(MinorUnits::new(6)),
                disposition: UsageDisposition::SettledAndTerminated,
                usage_complete: Some(true),
                effects_reconciled: Some(false),
                resource_claims_reconciled: Some(true),
                scope_digest: unreconciled_report.scope_digest.clone(),
                resource_claims_digest: unreconciled_report.resource_claims_digest.clone(),
                evidence_ref: unreconciled_report.evidence_ref.clone(),
            });
        let held_unreconciled = settle_model_slot_attempt(
            &ledger_both,
            &capacity_both,
            &proposal1.slot_claim,
            "res-1",
            "evt-settle-w1-unreconciled",
            &unreconciled_report,
            &interim_verifier,
        )
        .expect("unreconciled effects stay held while recording interim spend");
        assert!(!held_unreconciled.slot_released);
        assert_eq!(held_unreconciled.proposed_capacity.in_use["ornith"], 2);
        assert!(held_unreconciled.proposed_ledger.reservations["res-1"].outstanding);
        assert_eq!(
            held_unreconciled.proposed_ledger.reservations["res-1"].settled,
            MinorUnits::new(6)
        );

        // 3b. Flipping raw report flags (`effects_reconciled = Some(true)`) against the interim receipt
        // is rejected with InvalidSettlement and never releases capacity!
        let mut flipped_flags_report = unreconciled_report.clone();
        flipped_flags_report.effects_reconciled = Some(true);
        let flipped_err = settle_model_slot_attempt(
            &held_unreconciled.proposed_ledger,
            &held_unreconciled.proposed_capacity,
            &proposal1.slot_claim,
            "res-1",
            "evt-settle-w1-unreconciled",
            &flipped_flags_report,
            &interim_verifier,
        )
        .expect_err("flipping reconciliation flags against interim receipt must be rejected");
        assert!(matches!(
            flipped_err,
            ModelSelectionError::Reservation(
                ReservationError::EventCollision | ReservationError::InvalidSettlement
            )
        ));
        let flipped_fresh_evt_err = settle_model_slot_attempt(
            &ledger_both,
            &capacity_both,
            &proposal1.slot_claim,
            "res-1",
            "evt-settle-w1-unreconciled",
            &flipped_flags_report,
            &interim_verifier,
        )
        .expect_err("contradicting receipt reconciliation flags must fail with InvalidSettlement");
        assert!(matches!(
            flipped_fresh_evt_err,
            ModelSelectionError::Reservation(ReservationError::InvalidSettlement)
        ));

        // 3c. Replaying an interim report at the same cumulative usage (6) with a NEW settlement_event_id
        // is rejected and never double-charges!
        let replay_new_evt_verifier =
            interim_verifier
                .clone()
                .with_receipt(AuthenticatedClosureReceipt {
                    settlement_event_id: "evt-settle-w1-unreconciled-replay".into(),
                    reservation_id: "res-1".into(),
                    attempt_id: proposal1.slot_claim.attempt_id.clone(),
                    model_id: "ornith".into(),
                    expected_revision: held_unreconciled.proposed_ledger.reservations["res-1"]
                        .revision,
                    prior_settled_amount: MinorUnits::new(6),
                    measured_amount: Some(MinorUnits::new(6)),
                    disposition: UsageDisposition::SettledAndTerminated,
                    usage_complete: Some(true),
                    effects_reconciled: Some(false),
                    resource_claims_reconciled: Some(true),
                    scope_digest: unreconciled_report.scope_digest.clone(),
                    resource_claims_digest: unreconciled_report.resource_claims_digest.clone(),
                    evidence_ref: unreconciled_report.evidence_ref.clone(),
                });
        let duplicate_interim_err = settle_model_slot_attempt(
            &held_unreconciled.proposed_ledger,
            &held_unreconciled.proposed_capacity,
            &proposal1.slot_claim,
            "res-1",
            "evt-settle-w1-unreconciled-replay",
            &unreconciled_report,
            &replay_new_evt_verifier,
        )
        .expect_err("replaying same cumulative interim usage under a new event_id must fail");
        assert!(matches!(
            duplicate_interim_err,
            ModelSelectionError::Reservation(ReservationError::InvalidSettlement)
        ));

        // 4. Zero spend with SettledAndTerminated is NOT auto-converted into ConfirmedNoUsage,
        // and ConfirmedNoUsage with non-zero spend is rejected.
        report1.disposition = UsageDisposition::ConfirmedNoUsage;
        let bad_no_usage_verifier =
            AuthenticatedUsageVerifier::new().with_receipt(AuthenticatedClosureReceipt {
                settlement_event_id: "evt-settle-bad-no-usage".into(),
                reservation_id: "res-1".into(),
                attempt_id: proposal1.slot_claim.attempt_id.clone(),
                model_id: "ornith".into(),
                expected_revision: ledger_both.reservations["res-1"].revision,
                prior_settled_amount: MinorUnits::new(0),
                measured_amount: Some(MinorUnits::new(6)),
                disposition: UsageDisposition::ConfirmedNoUsage,
                usage_complete: Some(true),
                effects_reconciled: Some(true),
                resource_claims_reconciled: Some(true),
                scope_digest: report1.scope_digest.clone(),
                resource_claims_digest: report1.resource_claims_digest.clone(),
                evidence_ref: "receipt:worker-1-close".into(),
            });
        let bad_no_usage = settle_model_slot_attempt(
            &ledger_both,
            &capacity_both,
            &proposal1.slot_claim,
            "res-1",
            "evt-settle-bad-no-usage",
            &report1,
            &bad_no_usage_verifier,
        )
        .expect_err("non-zero ConfirmedNoUsage must be rejected");
        assert!(matches!(
            bad_no_usage,
            ModelSelectionError::Reservation(ReservationError::InvalidSettlement)
        ));
        report1.disposition = UsageDisposition::SettledAndTerminated;

        // 5. Chaining `held_unreconciled.proposed_ledger` (where 6 minor units are already settled)
        // into the first legitimate terminal settlement of Worker 1 (cumulative measured_amount = 6)
        // charges ONLY the delta (0), leaving total settled at 6 (not 12!), and releases 1 slot (2 -> 1).
        let (report1, verifier1) = build_authenticated_settlement(
            &held_unreconciled.proposed_ledger,
            &proposal1.slot_claim,
            "res-1",
            "evt-settle-w1",
            MinorUnits::new(6),
            UsageDisposition::SettledAndTerminated,
            "receipt:worker-1-close",
        );
        let first_settle = settle_model_slot_attempt(
            &held_unreconciled.proposed_ledger,
            &held_unreconciled.proposed_capacity,
            &proposal1.slot_claim,
            "res-1",
            "evt-settle-w1",
            &report1,
            &verifier1,
        )
        .expect("first legitimate terminal settlement chained after held interim settlement");
        assert!(first_settle.slot_released);
        assert!(!first_settle.idempotent_replay);
        assert!(!first_settle.proposed_ledger.reservations["res-1"].outstanding);
        assert_eq!(
            first_settle.proposed_ledger.reservations["res-1"].settled,
            MinorUnits::new(6)
        );
        assert_eq!(
            first_settle.proposed_ledger.settled[&proposal1.reservation_scope],
            MinorUnits::new(6)
        );
        assert!(first_settle.proposed_ledger.reservations["res-2"].outstanding);
        assert_eq!(first_settle.proposed_capacity.in_use["ornith"], 1);

        // Also verify chaining `held_unreconciled.proposed_ledger` (settled = 6) into a terminal
        // receipt with higher cumulative usage (8) charges only the delta (2), yielding total settled = 8.
        let (report1_cum8, verifier1_cum8) = build_authenticated_settlement(
            &held_unreconciled.proposed_ledger,
            &proposal1.slot_claim,
            "res-1",
            "evt-settle-w1-cum8",
            MinorUnits::new(8),
            UsageDisposition::SettledAndTerminated,
            "receipt:worker-1-close-cum8",
        );
        let chained_cum8 = settle_model_slot_attempt(
            &held_unreconciled.proposed_ledger,
            &held_unreconciled.proposed_capacity,
            &proposal1.slot_claim,
            "res-1",
            "evt-settle-w1-cum8",
            &report1_cum8,
            &verifier1_cum8,
        )
        .expect("chained terminal settlement with delta 2");
        assert!(chained_cum8.slot_released);
        assert_eq!(
            chained_cum8.proposed_ledger.reservations["res-1"].settled,
            MinorUnits::new(8)
        );

        // 6. Idempotent replay of the exact same settlement_event_id ("evt-settle-w1")
        // MUST NOT decrement capacity again or release Worker 2's active slot!
        let replayed_settle = settle_model_slot_attempt(
            &first_settle.proposed_ledger,
            &first_settle.proposed_capacity,
            &proposal1.slot_claim,
            "res-1",
            "evt-settle-w1",
            &report1,
            &verifier1,
        )
        .expect("idempotent replay of worker 1 settlement");
        assert!(replayed_settle.idempotent_replay);
        assert!(!replayed_settle.slot_released);
        assert_eq!(
            replayed_settle.proposed_ledger,
            first_settle.proposed_ledger
        );
        assert_eq!(replayed_settle.proposed_capacity.in_use["ornith"], 1);

        // 7. Reusing "evt-settle-w1" with a mutated payload fails with EventCollision.
        let (tampered_report, tampered_verifier) = build_authenticated_settlement(
            &first_settle.proposed_ledger,
            &proposal1.slot_claim,
            "res-1",
            "evt-settle-w1",
            MinorUnits::new(9),
            UsageDisposition::SettledAndTerminated,
            "receipt:worker-1-tampered",
        );
        let collision_err = settle_model_slot_attempt(
            &first_settle.proposed_ledger,
            &first_settle.proposed_capacity,
            &proposal1.slot_claim,
            "res-1",
            "evt-settle-w1",
            &tampered_report,
            &tampered_verifier,
        )
        .expect_err("reusing event_id with different payload must fail");
        assert!(matches!(
            collision_err,
            ModelSelectionError::Reservation(ReservationError::EventCollision)
        ));

        // 8. Attempting a second distinct settlement event on already-settled res-1 fails with InvalidSettlement.
        let duplicate_err = settle_model_slot_attempt(
            &first_settle.proposed_ledger,
            &first_settle.proposed_capacity,
            &proposal1.slot_claim,
            "res-1",
            "evt-settle-w1-second",
            &report1,
            &verifier1,
        )
        .expect_err("settling an already-settled reservation with a new event_id must fail");
        assert!(matches!(
            duplicate_err,
            ModelSelectionError::Reservation(ReservationError::InvalidSettlement)
        ));
    }

    #[test]
    fn chained_5000_to_10000_interim_to_terminal_and_exact_replay_without_digest_guessing() {
        let registry = ornith_luna_registry();
        let task = ready_task(4);
        let observed = observed_slots(&registry, Some(1), Some(0));
        let ledger0 = funded_ledger(20_000);
        let mut policy = base_policy(1, true);
        policy
            .model_attempt_budgets
            .insert("ornith".into(), MinorUnits::new(10_000));

        let proposal = match propose_model_slot_reservation(
            &registry,
            &task,
            &TaskModelAttemptHistory::default(),
            &policy,
            &observed,
            &ledger0,
            105,
        )
        .expect("reserve 10,000 minor units")
        {
            ModelSlotDecision::Ready { proposal } => *proposal,
            other => panic!("expected Ready, got {other:?}"),
        };
        assert_eq!(proposal.updated_capacity.in_use["ornith"], 2);

        let scope_digest =
            content_digest(&proposal.reservation_scope).expect("reservation scope digest");
        let claims_digest = content_digest(&proposal.slot_claim).expect("slot claim digest");

        // Step 1: Chained interim cumulative 5,000 minor units (held, effects_reconciled = false).
        let interim_report = UsageReconciliationReport {
            reservation_id: "res-1".into(),
            attempt_id: proposal.slot_claim.attempt_id.clone(),
            model_id: "ornith".into(),
            measured_amount: Some(MinorUnits::new(5_000)),
            disposition: UsageDisposition::SettledAndTerminated,
            usage_complete: Some(true),
            effects_reconciled: Some(false),
            resource_claims_reconciled: Some(true),
            scope_digest: scope_digest.clone(),
            resource_claims_digest: claims_digest.clone(),
            evidence_ref: "receipt:interim-5000".into(),
        };
        let verifier = AuthenticatedUsageVerifier::new()
            .with_receipt(AuthenticatedClosureReceipt {
                settlement_event_id: "evt-interim-5000".into(),
                reservation_id: "res-1".into(),
                attempt_id: proposal.slot_claim.attempt_id.clone(),
                model_id: "ornith".into(),
                expected_revision: proposal.next_ledger.reservations["res-1"].revision,
                prior_settled_amount: MinorUnits::new(0),
                measured_amount: Some(MinorUnits::new(5_000)),
                disposition: UsageDisposition::SettledAndTerminated,
                usage_complete: Some(true),
                effects_reconciled: Some(false),
                resource_claims_reconciled: Some(true),
                scope_digest: scope_digest.clone(),
                resource_claims_digest: claims_digest.clone(),
                evidence_ref: "receipt:interim-5000".into(),
            })
            .with_receipt(AuthenticatedClosureReceipt {
                settlement_event_id: "evt-terminal-10000".into(),
                reservation_id: "res-1".into(),
                attempt_id: proposal.slot_claim.attempt_id.clone(),
                model_id: "ornith".into(),
                expected_revision: proposal.next_ledger.reservations["res-1"].revision + 1,
                prior_settled_amount: MinorUnits::new(5_000),
                measured_amount: Some(MinorUnits::new(10_000)),
                disposition: UsageDisposition::SettledAndTerminated,
                usage_complete: Some(true),
                effects_reconciled: Some(true),
                resource_claims_reconciled: Some(true),
                scope_digest: scope_digest.clone(),
                resource_claims_digest: claims_digest.clone(),
                evidence_ref: "receipt:terminal-10000".into(),
            });

        let held_5000 = settle_model_slot_attempt(
            &proposal.next_ledger,
            &proposal.updated_capacity,
            &proposal.slot_claim,
            "res-1",
            "evt-interim-5000",
            &interim_report,
            &verifier,
        )
        .expect("interim 5,000 settlement");
        assert!(!held_5000.slot_released);
        assert!(!held_5000.idempotent_replay);
        assert!(held_5000.proposed_ledger.reservations["res-1"].outstanding);
        assert_eq!(
            held_5000.proposed_ledger.reservations["res-1"].settled,
            MinorUnits::new(5_000)
        );
        assert_eq!(held_5000.proposed_capacity.in_use["ornith"], 2);
        let interim_audit = held_5000.settlement_audit.as_ref().expect("interim audit");
        assert_eq!(interim_audit.delta_amount, MinorUnits::new(5_000));
        assert_eq!(
            interim_audit.cumulative_settled_amount,
            MinorUnits::new(5_000)
        );
        assert!(!interim_audit.terminal);

        // Step 2: Chained terminal cumulative 10,000 minor units (delta = 5,000 > 4,096).
        let terminal_report = UsageReconciliationReport {
            reservation_id: "res-1".into(),
            attempt_id: proposal.slot_claim.attempt_id.clone(),
            model_id: "ornith".into(),
            measured_amount: Some(MinorUnits::new(10_000)),
            disposition: UsageDisposition::SettledAndTerminated,
            usage_complete: Some(true),
            effects_reconciled: Some(true),
            resource_claims_reconciled: Some(true),
            scope_digest,
            resource_claims_digest: claims_digest,
            evidence_ref: "receipt:terminal-10000".into(),
        };
        let terminal_10000 = settle_model_slot_attempt(
            &held_5000.proposed_ledger,
            &held_5000.proposed_capacity,
            &proposal.slot_claim,
            "res-1",
            "evt-terminal-10000",
            &terminal_report,
            &verifier,
        )
        .expect("chained terminal 10,000 settlement");
        assert!(terminal_10000.slot_released);
        assert!(!terminal_10000.idempotent_replay);
        assert!(!terminal_10000.proposed_ledger.reservations["res-1"].outstanding);
        assert_eq!(
            terminal_10000.proposed_ledger.reservations["res-1"].settled,
            MinorUnits::new(10_000)
        );
        assert_eq!(terminal_10000.proposed_capacity.in_use["ornith"], 1);
        let term_audit = terminal_10000
            .settlement_audit
            .as_ref()
            .expect("terminal audit");
        assert_eq!(term_audit.prior_settled_amount, MinorUnits::new(5_000));
        assert_eq!(term_audit.delta_amount, MinorUnits::new(5_000));
        assert_eq!(
            term_audit.cumulative_settled_amount,
            MinorUnits::new(10_000)
        );
        assert!(term_audit.terminal);

        // Step 3: Exact replay of "evt-terminal-10000" on `terminal_10000.proposed_ledger`
        // (where `settled == 10_000` and original delta was `5_000 > 4_096`) succeeds in O(1)
        // without EventCollision and without releasing another slot!
        let replayed_10000 = settle_model_slot_attempt(
            &terminal_10000.proposed_ledger,
            &terminal_10000.proposed_capacity,
            &proposal.slot_claim,
            "res-1",
            "evt-terminal-10000",
            &terminal_report,
            &verifier,
        )
        .expect("exact replay of chained 5,000 -> 10,000 terminal settlement");
        assert!(replayed_10000.idempotent_replay);
        assert!(!replayed_10000.slot_released);
        assert_eq!(
            replayed_10000.proposed_ledger,
            terminal_10000.proposed_ledger
        );
        assert_eq!(replayed_10000.proposed_capacity.in_use["ornith"], 1);
        assert_eq!(
            replayed_10000.settlement_audit,
            terminal_10000.settlement_audit
        );

        // Step 4: After an allowed post-terminal CorrectSettlement (10,000 -> 12,000),
        // exact replay of "evt-terminal-10000" and "evt-interim-5000" succeeds idempotently
        // while preserving the corrected ledger (12,000) and capacity (in_use == 1).
        let corrected_12000 = reduce_reservation(
            &terminal_10000.proposed_ledger,
            ReservationEvent::CorrectSettlement {
                event_id: "evt-correct-12000".into(),
                reservation_id: "res-1".into(),
                binding: terminal_10000.proposed_ledger.reservations["res-1"].binding(),
                corrected_total: MinorUnits::new(12_000),
                evidence_ref: "receipt:late-provider-correction-12000".into(),
            },
        )
        .expect("allowed CorrectSettlement 10,000 -> 12,000");
        assert_eq!(
            corrected_12000.reservations["res-1"].settled,
            MinorUnits::new(12_000)
        );
        let replayed_after_upward_correction = settle_model_slot_attempt(
            &corrected_12000,
            &terminal_10000.proposed_capacity,
            &proposal.slot_claim,
            "res-1",
            "evt-terminal-10000",
            &terminal_report,
            &verifier,
        )
        .expect("exact terminal replay after CorrectSettlement 10,000 -> 12,000");
        assert!(replayed_after_upward_correction.idempotent_replay);
        assert!(!replayed_after_upward_correction.slot_released);
        assert_eq!(
            replayed_after_upward_correction.proposed_ledger,
            corrected_12000
        );
        assert_eq!(
            replayed_after_upward_correction.proposed_capacity.in_use["ornith"],
            1
        );
        assert_eq!(
            replayed_after_upward_correction.settlement_audit,
            terminal_10000.settlement_audit
        );

        let replayed_interim_after_correction = settle_model_slot_attempt(
            &corrected_12000,
            &terminal_10000.proposed_capacity,
            &proposal.slot_claim,
            "res-1",
            "evt-interim-5000",
            &interim_report,
            &verifier,
        )
        .expect("exact interim replay after CorrectSettlement 10,000 -> 12,000");
        assert!(replayed_interim_after_correction.idempotent_replay);
        assert!(!replayed_interim_after_correction.slot_released);
        assert_eq!(
            replayed_interim_after_correction.proposed_ledger,
            corrected_12000
        );

        // Downward CorrectSettlement (12,000 -> 8,000) also preserves idempotent terminal replay.
        let corrected_8000 = reduce_reservation(
            &corrected_12000,
            ReservationEvent::CorrectSettlement {
                event_id: "evt-correct-8000".into(),
                reservation_id: "res-1".into(),
                binding: corrected_12000.reservations["res-1"].binding(),
                corrected_total: MinorUnits::new(8_000),
                evidence_ref: "receipt:late-provider-credit-8000".into(),
            },
        )
        .expect("allowed CorrectSettlement 12,000 -> 8,000");
        let replayed_after_downward_correction = settle_model_slot_attempt(
            &corrected_8000,
            &terminal_10000.proposed_capacity,
            &proposal.slot_claim,
            "res-1",
            "evt-terminal-10000",
            &terminal_report,
            &verifier,
        )
        .expect("exact terminal replay after CorrectSettlement 12,000 -> 8,000");
        assert!(replayed_after_downward_correction.idempotent_replay);
        assert!(!replayed_after_downward_correction.slot_released);
        assert_eq!(
            replayed_after_downward_correction.proposed_ledger,
            corrected_8000
        );

        // Unrevised inconsistent ledger state (revision == expected_rev + 1 but settled != 10,000)
        // still fails closed with InvalidSettlement.
        let mut corrupted_unrevised = terminal_10000.proposed_ledger.clone();
        corrupted_unrevised
            .reservations
            .get_mut("res-1")
            .expect("res-1")
            .settled = MinorUnits::new(12_000);
        let corrupted_err = settle_model_slot_attempt(
            &corrupted_unrevised,
            &terminal_10000.proposed_capacity,
            &proposal.slot_claim,
            "res-1",
            "evt-terminal-10000",
            &terminal_report,
            &verifier,
        )
        .expect_err("unrevised settled mismatch must fail closed");
        assert!(matches!(
            corrupted_err,
            ModelSelectionError::Reservation(ReservationError::InvalidSettlement)
        ));
    }

    #[test]
    fn claimed_task_binds_next_attempt_id_and_owner_with_or_without_lifecycle_and_strategy_freshness_is_enforced()
     {
        let registry = ornith_luna_registry();
        let observed = observed_slots(&registry, Some(1), Some(0));
        let ledger = funded_ledger(1_000);
        let policy = base_policy(1, true);

        // 1. Claimed task with lifecycle = None must bind both task.attempt_id and task.owner to policy.
        let mut claimed_no_lifecycle = ready_task(3);
        claimed_no_lifecycle.state = SchedulingState::Claimed;
        claimed_no_lifecycle.attempt_id =
            Some(AttemptId::new("other-attempt").expect("attempt_id"));
        claimed_no_lifecycle.owner = Some(policy.owner.clone());
        let wrong_attempt_err = propose_model_slot_reservation(
            &registry,
            &claimed_no_lifecycle,
            &TaskModelAttemptHistory::default(),
            &policy,
            &observed,
            &ledger,
            105,
        )
        .expect_err("claimed task with mismatched attempt_id must fail");
        assert!(
            wrong_attempt_err
                .to_string()
                .contains("claimed task attempt_id does not match policy.next_attempt_id")
        );

        claimed_no_lifecycle.attempt_id = Some(policy.next_attempt_id.clone());
        claimed_no_lifecycle.owner = Some(PrincipalId::new("other-worker").expect("other-worker"));
        let wrong_owner_err = propose_model_slot_reservation(
            &registry,
            &claimed_no_lifecycle,
            &TaskModelAttemptHistory::default(),
            &policy,
            &observed,
            &ledger,
            105,
        )
        .expect_err("claimed task with mismatched owner must fail");
        assert!(
            wrong_owner_err
                .to_string()
                .contains("claimed task owner does not match policy.owner")
        );

        // Matching attempt_id and owner with lifecycle = None succeeds.
        claimed_no_lifecycle.owner = Some(policy.owner.clone());
        let valid_claimed = propose_model_slot_reservation(
            &registry,
            &claimed_no_lifecycle,
            &TaskModelAttemptHistory::default(),
            &policy,
            &observed,
            &ledger,
            105,
        )
        .expect("valid claimed task without lifecycle");
        assert!(matches!(valid_claimed, ModelSlotDecision::Ready { .. }));

        // 2. Claimed task with lifecycle = Some(...) must also bind (next_attempt_id -> owner) in lifecycle.attempts,
        // not merely match attempt count!
        let mut claimed_with_lifecycle = claimed_no_lifecycle.clone();
        claimed_with_lifecycle.lifecycle = Some(TaskLifecycleView {
            revision: 1,
            attempts: BTreeMap::from([(
                AttemptId::new("impostor-attempt").expect("impostor"),
                policy.owner.clone(),
            )]),
            closure_digest: None,
            decision: None,
            reason: None,
        });
        let impostor_lifecycle_err = propose_model_slot_reservation(
            &registry,
            &claimed_with_lifecycle,
            &TaskModelAttemptHistory::default(),
            &policy,
            &observed,
            &ledger,
            105,
        )
        .expect_err("count-matching lifecycle with wrong attempt key must fail");
        assert!(
            impostor_lifecycle_err
                .to_string()
                .contains("claimed task lifecycle attempts must bind next_attempt_id")
        );

        // 3. Direct and strategy callers enforce revision/freshness on StrategyCapacity.
        let mut wrong_rev_obs = observed.clone();
        wrong_rev_obs.registry_revision = "999".into();
        assert!(matches!(
            wrong_rev_obs.to_verified_strategy_capacity(&registry, 105),
            Err(ModelSelectionError::RegistryRevisionMismatch { .. })
        ));
        assert!(matches!(
            observed.to_verified_strategy_capacity(&registry, 150),
            Err(ModelSelectionError::StaleObservation { .. })
        ));
    }

    #[test]
    fn unqualified_failure_setup_error_and_drifted_model_digest_fail_closed() {
        let registry = ornith_luna_registry();
        let task = ready_task(4);
        let observed = observed_slots(&registry, Some(0), Some(0));
        let ledger = funded_ledger(1_000);

        // First reserve and settle attempt 1 with zero usage (explicitly attested ConfirmedNoUsage).
        let proposal1 = match propose_model_slot_reservation(
            &registry,
            &task,
            &TaskModelAttemptHistory::default(),
            &base_policy(1, true),
            &observed,
            &ledger,
            100,
        )
        .expect("attempt 1")
        {
            ModelSlotDecision::Ready { proposal } => *proposal,
            other => panic!("expected Ready, got {other:?}"),
        };
        let (report1, verifier1) = build_authenticated_settlement(
            &proposal1.next_ledger,
            &proposal1.slot_claim,
            "res-1",
            "evt-settle-1",
            MinorUnits::new(0),
            UsageDisposition::ConfirmedNoUsage,
            "receipt:no-usage",
        );
        let settled1 = settle_model_slot_attempt(
            &proposal1.next_ledger,
            &proposal1.updated_capacity,
            &proposal1.slot_claim,
            "res-1",
            "evt-settle-1",
            &report1,
            &verifier1,
        )
        .expect("confirmed no usage settlement");
        let ledger = settled1.proposed_ledger;

        // 1. Unqualified failure evidence blocks retry/escalation.
        let unqualified_history = TaskModelAttemptHistory {
            attempts: vec![ModelAttemptRecord {
                attempt_id: AttemptId::new("attempt-1").expect("attempt_id"),
                model_id: "ornith".into(),
                tier: 0,
                reservation_id: "res-1".into(),
                contract_revision: 1,
                contract_digest: proposal1.slot_claim.contract_digest.clone(),
                failure: Some(AttemptFailureEvidence {
                    reason: FailureReason::ContextExhausted,
                    qualified: false,
                    diagnostic_artifact: diagnostic_ref('1'),
                    closure_digest: sha256_tag('2'),
                }),
            }],
        };
        let res = propose_model_slot_reservation(
            &registry,
            &task,
            &unqualified_history,
            &base_policy(2, true),
            &observed,
            &ledger,
            101,
        )
        .expect("unqualified failure check");
        assert!(matches!(
            res,
            ModelSlotDecision::Waiting {
                reason: ModelSelectionWait::UnqualifiedFailureEvidence { .. },
                ..
            }
        ));

        // 2. SetupError blocks selection and never escalates to Luna even when allow_escalation=true.
        let setup_error_history = TaskModelAttemptHistory {
            attempts: vec![ModelAttemptRecord {
                attempt_id: AttemptId::new("attempt-1").expect("attempt_id"),
                model_id: "ornith".into(),
                tier: 0,
                reservation_id: "res-1".into(),
                contract_revision: 1,
                contract_digest: proposal1.slot_claim.contract_digest.clone(),
                failure: Some(AttemptFailureEvidence {
                    reason: FailureReason::SetupError,
                    qualified: true,
                    diagnostic_artifact: diagnostic_ref('3'),
                    closure_digest: sha256_tag('4'),
                }),
            }],
        };
        let res = propose_model_slot_reservation(
            &registry,
            &task,
            &setup_error_history,
            &base_policy(2, true),
            &observed,
            &ledger,
            101,
        )
        .expect("setup error check");
        assert!(matches!(
            res,
            ModelSlotDecision::Waiting {
                model_id: Some(ref id),
                reason: ModelSelectionWait::RegistryWait(WaitReason::SetupRequired),
            } if id == "ornith"
        ));

        // 3. Drifted observed model digest marks ornith unavailable; without capacity fallback it waits.
        let mut drifted_obs = observed.clone();
        drifted_obs
            .observed_model_digests
            .insert("ornith".into(), sha256_tag('f'));
        let res = propose_model_slot_reservation(
            &registry,
            &task,
            &TaskModelAttemptHistory::default(),
            &base_policy(2, true),
            &drifted_obs,
            &ledger,
            101,
        )
        .expect("drifted model digest check");
        assert!(matches!(
            res,
            ModelSlotDecision::Waiting {
                model_id: Some(ref id),
                reason: ModelSelectionWait::RegistryWait(WaitReason::CapacityOrUnavailable),
            } if id == "ornith"
        ));
    }

    #[test]
    fn parallel_strategy_candidate_comparison_and_synthesis_fallback_to_luna() {
        let registry = ornith_luna_registry();
        let contract = sample_contract(6);
        let contract_digest = content_digest(&contract).expect("contract digest");
        let observed = observed_slots(&registry, Some(4), Some(1));
        let ledger = funded_ledger(2_000);

        let best_of_config = BestOfConfig {
            schema_version: 1,
            candidate_model_id: "ornith".into(),
            synthesis_model_id: "ornith".into(),
            candidates: 2,
            max_concurrent: 3,
            max_total_attempts: 4,
            required_capabilities: BTreeSet::from(["coding".into(), "tool_calls".into()]),
            synthesis_fallback: Some(SynthesisFallback {
                model_id: "gpt-6-luna".into(),
                on_failures: vec![FailureReason::TestFail, FailureReason::ContextExhausted],
            }),
        };

        let strat_req = StrategyReservationRequest {
            run_id: "strat-run-1".into(),
            contract_digest: contract_digest.clone(),
            baseline_sha: "a".repeat(40),
            oracle_digest: sha256_tag('9'),
            owner: PrincipalId::new("coordinator-1").expect("owner"),
            incarnation: "inc-strat-1".into(),
            attempt_id: AttemptId::new("attempt-strat-1").expect("attempt_id"),
            account_id: AccountId::new("acct-inference").expect("account_id"),
            unit: CurrencyUnit::new("USD", 4).expect("unit"),
            per_unit_budgets: BTreeMap::from([
                ("ornith".into(), MinorUnits::new(10)),
                ("gpt-6-luna".into(), MinorUnits::new(250)),
            ]),
            reservation_id: "res-strat-1".into(),
            reservation_event_id: "evt-strat-1".into(),
            correlation_id: "corr-strat-1".into(),
        };

        let strat_decision = propose_strategy_slot_reservations(
            &best_of_config,
            &contract,
            &strat_req,
            &registry,
            &observed,
            &ledger,
            105,
        )
        .expect("strategy slot reservation");
        let strat_proposal = match strat_decision {
            StrategySlotDecision::Ready { proposal } => *proposal,
            other => panic!("expected Ready strategy proposal, got {other:?}"),
        };
        assert!(strat_proposal.proposal_only);
        assert!(strat_proposal.writer_atomicity_required);
        assert!(!strat_proposal.execution_granted);
        // 2 variants + 1 synthesis on ornith = 3 slots * 10 = 30 minor units reserved.
        assert_eq!(strat_proposal.plan.reserved_slots["ornith"], 3);
        assert_eq!(
            strat_proposal
                .next_ledger
                .reservations
                .get("res-strat-1")
                .expect("res-strat-1")
                .original,
            MinorUnits::new(30)
        );

        // Compare two variant outcomes:
        // Variant 0 has an authenticated custody receipt in `TrustedCustodyVerifierAdapter` and independent verifier.
        // Variant 1 has valid-looking deserializable fields (`claimed_checks_passed: true` + shaped digests + distinct principal strings),
        // but NO authenticated receipt in `TrustedCustodyVerifierAdapter` -> must be downgraded to ReconciledFailure!
        let v0 = &strat_proposal.plan.variants[0];
        let v1 = &strat_proposal.plan.variants[1];
        let cand0 = CandidateRef {
            commit_sha: "b".repeat(40),
            tree_sha: "c".repeat(40),
            artifact: diagnostic_ref('5'),
        };
        let cand1 = CandidateRef {
            commit_sha: "d".repeat(40),
            tree_sha: "e".repeat(40),
            artifact: diagnostic_ref('6'),
        };

        let attempt_v0 = AttemptId::new("attempt-v0").expect("attempt-v0");
        let attempt_v1 = AttemptId::new("attempt-v1").expect("attempt-v1");
        let worker_v0 = PrincipalId::new("worker-v0").expect("worker-v0");
        let worker_v1 = PrincipalId::new("worker-v1").expect("worker-v1");

        let strat_task = TaskView {
            contract: contract.clone(),
            state: SchedulingState::Running,
            attempt_id: Some(attempt_v0.clone()),
            owner: Some(worker_v0.clone()),
            candidate_ref: None,
            lifecycle: Some(TaskLifecycleView {
                revision: 2,
                attempts: BTreeMap::from([
                    (attempt_v0.clone(), worker_v0.clone()),
                    (attempt_v1.clone(), worker_v1.clone()),
                ]),
                closure_digest: None,
                decision: None,
                reason: None,
            }),
        };

        let entries = vec![
            VariantCandidateSubmission {
                unit_id: v0.id.clone(),
                attempt_id: attempt_v0.clone(),
                worker_principal: worker_v0.clone(),
                report: VariantReport {
                    unit_id: v0.id.clone(),
                    original: strat_proposal.plan.original.clone(),
                    outcome: VariantOutcome::Candidate {
                        candidate: cand0.clone(),
                        diagnostic: diagnostic_ref('7'),
                    },
                },
                claimed_verification: Some(CandidateDecisionEvidence {
                    contract_digest: contract_digest.clone(),
                    verification_policy_digest: sha256_tag('1'),
                    receipt_digest: sha256_tag('2'),
                    custody_digest: sha256_tag('3'),
                    closure_digest: sha256_tag('4'),
                    source_commit_sha: cand0.commit_sha.clone(),
                    source_tree_sha: cand0.tree_sha.clone(),
                    verifier: PrincipalId::new("independent-verifier").expect("verifier"),
                }),
                claimed_checks_passed: true,
            },
            VariantCandidateSubmission {
                unit_id: v1.id.clone(),
                attempt_id: attempt_v1.clone(),
                worker_principal: worker_v1.clone(),
                report: VariantReport {
                    unit_id: v1.id.clone(),
                    original: strat_proposal.plan.original.clone(),
                    outcome: VariantOutcome::Candidate {
                        candidate: cand1.clone(),
                        diagnostic: diagnostic_ref('8'),
                    },
                },
                // Distinct verifier string and shaped digests in raw JSON, but unattested by custody adapter!
                claimed_verification: Some(CandidateDecisionEvidence {
                    contract_digest: contract_digest.clone(),
                    verification_policy_digest: sha256_tag('1'),
                    receipt_digest: sha256_tag('2'),
                    custody_digest: sha256_tag('3'),
                    closure_digest: sha256_tag('4'),
                    source_commit_sha: cand1.commit_sha.clone(),
                    source_tree_sha: cand1.tree_sha.clone(),
                    verifier: PrincipalId::new("other-untrusted-verifier").expect("other-verifier"),
                }),
                claimed_checks_passed: true,
            },
        ];

        // With UntrustedProposalCustodyAdapter, BOTH candidates are downgraded to ReconciledFailure.
        let (_, untrusted_summary) = compare_candidates_and_plan_synthesis(
            &strat_proposal.plan,
            &strat_task,
            &entries,
            &UntrustedProposalCustodyAdapter,
            &registry,
            &observed,
            106,
        )
        .expect("untrusted comparison");
        assert!(untrusted_summary.custody_attested_units.is_empty());
        assert_eq!(untrusted_summary.downgraded_to_failure_units.len(), 2);
        assert!(untrusted_summary.proposal_only);
        assert!(!untrusted_summary.acceptance_granted);
        assert!(!untrusted_summary.execution_granted);

        // With TrustedCustodyVerifierAdapter holding a receipt ONLY for v0, only v0 enters synthesis.
        let valid_v0_receipt = AuthenticatedCandidateReceipt {
            unit_id: v0.id.clone(),
            attempt_id: attempt_v0.clone(),
            worker_principal: worker_v0.clone(),
            checks_passed: true,
            contract_digest: contract_digest.clone(),
            verification_policy_digest: sha256_tag('1'),
            commit_sha: cand0.commit_sha.clone(),
            tree_sha: cand0.tree_sha.clone(),
            receipt_digest: sha256_tag('2'),
            custody_digest: sha256_tag('3'),
            closure_digest: sha256_tag('4'),
            verifier: PrincipalId::new("independent-verifier").expect("verifier"),
        };
        let custody_verifier =
            TrustedCustodyVerifierAdapter::new().with_receipt(valid_v0_receipt.clone());

        // Regression tests for Bug 3:
        // (a) Substituting `submission.worker_principal` in raw JSON is rejected!
        let mut substituted_worker_entries = entries.clone();
        substituted_worker_entries[0].worker_principal =
            PrincipalId::new("impostor-worker").expect("impostor");
        compare_candidates_and_plan_synthesis(
            &strat_proposal.plan,
            &strat_task,
            &substituted_worker_entries,
            &custody_verifier,
            &registry,
            &observed,
            106,
        )
        .expect_err("substituting submission.worker_principal must be rejected");

        // (b) Passing `claimed_checks_passed: true` when `receipt.checks_passed == false` is rejected!
        let failed_receipt_verifier =
            TrustedCustodyVerifierAdapter::new().with_receipt(AuthenticatedCandidateReceipt {
                checks_passed: false,
                ..valid_v0_receipt.clone()
            });
        compare_candidates_and_plan_synthesis(
            &strat_proposal.plan,
            &strat_task,
            &entries,
            &failed_receipt_verifier,
            &registry,
            &observed,
            106,
        )
        .expect_err("claimed_checks_passed: true against checks_passed: false receipt must fail");

        // (c) Mismatched `verification_policy_digest` or self-verified `verifier == receipt.worker_principal` is rejected!
        let bad_policy_verifier =
            TrustedCustodyVerifierAdapter::new().with_receipt(AuthenticatedCandidateReceipt {
                verification_policy_digest: sha256_tag('a'),
                ..valid_v0_receipt.clone()
            });
        compare_candidates_and_plan_synthesis(
            &strat_proposal.plan,
            &strat_task,
            &entries,
            &bad_policy_verifier,
            &registry,
            &observed,
            106,
        )
        .expect_err("mismatched verification_policy_digest must fail");

        let self_verified_receipt_verifier =
            TrustedCustodyVerifierAdapter::new().with_receipt(AuthenticatedCandidateReceipt {
                verifier: worker_v0.clone(),
                ..valid_v0_receipt.clone()
            });
        compare_candidates_and_plan_synthesis(
            &strat_proposal.plan,
            &strat_task,
            &entries,
            &self_verified_receipt_verifier,
            &registry,
            &observed,
            106,
        )
        .expect_err("verifier == receipt.worker_principal must fail");

        // (d) Unowned worker not recorded in authoritative `TaskView` (`task.lifecycle.attempts`) is rejected!
        let mut unowned_task = strat_task.clone();
        unowned_task.lifecycle = Some(TaskLifecycleView {
            revision: 2,
            attempts: BTreeMap::from([(
                attempt_v0.clone(),
                PrincipalId::new("different-owner").expect("different-owner"),
            )]),
            closure_digest: None,
            decision: None,
            reason: None,
        });
        compare_candidates_and_plan_synthesis(
            &strat_proposal.plan,
            &unowned_task,
            &entries,
            &custody_verifier,
            &registry,
            &observed,
            106,
        )
        .expect_err(
            "receipt worker_principal not matching authoritative TaskView ownership must fail",
        );

        let (synth_decision, summary) = compare_candidates_and_plan_synthesis(
            &strat_proposal.plan,
            &strat_task,
            &entries,
            &custody_verifier,
            &registry,
            &observed,
            106,
        )
        .expect("compare and plan synthesis");
        assert_eq!(summary.custody_attested_units, vec![v0.id.clone()]);
        assert_eq!(summary.downgraded_to_failure_units, vec![v1.id.clone()]);
        assert!(summary.proposal_only);
        assert!(!summary.acceptance_granted);
        assert!(!summary.execution_granted);

        let synth_unit = match synth_decision {
            SynthesisDecision::Ready { unit } => *unit,
            other => panic!("expected Ready synthesis unit, got {other:?}"),
        };
        assert_eq!(synth_unit.candidate_inputs, vec![cand0]);

        // When primary synthesis on ornith fails with TestFail after 1 synthesis attempt,
        // ornith still has 1 tier attempt remaining (task_max_attempts = 2), so fallback waits
        // with RegistryRouteRequired rather than prematurely escalating to Luna.
        let in_tier_failure = QualifiedSynthesisFailure {
            unit_id: synth_unit.id.clone(),
            original: strat_proposal.plan.original.clone(),
            reason: FailureReason::TestFail,
            qualified: true,
            diagnostic: diagnostic_ref('f'),
            synthesis_attempts_by_tier: BTreeMap::from([(0, 1)]),
            total_attempts_used: 3,
        };
        let in_tier_decision = propose_synthesis_fallback_reservation(
            &strat_proposal.plan,
            &synth_unit,
            &in_tier_failure,
            &registry,
            &observed,
            &strat_proposal.next_ledger,
            PrincipalId::new("coordinator-1").expect("owner"),
            "inc-strat-1".into(),
            AttemptId::new("attempt-synth-in-tier").expect("attempt_id"),
            AccountId::new("acct-inference").expect("account_id"),
            CurrencyUnit::new("USD", 4).expect("unit"),
            MinorUnits::new(250),
            "res-synth-in-tier".into(),
            "evt-synth-in-tier".into(),
            "corr-synth-in-tier".into(),
            108,
        )
        .expect("in-tier synthesis check");
        assert!(matches!(
            in_tier_decision,
            SynthesisFallbackSlotDecision::Waiting {
                reason: StrategyWait::RegistryRouteRequired
            }
        ));

        // When primary synthesis on ornith fails with ContextExhausted (or exhausts tier cap),
        // it escalates to gpt-6-luna and reserves the Luna slot + budget!
        let synth_failure = QualifiedSynthesisFailure {
            unit_id: synth_unit.id.clone(),
            original: strat_proposal.plan.original.clone(),
            reason: FailureReason::ContextExhausted,
            qualified: true,
            diagnostic: diagnostic_ref('f'),
            synthesis_attempts_by_tier: BTreeMap::from([(0, 1)]),
            total_attempts_used: 3,
        };

        let fallback_decision = propose_synthesis_fallback_reservation(
            &strat_proposal.plan,
            &synth_unit,
            &synth_failure,
            &registry,
            &observed,
            &strat_proposal.next_ledger,
            PrincipalId::new("coordinator-1").expect("owner"),
            "inc-strat-1".into(),
            AttemptId::new("attempt-synth-fallback-1").expect("attempt_id"),
            AccountId::new("acct-inference").expect("account_id"),
            CurrencyUnit::new("USD", 4).expect("unit"),
            MinorUnits::new(250),
            "res-synth-fallback-1".into(),
            "evt-synth-fallback-1".into(),
            "corr-synth-fallback-1".into(),
            108,
        )
        .expect("synthesis fallback reservation");

        let fallback_proposal = match fallback_decision {
            SynthesisFallbackSlotDecision::Ready { proposal } => *proposal,
            other => panic!("expected Ready synthesis fallback proposal, got {other:?}"),
        };
        assert_eq!(fallback_proposal.unit.model_id, "gpt-6-luna");
        assert_eq!(fallback_proposal.slot_claim.model_id, "gpt-6-luna");
        assert_eq!(fallback_proposal.updated_capacity.in_use["gpt-6-luna"], 2);
        assert!(fallback_proposal.proposal_only);
        assert!(fallback_proposal.writer_atomicity_required);
        assert!(!fallback_proposal.execution_granted);
    }

    #[test]
    fn auth_transport_and_unknown_model_failures_require_repair_and_never_escalate() {
        let registry = ornith_luna_registry();
        let task = ready_task(4);
        let observed = observed_slots(&registry, Some(1), Some(0));
        let ledger = funded_ledger(1_000);

        let proposal1 = match propose_model_slot_reservation(
            &registry,
            &task,
            &TaskModelAttemptHistory::default(),
            &base_policy(1, true),
            &observed,
            &ledger,
            100,
        )
        .expect("attempt 1")
        {
            ModelSlotDecision::Ready { proposal } => *proposal,
            other => panic!("expected Ready, got {other:?}"),
        };
        let (report1, verifier1) = build_authenticated_settlement(
            &proposal1.next_ledger,
            &proposal1.slot_claim,
            "res-1",
            "evt-settle-1",
            MinorUnits::new(0),
            UsageDisposition::ConfirmedNoUsage,
            "receipt:repair-needed",
        );
        let settled1 = settle_model_slot_attempt(
            &proposal1.next_ledger,
            &proposal1.updated_capacity,
            &proposal1.slot_claim,
            "res-1",
            "evt-settle-1",
            &report1,
            &verifier1,
        )
        .expect("settle attempt 1");
        let ledger = settled1.proposed_ledger;

        for repair_kind in [
            TaskExecutionFailureKind::SetupError,
            TaskExecutionFailureKind::AuthenticationError,
            TaskExecutionFailureKind::UnknownModelError,
            TaskExecutionFailureKind::TransportError,
        ] {
            let history = TaskModelAttemptHistory {
                attempts: vec![ModelAttemptRecord {
                    attempt_id: AttemptId::new("attempt-1").expect("attempt_id"),
                    model_id: "ornith".into(),
                    tier: 0,
                    reservation_id: "res-1".into(),
                    contract_revision: 1,
                    contract_digest: proposal1.slot_claim.contract_digest.clone(),
                    failure: Some(AttemptFailureEvidence::from_classified(
                        repair_kind,
                        true,
                        diagnostic_ref('a'),
                        sha256_tag('b'),
                    )),
                }],
            };
            let decision = propose_model_slot_reservation(
                &registry,
                &task,
                &history,
                &base_policy(2, true),
                &observed,
                &ledger,
                102,
            )
            .expect("repair failure evaluation");
            assert!(matches!(
                decision,
                ModelSlotDecision::Waiting {
                    model_id: Some(ref id),
                    reason: ModelSelectionWait::RegistryWait(WaitReason::SetupRequired),
                } if id == "ornith"
            ));
        }
    }

    #[test]
    fn capacity_fallback_task_max_attempts_budget_cap_and_stale_observations_are_enforced() {
        let registry = ornith_luna_registry();
        let task = ready_task(1);
        // ornith is at full concurrency (16/16), luna has free slots (1/4 used).
        let full_ornith = observed_slots(&registry, Some(16), Some(1));
        let ledger = funded_ledger(1_000);

        // Without allow_capacity_fallback, queue waits on ornith capacity rather than spilling to Luna.
        let wait_decision = propose_model_slot_reservation(
            &registry,
            &task,
            &TaskModelAttemptHistory::default(),
            &base_policy(1, true),
            &full_ornith,
            &ledger,
            105,
        )
        .expect("bounded capacity wait");
        assert!(matches!(
            wait_decision,
            ModelSlotDecision::Waiting {
                model_id: Some(ref id),
                reason: ModelSelectionWait::RegistryWait(WaitReason::CapacityOrUnavailable),
            } if id == "ornith"
        ));

        // With allow_capacity_fallback = true, it routes to gpt-6-luna and reserves a Luna slot.
        let mut fallback_policy = base_policy(1, true);
        fallback_policy.allow_capacity_fallback = true;
        let fallback_decision = propose_model_slot_reservation(
            &registry,
            &task,
            &TaskModelAttemptHistory::default(),
            &fallback_policy,
            &full_ornith,
            &ledger,
            105,
        )
        .expect("capacity fallback to Luna");
        let proposal1 = match fallback_decision {
            ModelSlotDecision::Ready { proposal } => *proposal,
            other => panic!("expected Ready on capacity fallback, got {other:?}"),
        };
        assert_eq!(proposal1.selected_model_id, "gpt-6-luna");

        // Settle attempt 1; since task.contract.max_attempts == 1, attempt 2 hits TaskAttemptLimitReached.
        let (report1, verifier1) = build_authenticated_settlement(
            &proposal1.next_ledger,
            &proposal1.slot_claim,
            "res-1",
            "evt-settle-1",
            MinorUnits::new(250),
            UsageDisposition::SettledAndTerminated,
            "receipt:attempt-1",
        );
        let settled1 = settle_model_slot_attempt(
            &proposal1.next_ledger,
            &proposal1.updated_capacity,
            &proposal1.slot_claim,
            "res-1",
            "evt-settle-1",
            &report1,
            &verifier1,
        )
        .expect("settle attempt 1");
        let ledger = settled1.proposed_ledger;
        let history = TaskModelAttemptHistory {
            attempts: vec![ModelAttemptRecord {
                attempt_id: AttemptId::new("attempt-1").expect("attempt_id"),
                model_id: "gpt-6-luna".into(),
                tier: 1,
                reservation_id: "res-1".into(),
                contract_revision: 1,
                contract_digest: proposal1.slot_claim.contract_digest.clone(),
                failure: Some(AttemptFailureEvidence::from_classified(
                    TaskExecutionFailureKind::TaskCheckFailed,
                    true,
                    diagnostic_ref('c'),
                    sha256_tag('d'),
                )),
            }],
        };
        let cap_decision = propose_model_slot_reservation(
            &registry,
            &task,
            &history,
            &base_policy(2, true),
            &full_ornith,
            &ledger,
            106,
        )
        .expect("task attempt limit check");
        assert!(matches!(
            cap_decision,
            ModelSlotDecision::Waiting {
                reason: ModelSelectionWait::TaskAttemptLimitReached {
                    used: 1,
                    max_attempts: 1
                },
                ..
            }
        ));

        // Stale observation tick fails closed.
        let stale_err = propose_model_slot_reservation(
            &registry,
            &ready_task(4),
            &TaskModelAttemptHistory::default(),
            &base_policy(2, true),
            &full_ornith,
            &ledger,
            121,
        )
        .expect_err("stale observation rejected");
        assert!(matches!(
            stale_err,
            ModelSelectionError::StaleObservation { .. }
        ));

        // Insufficient budget limit fails closed through ReservationError::LimitExceeded.
        let low_ledger = funded_ledger(5);
        let budget_err = propose_model_slot_reservation(
            &registry,
            &ready_task(4),
            &TaskModelAttemptHistory::default(),
            &base_policy(1, true),
            &observed_slots(&registry, Some(0), Some(0)),
            &low_ledger,
            105,
        )
        .expect_err("budget limit exceeded");
        assert!(matches!(
            budget_err,
            ModelSelectionError::Reservation(ReservationError::LimitExceeded("account"))
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn async_server_handler_reads_private_registry_and_proposes_slot_reservation() {
        use std::os::unix::fs::DirBuilderExt;
        let dir = std::env::temp_dir().join(format!(
            "admiralty-model-selection-test-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .expect("private test dir");
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(dir.clone());

        let file = RegistryFile::new(dir.join("models.json")).expect("registry file");
        let reg = ornith_luna_registry();
        let persisted = file.replace("0", reg.models).expect("persist registry");
        let observed = observed_slots(&persisted, Some(1), Some(0));

        let Json(decision) = select_and_propose_model_slot(
            file,
            ready_task(3),
            TaskModelAttemptHistory::default(),
            base_policy(1, true),
            observed,
            funded_ledger(500),
            105,
        )
        .await
        .expect("async slot proposal succeeds");

        match decision {
            ModelSlotDecision::Ready { proposal } => {
                assert_eq!(proposal.selected_model_id, "ornith");
                assert_eq!(proposal.updated_capacity.in_use["ornith"], 2);
                assert!(proposal.proposal_only);
                assert!(proposal.writer_atomicity_required);
                assert!(!proposal.execution_granted);
            }
            other => panic!("expected Ready from async handler, got {other:?}"),
        }
    }

    #[test]
    #[ignore]
    fn model_admission_fake_child() {
        let marker = std::env::args()
            .skip(1)
            .find(|arg| arg.starts_with("MODEL_ADMISSION_MARKER="));
        if let Some(marker) = marker {
            let _ = std::fs::write(
                marker.trim_start_matches("MODEL_ADMISSION_MARKER="),
                b"admitted\n",
            );
        }
        let exit_code = std::env::args()
            .skip(1)
            .find(|arg| arg.starts_with("MODEL_ADMISSION_EXIT_CODE="))
            .and_then(|arg| {
                arg.trim_start_matches("MODEL_ADMISSION_EXIT_CODE=")
                    .parse::<i32>()
                    .ok()
            })
            .unwrap_or(0);
        println!("admitted model execution output");
        if exit_code != 0 {
            std::process::exit(exit_code);
        }
    }

    #[derive(Clone, Debug)]
    struct TestKernelPermitAuthority {
        active_permit_id: String,
        active_reservation_ref: String,
        active_host_incarnation: String,
        revoked: bool,
    }

    impl TestKernelPermitAuthority {
        fn for_claims(claims: &ResourcePermitClaims) -> Arc<dyn ResourcePermitAuthority> {
            Arc::new(Self {
                active_permit_id: claims.permit_id.clone(),
                active_reservation_ref: claims.reservation_ref.clone(),
                active_host_incarnation: claims.host_incarnation.clone(),
                revoked: false,
            })
        }

        fn revoked_for_claims(claims: &ResourcePermitClaims) -> Arc<dyn ResourcePermitAuthority> {
            Arc::new(Self {
                active_permit_id: claims.permit_id.clone(),
                active_reservation_ref: claims.reservation_ref.clone(),
                active_host_incarnation: claims.host_incarnation.clone(),
                revoked: true,
            })
        }
    }

    impl ResourcePermitAuthority for TestKernelPermitAuthority {
        fn is_current(&self, claims: &ResourcePermitClaims) -> bool {
            !self.revoked
                && claims.permit_id == self.active_permit_id
                && claims.reservation_ref == self.active_reservation_ref
                && claims.host_incarnation == self.active_host_incarnation
                && claims.expires_at_unix_ms > system_now_unix_ms()
                && claims.lease_expires_at_unix_ms > system_now_unix_ms()
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn build_prepared_command_for_proposal(
        proposal: &SlotReservationProposal,
        workspace: &std::path::Path,
        spool_dir: &std::path::Path,
        marker: &std::path::Path,
        run_id: &str,
        provider: &str,
        model: &str,
        permit_ref: &str,
    ) -> PreparedCommand {
        build_prepared_command_with_exit_code(
            proposal, workspace, spool_dir, marker, run_id, provider, model, permit_ref, 0,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn build_prepared_command_with_exit_code(
        proposal: &SlotReservationProposal,
        workspace: &std::path::Path,
        spool_dir: &std::path::Path,
        marker: &std::path::Path,
        run_id: &str,
        provider: &str,
        model: &str,
        permit_ref: &str,
        exit_code: i32,
    ) -> PreparedCommand {
        use admiralty_core::SourceIdentity;
        use admiralty_runtime::session::LaunchSpec;

        let identity = ExecutionIdentity {
            project_id: proposal.slot_claim.project_id.clone(),
            root_id: proposal.slot_claim.root_id.clone(),
            task_id: proposal.slot_claim.task_id.clone(),
            attempt_id: proposal.slot_claim.attempt_id.clone(),
            contract_digest: proposal.slot_claim.contract_digest.clone(),
            context_digest: sha256_tag('1'),
            candidate_digest: sha256_tag('2'),
            verification_policy_digest: sha256_tag('3'),
            evidence_source: SourceIdentity {
                producer_id: "model-admission-test".into(),
                incarnation: "inc-1".into(),
                sequence: "1".into(),
            },
            workspace: workspace.to_path_buf(),
            provider: provider.into(),
            model: model.into(),
            run_id: run_id.into(),
            resource_permit_ref: permit_ref.into(),
        };
        let spec = LaunchSpec {
            run_id: run_id.into(),
            program: std::env::current_exe().expect("test binary"),
            args: vec![
                "--exact".into(),
                "model_selection::tests::model_admission_fake_child".into(),
                "--ignored".into(),
                "--nocapture".into(),
                "--".into(),
                format!("MODEL_ADMISSION_MARKER={}", marker.display()),
                format!("MODEL_ADMISSION_EXIT_CODE={exit_code}"),
            ],
            cwd: workspace.to_path_buf(),
            spool_dir: spool_dir.to_path_buf(),
        };
        PreparedCommand::new(identity, spec, vec![]).expect("valid prepared command")
    }

    fn sample_permit_claims_for_proposal(
        proposal: &SlotReservationProposal,
        permit_id: &str,
        kernel_reservation_id: &str,
    ) -> ResourcePermitClaims {
        use admiralty_core::nodes::NodeId;

        let node_id = proposal
            .slot_claim
            .node_id
            .clone()
            .unwrap_or_else(|| "node-ornith-1".into());
        ResourcePermitClaims {
            issuer_ref: "authority-kernel-1".into(),
            permit_id: permit_id.into(),
            reservation_ref: kernel_reservation_id.into(),
            identity: AdmissionIdentity {
                project_id: proposal.slot_claim.project_id.clone(),
                task_id: proposal.slot_claim.task_id.clone(),
                attempt_id: proposal.slot_claim.attempt_id.clone(),
                node_id: NodeId::new(node_id).expect("valid node_id"),
                lease_id: "lease-ornith-1".into(),
            },
            host_incarnation: "host-incarnation-1".into(),
            expires_at_unix_ms: 4_000_000_000_000,
            lease_expires_at_unix_ms: 4_000_000_000_000,
            registered_cpu_scope: [0u32, 1u32].into_iter().collect(),
            cpu_set: [0u32].into_iter().collect(),
            memory_max_bytes: 512 * 1024 * 1024,
            max_tasks: 16,
            max_concurrency: 2,
            launch_spec_digest: sha256_tag('a'),
            worker_environment_digest: sha256_tag('b'),
            backend_config_digest: sha256_tag('c'),
        }
    }

    struct PrivateTestWorkspace(std::path::PathBuf);
    impl Drop for PrivateTestWorkspace {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn private_temp_workspace() -> (PrivateTestWorkspace, std::path::PathBuf) {
        use std::os::unix::fs::DirBuilderExt;
        let dir = std::env::temp_dir().join(format!(
            "admiralty-model-admission-test-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&dir)
            .expect("private test workspace");
        let canonical = std::fs::canonicalize(&dir).expect("canonical workspace");
        (PrivateTestWorkspace(dir), canonical)
    }

    #[test]
    fn runtime_execution_admission_gate_launches_and_settles_measured_and_unknown_post_run_evidence()
     {
        use admiralty_runtime::workspace::registry::NodeRef;

        let registry = ornith_luna_registry();
        let task = ready_task(3);
        let observed = observed_slots(&registry, Some(1), Some(0));
        let ledger0 = funded_ledger(1_000);
        let proposal = match propose_model_slot_reservation(
            &registry,
            &task,
            &TaskModelAttemptHistory::default(),
            &base_policy(1, true),
            &observed,
            &ledger0,
            105,
        )
        .expect("slot reservation proposal")
        {
            ModelSlotDecision::Ready { proposal } => *proposal,
            other => panic!("expected Ready, got {other:?}"),
        };

        let permit_claims =
            sample_permit_claims_for_proposal(&proposal, "permit-cpu-104", "res-kernel-1");
        let permit_authority = TestKernelPermitAuthority::for_claims(&permit_claims);
        let linked = propose_linked_kernel_resource_reservation(
            &proposal,
            &proposal.next_ledger,
            &permit_claims,
            "evt-reserve-kernel-1",
            "corr-kernel-1",
            MinorUnits::new(1),
        )
        .expect("linked kernel resource reservation succeeds");

        let expected_inference_digest =
            content_digest(&proposal.slot_claim).expect("inference digest");
        let expected_kernel_digest =
            native_resource_claims_digest(&permit_claims).expect("kernel digest");
        assert_ne!(expected_inference_digest, expected_kernel_digest);
        assert_eq!(
            linked.inference_reservation.scope.resource_claims_digest,
            expected_inference_digest
        );
        assert_eq!(
            linked.kernel_reservation.scope.resource_claims_digest,
            expected_kernel_digest
        );

        let (_cleanup, workspace) = private_temp_workspace();
        std::fs::create_dir_all(workspace.join("crates/admiralty-server/src")).expect("owned dir");
        let node_id = proposal
            .slot_claim
            .node_id
            .clone()
            .unwrap_or_else(|| "node-ornith-1".into());
        let workspace_spec = WorkspaceSpec {
            node_id: NodeRef::new(node_id).expect("node_id"),
            root_id: proposal.slot_claim.root_id.clone(),
            project_id: proposal.slot_claim.project_id.clone(),
            workspace: workspace.clone(),
            owned_paths: vec![std::path::PathBuf::from("crates/admiralty-server/src")],
            forbidden_paths: vec![],
        };
        let marker = workspace.join("admitted-marker");
        let spool = workspace.join("spool-run-1");
        let provider_str = provider_snake_case(&proposal.provider);
        let command = build_prepared_command_for_proposal(
            &proposal,
            &workspace,
            &spool,
            &marker,
            "run-admitted-1",
            provider_str,
            &proposal.selected_model_id,
            "permit-cpu-104",
        );
        let inference_reservation = linked.inference_reservation.clone();
        let kernel_reservation = linked.kernel_reservation.clone();
        let gate = ModelExecutionAdmissionGate::new(
            registry.clone(),
            observed.clone(),
            proposal.clone(),
            linked.next_ledger.clone(),
            105,
        )
        .with_linked_reservations_and_authority(linked.clone(), Arc::clone(&permit_authority));
        let adapter = ExecutionAdapter::new(gate.clone(), 65_536);
        adapter
            .launch(&command, &workspace_spec, &kernel_reservation)
            .expect(
                "admitted execution launch succeeds with linked kernel + inference reservations",
            );
        let evidence = adapter
            .finish("run-admitted-1")
            .expect("finish admitted run");
        assert!(matches!(
            evidence.outcome(),
            ExecutionOutcome::CandidateSuccess { .. }
        ));
        assert_eq!(
            std::fs::read(&marker).ok().as_deref(),
            Some(b"admitted\n".as_slice())
        );

        // Also run a short-lived non-zero exit process to verify ExecutionOutcome::Failed accounting.
        let failed_marker = workspace.join("failed-marker");
        let failed_spool = workspace.join("spool-run-failed-1");
        let failed_command = build_prepared_command_with_exit_code(
            &proposal,
            &workspace,
            &failed_spool,
            &failed_marker,
            "run-admitted-failed-1",
            provider_str,
            &proposal.selected_model_id,
            "permit-cpu-104",
            17,
        );
        adapter
            .launch(&failed_command, &workspace_spec, &kernel_reservation)
            .expect("admitted failed-outcome run launch succeeds");
        let failed_evidence = adapter
            .finish("run-admitted-failed-1")
            .expect("finish failed-outcome run");
        assert!(matches!(
            failed_evidence.outcome(),
            ExecutionOutcome::Failed {
                exit_code: Some(17),
                ..
            }
        ));

        // Deserialized / unauthenticated ObservedPostRunUsage claiming ConfirmedNoUsage (0)
        // with all-true closure booleans NEVER releases the reservation or slot for either
        // CandidateSuccess or Failed runs.
        let forged_zero_usage: ObservedPostRunUsage = serde_json::from_str(
            r#"{
                "kind": "measured",
                "cumulative_amount": "0",
                "disposition": "confirmed_no_usage",
                "usage_complete": true,
                "effects_reconciled": true,
                "resource_claims_reconciled": true,
                "evidence_ref": "forged:deserialized-zero"
            }"#,
        )
        .expect("deserialize ObservedPostRunUsage");
        for ev in [&evidence, &failed_evidence] {
            let unauth_held = settle_runtime_execution_evidence(
                ev,
                &proposal,
                &linked,
                &linked.next_ledger,
                &proposal.updated_capacity,
                "res-1",
                "evt-unauth-forged-zero",
                &forged_zero_usage,
                &UnauthenticatedPostRunUsageVerifier,
            )
            .expect("unauthenticated verifier retains liability conservatively");
            assert!(!unauth_held.settlement_proposal.slot_released);
            assert!(unauth_held.committed_ledger.reservations["res-1"].outstanding);
            assert_eq!(
                unauth_held.committed_ledger.reservations["res-1"].settled,
                MinorUnits::new(0)
            );
            assert_eq!(unauth_held.committed_capacity.in_use["ornith"], 2);
            assert!(unauth_held.in_memory_reducer_only);
            assert!(!unauth_held.durable_store_committed);
            assert!(!unauth_held.native_execution_qualified);

            // Empty AuthenticatedPostRunUsageVerifier rejects unauthenticated zero-usage release.
            assert!(
                settle_runtime_execution_evidence(
                    ev,
                    &proposal,
                    &linked,
                    &linked.next_ledger,
                    &proposal.updated_capacity,
                    "res-1",
                    "evt-auth-missing-receipt",
                    &forged_zero_usage,
                    &AuthenticatedPostRunUsageVerifier::new(),
                )
                .is_err()
            );
        }

        // Unknown / unpriced post-run usage NEVER fabricates zero-cost MinorUnits(0) settlement.
        for unpriced in [
            ObservedPostRunUsage::Unknown {
                reason: "telemetry delayed".into(),
                evidence_ref: "receipt:unknown-1".into(),
            },
            ObservedPostRunUsage::Unpriced {
                reason: "missing rate card".into(),
                evidence_ref: "receipt:unpriced-1".into(),
            },
        ] {
            let held = settle_runtime_execution_evidence(
                &evidence,
                &proposal,
                &linked,
                &linked.next_ledger,
                &proposal.updated_capacity,
                "res-1",
                "evt-postrun-held",
                &unpriced,
                &UnauthenticatedPostRunUsageVerifier,
            )
            .expect("unknown/unpriced usage stays held");
            assert!(!held.settlement_proposal.slot_released);
            assert!(held.committed_ledger.reservations["res-1"].outstanding);
            assert_eq!(
                held.committed_ledger.reservations["res-1"].settled,
                MinorUnits::new(0)
            );
            assert_eq!(held.committed_capacity.in_use["ornith"], 2);
            assert!(!held.native_execution_qualified);
        }

        // Independently authenticated post-run closure receipt commits the in-memory accounting
        // transition and releases the reserved slot, and exact replay is idempotent without double-release.
        let measured = ObservedPostRunUsage::Measured {
            cumulative_amount: MinorUnits::new(7),
            disposition: UsageDisposition::SettledAndTerminated,
            usage_complete: Some(true),
            effects_reconciled: Some(true),
            resource_claims_reconciled: Some(true),
            evidence_ref: "receipt:measured-7".into(),
        };
        let auth_receipt = AuthenticatedPostRunClosureReceipt::for_post_run_evidence(
            &evidence,
            &proposal,
            &linked,
            &inference_reservation,
            "evt-postrun-settle-1",
            MinorUnits::new(7),
            UsageDisposition::SettledAndTerminated,
            Some(true),
            Some(true),
            Some(true),
            "receipt:measured-7",
        )
        .expect("mint bound authenticated post-run closure receipt");
        let auth_verifier =
            AuthenticatedPostRunUsageVerifier::new().with_receipt(auth_receipt.clone());
        let settled = settle_runtime_execution_evidence(
            &evidence,
            &proposal,
            &linked,
            &linked.next_ledger,
            &proposal.updated_capacity,
            "res-1",
            "evt-postrun-settle-1",
            &measured,
            &auth_verifier,
        )
        .expect("authenticated measured post-run settlement succeeds");
        assert!(settled.settlement_proposal.slot_released);
        assert!(!settled.settlement_proposal.idempotent_replay);
        assert!(!settled.committed_ledger.reservations["res-1"].outstanding);
        assert_eq!(
            settled.committed_ledger.reservations["res-1"].settled,
            MinorUnits::new(7)
        );
        assert_eq!(settled.committed_capacity.in_use["ornith"], 1);
        assert!(settled.in_memory_reducer_only);
        assert!(!settled.durable_store_committed);
        assert!(!settled.native_execution_qualified);

        // Exact replay against the already-settled ledger/capacity is idempotent and does NOT double-release.
        let replayed = settle_runtime_execution_evidence(
            &evidence,
            &proposal,
            &linked,
            &settled.committed_ledger,
            &settled.committed_capacity,
            "res-1",
            "evt-postrun-settle-1",
            &measured,
            &auth_verifier,
        )
        .expect("exact replay of authenticated post-run settlement is idempotent");
        assert!(replayed.settlement_proposal.idempotent_replay);
        assert!(!replayed.settlement_proposal.slot_released);
        assert_eq!(replayed.committed_capacity.in_use["ornith"], 1);
        assert_eq!(replayed.committed_ledger, settled.committed_ledger);

        // Tampering with the receipt's kernel_resource_claims_digest fails closed.
        let mut tampered_receipt = auth_receipt;
        tampered_receipt.kernel_resource_claims_digest = sha256_tag('f');
        let tampered_verifier =
            AuthenticatedPostRunUsageVerifier::new().with_receipt(tampered_receipt);
        assert!(matches!(
            settle_runtime_execution_evidence(
                &evidence,
                &proposal,
                &linked,
                &linked.next_ledger,
                &proposal.updated_capacity,
                "res-1",
                "evt-postrun-settle-1",
                &measured,
                &tampered_verifier,
            ),
            Err(ModelSelectionError::Reservation(
                ReservationError::BindingMismatch
            ))
        ));

        // ExecutionOutcome::Unknown (capture bound exceeded) never fabricates zero-cost settlement.
        let spool_overflow = workspace.join("spool-run-overflow");
        let cmd_overflow = build_prepared_command_for_proposal(
            &proposal,
            &workspace,
            &spool_overflow,
            &marker,
            "run-overflow-1",
            provider_str,
            &proposal.selected_model_id,
            "permit-cpu-104",
        );
        let tiny_adapter = ExecutionAdapter::new(gate, 2);
        tiny_adapter
            .launch(&cmd_overflow, &workspace_spec, &kernel_reservation)
            .expect("launch overflow run");
        let unknown_evidence = tiny_adapter
            .finish("run-overflow-1")
            .expect("finish overflow run");
        assert!(matches!(
            unknown_evidence.outcome(),
            ExecutionOutcome::Unknown { .. }
        ));
        let zero_claim = ObservedPostRunUsage::Measured {
            cumulative_amount: MinorUnits::new(0),
            disposition: UsageDisposition::ConfirmedNoUsage,
            usage_complete: Some(true),
            effects_reconciled: Some(true),
            resource_claims_reconciled: Some(true),
            evidence_ref: "receipt:false-no-usage".into(),
        };
        assert!(
            settle_runtime_execution_evidence(
                &unknown_evidence,
                &proposal,
                &linked,
                &linked.next_ledger,
                &proposal.updated_capacity,
                "res-1",
                "evt-postrun-unknown-zero",
                &zero_claim,
                &UnauthenticatedPostRunUsageVerifier,
            )
            .is_err()
        );
    }

    #[test]
    fn runtime_execution_admission_gate_rejects_drifted_registry_stale_tick_disabled_model_mismatch_and_stopped_reservation()
     {
        use admiralty_runtime::workspace::registry::NodeRef;

        let registry = ornith_luna_registry();
        let task = ready_task(3);
        let observed = observed_slots(&registry, Some(1), Some(0));
        let ledger0 = funded_ledger(1_000);
        let proposal = match propose_model_slot_reservation(
            &registry,
            &task,
            &TaskModelAttemptHistory::default(),
            &base_policy(1, true),
            &observed,
            &ledger0,
            105,
        )
        .expect("slot reservation proposal")
        {
            ModelSlotDecision::Ready { proposal } => *proposal,
            other => panic!("expected Ready, got {other:?}"),
        };

        let permit_claims =
            sample_permit_claims_for_proposal(&proposal, "permit-cpu-104", "res-kernel-1");
        let permit_authority = TestKernelPermitAuthority::for_claims(&permit_claims);
        let linked = propose_linked_kernel_resource_reservation(
            &proposal,
            &proposal.next_ledger,
            &permit_claims,
            "evt-reserve-kernel-1",
            "corr-kernel-1",
            MinorUnits::new(1),
        )
        .expect("linked kernel resource reservation");

        let (_cleanup, workspace) = private_temp_workspace();
        std::fs::create_dir_all(workspace.join("crates/admiralty-server/src")).expect("owned dir");
        let node_id = proposal
            .slot_claim
            .node_id
            .clone()
            .unwrap_or_else(|| "node-ornith-1".into());
        let workspace_spec = WorkspaceSpec {
            node_id: NodeRef::new(node_id).expect("node_id"),
            root_id: proposal.slot_claim.root_id.clone(),
            project_id: proposal.slot_claim.project_id.clone(),
            workspace: workspace.clone(),
            owned_paths: vec![std::path::PathBuf::from("crates/admiralty-server/src")],
            forbidden_paths: vec![],
        };
        let marker = workspace.join("denied-marker");
        let spool = workspace.join("spool-denied");
        let provider_str = provider_snake_case(&proposal.provider);
        let command = build_prepared_command_for_proposal(
            &proposal,
            &workspace,
            &spool,
            &marker,
            "run-denied-1",
            provider_str,
            &proposal.selected_model_id,
            "permit-cpu-104",
        );
        let reservation = proposal.next_ledger.reservations["res-1"].clone();

        // 1. Drifted registry_revision rejected.
        let mut drifted_reg = registry.clone();
        drifted_reg.revision = "2".into();
        let gate_drift = ModelExecutionAdmissionGate::new(
            drifted_reg,
            observed.clone(),
            proposal.clone(),
            proposal.next_ledger.clone(),
            105,
        );
        assert!(matches!(
            ExecutionAdapter::new(gate_drift, 65_536).launch(
                &command,
                &workspace_spec,
                &reservation
            ),
            Err(ExecutionError::Denied(_))
        ));

        // 2. Expired slot observation window (current_tick > valid_through_tick) rejected.
        let gate_stale = ModelExecutionAdmissionGate::new(
            registry.clone(),
            observed.clone(),
            proposal.clone(),
            proposal.next_ledger.clone(),
            125,
        );
        assert!(matches!(
            ExecutionAdapter::new(gate_stale, 65_536).launch(
                &command,
                &workspace_spec,
                &reservation
            ),
            Err(ExecutionError::Denied(_))
        ));

        // 3. Disabled model rejected.
        let mut disabled_reg = registry.clone();
        disabled_reg
            .models
            .iter_mut()
            .find(|m| m.id == "ornith")
            .expect("ornith")
            .enabled = false;
        let gate_disabled = ModelExecutionAdmissionGate::new(
            disabled_reg,
            observed.clone(),
            proposal.clone(),
            proposal.next_ledger.clone(),
            105,
        );
        assert!(matches!(
            ExecutionAdapter::new(gate_disabled, 65_536).launch(
                &command,
                &workspace_spec,
                &reservation
            ),
            Err(ExecutionError::Denied(_))
        ));

        // 4. Provider or model mismatch rejected.
        let bad_provider_cmd = build_prepared_command_for_proposal(
            &proposal,
            &workspace,
            &spool,
            &marker,
            "run-denied-provider",
            "codex_cli",
            &proposal.selected_model_id,
            "permit-cpu-104",
        );
        let bad_model_cmd = build_prepared_command_for_proposal(
            &proposal,
            &workspace,
            &spool,
            &marker,
            "run-denied-model",
            provider_str,
            "gpt-6-luna",
            "permit-cpu-104",
        );
        let valid_gate = ModelExecutionAdmissionGate::new(
            registry.clone(),
            observed.clone(),
            proposal.clone(),
            proposal.next_ledger.clone(),
            105,
        );
        assert!(matches!(
            ExecutionAdapter::new(valid_gate.clone(), 65_536).launch(
                &bad_provider_cmd,
                &workspace_spec,
                &reservation
            ),
            Err(ExecutionError::Denied(_))
        ));
        assert!(matches!(
            ExecutionAdapter::new(valid_gate.clone(), 65_536).launch(
                &bad_model_cmd,
                &workspace_spec,
                &reservation
            ),
            Err(ExecutionError::Denied(_))
        ));

        // 5. Conflating kernel_reservation.scope.resource_claims_digest with inference_claims_digest
        // or stopping the linked inference reservation fails closed.
        let mut conflated_linked = linked.clone();
        conflated_linked
            .kernel_reservation
            .scope
            .resource_claims_digest = conflated_linked
            .inference_reservation
            .scope
            .resource_claims_digest
            .clone();
        let gate_conflated = ModelExecutionAdmissionGate::new(
            registry.clone(),
            observed.clone(),
            proposal.clone(),
            linked.next_ledger.clone(),
            105,
        )
        .with_linked_reservations_and_authority(
            conflated_linked.clone(),
            Arc::clone(&permit_authority),
        );
        assert!(matches!(
            ExecutionAdapter::new(gate_conflated, 65_536).launch(
                &command,
                &workspace_spec,
                &conflated_linked.kernel_reservation
            ),
            Err(ExecutionError::Denied(_))
        ));

        let mut stopped_inference_ledger = linked.next_ledger.clone();
        stopped_inference_ledger
            .reservations
            .get_mut("res-1")
            .expect("res-1")
            .stop_requested = true;
        let gate_stopped_inference = ModelExecutionAdmissionGate::new(
            registry.clone(),
            observed.clone(),
            proposal.clone(),
            stopped_inference_ledger,
            105,
        )
        .with_linked_reservations_and_authority(linked.clone(), Arc::clone(&permit_authority));
        assert!(matches!(
            ExecutionAdapter::new(gate_stopped_inference, 65_536).launch(
                &command,
                &workspace_spec,
                &linked.kernel_reservation
            ),
            Err(ExecutionError::Denied(_))
        ));

        // 6. Expired kernel permit_claims (expires_at_unix_ms = 0, lease_expires_at_unix_ms = 0,
        // or <= current_unix_ms), missing ResourcePermitAuthority, or revoked permit fails closed.
        for (exp_ms, lease_ms) in [
            (0, 4_000_000_000_000),
            (4_000_000_000_000, 0),
            (1_000, 1_000),
        ] {
            let mut expired_claims = permit_claims.clone();
            expired_claims.expires_at_unix_ms = exp_ms;
            expired_claims.lease_expires_at_unix_ms = lease_ms;
            assert!(
                propose_linked_kernel_resource_reservation(
                    &proposal,
                    &proposal.next_ledger,
                    &expired_claims,
                    "evt-reserve-kernel-expired",
                    "corr-kernel-expired",
                    MinorUnits::new(1),
                )
                .is_err()
            );

            let mut expired_linked = linked.clone();
            expired_linked.permit_claims.expires_at_unix_ms = exp_ms;
            expired_linked.permit_claims.lease_expires_at_unix_ms = lease_ms;
            let gate_expired = ModelExecutionAdmissionGate::new(
                registry.clone(),
                observed.clone(),
                proposal.clone(),
                linked.next_ledger.clone(),
                105,
            )
            .with_linked_reservations_and_authority(expired_linked, Arc::clone(&permit_authority));
            assert!(matches!(
                ExecutionAdapter::new(gate_expired, 65_536).launch(
                    &command,
                    &workspace_spec,
                    &linked.kernel_reservation
                ),
                Err(ExecutionError::Denied(_))
            ));
        }

        // Advance current_unix_ms past permit_claims.expires_at_unix_ms (4_000_000_000_000): denied.
        let gate_past_expiry = ModelExecutionAdmissionGate::new(
            registry.clone(),
            observed.clone(),
            proposal.clone(),
            linked.next_ledger.clone(),
            105,
        )
        .with_linked_reservations_and_authority(linked.clone(), Arc::clone(&permit_authority))
        .with_current_unix_ms(4_000_000_000_000);
        assert!(matches!(
            ExecutionAdapter::new(gate_past_expiry, 65_536).launch(
                &command,
                &workspace_spec,
                &linked.kernel_reservation
            ),
            Err(ExecutionError::Denied(_))
        ));

        // Missing ResourcePermitAuthority or revoked authority fails closed.
        let gate_no_authority = ModelExecutionAdmissionGate::new(
            registry.clone(),
            observed.clone(),
            proposal.clone(),
            linked.next_ledger.clone(),
            105,
        )
        .with_linked_reservations(linked.clone());
        assert!(matches!(
            ExecutionAdapter::new(gate_no_authority, 65_536).launch(
                &command,
                &workspace_spec,
                &linked.kernel_reservation
            ),
            Err(ExecutionError::Denied(_))
        ));

        let gate_revoked_authority = ModelExecutionAdmissionGate::new(
            registry,
            observed,
            proposal,
            linked.next_ledger.clone(),
            105,
        )
        .with_linked_reservations_and_authority(
            linked.clone(),
            TestKernelPermitAuthority::revoked_for_claims(&permit_claims),
        );
        assert!(matches!(
            ExecutionAdapter::new(gate_revoked_authority, 65_536).launch(
                &command,
                &workspace_spec,
                &linked.kernel_reservation
            ),
            Err(ExecutionError::Denied(_))
        ));

        // 7. Reservation with stop_requested == true or outstanding == false rejected.
        let mut stopped_res = reservation.clone();
        stopped_res.stop_requested = true;
        assert!(
            ExecutionAdapter::new(valid_gate.clone(), 65_536)
                .launch(&command, &workspace_spec, &stopped_res)
                .is_err()
        );
        let mut closed_res = reservation;
        closed_res.outstanding = false;
        assert!(
            ExecutionAdapter::new(valid_gate, 65_536)
                .launch(&command, &workspace_spec, &closed_res)
                .is_err()
        );
        assert!(!marker.exists());
    }
}
