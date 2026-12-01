//! Opt-in autonomous engineering harness composition crate.
//!
//! Operates strictly under an explicit execution profile (initially
//! [`ExecutionProfile::TrustedLocal`]) loaded from an owner-only `0600` TOML
//! configuration file. Does not alter legacy `native_execution_qualified: false`
//! invariants on `/v1/*` or `/v2/fleet` endpoints.

pub mod authority;
pub mod config;
pub mod profile;

pub use authority::{
    DecisionLedger, TrustedLocalLifecycleAuthority, install_trusted_local_authorities,
};
pub use config::{
    HarnessConfig, HarnessConfigError, HostConfig, PoolConfig, ProjectConfig, RolePolicyConfig,
    RolesConfig, WorkerPermissionMode,
};
pub use profile::{ExecutionProfile, ResourceProfile};
