//! Probe-based, provider-neutral agent CLI adapter layer.
//!
//! Replaces hardcoded CLI version pins with runtime `--version` / `--help`
//! capability probing, tolerant streaming JSONL parsing, cumulative token
//! deduplication, and defense-in-depth worker environment isolation.

use crate::{
    models::{ModelSpec, Provider},
    session::{LaunchSpec, OutputStream, validate_launch_envelope},
};
use admiralty_core::{
    harness::{
        HarnessAdapterProbeStatus, HarnessAgentEventPayload, HarnessRejectReason, HarnessRole,
        HarnessUsageTotals,
    },
    interfaces::DecimalU64,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    io::{self, Read},
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};
use thiserror::Error;

pub const MAX_LINE_BYTES: usize = 256 * 1024;
pub const MAX_RAW_LINE_CHARS: usize = 4_096;
pub const MAX_PROBE_OUTPUT_BYTES: usize = 256 * 1024;

/// Forge / credential environment variables that workers must NEVER inherit.
pub const FORBIDDEN_WORKER_ENV_VARS: &[&str] = &[
    "GH_TOKEN",
    "GITHUB_TOKEN",
    "GITHUB_ENTERPRISE_TOKEN",
    "SSH_AUTH_SOCK",
    "GIT_ASKPASS",
    "SSH_ASKPASS",
    "NPM_TOKEN",
    "CARGO_REGISTRY_TOKEN",
];

const ALLOWLISTED_HOST_ENV_VARS: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "LANG",
    "LC_ALL",
    "TZ",
    "TMPDIR",
    "XDG_CONFIG_HOME",
    "XDG_CACHE_HOME",
    "XDG_DATA_HOME",
];

