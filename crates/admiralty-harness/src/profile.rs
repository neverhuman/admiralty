//! Execution profile and per-role resource bounds (remediating the F8 `max_tasks: 32`
//! EAGAIN failure recorded in `receipts/integration/native-codex-minimal-failure-20261019T0353Z.json`).

use admiralty_core::harness::HarnessRole;
use admiralty_runtime::session::SessionLimits;
use serde::{Deserialize, Serialize};
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionProfile {
    /// Same-user Unix process-group supervision with linked git worktrees,
    /// path-scope sealing, and defense-in-depth push/credential blocking.
    /// Not a hostile-code container sandbox.
    TrustedLocal,
}

impl ExecutionProfile {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::TrustedLocal => "trusted_local",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResourceProfile {
    pub max_tasks: u32,
    pub memory_max_bytes: u64,
    pub wall_clock_secs: u32,
    pub max_capture_bytes: u64,
    pub segment_bytes: u64,
}

impl ResourceProfile {
    pub fn for_role(role: HarnessRole) -> Self {
        match role {
            HarnessRole::Worker => Self {
                max_tasks: 4_096,
                memory_max_bytes: 8 * 1024 * 1024 * 1024,
                wall_clock_secs: 2_700,
                max_capture_bytes: 256 * 1024 * 1024,
                segment_bytes: 8 * 1024 * 1024,
            },
            HarnessRole::Planner | HarnessRole::Captain | HarnessRole::Reviewer => Self {
                max_tasks: 1_024,
                memory_max_bytes: 4 * 1024 * 1024 * 1024,
                wall_clock_secs: 900,
                max_capture_bytes: 64 * 1024 * 1024,
                segment_bytes: 8 * 1024 * 1024,
            },
            HarnessRole::Admiral => Self {
                max_tasks: 512,
                memory_max_bytes: 2 * 1024 * 1024 * 1024,
                wall_clock_secs: 300,
                max_capture_bytes: 16 * 1024 * 1024,
                segment_bytes: 4 * 1024 * 1024,
            },
        }
    }

    pub fn to_session_limits(&self) -> SessionLimits {
        SessionLimits {
            max_capture_bytes: self.max_capture_bytes,
            segment_bytes: self.segment_bytes,
            term_grace: Duration::from_millis(500),
            ..SessionLimits::harness_default()
        }
    }
}
