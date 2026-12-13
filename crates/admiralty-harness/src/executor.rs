//! Local agent execution host wrapping `SessionHost::with_limits`, provider
//! adapters, optional `launch_wrapper` prefixes, event pumps, and bounded
//! streaming subscriptions.

use crate::{
    profile::ResourceProfile,
    pump::{
        PumpConfig, PumpHandle, PumpSharedState, RunExitRecord, StoredEvent, read_stored_events,
        spawn_event_pump,
    },
};
use admiralty_core::{
    AttemptId,
    harness::{HarnessOrderRecord, HarnessRole, HarnessUsageTotals},
    interfaces::DecimalU64,
};
use admiralty_runtime::{
    models::{ModelSpec, Provider},
    providers::adapter::{
        AdapterError, AdapterRegistry, AgentLaunchRequest, PermissionProfile, ProbeReport,
        SessionMode,
    },
    session::{LaunchSpec, SessionError, SessionHost, SessionLimits},
};
use admiralty_store::{
    Store, StoreError,
    harness::{HarnessCommand, HarnessCommandEnvelope, HarnessQuery, HarnessQueryResult},
};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap},
    fs::{self, File},
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use thiserror::Error;
use tokio::sync::broadcast;

const DEFAULT_STALL_SECS: u64 = 600;
const BROADCAST_CAPACITY: usize = 512;

