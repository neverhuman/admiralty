//! Startup PID reconciliation and graceful shutdown drain for `admiraltyd --harness-config`.
//!
//! Verifies in-flight attempts recorded in SQLite against live OS `(pid, starttime)`
//! identity (Linux `/proc/<pid>/stat` field 22) to prevent PID-reuse false positives,
//! duplicate launches, or burning coding attempts on daemon crash recovery.

use crate::executor::LocalExecutor;
use admiralty_core::harness::{HarnessAttemptState, HarnessRejectReason};
use admiralty_store::{
    Store, StoreError,
    harness::{HarnessCommand, HarnessCommandEnvelope, HarnessQuery, HarnessQueryResult},
};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};
use thiserror::Error;

pub const DEFAULT_GRACEFUL_DRAIN_SECS: u64 = 30;

#[derive(Debug, Error)]
pub enum RecoveryError {
    #[error("store error during recovery: {0}")]
    Store(#[from] StoreError),
    #[error("recovery I/O error: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunPidMetadata {
    pub run_id: String,
    pub pid: u32,
    pub starttime_ticks: Option<u64>,
    pub started_utc: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryReport {
    pub checked_attempts: usize,
    pub still_running: Vec<String>,
    pub recovered_dead: Vec<String>,
    pub abandoned_queued: Vec<String>,
}

pub trait ProcessLivenessProbe: Send + Sync {
    fn is_alive(&self, pid: u32, expected_starttime: Option<u64>) -> bool;
}

/// Real Linux `/proc/<pid>/stat` liveness probe matching both PID and kernel `starttime`.
#[derive(Clone, Copy, Debug, Default)]
pub struct LinuxProcProbe;

impl ProcessLivenessProbe for LinuxProcProbe {
    fn is_alive(&self, pid: u32, expected_starttime: Option<u64>) -> bool {
        if pid == 0 {
            return false;
        }
        #[cfg(target_os = "linux")]
        {
            match read_linux_proc_starttime(pid) {
                Some(actual) => match expected_starttime {
                    Some(expected) => actual == expected,
                    None => true,
                },
                None => false,
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = expected_starttime;
            false
        }
    }
}

/// Parses Linux `/proc/<pid>/stat` field 22 (`starttime` in clock ticks since boot).
/// Skips past the last `')'` so process names containing spaces or parentheses never shift fields.
pub fn parse_linux_proc_starttime(stat_content: &str) -> Option<u64> {
    let after_comm = stat_content.rsplit_once(')')?.1;
    after_comm.split_whitespace().nth(19)?.parse::<u64>().ok()
}

/// Reads `/proc/<pid>/stat` on Linux and extracts field 22 (`starttime`).
pub fn read_linux_proc_starttime(pid: u32) -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let path = format!("/proc/{pid}/stat");
        let raw = fs::read_to_string(path).ok()?;
        parse_linux_proc_starttime(&raw)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        None
    }
}

pub fn pid_metadata_path(run_dir: &Path) -> PathBuf {
    run_dir.join("pid.json")
}

pub fn write_run_pid_metadata(run_dir: &Path, meta: &RunPidMetadata) -> std::io::Result<()> {
    let bytes = serde_json::to_vec_pretty(meta)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
    let path = pid_metadata_path(run_dir);
    let tmp = run_dir.join("pid.json.tmp");
    fs::write(&tmp, &bytes)?;
    fs::rename(&tmp, &path)
}

pub fn read_run_pid_metadata(state_dir: &Path, attempt_id: &str) -> Option<RunPidMetadata> {
    let runs_root = state_dir.join("harness").join("runs");
    for candidate in [attempt_id.to_owned(), format!("run-{attempt_id}")] {
        let path = pid_metadata_path(&runs_root.join(candidate));
        if let Ok(raw) = fs::read_to_string(&path)
            && let Ok(meta) = serde_json::from_str::<RunPidMetadata>(&raw)
        {
            return Some(meta);
        }
    }
    None
}

/// Reconciles active in-flight attempts on startup against live OS `(pid, starttime)`.
///
/// - `Queued` attempts (never launched) transition cleanly to `Abandoned`.
/// - `Preparing | Running | Exited | Verifying` attempts whose recorded `(pid, starttime)`
///   is still live are preserved in `still_running` without launching duplicates.
/// - Dead or unverified attempts transition through `OutcomeUnknown` -> `Rejected(Infra)`
///   so `counted_attempt` becomes `false` and crash recovery NEVER burns coding attempts.
pub fn reconcile_startup(
    store: &Store,
    state_dir: &Path,
    probe: &dyn ProcessLivenessProbe,
    now_utc: &str,
) -> Result<RecoveryReport, RecoveryError> {
    let active_attempts = match store.harness_query(HarnessQuery::ListActiveAttempts)? {
        HarnessQueryResult::Attempts(list) => list,
        _ => Vec::new(),
    };
    let mut report = RecoveryReport {
        checked_attempts: active_attempts.len(),
        ..RecoveryReport::default()
    };

    for attempt in active_attempts {
        let aid = attempt.attempt_id.as_str().to_owned();
        if attempt.state == HarnessAttemptState::Queued {
            let _ = store.harness(HarnessCommandEnvelope {
                command_id: format!("recovery:abandon-queued:{aid}"),
                observed_utc: now_utc.to_owned(),
                command: HarnessCommand::UpdateAttempt {
                    attempt_id: attempt.attempt_id.clone(),
                    state: HarnessAttemptState::Abandoned,
                    reject_reason: Some(HarnessRejectReason::Infra),
                    observed_model: None,
                    provider_session_id: None,
                    candidate_commit: None,
                    finished_utc: Some(now_utc.to_owned()),
                },
            })?;
            report.abandoned_queued.push(aid);
            continue;
        }

        let live = read_run_pid_metadata(state_dir, &aid)
            .is_some_and(|meta| probe.is_alive(meta.pid, meta.starttime_ticks));

        if live {
            report.still_running.push(aid);
            continue;
        }

        // Dead process: mark OutcomeUnknown -> Rejected(Infra) so counted_attempt becomes false.
        let _ = store.harness(HarnessCommandEnvelope {
            command_id: format!("recovery:unknown:{aid}"),
            observed_utc: now_utc.to_owned(),
            command: HarnessCommand::UpdateAttempt {
                attempt_id: attempt.attempt_id.clone(),
                state: HarnessAttemptState::OutcomeUnknown,
                reject_reason: None,
                observed_model: None,
                provider_session_id: None,
                candidate_commit: None,
                finished_utc: None,
            },
        })?;
        let _ = store.harness(HarnessCommandEnvelope {
            command_id: format!("recovery:dead-infra:{aid}"),
            observed_utc: now_utc.to_owned(),
            command: HarnessCommand::UpdateAttempt {
                attempt_id: attempt.attempt_id.clone(),
                state: HarnessAttemptState::Rejected,
                reject_reason: Some(HarnessRejectReason::Infra),
                observed_model: None,
                provider_session_id: None,
                candidate_commit: None,
                finished_utc: Some(now_utc.to_owned()),
            },
        })?;
        report.recovered_dead.push(aid);
    }

    Ok(report)
}

/// Gracefully drains all active runs managed by `LocalExecutor` within `grace` (default 30s).
pub fn drain_active_runs(executor: &LocalExecutor, grace: Duration) -> Vec<String> {
    executor.drain_all(grace)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_linux_proc_stat_with_parentheses_in_comm() {
        let sample = "4242 (weird (proc) name) S 1 4242 4242 0 -1 4194304 100 0 0 0 1 2 0 0 20 0 1 0 987654321 12345 678";
        assert_eq!(parse_linux_proc_starttime(sample), Some(987654321));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_proc_probe_identifies_current_process_and_rejects_wrong_starttime() {
        let pid = std::process::id();
        let starttime = read_linux_proc_starttime(pid).expect("current process starttime");
        let probe = LinuxProcProbe;
        assert!(probe.is_alive(pid, Some(starttime)));
        assert!(!probe.is_alive(pid, Some(starttime.wrapping_add(1))));
        assert!(!probe.is_alive(u32::MAX, Some(1)));
    }
}