#[derive(Debug, Error)]
pub enum AdapterError {
    #[error("invalid launch request: {0}")]
    InvalidRequest(String),
    #[error("provider adapter is unavailable: {0}")]
    Unavailable(String),
    #[error("permission profile {profile:?} is not supported or not permitted: {detail}")]
    UnsupportedPermission {
        profile: PermissionProfile,
        detail: String,
    },
    #[error("session resume is not supported by provider {0:?}")]
    ResumeUnsupported(Provider),
    #[error("required CLI flag missing from probed help: {0}")]
    MissingFlag(String),
    #[error("launch envelope validation failed: {0}")]
    Envelope(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionProfile {
    ReadOnly,
    WorkspaceWrite,
    Bypass,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionMode {
    Fresh,
    Resume(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeStatus {
    Ready,
    UnknownDialect,
    Unavailable,
}

impl ProbeStatus {
    pub fn to_harness_status(self) -> HarnessAdapterProbeStatus {
        match self {
            Self::Ready => HarnessAdapterProbeStatus::Ready,
            Self::UnknownDialect => HarnessAdapterProbeStatus::UnknownDialect,
            Self::Unavailable => HarnessAdapterProbeStatus::Unavailable,
        }
    }

    pub fn is_launchable(self, allow_unknown_dialect: bool) -> bool {
        match self {
            Self::Ready => true,
            Self::UnknownDialect => allow_unknown_dialect,
            Self::Unavailable => false,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeCapabilities {
    pub stream_json: bool,
    pub supports_resume: bool,
    pub supports_output_schema: bool,
    pub supports_budget_cap: bool,
    pub supports_turn_cap: bool,
    pub supports_mcp_config: bool,
    pub supported_permissions: BTreeSet<PermissionProfile>,
    pub detected_flags: BTreeSet<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeReport {
    pub provider: Provider,
    pub program: PathBuf,
    pub status: ProbeStatus,
    pub observed_version: Option<String>,
    pub capabilities: ProbeCapabilities,
    pub notes: Vec<String>,
}

impl ProbeReport {
    pub fn unavailable(provider: Provider, program: PathBuf, note: impl Into<String>) -> Self {
        Self {
            provider,
            program,
            status: ProbeStatus::Unavailable,
            observed_version: None,
            capabilities: ProbeCapabilities::default(),
            notes: vec![note.into()],
        }
    }

    pub fn has_flag(&self, flag: &str) -> bool {
        self.capabilities.detected_flags.contains(flag)
    }
}

#[derive(Clone, Debug)]
pub struct ProbeCommandOutput {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

/// Abstracts running read-only `--version` and `--help` commands for offline conformance testing.
pub trait ProbeRunner: Send + Sync {
    fn run_probe(
        &self,
        program: &Path,
        args: &[&str],
        timeout: Duration,
    ) -> io::Result<ProbeCommandOutput>;
}

/// Real OS probe runner executing only `--version` / `--help` with bounded capture and timeout.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemProbeRunner;

impl ProbeRunner for SystemProbeRunner {
    fn run_probe(
        &self,
        program: &Path,
        args: &[&str],
        timeout: Duration,
    ) -> io::Result<ProbeCommandOutput> {
        let mut cmd = Command::new(program);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env_clear();
        for key in ALLOWLISTED_HOST_ENV_VARS {
            if let Some(val) = std::env::var_os(key) {
                cmd.env(key, val);
            }
        }
        cmd.env("TERM", "dumb");
        cmd.env("NO_COLOR", "1");
        cmd.env("AGY_CLI_DISABLE_AUTO_UPDATE", "true");
        let mut child = cmd.spawn()?;
        let stdout_pipe = child.stdout.take();
        let stderr_pipe = child.stderr.take();
        let stdout_handle =
            thread::spawn(move || read_bounded(stdout_pipe, MAX_PROBE_OUTPUT_BYTES));
        let stderr_handle =
            thread::spawn(move || read_bounded(stderr_pipe, MAX_PROBE_OUTPUT_BYTES));

        let deadline = Instant::now() + timeout;
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break Some(status);
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            thread::sleep(Duration::from_millis(10));
        };

        let stdout = stdout_handle.join().unwrap_or_default();
        let stderr = stderr_handle.join().unwrap_or_default();
        if status.is_none() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("probe command timed out after {}ms", timeout.as_millis()),
            ));
        }
        Ok(ProbeCommandOutput {
            exit_code: status.and_then(|s| s.code()),
            stdout,
            stderr,
        })
    }
}

fn read_bounded<R: Read>(pipe: Option<R>, limit: usize) -> String {
    let Some(pipe) = pipe else {
        return String::new();
    };
    let mut buf = Vec::new();
    let _ = pipe.take(limit as u64).read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).into_owned()
}

#[derive(Clone, Debug)]
pub struct AgentLaunchRequest {
    pub run_id: String,
    pub role: HarnessRole,
    pub model: ModelSpec,
    pub effort: String,
    pub lane_root: PathBuf,
    pub cwd: PathBuf,
    pub spool_dir: PathBuf,
    pub brief_rel_path: String,
    pub permissions: PermissionProfile,
    pub allow_bypass: bool,
    pub allow_unknown_dialect: bool,
    pub session: SessionMode,
    pub output_schema_path: Option<PathBuf>,
    pub max_turns: Option<u32>,
    pub max_budget_microusd: Option<u64>,
    pub mcp_config: Option<PathBuf>,
    pub extra_read_dirs: Vec<PathBuf>,
    pub project_env: BTreeMap<String, String>,
    pub auth_env_passthrough: Vec<String>,
    pub gh_empty_config_dir: PathBuf,
}

#[derive(Clone, Debug)]
pub struct LaunchPlan {
    pub spec: LaunchSpec,
    pub environment: Vec<(OsString, OsString)>,
    pub initial_stdin: Option<Vec<u8>>,
    pub close_stdin: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExitInfo {
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub killed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExitClass {
    Completed,
    Quota,
    Auth,
    Crashed,
    Refused,
    TimedOut,
    Unknown,
}

impl ExitClass {
    pub fn to_reject_reason(self) -> Option<HarnessRejectReason> {
        match self {
            Self::Completed => None,
            Self::Quota => Some(HarnessRejectReason::ProviderQuota),
            Self::Auth => Some(HarnessRejectReason::ProviderAuth),
            Self::Crashed => Some(HarnessRejectReason::ProviderCrash),
            Self::Refused => Some(HarnessRejectReason::Infra),
            Self::TimedOut => Some(HarnessRejectReason::Timeout),
            Self::Unknown => Some(HarnessRejectReason::Infra),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParserSummary {
    pub provider_session_id: Option<String>,
    pub observed_model: Option<String>,
    pub usage: HarnessUsageTotals,
    pub saw_completed_ok: bool,
    pub saw_completed_fail: bool,
    pub saw_quota_or_rate_limit: bool,
    pub saw_auth_error: bool,
    pub saw_permission_denied: bool,
    pub last_error: Option<String>,
    pub final_text: Option<String>,
    pub total_events: u64,
    pub raw_events: u64,
}

pub trait EventParser: Send {
    fn push(&mut self, stream: OutputStream, bytes: &[u8]) -> Vec<HarnessAgentEventPayload>;
    fn finish(self: Box<Self>) -> ParserSummary;
}

pub trait ProviderAdapter: Send + Sync {
    fn provider(&self) -> Provider;
    fn default_program(&self) -> &'static str;

    fn probe(&self, program: &Path, timeout: Duration) -> ProbeReport {
        self.probe_with(program, timeout, &SystemProbeRunner)
    }

    fn probe_with(
        &self,
        program: &Path,
        timeout: Duration,
        runner: &dyn ProbeRunner,
    ) -> ProbeReport;

    fn build_launch(
        &self,
        req: &AgentLaunchRequest,
        probe: &ProbeReport,
    ) -> Result<LaunchPlan, AdapterError>;

    fn parser(&self, req: &AgentLaunchRequest) -> Box<dyn EventParser>;

    fn classify_exit(&self, exit: &ExitInfo, summary: &ParserSummary) -> ExitClass {
        default_classify_exit(exit, summary)
    }
}

pub fn default_classify_exit(exit: &ExitInfo, summary: &ParserSummary) -> ExitClass {
    if exit.timed_out {
        return ExitClass::TimedOut;
    }
    if summary.saw_quota_or_rate_limit {
        return ExitClass::Quota;
    }
    if summary.saw_auth_error {
        return ExitClass::Auth;
    }
    if summary.saw_permission_denied {
        return ExitClass::Refused;
    }
    if summary.saw_completed_fail {
        return ExitClass::Crashed;
    }
    if exit.exit_code == Some(0) {
        return ExitClass::Completed;
    }
    if exit.killed || exit.exit_code.is_some() {
        return ExitClass::Crashed;
    }
    ExitClass::Unknown
}

pub fn bootstrap_prompt(brief_rel_path: &str) -> String {
    format!(
        "Read the file {brief_rel_path} in the current workspace and carry it out completely. Do not ask interactive questions."
    )
}

pub fn resolve_program(model: &ModelSpec, default_name: &str) -> Option<PathBuf> {
    if let Some(program) = &model.program {
        return Some(program.clone());
    }
    find_on_path(default_name)
}

pub fn find_on_path(program_name: &str) -> Option<PathBuf> {
    if program_name.is_empty() || program_name.contains('/') || program_name.contains('\0') {
        return None;
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        if !dir.is_absolute() {
            continue;
        }
        let candidate = dir.join(program_name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

pub fn is_normalized_absolute(path: &Path) -> bool {
    if !path.is_absolute()
        || path
            .to_str()
            .is_none_or(|value| value.chars().any(char::is_control))
    {
        return false;
    }
    path.components()
        .all(|component| matches!(component, Component::RootDir | Component::Normal(_)))
        && path.file_name().is_some()
        && path.components().collect::<PathBuf>().as_os_str() == path.as_os_str()
}

pub fn validate_launch_request(
    req: &AgentLaunchRequest,
    probe: &ProbeReport,
    expected_provider: Provider,
) -> Result<(), AdapterError> {
    if req.model.provider != expected_provider {
        return Err(AdapterError::InvalidRequest(format!(
            "model provider {:?} does not match adapter {:?}",
            req.model.provider, expected_provider
        )));
    }
    if !probe.status.is_launchable(req.allow_unknown_dialect) {
        return Err(AdapterError::Unavailable(format!(
            "probe status {:?} for {:?}",
            probe.status, probe.program
        )));
    }
    if req.model.provider_model.trim().is_empty()
        || req.model.provider_model.chars().any(char::is_control)
    {
        return Err(AdapterError::InvalidRequest(
            "model.provider_model must be non-empty".into(),
        ));
    }
    if req.effort.trim().is_empty() || req.effort.chars().any(char::is_control) {
        return Err(AdapterError::InvalidRequest(
            "effort must be non-empty (invariant I8/I9)".into(),
        ));
    }
    if !is_normalized_absolute(&req.lane_root) || !is_normalized_absolute(&req.cwd) {
        return Err(AdapterError::InvalidRequest(
            "lane_root and cwd must be normalized absolute paths".into(),
        ));
    }
    if !req.cwd.starts_with(&req.lane_root) {
        return Err(AdapterError::InvalidRequest(format!(
            "cwd {} escapes lane_root {}",
            req.cwd.display(),
            req.lane_root.display()
        )));
    }
    if !is_normalized_absolute(&req.spool_dir) {
        return Err(AdapterError::InvalidRequest(
            "spool_dir must be a normalized absolute path".into(),
        ));
    }
    if req.brief_rel_path.trim().is_empty()
        || !admiralty_core::safe_relative_path(&req.brief_rel_path)
    {
        return Err(AdapterError::InvalidRequest(
            "brief_rel_path must be a safe workspace-relative path".into(),
        ));
    }
    if req.permissions == PermissionProfile::Bypass && !req.allow_bypass {
        return Err(AdapterError::UnsupportedPermission {
            profile: req.permissions,
            detail: "allow_bypass = true is required in project policy".into(),
        });
    }
    if !probe
        .capabilities
        .supported_permissions
        .contains(&req.permissions)
    {
        return Err(AdapterError::UnsupportedPermission {
            profile: req.permissions,
            detail: "probed CLI does not support requested permission profile".into(),
        });
    }
    if matches!(req.session, SessionMode::Resume(ref id) if id.trim().is_empty() || id.chars().any(char::is_control))
    {
        return Err(AdapterError::InvalidRequest(
            "resume session id must be non-empty without control characters".into(),
        ));
    }
    if matches!(req.session, SessionMode::Resume(_)) && !probe.capabilities.supports_resume {
        return Err(AdapterError::ResumeUnsupported(expected_provider));
    }
    for dir in &req.extra_read_dirs {
        if !is_normalized_absolute(dir) {
            return Err(AdapterError::InvalidRequest(
                "extra_read_dirs entries must be normalized absolute paths".into(),
            ));
        }
    }
    if let Some(schema) = &req.output_schema_path
        && !is_normalized_absolute(schema)
    {
        return Err(AdapterError::InvalidRequest(
            "output_schema_path must be normalized and absolute".into(),
        ));
    }
    if let Some(mcp) = &req.mcp_config
        && !is_normalized_absolute(mcp)
    {
        return Err(AdapterError::InvalidRequest(
            "mcp_config must be normalized and absolute".into(),
        ));
    }
    Ok(())
}

pub fn is_forbidden_worker_env(name: &str) -> bool {
    FORBIDDEN_WORKER_ENV_VARS
        .iter()
        .any(|blocked| name.eq_ignore_ascii_case(blocked))
}

/// Builds the defense-in-depth cleared worker environment with push blocking and
/// forbidden forge credential scrubbing.
pub fn build_worker_environment(
    req: &AgentLaunchRequest,
    extra_env: &[(&str, &str)],
) -> Result<Vec<(OsString, OsString)>, AdapterError> {
    let mut env_map: BTreeMap<String, String> = BTreeMap::new();

    for key in ALLOWLISTED_HOST_ENV_VARS {
        if let Ok(value) = std::env::var(key) {
            env_map.insert((*key).to_owned(), value);
        }
    }
    env_map.insert("TERM".into(), "dumb".into());
    env_map.insert("NO_COLOR".into(), "1".into());

    // Defense-in-depth push & interactive-prompt blocking (I6/I7).
    env_map.insert("GIT_TERMINAL_PROMPT".into(), "0".into());
    env_map.insert("GIT_SSH_COMMAND".into(), "/usr/bin/false".into());
    env_map.insert(
        "GH_CONFIG_DIR".into(),
        req.gh_empty_config_dir.to_string_lossy().into_owned(),
    );
    env_map.insert("GIT_CONFIG_COUNT".into(), "2".into());
    env_map.insert("GIT_CONFIG_KEY_0".into(), "credential.helper".into());
    env_map.insert("GIT_CONFIG_VALUE_0".into(), String::new());
    env_map.insert("GIT_CONFIG_KEY_1".into(), "remote.origin.pushurl".into());
    env_map.insert(
        "GIT_CONFIG_VALUE_1".into(),
        "file:///dev/null/admiralty-no-push".into(),
    );

    // Explicitly requested provider auth variables from host env (never forge tokens).
    for key in &req.auth_env_passthrough {
        if is_forbidden_worker_env(key) {
            return Err(AdapterError::InvalidRequest(format!(
                "forbidden worker environment variable in auth_env_passthrough: {key}"
            )));
        }
        if let Ok(value) = std::env::var(key) {
            env_map.insert(key.clone(), value);
        }
    }

    // Project-declared non-secret env vars (never forge tokens; may override GIT_SSH_COMMAND if explicitly opted in).
    for (key, value) in &req.project_env {
        if is_forbidden_worker_env(key) {
            return Err(AdapterError::InvalidRequest(format!(
                "forbidden worker environment variable in project_env: {key}"
            )));
        }
        if key.is_empty() || key.contains('=') || key.contains('\0') || value.contains('\0') {
            return Err(AdapterError::InvalidRequest(format!(
                "invalid environment entry: {key}"
            )));
        }
        env_map.insert(key.clone(), value.clone());
    }

    for (key, value) in extra_env {
        if is_forbidden_worker_env(key) {
            return Err(AdapterError::InvalidRequest(format!(
                "forbidden worker environment variable in extra_env: {key}"
            )));
        }
        env_map.insert((*key).to_owned(), (*value).to_owned());
    }

    // Final guarantee: forbidden keys can never slip through.
    env_map.retain(|k, _| !is_forbidden_worker_env(k));

    Ok(env_map
        .into_iter()
        .map(|(k, v)| (OsString::from(k), OsString::from(v)))
        .collect())
}

pub fn finalize_launch_plan(
    req: &AgentLaunchRequest,
    program: PathBuf,
    args: Vec<String>,
    extra_env: &[(&str, &str)],
    initial_stdin: Option<Vec<u8>>,
    close_stdin: bool,
) -> Result<LaunchPlan, AdapterError> {
    let spec = LaunchSpec {
        run_id: req.run_id.clone(),
        program,
        args,
        cwd: req.cwd.clone(),
        spool_dir: req.spool_dir.clone(),
    };
    validate_launch_envelope(&spec).map_err(|err| AdapterError::Envelope(err.to_string()))?;
    let environment = build_worker_environment(req, extra_env)?;
    Ok(LaunchPlan {
        spec,
        environment,
        initial_stdin,
        close_stdin,
    })
}

/// Detect whether any of the candidate CLI flags appear in help text.
pub fn help_contains_any(help: &str, candidates: &[&str]) -> bool {
    candidates.iter().any(|flag| help_has_flag(help, flag))
}

pub fn help_has_flag(help: &str, flag: &str) -> bool {
    help.split(|ch: char| {
        ch.is_whitespace() || matches!(ch, ',' | '=' | '[' | ']' | '(' | ')' | '<' | '>' | '|')
    })
    .any(|tok| tok == flag)
}

pub fn extract_first_nonempty_line(stdout: &str, stderr: &str) -> Option<String> {
    stdout
        .lines()
        .chain(stderr.lines())
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(|line| truncate_chars(line, 200))
}

pub fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        text.to_owned()
    } else {
        let mut out: String = text.chars().take(max_chars).collect();
        out.push('…');
        out
    }
}

/// Tolerant byte-level JSONL line framer surviving split multi-byte UTF-8 and oversized lines.
#[derive(Debug, Default)]
pub struct LineFramer {
    stdout_buf: Vec<u8>,
    stderr_buf: Vec<u8>,
    stdout_discard: bool,
    stderr_discard: bool,
}

#[derive(Debug)]
pub struct FramedLine {
    pub stream: OutputStream,
    pub text: String,
    pub truncated: bool,
}

impl LineFramer {
    pub fn push(&mut self, stream: OutputStream, bytes: &[u8]) -> Vec<FramedLine> {
        let (buf, discard) = match stream {
            OutputStream::Stdout => (&mut self.stdout_buf, &mut self.stdout_discard),
            OutputStream::Stderr => (&mut self.stderr_buf, &mut self.stderr_discard),
        };
        let mut lines = Vec::new();
        for &byte in bytes {
            if *discard {
                if byte == b'\n' {
                    *discard = false;
                }
                continue;
            }
            if byte == b'\n' {
                if buf.last() == Some(&b'\r') {
                    buf.pop();
                }
                let text = String::from_utf8_lossy(buf).into_owned();
                buf.clear();
                if !text.is_empty() {
                    lines.push(FramedLine {
                        stream,
                        text,
                        truncated: false,
                    });
                }
                continue;
            }
            buf.push(byte);
            if buf.len() >= MAX_LINE_BYTES {
                let prefix =
                    String::from_utf8_lossy(&buf[..buf.len().min(MAX_RAW_LINE_CHARS)]).into_owned();
                buf.clear();
                *discard = true;
                lines.push(FramedLine {
                    stream,
                    text: prefix,
                    truncated: true,
                });
            }
        }
        lines
    }

    pub fn flush(&mut self) -> Vec<FramedLine> {
        let mut lines = Vec::new();
        for (stream, buf, discard) in [
            (
                OutputStream::Stdout,
                &mut self.stdout_buf,
                &mut self.stdout_discard,
            ),
            (
                OutputStream::Stderr,
                &mut self.stderr_buf,
                &mut self.stderr_discard,
            ),
        ] {
            *discard = false;
            if !buf.is_empty() {
                if buf.last() == Some(&b'\r') {
                    buf.pop();
                }
                let text = String::from_utf8_lossy(buf).into_owned();
                buf.clear();
                if !text.is_empty() {
                    lines.push(FramedLine {
                        stream,
                        text,
                        truncated: false,
                    });
                }
            }
        }
        lines
    }
}

/// Deduplicating token & cost accumulator supporting both delta and cumulative snapshots (C4).
#[derive(Clone, Debug, Default)]
pub struct UsageTracker {
    total_input: u64,
    total_cached: u64,
    total_output: u64,
    total_reasoning: u64,
    total_cost_microusd: Option<u64>,
    // Last cumulative watermark observed per stream/session.
    cum_input: u64,
    cum_cached: u64,
    cum_output: u64,
    cum_reasoning: u64,
    cum_cost_microusd: u64,
}

impl UsageTracker {
    pub fn record(&mut self, sample: &HarnessUsageTotals, cumulative: bool) -> HarnessUsageTotals {
        let inp = sample.input_tokens.get();
        let cached = sample.cached_input_tokens.get();
        let out = sample.output_tokens.get();
        let reas = sample.reasoning_output_tokens.get();
        let cost = sample.cost_microusd.as_ref().map(DecimalU64::get);

        if cumulative {
            let d_in = inp.saturating_sub(self.cum_input);
            let d_cached = cached.saturating_sub(self.cum_cached);
            let d_out = out.saturating_sub(self.cum_output);
            let d_reas = reas.saturating_sub(self.cum_reasoning);
            self.cum_input = self.cum_input.max(inp);
            self.cum_cached = self.cum_cached.max(cached);
            self.cum_output = self.cum_output.max(out);
            self.cum_reasoning = self.cum_reasoning.max(reas);

            self.total_input = self.total_input.saturating_add(d_in);
            self.total_cached = self.total_cached.saturating_add(d_cached);
            self.total_output = self.total_output.saturating_add(d_out);
            self.total_reasoning = self.total_reasoning.saturating_add(d_reas);

            let d_cost = cost.map(|c| {
                let delta = c.saturating_sub(self.cum_cost_microusd);
                self.cum_cost_microusd = self.cum_cost_microusd.max(c);
                let prev = self.total_cost_microusd.unwrap_or(0);
                self.total_cost_microusd = Some(prev.saturating_add(delta));
                DecimalU64::new(delta)
            });

            let cost_known = sample.cost_known && d_cost.is_some();
            HarnessUsageTotals {
                input_tokens: DecimalU64::new(d_in),
                cached_input_tokens: DecimalU64::new(d_cached),
                output_tokens: DecimalU64::new(d_out),
                reasoning_output_tokens: DecimalU64::new(d_reas),
                cost_microusd: d_cost,
                cost_known,
            }
        } else {
            self.total_input = self.total_input.saturating_add(inp);
            self.total_cached = self.total_cached.saturating_add(cached);
            self.total_output = self.total_output.saturating_add(out);
            self.total_reasoning = self.total_reasoning.saturating_add(reas);
            if let Some(c) = cost {
                let prev = self.total_cost_microusd.unwrap_or(0);
                self.total_cost_microusd = Some(prev.saturating_add(c));
            }
            sample.clone()
        }
    }

    pub fn totals(&self) -> HarnessUsageTotals {
        HarnessUsageTotals {
            input_tokens: DecimalU64::new(self.total_input),
            cached_input_tokens: DecimalU64::new(self.total_cached),
            output_tokens: DecimalU64::new(self.total_output),
            reasoning_output_tokens: DecimalU64::new(self.total_reasoning),
            cost_microusd: self.total_cost_microusd.map(DecimalU64::new),
            cost_known: self.total_cost_microusd.is_some(),
        }
    }
}

pub fn text_indicates_quota(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("rate limit")
        || lower.contains("rate_limit")
        || lower.contains("too many requests")
        || lower.contains("429")
        || lower.contains("quota")
        || lower.contains("usage limit")
        || lower.contains("overloaded")
        || lower.contains("capacity exhausted")
}

pub fn text_indicates_auth(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("unauthorized")
        || lower.contains("authentication")
        || lower.contains("invalid api key")
        || lower.contains("invalid_api_key")
        || lower.contains("not logged in")
        || lower.contains("please login")
        || lower.contains("401")
        || lower.contains("403 forbidden")
}

pub fn text_indicates_permission_denied(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("permission denied")
        || lower.contains("permission_denied")
        || lower.contains("soft-denied")
        || lower.contains("approval required")
}

pub fn raw_event(stream: OutputStream, line: &str) -> HarnessAgentEventPayload {
    HarnessAgentEventPayload::Raw {
        stream: match stream {
            OutputStream::Stdout => "stdout".into(),
            OutputStream::Stderr => "stderr".into(),
        },
        line: truncate_chars(line, MAX_RAW_LINE_CHARS),
    }
}

pub fn usd_to_microusd(usd: f64) -> Option<DecimalU64> {
    if !usd.is_finite() || usd < 0.0 {
        return None;
    }
    let micro = (usd * 1_000_000.0).round();
    if micro > u64::MAX as f64 {
        return None;
    }
    Some(DecimalU64::new(micro as u64))
}

/// Registry mapping [`Provider`] variants to their concrete [`ProviderAdapter`] implementations.
#[derive(Clone, Default)]
pub struct AdapterRegistry {
    adapters: BTreeMap<Provider, Arc<dyn ProviderAdapter>>,
}

impl AdapterRegistry {
    pub fn empty() -> Self {
        Self::default()
    }

    /// Creates the production adapter registry (all real CLIs; `Fake` is NOT registered by default).
    pub fn standard() -> Self {
        let mut reg = Self::empty();
        reg.register(Arc::new(super::adapters::codex::CodexAdapter));
        reg.register(Arc::new(super::adapters::claude::ClaudeAdapter));
        reg.register(Arc::new(super::adapters::agy::AgyAdapter));
        reg.register(Arc::new(super::adapters::grok::GrokAdapter));
        reg.register(Arc::new(super::adapters::opencode::OpenCodeAdapter::local()));
        reg.register(Arc::new(super::adapters::opencode::OpenCodeAdapter::ssh()));
        reg.register(Arc::new(
            super::adapters::opencode::OpenCodeAdapter::openai_compatible(),
        ));
        reg
    }

    /// Returns a copy of this registry with the offline `FakeAdapter` explicitly registered.
    pub fn with_fake(mut self) -> Self {
        self.register(Arc::new(super::adapters::fake::FakeAdapter));
        self
    }

    pub fn register(&mut self, adapter: Arc<dyn ProviderAdapter>) {
        self.adapters.insert(adapter.provider(), adapter);
    }

    pub fn get(&self, provider: &Provider) -> Option<Arc<dyn ProviderAdapter>> {
        self.adapters.get(provider).cloned()
    }

    pub fn providers(&self) -> Vec<Provider> {
        self.adapters.keys().cloned().collect()
    }
}
