//! Startup PID reconciliation and graceful shutdown drain for `admiraltyd --harness-config`.
//!
//! Verifies in-flight attempts recorded in SQLite against live OS `(pid, starttime)`
//! identity (Linux `/proc/<pid>/stat` field 22) to prevent PID-reuse false positives,
//! duplicate launches, or burning coding attempts on daemon crash recovery.

use crate::{authority::HARNESS_CAPTAIN_PRODUCER, executor::LocalExecutor};
use admiralty_core::{
    AttemptId, LifecycleAction, LifecycleCommand, PrincipalId, SchedulingState, SourceIdentity,
    TaskId, content_digest,
    harness::{HarnessAttemptState, HarnessRejectReason},
};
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
            requeue_dead_task(store, &attempt.task_id, &attempt.attempt_id, now_utc)?;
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
        requeue_dead_task(store, &attempt.task_id, &attempt.attempt_id, now_utc)?;
        report.recovered_dead.push(aid);
    }

    Ok(report)
}

/// Closes a dead or abandoned active attempt in the core Store projection and retries
/// the task back to `Ready` (when attempt budget allows) so restart recovery never leaves
/// an order permanently stalled on a dead attempt.
fn requeue_dead_task(
    store: &Store,
    task_id: &TaskId,
    attempt_id: &AttemptId,
    now_utc: &str,
) -> Result<bool, RecoveryError> {
    let snap = store.snapshot()?;
    let Some(tv) = snap.projection.tasks.get(task_id) else {
        return Ok(false);
    };
    if tv.attempt_id.as_ref() != Some(attempt_id) {
        return Ok(false);
    }
    let actor = PrincipalId::new(HARNESS_CAPTAIN_PRODUCER)
        .map_err(|err| RecoveryError::Io(std::io::Error::other(err.to_string())))?;
    let incarnation = format!("recovery-{}", attempt_id.as_str());

    if matches!(
        tv.state,
        SchedulingState::Claimed | SchedulingState::Running | SchedulingState::AwaitingVerification
    ) {
        let closure_digest = content_digest(&(attempt_id.as_str(), "recovery:dead-infra"))
            .map_err(|err| RecoveryError::Io(std::io::Error::other(err.to_string())))?;
        let digest1 = content_digest(tv)
            .map_err(|err| RecoveryError::Io(std::io::Error::other(err.to_string())))?;
        store.execute_lifecycle(
            SourceIdentity {
                producer_id: HARNESS_CAPTAIN_PRODUCER.into(),
                incarnation: incarnation.clone(),
                sequence: "1".into(),
            },
            LifecycleCommand {
                protocol_version: 2,
                task_id: task_id.clone(),
                expected_task_digest: digest1,
                actor: actor.clone(),
                action: LifecycleAction::CloseAttempt {
                    attempt_id: attempt_id.clone(),
                    closure_digest,
                    reason: "startup recovery: worker process no longer alive".into(),
                    cancelled: false,
                },
            },
            now_utc.to_owned(),
            None,
        )?;
    }

    let snap2 = store.snapshot()?;
    let Some(tv2) = snap2.projection.tasks.get(task_id) else {
        return Ok(false);
    };
    if tv2.attempt_id.as_ref() != Some(attempt_id)
        || !matches!(
            tv2.state,
            SchedulingState::Failed | SchedulingState::Cancelled
        )
    {
        return Ok(false);
    }
    let Some(lifecycle) = &tv2.lifecycle else {
        return Ok(false);
    };
    let Some(closure_digest) = lifecycle.closure_digest.clone() else {
        return Ok(false);
    };
    if lifecycle.attempts.len() >= usize::from(tv2.contract.max_attempts) {
        return Ok(false);
    }
    let digest2 = content_digest(tv2)
        .map_err(|err| RecoveryError::Io(std::io::Error::other(err.to_string())))?;
    store.execute_lifecycle(
        SourceIdentity {
            producer_id: HARNESS_CAPTAIN_PRODUCER.into(),
            incarnation,
            sequence: "2".into(),
        },
        LifecycleCommand {
            protocol_version: 2,
            task_id: task_id.clone(),
            expected_task_digest: digest2,
            actor,
            action: LifecycleAction::Retry {
                attempt_id: attempt_id.clone(),
                closure_digest,
            },
        },
        now_utc.to_owned(),
        None,
    )?;
    Ok(true)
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

    struct DeadProbe;
    impl ProcessLivenessProbe for DeadProbe {
        fn is_alive(&self, _pid: u32, _expected_starttime: Option<u64>) -> bool {
            false
        }
    }

    #[test]
    fn reconcile_startup_requeues_running_core_task_after_dead_worker() {
        use crate::authority::{DecisionLedger, install_trusted_local_authorities};
        use admiralty_core::{
            AcceptanceCriterion, CONTRACT_VERSION, CheckSpec, DomainEvent, ProjectId, RootId,
            TaskContract,
            harness::{
                HARNESS_SCHEMA_VERSION, HarnessApprovalMode, HarnessAttemptRecord,
                HarnessDeliverMode, HarnessOrderBudget, HarnessOrderSpec, HarnessOrderTarget,
                HarnessOutcomeSpec, HarnessUsageTotals,
            },
            interfaces::DecimalU64,
        };
        use std::sync::Arc;

        let tmp = tempfile::tempdir().expect("tempdir");
        let state_dir = tmp.path().join("state");
        fs::create_dir_all(&state_dir).expect("state dir");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&state_dir, fs::Permissions::from_mode(0o700)).expect("chmod 0700");
        }
        let db = state_dir.join("recovery.db");
        let ledger = Arc::new(DecisionLedger::new());
        let store = Store::open_with_startup_authorities(
            &db,
            install_trusted_local_authorities(Arc::clone(&ledger)),
        )
        .expect("store");

        let proj = ProjectId::new("proj").expect("proj");
        let root_id = RootId::new("root-rec").expect("root");
        let task_id = TaskId::new("ord-rec.t1").expect("task");
        let attempt_id = AttemptId::new("att-rec-1").expect("attempt");
        let now = "2026-12-01T12:00:00Z";

        let spec = HarnessOrderSpec {
            schema_version: HARNESS_SCHEMA_VERSION,
            order_id: "ord-rec".into(),
            root_id: root_id.clone(),
            title: "Recovery test".into(),
            request_text: "Test requeue".into(),
            targets: vec![HarnessOrderTarget {
                project_id: proj.clone(),
                base_ref: "main".into(),
                deliver: HarnessDeliverMode::LocalFastForward,
            }],
            outcomes: vec![HarnessOutcomeSpec {
                id: "O1".into(),
                text: "Recovered".into(),
                source_quote: None,
            }],
            budget: HarnessOrderBudget {
                max_cost_microusd: DecimalU64::new(1_000_000),
                max_input_tokens: DecimalU64::new(100_000),
                max_output_tokens: DecimalU64::new(100_000),
                max_wall_secs: 3600,
                max_total_attempts: 4,
            },
            approval: HarnessApprovalMode::Auto,
            requested_planner_profile: None,
            requested_worker_profile: None,
        };
        store
            .harness(HarnessCommandEnvelope {
                command_id: "rec-create".into(),
                observed_utc: now.into(),
                command: HarnessCommand::CreateOrder { spec },
            })
            .expect("create order");

        let contract = TaskContract {
            schema_version: CONTRACT_VERSION,
            task_id: task_id.clone(),
            root_id,
            project_id: proj,
            revision: 1,
            title: "Task 1".into(),
            objective: "Recoverable task".into(),
            non_goals: Vec::new(),
            owned_paths: vec!["src/lib.rs".into()],
            forbidden_paths: Vec::new(),
            read_first: Vec::new(),
            dependencies: Vec::new(),
            criteria: vec![AcceptanceCriterion {
                id: "ac1".into(),
                text: "Passes check c1".into(),
                check_ids: vec!["c1".into()],
            }],
            checks: vec![CheckSpec {
                id: "c1".into(),
                program: "true".into(),
                args: Vec::new(),
                cwd: ".".into(),
                timeout_secs: 30,
            }],
            authority_ref: "ord-rec".into(),
            max_attempts: 3,
            simulated: false,
        };
        store
            .append(
                SourceIdentity {
                    producer_id: HARNESS_CAPTAIN_PRODUCER.into(),
                    incarnation: "order-ord-rec".into(),
                    sequence: "1".into(),
                },
                DomainEvent::TaskSubmitted { contract },
                now.into(),
            )
            .expect("submit");
        store
            .append(
                SourceIdentity {
                    producer_id: "harness.worker".into(),
                    incarnation: "order-ord-rec".into(),
                    sequence: "1".into(),
                },
                DomainEvent::TaskClaimed {
                    task_id: task_id.clone(),
                    revision: 1,
                    attempt_id: attempt_id.clone(),
                    owner: PrincipalId::new("harness.worker").expect("owner"),
                },
                now.into(),
            )
            .expect("claim");
        store
            .append(
                SourceIdentity {
                    producer_id: "harness.worker".into(),
                    incarnation: "order-ord-rec".into(),
                    sequence: "2".into(),
                },
                DomainEvent::TaskStarted {
                    task_id: task_id.clone(),
                    attempt_id: attempt_id.clone(),
                },
                now.into(),
            )
            .expect("start");
        store
            .harness(HarnessCommandEnvelope {
                command_id: "rec-start-att".into(),
                observed_utc: now.into(),
                command: HarnessCommand::StartAttempt {
                    attempt: HarnessAttemptRecord {
                        schema_version: HARNESS_SCHEMA_VERSION,
                        attempt_id: attempt_id.clone(),
                        order_id: "ord-rec".into(),
                        task_id: task_id.clone(),
                        attempt_number: 1,
                        counted_attempt: true,
                        state: HarnessAttemptState::Running,
                        reject_reason: None,
                        lane_id: None,
                        profile_id: "fake-worker".into(),
                        requested_model: "fake-worker".into(),
                        observed_model: None,
                        requested_effort: None,
                        provider_session_id: None,
                        candidate_commit: None,
                        usage: HarnessUsageTotals::default(),
                        started_utc: now.into(),
                        finished_utc: None,
                    },
                },
            })
            .expect("start attempt");

        let report = reconcile_startup(&store, &state_dir, &DeadProbe, "2026-12-01T12:05:00Z")
            .expect("reconcile");
        assert_eq!(report.recovered_dead, vec![attempt_id.as_str().to_owned()]);

        let snap = store.snapshot().expect("snapshot");
        let view = snap.projection.tasks.get(&task_id).expect("task view");
        assert_eq!(view.state, SchedulingState::Ready);
        assert!(view.attempt_id.is_none());
    }
}
