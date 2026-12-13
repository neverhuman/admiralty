//! Opt-in autonomous engineering harness composition crate.
//!
//! Operates strictly under an explicit execution profile (initially
//! [`ExecutionProfile::TrustedLocal`]) loaded from an owner-only `0600` TOML
//! configuration file. Does not alter legacy `native_execution_qualified: false`
//! invariants on `/v1/*` or `/v2/fleet` endpoints.

pub mod admiral;
pub mod authority;
pub mod baseline;
pub mod bench;
pub mod briefs;
pub mod captain;
pub mod config;
pub mod decisions;
pub mod delivery;
pub mod executor;
pub mod host_guard;
pub mod merge_train;
pub mod planner;
pub mod portfolio;
pub mod profile;
pub mod pump;
pub mod recovery;
pub mod smoke;
pub mod verifier;
pub mod worker_tokens;

pub use admiral::{
    Admiral, AdmiralError, AdmiralForge, AdmiralOptions, AdmiralTickReport,
    ShadowOrderReadinessDiff, ShadowReadinessComparison, project_config_to_captain_context,
};
pub use authority::{
    DecisionLedger, TrustedLocalLifecycleAuthority, install_trusted_local_authorities,
};
pub use baseline::{
    BaselineCode, BaselineDiagnostic, BaselineError, BaselineProjectContext, BaselineReport,
    PreflightOutcome,
};
pub use bench::{
    BenchError, BenchmarkScorecard, ComparativeArmSpec, ComparativeBenchmarkSpec,
    ComparativeOrderSpec, ScenarioOutcome, SeededFaultScenarioSpec, SeededSuiteManifest,
    run_seeded_benchmark,
};
pub use briefs::{RenderedBrief, render_planner_brief, render_worker_brief};
pub use captain::{
    CaptainError, CaptainProjectContext, CaptainRunReport, CaptainRunner, CaptainRuntimeConfig,
    Clock, FakeClock, SystemClock,
};
pub use config::{
    HarnessConfig, HarnessConfigError, HostConfig, OverlapPolicy, PoolConfig,
    ProjectApprovalSetting, ProjectCheckConfig, ProjectConfig, ProjectForge, RolePolicyConfig,
    RolesConfig, WorkerPermissionMode,
};
pub use decisions::{CaptainDecision, DecisionError, DecisionJobConfig};
pub use delivery::{
    DeliveredPull, DeliveryError, DeliveryOutcome, DeliveryTargetConfig, ProjectGate,
};
pub use executor::{
    EventPage, ExecError, Executor, LocalExecutor, RunHandle, RunStateSummary, StartRunRequest,
};
pub use host_guard::{HostGuard, HostProbe, HostTelemetry, MockHostProbe, SystemHostProbe};
pub use merge_train::{MergeOutcome, MergeTrain, MergeTrainError};
pub use planner::{PlannerConfig, PlannerError, PlannerOutcome, PlannerTargetRepo};
pub use portfolio::{
    BlockerGroup, CapacityWhatIfInput, CapacityWhatIfPreview, HypotheticalOrder, collapse_blockers,
    preview_capacity_what_if,
};
pub use profile::{ExecutionProfile, ResourceProfile};
pub use pump::{RunExitRecord, StoredEvent};
pub use recovery::{
    DEFAULT_GRACEFUL_DRAIN_SECS, LinuxProcProbe, ProcessLivenessProbe, RecoveryError,
    RecoveryReport, RunPidMetadata, drain_active_runs, parse_linux_proc_starttime,
    read_linux_proc_starttime, reconcile_startup,
};
pub use smoke::{ModelProbeEntry, SmokeError, SmokeOptions, SmokeReport};
pub use verifier::{ReviewFinding, ReviewVerdict, SealOutcome, VerifiedCandidate, VerifyError};
pub use worker_tokens::{
    IssuedWorkerToken, ScopedTokenGuard, WorkerTokenRegistry, WorkerTokenScope,
};
