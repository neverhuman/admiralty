//! Opt-in autonomous engineering harness composition crate.
//!
//! Operates strictly under an explicit execution profile (initially
//! [`ExecutionProfile::TrustedLocal`]) loaded from an owner-only `0600` TOML
//! configuration file. Does not alter legacy `native_execution_qualified: false`
//! invariants on `/v1/*` or `/v2/fleet` endpoints.

pub mod authority;
pub mod baseline;
pub mod briefs;
pub mod captain;
pub mod config;
pub mod decisions;
pub mod delivery;
pub mod executor;
pub mod merge_train;
pub mod planner;
pub mod profile;
pub mod pump;
pub mod smoke;
pub mod verifier;

pub use authority::{
    DecisionLedger, TrustedLocalLifecycleAuthority, install_trusted_local_authorities,
};
pub use baseline::{
    BaselineCode, BaselineDiagnostic, BaselineError, BaselineProjectContext, BaselineReport,
    PreflightOutcome,
};
pub use briefs::{RenderedBrief, render_planner_brief, render_worker_brief};
pub use captain::{
    CaptainError, CaptainProjectContext, CaptainRunReport, CaptainRunner, CaptainRuntimeConfig,
    Clock, FakeClock, SystemClock,
};
pub use config::{
    HarnessConfig, HarnessConfigError, HostConfig, PoolConfig, ProjectConfig, RolePolicyConfig,
    RolesConfig, WorkerPermissionMode,
};
pub use decisions::{CaptainDecision, DecisionError, DecisionJobConfig};
pub use delivery::{
    DeliveredPull, DeliveryError, DeliveryOutcome, DeliveryTargetConfig, ProjectGate,
};
pub use executor::{
    EventPage, ExecError, Executor, LocalExecutor, RunHandle, RunStateSummary, StartRunRequest,
};
pub use merge_train::{MergeOutcome, MergeTrain, MergeTrainError};
pub use planner::{PlannerConfig, PlannerError, PlannerOutcome, PlannerTargetRepo};
pub use profile::{ExecutionProfile, ResourceProfile};
pub use pump::{RunExitRecord, StoredEvent};
pub use smoke::{ModelProbeEntry, SmokeError, SmokeOptions, SmokeReport};
pub use verifier::{ReviewFinding, ReviewVerdict, SealOutcome, VerifiedCandidate, VerifyError};
