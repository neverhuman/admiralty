//! Pure deterministic harness contracts, state machines, and plan linter.
//!
//! No filesystem, clock, process, or network I/O occurs in this module.
//! All 64-bit counters and currency amounts serialize as canonical decimal
//! strings via [`crate::interfaces::DecimalU64`] for exact JavaScript fidelity.

pub mod allocator;
pub mod api;
pub mod attempt;
pub mod lint;
pub mod order;
pub mod plan;
pub mod readiness;

pub use allocator::*;
pub use api::*;
pub use attempt::*;
pub use lint::*;
pub use order::*;
pub use plan::*;
pub use readiness::*;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

pub const HARNESS_SCHEMA_VERSION: u32 = 1;
pub const MAX_HARNESS_TEXT_BYTES: usize = 64 * 1024;
pub const MAX_HARNESS_ITEMS: usize = 256;
pub const MAX_HARNESS_PLAN_TASKS: usize = 64;
pub const MAX_HARNESS_OWNED_PATHS: usize = 12;
pub const DEFAULT_MAX_CAPSULE_TOKENS: usize = 2_500;
pub const HARNESS_CONTRACT_MAX_ATTEMPTS: u16 = 64;

#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum HarnessRole {
    Admiral,
    Planner,
    Captain,
    Worker,
    Reviewer,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HarnessError {
    #[error("invalid harness contract: {0}")]
    Invalid(String),
    #[error("illegal harness state transition from {from} on {event}")]
    IllegalTransition { from: String, event: String },
}

pub(crate) fn valid_safe_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value != "."
        && value != ".."
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_.-".contains(&byte))
}

pub(crate) fn valid_readable(value: &str, max_bytes: usize) -> bool {
    !value.trim().is_empty()
        && value.len() <= max_bytes
        && !value
            .chars()
            .any(|ch| ch.is_control() && ch != '\n' && ch != '\t')
}

pub(crate) fn valid_single_line(value: &str, max_bytes: usize) -> bool {
    !value.trim().is_empty() && value.len() <= max_bytes && !value.chars().any(char::is_control)
}

pub(crate) fn valid_git_ref(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && !value.starts_with('/')
        && !value.ends_with('/')
        && !value.ends_with('.')
        && !value.contains("..")
        && !value.contains("//")
        && !value.contains("@{")
        && !value.contains('\\')
        && !value.contains('\0')
        && !value
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace())
        && !value
            .bytes()
            .any(|byte| matches!(byte, b'~' | b'^' | b':' | b'?' | b'*' | b'['))
}

pub(crate) fn valid_utc_timestamp(value: &str) -> bool {
    value.len() >= 20
        && value.len() <= 40
        && value.is_ascii()
        && value.contains('T')
        && (value.ends_with('Z') || value.contains('+') || value[10..].contains('-'))
        && !value.chars().any(char::is_control)
}

pub fn normalize_rel_path(path: &str) -> String {
    let trimmed = path.trim_start_matches("./").trim_end_matches('/');
    if trimmed.is_empty() {
        ".".to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// Returns true when two normalized repository-relative paths overlap (identical or nested).
pub fn paths_overlap(left: &str, right: &str) -> bool {
    let a = normalize_rel_path(left);
    let b = normalize_rel_path(right);
    if a == "." || b == "." || a == b {
        return true;
    }
    let a_prefix = format!("{a}/");
    let b_prefix = format!("{b}/");
    b.starts_with(&a_prefix) || a.starts_with(&b_prefix)
}