#[derive(Debug, Error)]
pub enum ExecError {
    #[error("adapter error: {0}")]
    Adapter(#[from] AdapterError),
    #[error("session host error: {0}")]
    Session(#[from] SessionError),
    #[error("executor I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("unknown run id: {0}")]
    UnknownRun(String),
    #[error("no registered provider adapter for {0:?}")]
    MissingAdapter(admiralty_runtime::models::Provider),
    #[error("invalid executor input: {0}")]
    Invalid(String),
}

#[derive(Clone, Debug)]
pub struct StartRunRequest {
    pub run_id: String,
    pub role: HarnessRole,
    pub model: ModelSpec,
    pub effort: String,
    pub lane_root: PathBuf,
    pub cwd: PathBuf,
    pub brief_rel_path: String,
    pub brief_markdown: String,
    pub permissions: PermissionProfile,
    pub allow_bypass: bool,
    pub allow_unknown_dialect: bool,
    pub session: SessionMode,
    pub probe: ProbeReport,
    pub output_schema_path: Option<PathBuf>,
    pub max_turns: Option<u32>,
    pub max_budget_microusd: Option<u64>,
    pub mcp_config: Option<PathBuf>,
    pub extra_read_dirs: Vec<PathBuf>,
    pub project_env: BTreeMap<String, String>,
    pub auth_env_passthrough: Vec<String>,
    pub deadline_override: Option<Duration>,
    pub stall_timeout_override: Option<Duration>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunHandle {
    pub run_id: String,
    pub pid: u32,
    pub run_dir: PathBuf,
    pub started_utc: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum RunStateSummary {
    Running {
        pid: u32,
        stalled: bool,
        events_count: u64,
        bytes_read: u64,
    },
    Exited(Box<RunExitRecord>),
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventPage {
    pub events: Vec<StoredEvent>,
    pub next_seq: u64,
    pub has_more: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct HarnessRunManifest {
    schema_version: u32,
    run_id: String,
    role: HarnessRole,
    model_id: String,
    provider: admiralty_runtime::models::Provider,
    provider_model: String,
    effort: String,
    program: PathBuf,
    args: Vec<String>,
    cwd: PathBuf,
    brief_path: PathBuf,
    started_utc: String,
}

pub trait Executor: Send + Sync {
    fn start(&self, req: StartRunRequest) -> Result<RunHandle, ExecError>;
    fn status(&self, run_id: &str) -> Result<RunStateSummary, ExecError>;
    fn stop(&self, run_id: &str, grace: Duration) -> Result<RunExitRecord, ExecError>;
    fn events(&self, run_id: &str, after_seq: u64, limit: usize) -> Result<EventPage, ExecError>;
    fn subscribe(&self, run_id: &str) -> Result<broadcast::Receiver<StoredEvent>, ExecError>;
}

struct ActiveRun {
    run_dir: PathBuf,
    launch_req: AgentLaunchRequest,
    adapter: Arc<dyn admiralty_runtime::providers::adapter::ProviderAdapter>,
    deadline: Duration,
    stall_timeout: Duration,
    started_at: Instant,
    shared: Arc<Mutex<PumpSharedState>>,
    broadcaster: broadcast::Sender<StoredEvent>,
    externally_killed: Arc<AtomicBool>,
    pump: Mutex<PumpHandle>,
}

/// Same-host `trusted_local` executor backed by [`SessionHost::with_limits`].
pub struct LocalExecutor {
    state_dir: PathBuf,
    host: Arc<SessionHost>,
    adapters: Arc<AdapterRegistry>,
    launch_wrapper: Vec<String>,
    default_stall_timeout: Duration,
    runs: Mutex<HashMap<String, Arc<ActiveRun>>>,
}

impl LocalExecutor {
    pub fn new(
        state_dir: PathBuf,
        adapters: Arc<AdapterRegistry>,
        limits: SessionLimits,
        launch_wrapper: Vec<String>,
    ) -> Result<Self, ExecError> {
        let runs_root = state_dir.join("harness").join("runs");
        fs::create_dir_all(&runs_root)?;
        Ok(Self {
            state_dir,
            host: Arc::new(SessionHost::with_limits(limits)),
            adapters,
            launch_wrapper,
            default_stall_timeout: Duration::from_secs(DEFAULT_STALL_SECS),
            runs: Mutex::new(HashMap::new()),
        })
    }

    pub fn with_default_stall_timeout(mut self, stall: Duration) -> Self {
        self.default_stall_timeout = stall;
        self
    }

    pub fn run_dir(&self, run_id: &str) -> PathBuf {
        self.state_dir.join("harness").join("runs").join(run_id)
    }

    /// Blocks until the run finishes or `timeout` elapses.
    pub fn wait_for_exit(
        &self,
        run_id: &str,
        timeout: Duration,
    ) -> Result<RunExitRecord, ExecError> {
        let deadline = Instant::now() + timeout;
        loop {
            match self.status(run_id)? {
                RunStateSummary::Exited(record) => return Ok(*record),
                RunStateSummary::Running { .. } => {
                    if Instant::now() >= deadline {
                        return self.stop(run_id, Duration::from_secs(2));
                    }
                    thread::sleep(Duration::from_millis(15));
                }
                RunStateSummary::Unknown => {
                    return Err(ExecError::UnknownRun(run_id.to_owned()));
                }
            }
        }
    }

    /// Detaches the active pump thread for `run_id` and spawns a brand new pump
    /// resuming from `events.ndjson` + `pump.cursor.json`. Used for crash-recovery
    /// verification of zero lost or duplicated events.
    pub fn restart_pump(&self, run_id: &str) -> Result<(), ExecError> {
        let active = {
            let guard = self
                .runs
                .lock()
                .map_err(|_| ExecError::Invalid("runs mutex poisoned".into()))?;
            guard
                .get(run_id)
                .cloned()
                .ok_or_else(|| ExecError::UnknownRun(run_id.to_owned()))?
        };
        let mut pump_guard = active
            .pump
            .lock()
            .map_err(|_| ExecError::Invalid("pump mutex poisoned".into()))?;
        pump_guard.request_detach();
        pump_guard.join_now();

        let new_stop = Arc::new(AtomicBool::new(false));
        let new_pump = spawn_event_pump(PumpConfig {
            run_id: run_id.to_owned(),
            run_dir: active.run_dir.clone(),
            host: Arc::clone(&self.host),
            adapter: Arc::clone(&active.adapter),
            launch_req: active.launch_req.clone(),
            deadline: active.deadline,
            stall_timeout: active.stall_timeout,
            started_at: active.started_at,
            shared: Arc::clone(&active.shared),
            broadcaster: active.broadcaster.clone(),
            stop_flag: new_stop,
            externally_killed: Arc::clone(&active.externally_killed),
        });
        *pump_guard = new_pump;
        Ok(())
    }

    /// Lists run IDs currently tracked as running in this executor process.
    pub fn active_run_ids(&self) -> Vec<String> {
        let Ok(guard) = self.runs.lock() else {
            return Vec::new();
        };
        guard
            .iter()
            .filter_map(|(id, active)| {
                let running = active
                    .shared
                    .lock()
                    .ok()
                    .is_some_and(|st| st.exit_record.is_none());
                running.then(|| id.clone())
            })
            .collect()
    }

    /// Gracefully stops all active runs within `grace`, returning the drained run IDs.
    pub fn drain_all(&self, grace: Duration) -> Vec<String> {
        let active_ids = self.active_run_ids();
        if active_ids.is_empty() {
            return Vec::new();
        }
        let per_run = grace
            .checked_div(u32::try_from(active_ids.len()).unwrap_or(1))
            .unwrap_or(Duration::from_secs(2))
            .max(Duration::from_secs(2));
        let mut drained = Vec::with_capacity(active_ids.len());
        for run_id in active_ids {
            let _ = self.stop(&run_id, per_run);
            drained.push(run_id);
        }
        drained
    }
}

impl Executor for LocalExecutor {
    fn start(&self, req: StartRunRequest) -> Result<RunHandle, ExecError> {
        let adapter = self
            .adapters
            .get(&req.model.provider)
            .ok_or_else(|| ExecError::MissingAdapter(req.model.provider.clone()))?;

        let run_dir = self.run_dir(&req.run_id);
        fs::create_dir_all(&run_dir)?;

        // Write prompt brief into the lane AND keep an immutable audit copy in run_dir.
        let lane_brief_path = req.cwd.join(&req.brief_rel_path);
        if let Some(parent) = lane_brief_path.parent() {
            fs::create_dir_all(parent)?;
        }
        write_file_synced(&lane_brief_path, req.brief_markdown.as_bytes())?;
        write_file_synced(&run_dir.join("brief.md"), req.brief_markdown.as_bytes())?;

        // Empty private directory for GH_CONFIG_DIR push-blocking defense.
        let gh_empty = run_dir.join("gh-empty");
        fs::create_dir_all(&gh_empty)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&gh_empty, fs::Permissions::from_mode(0o700));
        }

        let session_spool = run_dir.join("session");
        let launch_req = AgentLaunchRequest {
            run_id: req.run_id.clone(),
            role: req.role,
            model: req.model.clone(),
            effort: req.effort.clone(),
            lane_root: req.lane_root.clone(),
            cwd: req.cwd.clone(),
            spool_dir: session_spool,
            brief_rel_path: req.brief_rel_path.clone(),
            permissions: req.permissions,
            allow_bypass: req.allow_bypass,
            allow_unknown_dialect: req.allow_unknown_dialect,
            session: req.session.clone(),
            output_schema_path: req.output_schema_path.clone(),
            max_turns: req.max_turns,
            max_budget_microusd: req.max_budget_microusd,
            mcp_config: req.mcp_config.clone(),
            extra_read_dirs: req.extra_read_dirs.clone(),
            project_env: req.project_env.clone(),
            auth_env_passthrough: req.auth_env_passthrough.clone(),
            gh_empty_config_dir: gh_empty,
        };

        let mut plan = adapter.build_launch(&launch_req, &req.probe)?;
        if !self.launch_wrapper.is_empty() {
            plan.spec = apply_launch_wrapper(plan.spec, &self.launch_wrapper)?;
        }

        let started_utc = Utc::now().to_rfc3339();
        let manifest = HarnessRunManifest {
            schema_version: 1,
            run_id: req.run_id.clone(),
            role: req.role,
            model_id: req.model.id.clone(),
            provider: req.model.provider.clone(),
            provider_model: req.model.provider_model.clone(),
            effort: req.effort.clone(),
            program: plan.spec.program.clone(),
            args: plan.spec.args.clone(),
            cwd: plan.spec.cwd.clone(),
            brief_path: lane_brief_path,
            started_utc: started_utc.clone(),
        };
        let manifest_bytes = serde_json::to_vec_pretty(&manifest)
            .map_err(|err| ExecError::Invalid(format!("manifest json error: {err}")))?;
        write_file_synced(&run_dir.join("harness_run.json"), &manifest_bytes)?;

        // Launch process through SessionHost (process group isolated + rotating output journal).
        if let Some(stdin_bytes) = &plan.initial_stdin {
            self.host.launch_with_environment_and_stdin(
                plan.spec,
                Some(&plan.environment),
                stdin_bytes,
            )?;
        } else {
            self.host
                .launch_with_environment(plan.spec, &plan.environment)?;
            if plan.close_stdin {
                let _ = self.host.close_input(&req.run_id);
            }
        }

        let pid = self
            .host
            .status(&req.run_id)
            .map(|st| st.pid)
            .unwrap_or_default();
        let _ = crate::recovery::write_run_pid_metadata(
            &run_dir,
            &crate::recovery::RunPidMetadata {
                run_id: req.run_id.clone(),
                pid,
                starttime_ticks: crate::recovery::read_linux_proc_starttime(pid),
                started_utc: started_utc.clone(),
            },
        );

        let profile = ResourceProfile::for_role(req.role);
        let deadline = req
            .deadline_override
            .unwrap_or_else(|| Duration::from_secs(u64::from(profile.wall_clock_secs)));
        let stall_timeout = req
            .stall_timeout_override
            .unwrap_or(self.default_stall_timeout);

        let shared = Arc::new(Mutex::new(PumpSharedState {
            pid,
            events_count: 0,
            bytes_read: 0,
            stalled: false,
            running: true,
            exit_record: None,
        }));
        let (broadcaster, _) = broadcast::channel(BROADCAST_CAPACITY);
        let stop_flag = Arc::new(AtomicBool::new(false));
        let externally_killed = Arc::new(AtomicBool::new(false));
        let started_at = Instant::now();

        let pump = spawn_event_pump(PumpConfig {
            run_id: req.run_id.clone(),
            run_dir: run_dir.clone(),
            host: Arc::clone(&self.host),
            adapter: Arc::clone(&adapter),
            launch_req: launch_req.clone(),
            deadline,
            stall_timeout,
            started_at,
            shared: Arc::clone(&shared),
            broadcaster: broadcaster.clone(),
            stop_flag,
            externally_killed: Arc::clone(&externally_killed),
        });

        let active = Arc::new(ActiveRun {
            run_dir: run_dir.clone(),
            launch_req,
            adapter,
            deadline,
            stall_timeout,
            started_at,
            shared,
            broadcaster,
            externally_killed,
            pump: Mutex::new(pump),
        });

        let mut runs = self
            .runs
            .lock()
            .map_err(|_| ExecError::Invalid("runs mutex poisoned".into()))?;
        runs.insert(req.run_id.clone(), active);

        Ok(RunHandle {
            run_id: req.run_id,
            pid,
            run_dir,
            started_utc,
        })
    }

    fn status(&self, run_id: &str) -> Result<RunStateSummary, ExecError> {
        let active = {
            let guard = self
                .runs
                .lock()
                .map_err(|_| ExecError::Invalid("runs mutex poisoned".into()))?;
            guard.get(run_id).cloned()
        };
        if let Some(active) = active {
            let st = active
                .shared
                .lock()
                .map_err(|_| ExecError::Invalid("shared pump state poisoned".into()))?;
            if let Some(exit) = &st.exit_record {
                return Ok(RunStateSummary::Exited(Box::new(exit.clone())));
            }
            return Ok(RunStateSummary::Running {
                pid: st.pid,
                stalled: st.stalled,
                events_count: st.events_count,
                bytes_read: st.bytes_read,
            });
        }
        // Fallback to durable exit.json on disk for completed runs after restart.
        let exit_path = self.run_dir(run_id).join("exit.json");
        if exit_path.exists() {
            let raw = fs::read_to_string(&exit_path)?;
            let record: RunExitRecord = serde_json::from_str(&raw)
                .map_err(|err| ExecError::Invalid(format!("corrupt exit.json: {err}")))?;
            return Ok(RunStateSummary::Exited(Box::new(record)));
        }
        Ok(RunStateSummary::Unknown)
    }

    fn stop(&self, run_id: &str, grace: Duration) -> Result<RunExitRecord, ExecError> {
        let active = {
            let guard = self
                .runs
                .lock()
                .map_err(|_| ExecError::Invalid("runs mutex poisoned".into()))?;
            guard
                .get(run_id)
                .cloned()
                .ok_or_else(|| ExecError::UnknownRun(run_id.to_owned()))?
        };
        active.externally_killed.store(true, Ordering::SeqCst);
        let _ = self.host.terminate(run_id);

        let deadline = Instant::now() + grace.max(Duration::from_secs(2));
        while Instant::now() < deadline {
            if let Ok(st) = active.shared.lock()
                && let Some(exit) = &st.exit_record
            {
                return Ok(exit.clone());
            }
            thread::sleep(Duration::from_millis(10));
        }

        // Wait for pump thread exit if still finishing.
        if let Ok(mut pump) = active.pump.lock() {
            pump.join_now();
        }
        let st = active
            .shared
            .lock()
            .map_err(|_| ExecError::Invalid("shared pump state poisoned".into()))?;
        st.exit_record
            .clone()
            .ok_or_else(|| ExecError::Invalid(format!("run {run_id} did not produce exit record")))
    }

    fn events(&self, run_id: &str, after_seq: u64, limit: usize) -> Result<EventPage, ExecError> {
        let events_path = self.run_dir(run_id).join("events.ndjson");
        let (events, next_seq, has_more) =
            read_stored_events(&events_path, after_seq, limit.clamp(1, 2000))?;
        Ok(EventPage {
            events,
            next_seq,
            has_more,
        })
    }

    fn subscribe(&self, run_id: &str) -> Result<broadcast::Receiver<StoredEvent>, ExecError> {
        let guard = self
            .runs
            .lock()
            .map_err(|_| ExecError::Invalid("runs mutex poisoned".into()))?;
        let active = guard
            .get(run_id)
            .ok_or_else(|| ExecError::UnknownRun(run_id.to_owned()))?;
        Ok(active.broadcaster.subscribe())
    }
}

fn apply_launch_wrapper(mut spec: LaunchSpec, wrapper: &[String]) -> Result<LaunchSpec, ExecError> {
    let Some((first, rest)) = wrapper.split_first() else {
        return Ok(spec);
    };
    let wrapper_prog = PathBuf::from(first);
    if !wrapper_prog.is_absolute() {
        return Err(ExecError::Invalid(
            "launch_wrapper[0] must be an absolute executable path".into(),
        ));
    }
    let mut new_args: Vec<String> = rest.to_vec();
    new_args.push(spec.program.to_string_lossy().into_owned());
    new_args.extend(spec.args);
    spec.program = wrapper_prog;
    spec.args = new_args;
    Ok(spec)
}

fn write_file_synced(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut file = File::create(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

fn role_label(role: HarnessRole) -> &'static str {
    match role {
        HarnessRole::Admiral => "admiral",
        HarnessRole::Planner => "planner",
        HarnessRole::Captain => "captain",
        HarnessRole::Worker => "worker",
        HarnessRole::Reviewer => "reviewer",
    }
}

/// Returns `true` only when the provider and its probed binary are proven to
/// enforce `--max-budget-usd` (or are the offline non-billable `Provider::Fake`).
pub(crate) fn provider_enforces_budget_cap(model: &ModelSpec, probe: &ProbeReport) -> bool {
    probe.provider == model.provider
        && probe.capabilities.supports_budget_cap
        && matches!(model.provider, Provider::Fake | Provider::ClaudeCli)
}

/// Normalizes usage reported by a completed run for durable budget settlement.
/// `Provider::Fake` launches no billable provider, so omitted cost defaults to 0.
/// Real billable providers with missing cost remain `cost_known = false` so
/// further spend stays blocked fail-closed.
pub(crate) fn settle_usage_for_provider(
    provider: &Provider,
    usage: &HarnessUsageTotals,
) -> HarnessUsageTotals {
    let mut settled = usage.clone();
    if *provider == Provider::Fake && settled.cost_microusd.is_none() {
        settled.cost_microusd = Some(DecimalU64::new(0));
        settled.cost_known = true;
    }
    settled
}

/// Reserves the remaining order budget ceiling for a non-worker billable role
/// (`Planner`, `Reviewer`, `Captain`) in the sole-writer SQLite `Store`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn reserve_role_spend(
    store: &Store,
    order: &HarnessOrderRecord,
    role: HarnessRole,
    run_id: &str,
    model: &ModelSpec,
    probe: &ProbeReport,
    verifying_attempt_id: Option<&AttemptId>,
    observed_utc: &str,
) -> Result<u64, String> {
    let label = role_label(role);
    if !provider_enforces_budget_cap(model, probe) {
        return Err(format!(
            "{label} provider cannot enforce the spending limit"
        ));
    }
    let HarnessQueryResult::Attempts(prior) = store
        .harness_query(HarnessQuery::ListAttempts {
            order_id: order.order_id.clone(),
            task_id: None,
        })
        .map_err(|err| format!("failed to query worker spend history: {err}"))?
    else {
        return Err("missing worker spend history".into());
    };
    let HarnessQueryResult::RoleSpend(role_runs) = store
        .harness_query(HarnessQuery::ListRoleSpend {
            order_id: order.order_id.clone(),
        })
        .map_err(|err| format!("failed to query role spend history: {err}"))?
    else {
        return Err("missing role spend history".into());
    };
    let Some(ceiling) = admiralty_store::harness::order_allowance(
        order,
        &prior,
        &role_runs,
        role,
        verifying_attempt_id,
    ) else {
        return Err(format!(
            "{label} budget exhausted or previous cost unresolved"
        ));
    };
    let receipt = store
        .harness(HarnessCommandEnvelope {
            command_id: format!("reserve-role-{run_id}"),
            observed_utc: observed_utc.to_owned(),
            command: HarnessCommand::ReserveRoleSpend {
                run_id: run_id.to_owned(),
                order_id: order.order_id.clone(),
                role,
                profile_id: model.id.clone(),
                verifying_attempt_id: verifying_attempt_id.cloned(),
                expected_revision: order.revision.clone(),
                expected_captain_epoch: order.captain_epoch.clone(),
                ceiling_microusd: DecimalU64::new(ceiling),
            },
        })
        .map_err(|err| format!("{label} budget reservation failed: {err}"))?;
    if receipt.duplicate {
        return Err(format!("{label} reservation already consumed"));
    }
    Ok(ceiling)
}

/// Persists durable spend settlement for a reserved non-worker role run using
/// its canonical `usage-role-{run_id}` command ID.
pub(crate) fn settle_role_spend(
    store: &Store,
    run_id: &str,
    provider: &Provider,
    usage: &HarnessUsageTotals,
    observed_utc: &str,
) -> Result<(), StoreError> {
    let settled = settle_usage_for_provider(provider, usage);
    let _ = store.harness(HarnessCommandEnvelope {
        command_id: format!("usage-role-{run_id}"),
        observed_utc: observed_utc.to_owned(),
        command: HarnessCommand::SettleRoleSpend {
            run_id: run_id.to_owned(),
            usage: settled,
        },
    })?;
    Ok(())
}
