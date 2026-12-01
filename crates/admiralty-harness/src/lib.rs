//! Opt-in autonomous engineering harness composition crate.
//!
//! Operates strictly under an explicit execution profile (initially
//! [`ExecutionProfile::TrustedLocal`]) loaded from an owner-only `0600` TOML
//! configuration file. Does not alter legacy `native_execution_qualified: false`
//! invariants on `/v1/*` or `/v2/fleet` endpoints.

pub mod authority;
pub mod config;
pub mod executor;
pub mod profile;
pub mod pump;
pub mod smoke;

pub use authority::{
    DecisionLedger, TrustedLocalLifecycleAuthority, install_trusted_local_authorities,
};
pub use config::{
    HarnessConfig, HarnessConfigError, HostConfig, PoolConfig, ProjectConfig, RolePolicyConfig,
    RolesConfig, WorkerPermissionMode,
};
pub use executor::{
    EventPage, ExecError, Executor, LocalExecutor, RunHandle, RunStateSummary, StartRunRequest,
};
pub use profile::{ExecutionProfile, ResourceProfile};
pub use pump::{RunExitRecord, StoredEvent};
pub use smoke::{ModelProbeEntry, SmokeError, SmokeOptions, SmokeReport};
