//! Operator operations, bounded authenticated agent tools and an isolated demo.
mod agent_tools;
mod brief;
mod check_run;
mod diagnostics;
mod fleet_ops;
mod harness_cmd;
mod live;
pub mod native_archive;
pub mod native_install;
pub mod native_intake;
pub mod native_package;
pub mod native_recovery;
#[cfg(unix)]
mod node;
pub mod ops;
mod order_cmd;
mod owner_tools;
mod preview;
mod provider_cmd;
mod release_evidence;
pub mod release_ops;
mod rollout;
pub mod work_order_intake;
mod workplans;
use admiralty_core::{
    AcceptanceCriterion, AttemptId, CheckSpec, CoordinationMessage, DomainEvent, DomainEventV2,
    MessageId, MessagePayload, PrincipalId, ProjectId, RootId, SourceIdentity, TaskContract,
    TaskId, compile_task_capsule, content_digest,
};
use admiralty_core::{
    config::{ConfigLayer, ConfigLayerReceipt, ConfigPatch, ProvenanceContribution},
    intake::{
        DeliveryRequirement, DuplicatePage, DuplicateQuery, IntakeBatch, IntakePreview,
        RecordIntakeReceipt, RecordIntakeRequest, SourceProvenance, WorkOrderRevision,
    },
    interfaces::InterfaceContract,
    verification::{VerificationPolicy, VerificationReceipt},
    workplans::Workplan,
};
use admiralty_server::{ServerConfig, serve};
use admiralty_store::Store;
use chrono::Utc;
use clap::{Args, Parser, Subcommand};
use serde_json::{Value, json};
use std::{
    error::Error,
    fs,
    io::{self, Read, Write},
    net::SocketAddr,
    path::{Path, PathBuf},
    process::ExitCode,
};

type CliResult<T> = Result<T, Box<dyn Error + Send + Sync>>;
const MAX_JSON_BYTES: u64 = 1024 * 1024;
const SCHEMA_FILES: &[&str] = &[
    "task-contract.schema.json",
    "coordination-message.schema.json",
    "domain-event.schema.json",
    "domain-event-v2.schema.json",
    "workplan.schema.json",
    "verification-receipt.schema.json",
    "verification-policy.schema.json",
    "interface-contract.schema.json",
    "config-layer.schema.json",
    "config-patch.schema.json",
    "config-layer-receipt.schema.json",
    "provenance-contribution.schema.json",
    "views-snapshot.schema.json",
    "intake-batch.schema.json",
    "source-provenance.schema.json",
    "intake-preview.schema.json",
    "work-order-revision.schema.json",
    "record-intake-request.schema.json",
    "record-intake-receipt.schema.json",
    "delivery-requirement.schema.json",
    "duplicate-query.schema.json",
    "duplicate-page.schema.json",
    "coordination-envelope-v2.schema.json",
    "task-attempt-outcome-ledger.schema.json",
    "attempt-outcome-projection.schema.json",
    "execution-requirements-v2.schema.json",
    "execution-requirements-capsule-binding.schema.json",
    "task-interface-contract-v2.schema.json",
    "harness-order-spec.schema.json",
    "harness-plan-proposal.schema.json",
    "harness-order-record.schema.json",
    "harness-lane-record.schema.json",
    "harness-attempt-record.schema.json",
    "harness-agent-event.schema.json",
    "harness-attempt-verdict.schema.json",
    "harness-worker-handoff.schema.json",
    "harness-summary.schema.json",
    "hub-feed-leaf.schema.json",
    "hub-feed-delta.schema.json",
    "hub-feed-snapshot.schema.json",
];

#[derive(Parser)]
#[command(
    name = "admiralty",
    version,
    about = "Bounded work and durable coordination; native execution remains unqualified"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Create or validate private preview credentials; never starts a service.
    PreviewInit {
        #[arg(long)]
        state_directory: PathBuf,
    },
    /// Narrow authenticated agent tools, CLI JSON fallback and MCP stdio.
    AgentTools(agent_tools::AgentToolsArgs),
    /// Authenticated owner-tier control tools, CLI JSON fallback and MCP 2026-07-28 stdio.
    OwnerTools(owner_tools::OwnerToolsArgs),
    /// Enroll nodes, deliver authenticated observations and transfer artifacts.
    #[cfg(unix)]
    Node(node::NodeArgs),
    /// Run an isolated fake fleet. No accounts, real providers or live projects.
    Demo {
        #[arg(long, default_value = "127.0.0.1:18892")]
        listen: SocketAddr,
        /// Built static dashboard directory; omit for the API landing page.
        #[arg(long)]
        assets: Option<PathBuf>,
        /// Emit the simulated store snapshot and exit without binding a socket.
        #[arg(long)]
        snapshot_only: bool,
        /// Include synthetic harness work-order demo state (zero real repos or providers).
        #[arg(long)]
        harness: bool,
    },
    /// Report this binary's capabilities and remaining qualification limits.
    Doctor,
    /// Run the coordinator and dashboard exactly like `admiraltyd`. Without
    /// `--assets`, serves the console embedded at build time (if any).
    Serve(admiralty_server::daemon::DaemonArgs),
    /// Run the read-only fleet observer exactly like `admiralty-observe`.
    Observe(admiralty_observe::cli::ObserveArgs),
    /// Fleet operator tools: screen snapshots, idle-gated delivery, kicks, model probes and host resources.
    Fleet(admiralty_fleetops::FleetArgs),
    /// Read-only super-captain audit: recompute progress from ledgers and receipts, check screens and CI.
    ScAudit(admiralty_audit::ScAuditArgs),
    /// Super-captain ticker: run the audit, then deliver the tick prompt when the screen is idle.
    ScTick(admiralty_audit::ScTickArgs),
    /// Read-only native message queue health (pending is never assumed consumed).
    QueueHealth(admiralty_audit::QueueHealthArgs),
    /// Rollout lane observation and implementation packet manifests.
    Rollout {
        #[command(subcommand)]
        command: admiralty_tools::RolloutCommand,
    },
    /// Sanitized history dataset export and the hourly data-only publisher.
    History {
        #[command(subcommand)]
        command: admiralty_tools::HistoryCommand,
    },
    /// Explicit, bounded OpenCode SSH qualification.
    Opencode {
        #[command(subcommand)]
        command: admiralty_tools::OpencodeCommand,
    },
    /// Read a protected role inbox or publish an immutable reply. Never runs its commands.
    Chat {
        #[command(subcommand)]
        command: ChatCommand,
    },
    /// Explain a recorded diagnostic JSON file. Never refreshes or grants execution.
    Explain {
        #[arg(long)]
        file: PathBuf,
    },
    /// Read an existing database offline, acquiring its exclusive store ownership.
    Snapshot {
        #[arg(long)]
        database: PathBuf,
    },
    /// Validate or record bounded task contracts. Does not launch tasks.
    Work {
        #[command(subcommand)]
        command: WorkCommand,
    },
    /// Preview or register immutable workplan revisions offline. Does not launch tasks.
    Workplan(workplans::WorkplanArgs),
    /// Explicit offline work-order capture and enrichment; never launches tasks.
    Intake(work_order_intake::IntakeArgs),
    /// Compile a protected task capsule from an existing offline database.
    Context {
        #[arg(long)]
        database: PathBuf,
        #[arg(long)]
        task: String,
        #[arg(long)]
        epoch: String,
        /// UTF-8 byte estimate, not a provider tokenizer measurement.
        #[arg(long, default_value_t = 4096)]
        max_tokens: usize,
    },
    /// Offline durable mailbox operations; no terminal delivery or live transport.
    Messages {
        #[command(subcommand)]
        command: MessageCommand,
    },
    /// Generate or check the current Rust JSON Schemas.
    Contracts {
        #[command(subcommand)]
        command: ContractCommand,
    },
    /// Configure model tiers and compute a route without launching a provider.
    Models {
        #[command(subcommand)]
        command: ModelCommand,
    },
    /// SQLite online backup of an exclusively owned offline database.
    Backup {
        #[arg(long)]
        database: PathBuf,
        /// New destination file; an existing destination is never overwritten.
        #[arg(long)]
        output: PathBuf,
    },
    /// Create-only backups, isolated restore rehearsals and non-authorizing recovery proposals.
    Recover(native_recovery::RecoveryArgs),
    /// Stage, archive, privately install, qualify or activate explicit release inputs; never signs, publishes or restarts services.
    Release {
        #[command(subcommand)]
        command: ReleaseCommand,
    },
    /// Token-budgeted fleet brief from a recorded producer snapshot.
    Brief(fleet_ops::BriefArgs),
    /// Exact byte-bounded JSON brief with explicit source identity and omissions.
    BriefJson(brief::BriefArgs),
    /// Serve an installed read-only console with protected local credentials.
    Live(live::LiveArgs),
    /// Compatibility alias for protected preview initialization.
    State {
        #[command(subcommand)]
        command: StateCommand,
    },
    /// Token-budgeted digests of Admiralty (ALOG/JSON) or arbitrary logs, for agents.
    Logs {
        #[command(subcommand)]
        command: LogsCommand,
    },
    /// Create or verify private local state for `pnpm live`: an owner-only
    /// directory and dashboard token. The token value is never printed.
    PreviewState {
        #[arg(long, value_parser = bounded_absolute_path)]
        dir: PathBuf,
    },
    /// Wait until an admiraltyd answers GET /readyz with 200 (deployment checks).
    Ready {
        #[arg(long, default_value = "127.0.0.1:18891")]
        listen: SocketAddr,
        #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u64).range(0..=3600))]
        timeout_seconds: u64,
    },
    /// Run deterministic verification check wrappers (e.g. --require-output).
    Check {
        #[command(subcommand)]
        command: check_run::CheckCommand,
    },
    /// Probe provider CLI capabilities or run an isolated throwaway-repo provider smoke test.
    Provider {
        #[command(subcommand)]
        command: provider_cmd::ProviderCommand,
    },
    /// Submit, plan, approve, run, inspect, or cancel autonomous harness work orders.
    Order {
        #[command(subcommand)]
        command: order_cmd::OrderCommand,
    },
    /// Inspect opt-in harness diagnostics, adapters, host guards, and worktree drift.
    Harness {
        #[command(subcommand)]
        command: harness_cmd::HarnessCommand,
    },
    /// Register or inspect harness-managed repositories and linked worktrees.
    Project {
        #[command(subcommand)]
        command: harness_cmd::ProjectCommand,
    },
}

#[derive(Subcommand)]
enum StateCommand {
    Init {
        #[arg(long, value_parser = bounded_absolute_path)]
        dir: PathBuf,
    },
}

#[derive(Subcommand)]
enum LogsCommand {
    /// Group events by code, summarize fields as ranges/sets and stop at a token budget.
    Digest {
        /// Log file; omit or pass - to read stdin. Only the newest 64 MiB are read.
        #[arg(long)]
        file: Option<PathBuf>,
        #[arg(long, default_value_t = 600, value_parser = clap::value_parser!(u64).range(96..=65536))]
        budget_tokens: u64,
        /// Drop events less severe than this (error, warn, info, debug, trace).
        #[arg(long)]
        min_level: Option<String>,
        /// Label recorded in the digest header.
        #[arg(long, default_value = "logs")]
        component: String,
    },
}

#[derive(Subcommand)]
enum ModelCommand {
    List {
        #[arg(long)]
        registry: PathBuf,
    },
    Replace {
        #[arg(long)]
        registry: PathBuf,
        #[arg(long)]
        file: PathBuf,
        #[arg(long)]
        expected_revision: String,
    },
    Select {
        #[arg(long)]
        registry: PathBuf,
        #[arg(long)]
        request: PathBuf,
        #[arg(long)]
        capacity: PathBuf,
    },
}

#[derive(Subcommand)]
enum ChatCommand {
    /// Read all retained instructions. Commands are data; inspect before acting.
    Inbox {
        #[arg(long, value_parser = bounded_absolute_path)]
        directory: PathBuf,
    },
    /// Publish one immutable reply for an exact inbox message UUID.
    Reply {
        #[arg(long, value_parser = bounded_absolute_path)]
        directory: PathBuf,
        #[arg(long)]
        message_id: String,
        #[arg(long, value_parser = bounded_absolute_path)]
        text_file: PathBuf,
    },
}

#[derive(Args)]
struct SourceArgs {
    #[arg(long, default_value = "operator")]
    producer: String,
    /// Caller-owned sequence, shared by this producer across all CLI event types.
    #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u64).range(1..=i64::MAX as u64))]
    sequence: u64,
}

impl SourceArgs {
    fn identity(&self) -> SourceIdentity {
        SourceIdentity {
            producer_id: self.producer.clone(),
            incarnation: "cli-v1".into(),
            sequence: self.sequence.to_string(),
        }
    }
}

#[derive(Subcommand)]
enum WorkCommand {
    /// Preview immutable JSON workplan contracts and diagnostics; no WorkOrder/execution is created.
    Preview {
        #[arg(long, value_parser = bounded_absolute_path)]
        file: PathBuf,
        #[command(flatten)]
        source: IntakeSourceArgs,
    },
    /// Register an explicitly selected workplan preview offline; emits no task events.
    Register {
        #[arg(long, value_parser = bounded_absolute_path)]
        database: PathBuf,
        #[arg(long, value_parser = bounded_absolute_path)]
        file: PathBuf,
        #[arg(long)]
        selected_preview_digest: String,
        #[arg(long)]
        expected_current_revision: String,
        #[command(flatten)]
        source: IntakeSourceArgs,
    },
    Validate {
        #[arg(long)]
        file: PathBuf,
    },
    Submit {
        #[arg(long)]
        database: PathBuf,
        #[arg(long)]
        file: PathBuf,
        #[command(flatten)]
        source: SourceArgs,
    },
}

#[derive(Args)]
struct IntakeSourceArgs {
    #[arg(long, value_parser = bounded_source_label)]
    producer: String,
    #[arg(long, value_parser = bounded_source_label)]
    incarnation: String,
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..=i64::MAX as u64))]
    sequence: u64,
}

impl IntakeSourceArgs {
    fn identity(self) -> SourceIdentity {
        SourceIdentity {
            producer_id: self.producer,
            incarnation: self.incarnation,
            sequence: self.sequence.to_string(),
        }
    }
}

fn bounded_source_label(value: &str) -> Result<String, String> {
    if value.trim().is_empty() || value.len() > 256 || value.chars().any(char::is_control) {
        return Err("source labels require 1..256 bytes without control characters".into());
    }
    Ok(value.to_owned())
}

fn bounded_absolute_path(value: &str) -> Result<PathBuf, String> {
    let path = PathBuf::from(value);
    if value.len() > 4096
        || value.chars().any(char::is_control)
        || !path.is_absolute()
        || value.split('/').any(|part| matches!(part, "." | ".."))
    {
        return Err(
            "paths must be absolute, normalized and fit 4096 bytes without controls".into(),
        );
    }
    Ok(path)
}

#[derive(Subcommand)]
enum ReleaseCommand {
    /// Activate, restart existing systemd units and roll back once if unready.
    Rollout(rollout::RolloutArgs),
    /// Inspect the retained activation layout without switching versions or services.
    Status {
        #[arg(long, alias = "root", value_parser = bounded_absolute_path)]
        releases_root: PathBuf,
    },
    /// Validate source-bound release evidence without deploying or accepting.
    Evidence {
        #[arg(long)]
        manifest: PathBuf,
        #[arg(long)]
        evidence_root: PathBuf,
        #[arg(long)]
        expected_revision: String,
    },
    /// Rehearse stage → archive twice (byte-identical) → private install →
    /// installed doctor and demo, offline with an empty PATH; retain all
    /// evidence in a new directory. Replaces scripts/release/qualify_native.py.
    Qualify {
        /// Binary under qualification; defaults to this executable.
        #[arg(long, value_parser = bounded_absolute_path)]
        binary: Option<PathBuf>,
        /// Built dashboard directory containing index.html.
        #[arg(long, value_parser = bounded_absolute_path)]
        assets: PathBuf,
        /// Repository providing schemas, guards and documents.
        #[arg(long, value_parser = bounded_absolute_path)]
        repository: PathBuf,
        /// New evidence directory; it must not exist.
        #[arg(long, value_parser = bounded_absolute_path)]
        output: PathBuf,
        #[arg(long)]
        source_commit: String,
        #[arg(long)]
        target: String,
    },
    /// Atomically point <releases-root>/current at an installed version
    /// directory and journal the change. Does not restart services.
    Activate {
        #[arg(long, value_parser = bounded_absolute_path)]
        releases_root: PathBuf,
        /// Directory name directly under the releases root.
        #[arg(long)]
        version: String,
    },
    /// Undo the latest switch: re-point current at the version it replaced.
    Rollback {
        #[arg(long, value_parser = bounded_absolute_path)]
        releases_root: PathBuf,
    },
    /// Deterministic `.tar.gz` from an explicit file list (formerly `scripts/release/package.py`).
    SourcePackage(admiralty_qualify::source_package::PackageArgs),
    /// Install a private native archive and exercise the real CLI and dashboard payloads offline.
    QualifyNative(admiralty_qualify::native_qualify::QualifyArgs),
    /// Install integrity-pinned bytes into one new private version directory; no services or activation.
    Install {
        #[arg(long, value_parser = bounded_absolute_path)]
        archive: PathBuf,
        #[arg(long)]
        expected_archive_sha256: String,
        #[arg(long)]
        expected_manifest_sha256: String,
        #[arg(long, value_parser = bounded_absolute_path)]
        destination: PathBuf,
    },
    /// Archive a reviewed native stage; no install, signing, publishing or execution.
    Archive {
        #[arg(long, value_parser = bounded_absolute_path)]
        staged_dir: PathBuf,
        /// Owner-only expected PackageManifest JSON, reviewed independently of the staged tree.
        #[arg(long, value_parser = bounded_absolute_path)]
        manifest: PathBuf,
        /// 64 lowercase hex SHA-256 digits over complete staged MANIFEST.json bytes, including newline.
        #[arg(long)]
        expected_manifest_sha256: String,
        #[arg(long, value_parser = bounded_absolute_path)]
        output: PathBuf,
    },
    Stage {
        #[arg(long, value_parser = bounded_absolute_path)]
        input_root: PathBuf,
        #[arg(long, value_parser = bounded_absolute_path)]
        output: PathBuf,
        /// Private JSON array of {source,expected_sha256,mode}; SHA-256 is raw 64-character lowercase hex.
        #[arg(long, value_parser = bounded_absolute_path)]
        allowlist: PathBuf,
        #[arg(long)]
        version: String,
        #[arg(long)]
        target: String,
        /// Recorded full commit label; this command does not attest checkout/build provenance.
        #[arg(long)]
        source_commit: String,
    },
}

fn read_private_command_input(path: &Path) -> CliResult<Vec<u8>> {
    if !path.is_absolute() || path.as_os_str().len() > 4096 {
        return Err(invalid(
            "new command input requires an absolute bounded path",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
        let mut current = PathBuf::from("/");
        for part in path.components() {
            if let std::path::Component::Normal(name) = part {
                current.push(name);
                if fs::symlink_metadata(&current)?.file_type().is_symlink() {
                    return Err(invalid("command input path must not contain symlinks"));
                }
            } else if matches!(
                part,
                std::path::Component::CurDir | std::path::Component::ParentDir
            ) {
                return Err(invalid("command input path must be normalized"));
            }
        }
        let file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(
                (rustix::fs::OFlags::NOFOLLOW
                    | rustix::fs::OFlags::NONBLOCK
                    | rustix::fs::OFlags::CLOEXEC)
                    .bits() as i32,
            )
            .open(path)?;
        let metadata = file.metadata()?;
        if !metadata.is_file()
            || metadata.nlink() != 1
            || metadata.uid() != rustix::process::geteuid().as_raw()
            || metadata.permissions().mode() & 0o077 != 0
            || metadata.len() > MAX_JSON_BYTES
        {
            return Err(invalid(
                "command input must be an owner-only regular file of at most 1 MiB",
            ));
        }
        let mut bytes = Vec::with_capacity(metadata.len() as usize);
        file.take(MAX_JSON_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_JSON_BYTES {
            return Err(invalid("command input exceeds 1 MiB"));
        }
        Ok(bytes)
    }
    #[cfg(not(unix))]
    {
        Err(invalid(
            "private input custody is unsupported on this platform",
        ))
    }
}

#[derive(Subcommand)]
enum MessageCommand {
    Queue {
        #[arg(long)]
        database: PathBuf,
        /// JSON CoordinationMessage; its scope is checked against existing tasks.
        #[arg(long)]
        file: PathBuf,
        #[command(flatten)]
        source: SourceArgs,
    },
    Inbox {
        #[arg(long)]
        database: PathBuf,
        #[arg(long)]
        recipient: String,
        #[arg(long)]
        include_acked: bool,
    },
    Ack {
        #[arg(long)]
        database: PathBuf,
        #[arg(long)]
        message: String,
        #[arg(long)]
        recipient: String,
        #[arg(long)]
        epoch: String,
        #[command(flatten)]
        source: SourceArgs,
    },
}

#[derive(Subcommand)]
enum ContractCommand {
    Export {
        #[arg(long, default_value = "schemas")]
        directory: PathBuf,
    },
    Check {
        #[arg(long, default_value = "schemas")]
        directory: PathBuf,
    },
}

fn invalid(message: impl Into<String>) -> Box<dyn Error + Send + Sync> {
    io::Error::new(io::ErrorKind::InvalidInput, message.into()).into()
}

fn private_tempdir(prefix: &str) -> io::Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(prefix);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    builder.tempdir()
}

fn read_bounded(path: &Path) -> CliResult<Vec<u8>> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(
            (rustix::fs::OFlags::NONBLOCK | rustix::fs::OFlags::CLOEXEC).bits() as i32,
        );
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() > MAX_JSON_BYTES {
        return Err(invalid(
            "JSON input must be a regular file of at most one MiB",
        ));
    }
    let mut data = Vec::with_capacity(metadata.len() as usize);
    file.take(MAX_JSON_BYTES + 1).read_to_end(&mut data)?;
    if data.len() as u64 > MAX_JSON_BYTES {
        return Err(invalid(
            "JSON input exceeds one MiB; use bounded artifact references",
        ));
    }
    Ok(data)
}

fn read_contract(path: &Path) -> CliResult<TaskContract> {
    let contract: TaskContract = serde_json::from_slice(&read_bounded(path)?)?;
    contract.validate()?;
    Ok(contract)
}

fn explain_file(path: &Path) -> CliResult<diagnostics::OperatorDiagnostic> {
    // Separate from the existing readers so this command cannot block opening
    // a FIFO/device or follow a final-component symlink. No other CLI flow changes.
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(
            (rustix::fs::OFlags::NONBLOCK
                | rustix::fs::OFlags::NOFOLLOW
                | rustix::fs::OFlags::CLOEXEC)
                .bits() as i32,
        );
    }
    #[cfg(not(unix))]
    if fs::symlink_metadata(path)?.file_type().is_symlink() {
        return Err(invalid("recorded diagnostic input must not be a symlink"));
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() > MAX_JSON_BYTES {
        return Err(invalid(
            "recorded diagnostic input must be a regular file of at most one MiB",
        ));
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take(MAX_JSON_BYTES + 1).read_to_end(&mut bytes)?;
    Ok(diagnostics::parse_and_explain(&bytes)?)
}

fn open_existing(path: &Path) -> CliResult<Store> {
    if !path.is_file() {
        return Err(invalid(format!(
            "database does not exist: {}; submit a contract or register a workplan in a new owned database first",
            path.display()
        )));
    }
    Ok(Store::open(path)?)
}

fn print_json(value: Value) -> CliResult<()> {
    let stdout = io::stdout();
    let mut output = stdout.lock();
    serde_json::to_writer_pretty(&mut output, &value)?;
    writeln!(output)?;
    Ok(())
}

fn schema_documents() -> CliResult<Vec<(&'static str, Vec<u8>)>> {
    let schemas = [
        serde_json::to_value(schemars::schema_for!(TaskContract))?,
        serde_json::to_value(schemars::schema_for!(CoordinationMessage))?,
        serde_json::to_value(schemars::schema_for!(DomainEvent))?,
        serde_json::to_value(schemars::schema_for!(DomainEventV2))?,
        serde_json::to_value(schemars::schema_for!(Workplan))?,
        serde_json::to_value(schemars::schema_for!(VerificationReceipt))?,
        serde_json::to_value(schemars::schema_for!(VerificationPolicy))?,
        serde_json::to_value(schemars::schema_for!(InterfaceContract))?,
        serde_json::to_value(schemars::schema_for!(ConfigLayer))?,
        serde_json::to_value(schemars::schema_for!(ConfigPatch))?,
        serde_json::to_value(schemars::schema_for!(ConfigLayerReceipt))?,
        serde_json::to_value(schemars::schema_for!(ProvenanceContribution))?,
        serde_json::to_value(schemars::schema_for!(admiralty_core::views::ViewsSnapshot))?,
        serde_json::to_value(schemars::schema_for!(IntakeBatch))?,
        serde_json::to_value(schemars::schema_for!(SourceProvenance))?,
        serde_json::to_value(schemars::schema_for!(IntakePreview))?,
        serde_json::to_value(schemars::schema_for!(WorkOrderRevision))?,
        serde_json::to_value(schemars::schema_for!(RecordIntakeRequest))?,
        serde_json::to_value(schemars::schema_for!(RecordIntakeReceipt))?,
        serde_json::to_value(schemars::schema_for!(DeliveryRequirement))?,
        serde_json::to_value(schemars::schema_for!(DuplicateQuery))?,
        serde_json::to_value(schemars::schema_for!(DuplicatePage))?,
        serde_json::to_value(schemars::schema_for!(
            admiralty_core::coordination::envelope::CoordinationEnvelopeV2
        ))?,
        serde_json::to_value(schemars::schema_for!(
            admiralty_core::attempt_outcome::TaskAttemptOutcomeLedger
        ))?,
        serde_json::to_value(schemars::schema_for!(
            admiralty_core::attempt_outcome::AttemptOutcomeProjection
        ))?,
        serde_json::to_value(schemars::schema_for!(
            admiralty_core::execution_requirements::ExecutionRequirementsV2
        ))?,
        serde_json::to_value(schemars::schema_for!(
            admiralty_core::execution_requirements::ExecutionRequirementsCapsuleBinding
        ))?,
        serde_json::to_value(schemars::schema_for!(
            admiralty_core::interface_compatibility::TaskInterfaceContractV2
        ))?,
        serde_json::to_value(schemars::schema_for!(
            admiralty_core::harness::HarnessOrderSpec
        ))?,
        serde_json::to_value(schemars::schema_for!(
            admiralty_core::harness::HarnessPlanProposal
        ))?,
        serde_json::to_value(schemars::schema_for!(
            admiralty_core::harness::HarnessOrderRecord
        ))?,
        serde_json::to_value(schemars::schema_for!(
            admiralty_core::harness::HarnessLaneRecord
        ))?,
        serde_json::to_value(schemars::schema_for!(
            admiralty_core::harness::HarnessAttemptRecord
        ))?,
        serde_json::to_value(schemars::schema_for!(
            admiralty_core::harness::HarnessAgentEvent
        ))?,
        serde_json::to_value(schemars::schema_for!(
            admiralty_core::harness::HarnessAttemptVerdict
        ))?,
        serde_json::to_value(schemars::schema_for!(
            admiralty_core::harness::HarnessWorkerHandoff
        ))?,
        serde_json::to_value(schemars::schema_for!(
            admiralty_core::harness::HarnessSummary
        ))?,
        serde_json::to_value(schemars::schema_for!(admiralty_core::hub_feed::FeedLeaf))?,
        serde_json::to_value(schemars::schema_for!(admiralty_core::hub_feed::FeedDelta))?,
        serde_json::to_value(schemars::schema_for!(
            admiralty_core::hub_feed::FeedSnapshot
        ))?,
    ];
    SCHEMA_FILES
        .iter()
        .copied()
        .zip(schemas)
        .map(|(name, schema)| {
            let mut bytes = serde_json::to_vec_pretty(&schema)?;
            bytes.push(b'\n');
            Ok((name, bytes))
        })
        .collect()
}

fn export_schemas(directory: &Path) -> CliResult<()> {
    let documents = schema_documents()?;
    fs::create_dir_all(directory)?;
    for (name, bytes) in documents {
        let mut staging = tempfile::NamedTempFile::new_in(directory)?;
        staging.write_all(&bytes)?;
        staging.as_file().sync_all()?;
        staging.persist(directory.join(name))?;
    }
    Ok(())
}

fn check_schemas(directory: &Path) -> CliResult<()> {
    let generated = tempfile::tempdir()?;
    export_schemas(generated.path())?;
    let mut drift = Vec::new();
    for &name in SCHEMA_FILES {
        match fs::read(directory.join(name)) {
            Ok(actual) if actual == fs::read(generated.path().join(name))? => {}
            _ => drift.push(name),
        }
    }
    if !drift.is_empty() {
        return Err(invalid(format!(
            "contract schema drift or missing files in {}: {}; run contracts export --directory with the intended directory",
            directory.display(),
            drift.join(", ")
        )));
    }
    Ok(())
}

fn demo_contract(project: &str, task: &str, dependencies: Vec<TaskId>) -> CliResult<TaskContract> {
    let contract = TaskContract {
        schema_version: 1,
        project_id: ProjectId::new(project)?,
        root_id: RootId::new(format!("{project}-root"))?,
        task_id: TaskId::new(task)?,
        revision: 1,
        title: format!("Synthetic task {task}"),
        objective: "Demonstrate bounded coordination with explicit scope and uncertainty".into(),
        non_goals: vec!["No provider, publication, or real repository operations".into()],
        owned_paths: vec![format!("demo/{task}.txt")],
        forbidden_paths: vec![".github".into()],
        read_first: vec!["README.md".into()],
        dependencies,
        criteria: vec![AcceptanceCriterion {
            id: "synthetic-check".into(),
            text: "Synthetic result remains a candidate until independently verified".into(),
            check_ids: vec!["offline-check".into()],
        }],
        checks: vec![CheckSpec {
            id: "offline-check".into(),
            program: "admiralty".into(),
            args: vec!["doctor".into()],
            cwd: ".".into(),
            timeout_secs: 10,
        }],
        authority_ref: "demo:synthetic-no-live-authority".into(),
        max_attempts: 1,
        simulated: true,
    };
    contract.validate()?;
    Ok(contract)
}

/// Only records synthetic facts. No process or external effects are involved.
fn seed_demo(store: &Store) -> CliResult<()> {
    let first = demo_contract("example-harbor", "demo-contract", vec![])?;
    let second = demo_contract("example-observatory", "demo-ui", vec![])?;
    let third = demo_contract(
        "example-harbor",
        "demo-consumer",
        vec![first.task_id.clone()],
    )?;
    let owner = PrincipalId::new("demo-worker")?;
    let captain = PrincipalId::new("demo-captain")?;
    let first_attempt = AttemptId::new("demo-contract-attempt")?;
    let second_attempt = AttemptId::new("demo-ui-attempt")?;
    let assignment_id = MessageId::new("demo-assignment")?;
    let first_digest = content_digest(&first)?;
    let first_id = first.task_id.clone();
    let second_id = second.task_id.clone();
    let first_project = first.project_id.clone();
    let events = vec![
        DomainEvent::TaskSubmitted { contract: first },
        DomainEvent::TaskSubmitted { contract: second },
        DomainEvent::TaskSubmitted { contract: third },
        DomainEvent::TaskClaimed {
            task_id: first_id.clone(),
            revision: 1,
            attempt_id: first_attempt.clone(),
            owner: owner.clone(),
        },
        DomainEvent::TaskStarted {
            task_id: first_id.clone(),
            attempt_id: first_attempt,
        },
        DomainEvent::TaskClaimed {
            task_id: second_id.clone(),
            revision: 1,
            attempt_id: second_attempt.clone(),
            owner: PrincipalId::new("demo-ui-worker")?,
        },
        DomainEvent::TaskStarted {
            task_id: second_id.clone(),
            attempt_id: second_attempt.clone(),
        },
        DomainEvent::CandidateSubmitted {
            task_id: second_id,
            attempt_id: second_attempt,
            candidate_ref: "synthetic:demo-candidate-not-verified".into(),
        },
        DomainEvent::MessageQueued {
            message: CoordinationMessage {
                schema_version: 1,
                message_id: assignment_id.clone(),
                project_id: first_project.clone(),
                sender: captain,
                recipient: owner.clone(),
                causation_id: None,
                context_epoch: "demo-epoch-1".into(),
                authority_ref: "demo:synthetic-no-live-authority".into(),
                payload: MessagePayload::TaskAssigned {
                    task_id: first_id.clone(),
                    revision: 1,
                    contract_digest: first_digest,
                },
            },
        },
        DomainEvent::MessageAcknowledged {
            message_id: assignment_id.clone(),
            recipient: owner.clone(),
            context_epoch: "demo-epoch-1".into(),
        },
        DomainEvent::MessageQueued {
            message: CoordinationMessage {
                schema_version: 1,
                message_id: MessageId::new("demo-interface-question")?,
                project_id: first_project,
                sender: owner,
                recipient: PrincipalId::new("demo-interface-owner")?,
                causation_id: Some(assignment_id),
                context_epoch: "demo-epoch-1".into(),
                authority_ref: "demo:synthetic-no-live-authority".into(),
                payload: MessagePayload::Question {
                    task_id: first_id,
                    requirement: "Versioned interface before dependent work".into(),
                    question: "Which pinned interface revision should the consumer use?".into(),
                    options: vec![
                        "Wait for independently verified contract".into(),
                        "Request an explicitly provisional interface".into(),
                    ],
                },
            },
        },
    ];
    for (index, event) in events.into_iter().enumerate() {
        store.append(
            SourceIdentity {
                producer_id: "isolated-demo".into(),
                incarnation: "synthetic-v1".into(),
                sequence: (index + 1).to_string(),
            },
            event,
            Utc::now().to_rfc3339(),
        )?;
    }
    Ok(())
}

/// Subcommands ported from operator scripts keep their documented exit codes
/// (for example 2 for usage, 64/127 for launcher refusals).
fn exit_with(code: i32) {
    if code != 0 {
        use std::io::Write;
        let _ = std::io::stdout().flush();
        let _ = std::io::stderr().flush();
        std::process::exit(code);
    }
}

async fn run(cli: Cli) -> CliResult<()> {
    match cli.command {
        Command::Live(args) => live::run(args).await?,
        Command::BriefJson(args) => brief::run(args)?,
        Command::PreviewInit { state_directory } => {
            print_json(preview::prepare(&state_directory)?)?
        }
        #[cfg(unix)]
        Command::Node(args) => node::run(args)?,
        Command::Demo {
            listen,
            assets,
            snapshot_only,
            harness,
        } => {
            if !listen.ip().is_loopback() {
                return Err(invalid("demo bind must use a loopback address"));
            }
            if let Some(path) = &assets
                && (!path.is_dir() || !path.join("index.html").is_file())
            {
                return Err(invalid(
                    "assets must name a built dashboard directory containing index.html",
                ));
            }
            let directory = private_tempdir("admiralty-isolated-demo-")?;
            let store = Store::open(directory.path().join("demo.sqlite"))?;
            seed_demo(&store)?;
            let harness_demo = if harness {
                Some(harness_cmd::seed_harness_demo(&store)?)
            } else {
                None
            };
            eprintln!(
                "Isolated synthetic demo: no live providers, project authority or acceptance. Temporary state is removed after clean shutdown (SIGINT/SIGTERM)."
            );
            if snapshot_only {
                let mut snapshot_value = serde_json::to_value(store.snapshot()?)?;
                if let Some(harness_value) = harness_demo
                    && let Some(obj) = snapshot_value.as_object_mut()
                {
                    obj.insert("harness".into(), harness_value);
                }
                print_json(snapshot_value)?;
                drop(store);
            } else {
                serve(
                    store,
                    ServerConfig {
                        listen,
                        simulated: true,
                        token: None,
                        assets,
                        legacy: None,
                        models_file: None,
                    },
                )
                .await?;
            }
            // Store ownership and active SSE streams drain before closing the enclosing temporary directory.
            directory.close()?;
        }
        Command::AgentTools(args) => args.run()?,
        Command::OwnerTools(args) => args.run()?,
        Command::Chat { command } => match command {
            ChatCommand::Inbox { directory } => print_json(serde_json::to_value(
                admiralty_server::operator_chat::inbox(&directory)?,
            )?)?,
            ChatCommand::Reply {
                directory,
                message_id,
                text_file,
            } => {
                let mut bytes = Vec::new();
                fs::File::open(text_file)?
                    .take(8193)
                    .read_to_end(&mut bytes)?;
                let text = std::str::from_utf8(&bytes)?;
                print_json(serde_json::to_value(
                    admiralty_server::operator_chat::reply(&directory, &message_id, text)?,
                )?)?;
            }
        },
        Command::Release {
            command:
                ReleaseCommand::Evidence {
                    manifest,
                    evidence_root,
                    expected_revision,
                },
        } => {
            let status = release_evidence::run(&manifest, &evidence_root, &expected_revision);
            if status != 0 {
                std::process::exit(i32::from(status));
            }
        }
        Command::Release {
            command: ReleaseCommand::Rollout(args),
        } => exit_with(rollout::run(args)?),
        Command::Release {
            command: ReleaseCommand::Status { releases_root },
        } => print_json(release_ops::status(&releases_root)?)?,
        Command::Brief(args) => {
            println!("{}", fleet_ops::run_brief(args)?);
        }
        Command::State {
            command: StateCommand::Init { dir },
        } => {
            let token = ops::init_preview_state(&dir)?;
            eprintln!(
                "Dashboard access token file: {} (value not displayed)",
                token.display()
            );
        }
        Command::Doctor => {
            print_json(json!({
                "version": env!("CARGO_PKG_VERSION"), "platform": std::env::consts::OS,
                "architecture": std::env::consts::ARCH,
                "capabilities": {
                    "isolated_offline_demo": true, "durable_single_owner_event_store": true,
                    "task_contract_validation": true, "offline_mailboxes": true,
                    "workplan_import_preview": true,
                    "offline_workplan_revision_registry": true,
                    "protected_capsule_compiler": true, "read_only_http_snapshot_and_replay": true,
                    "sqlite_online_backup": true, "json_schema_export_and_drift_check": true
                },
                "native_execution_qualified": false, "runtime_enabled": false,
                "harness": {
                    "opt_in_available": true,
                    "configured": false,
                    "execution_profiles": ["trusted_local"],
                    "requires_flag": "--harness-config"
                },
                "embedded_dashboard": admiralty_server::embedded::embedded_dashboard().map(|d| json!({
                    "files": d.files, "bytes": d.bytes, "tree_sha256": d.tree_sha256
                })),
                "limits": [
                    "No provider adapter, managed session, scheduling, fleet enrollment or publication is qualified",
                    "Offline database commands require exclusive ownership; stop its server before opening that same database",
                    "Capsule token counts are UTF-8 byte estimates; no measured savings claim",
                    "TypeScript bindings and runtime guards are generated by the repository's contracts scripts"
                ]
            }))?;
        }
        Command::Serve(args) => admiralty_server::daemon::run(args).await?,
        Command::Observe(args) => admiralty_observe::cli::run(args).await?,
        Command::Fleet(args) => exit_with(admiralty_fleetops::run(args)?),
        Command::ScAudit(args) => exit_with(admiralty_audit::run_sc_audit(&args)?),
        Command::ScTick(args) => exit_with(admiralty_audit::run_sc_tick(&args)?),
        Command::QueueHealth(args) => exit_with(admiralty_audit::run_queue_health(&args)?),
        Command::Rollout { command } => exit_with(admiralty_tools::run_rollout(command)?),
        Command::History { command } => exit_with(admiralty_tools::run_history(command)?),
        Command::Opencode { command } => exit_with(admiralty_tools::run_opencode(command)?),
        Command::Explain { file } => {
            eprintln!(
                "Recorded-only diagnostic: no live refresh, execution or acceptance authority."
            );
            let diagnostic = explain_file(&file)?;
            if diagnostic.execution_granted() || diagnostic.acceptance_granted() {
                return Err(invalid(
                    "recorded diagnostic unexpectedly granted authority",
                ));
            }
            print_json(serde_json::to_value(diagnostic)?)?;
        }
        Command::Snapshot { database } => {
            print_json(serde_json::to_value(open_existing(&database)?.snapshot()?)?)?;
        }
        Command::Workplan(args) => workplans::run(args)?,
        Command::Intake(args) => work_order_intake::run(args)?,
        Command::Work { command } => match command {
            WorkCommand::Preview { file, source } => {
                let preview = native_intake::preview_work_order(
                    &read_private_command_input(&file)?,
                    source.identity(),
                )?;
                print_json(native_intake::preview_json(&preview))?;
            }
            WorkCommand::Register {
                database,
                file,
                selected_preview_digest,
                expected_current_revision,
                source,
            } => {
                let preview = native_intake::preview_work_order(
                    &read_private_command_input(&file)?,
                    source.identity(),
                )?;
                native_intake::validate_selection(
                    &preview,
                    &selected_preview_digest,
                    &expected_current_revision,
                )?;
                let store = Store::open(database)?;
                let receipt = native_intake::register_preview(
                    &store,
                    &preview,
                    &selected_preview_digest,
                    &expected_current_revision,
                )?;
                print_json(
                    json!({"recorded_only":true,"kind":"workplan_registration","receipt":receipt,
                    "work_order_created":false,"execution_granted":false,"acceptance_granted":false,"native_execution_qualified":false}),
                )?;
            }
            WorkCommand::Validate { file } => {
                let contract = read_contract(&file)?;
                print_json(
                    json!({"valid": true, "task_id": contract.task_id, "revision": contract.revision, "contract_digest": content_digest(&contract)?, "native_execution_qualified": false}),
                )?;
            }
            WorkCommand::Submit {
                database,
                file,
                source,
            } => {
                let contract = read_contract(&file)?;
                let store = Store::open(database)?;
                let receipt = store.append(
                    source.identity(),
                    DomainEvent::TaskSubmitted { contract },
                    Utc::now().to_rfc3339(),
                )?;
                print_json(
                    json!({"offline": true, "execution_started": false, "receipt": receipt}),
                )?;
            }
        },
        Command::Context {
            database,
            task,
            epoch,
            max_tokens,
        } => {
            let task_id = TaskId::new(task)?;
            let snapshot = open_existing(&database)?.snapshot()?;
            let view = snapshot
                .projection
                .tasks
                .get(&task_id)
                .ok_or_else(|| invalid("task does not exist in this database"))?;
            let capsule =
                compile_task_capsule(&view.contract, &epoch, max_tokens).map_err(invalid)?;
            print_json(serde_json::to_value(capsule)?)?;
        }
        Command::Messages { command } => match command {
            MessageCommand::Queue {
                database,
                file,
                source,
            } => {
                let message: CoordinationMessage = serde_json::from_slice(&read_bounded(&file)?)?;
                message.validate().map_err(invalid)?;
                let receipt = open_existing(&database)?.append(
                    source.identity(),
                    DomainEvent::MessageQueued { message },
                    Utc::now().to_rfc3339(),
                )?;
                print_json(
                    json!({"offline": true, "terminal_delivery": false, "receipt": receipt}),
                )?;
            }
            MessageCommand::Inbox {
                database,
                recipient,
                include_acked,
            } => {
                let recipient = PrincipalId::new(recipient)?;
                let snapshot = open_existing(&database)?.snapshot()?;
                let messages: Vec<_> = snapshot
                    .projection
                    .messages
                    .values()
                    .filter(|message| {
                        message.recipient == recipient
                            && (include_acked
                                || !snapshot
                                    .projection
                                    .acknowledgments
                                    .contains_key(&message.message_id))
                    })
                    .collect();
                print_json(
                    json!({"offline": true, "cursor": snapshot.cursor, "recipient": recipient, "messages": messages}),
                )?;
            }
            MessageCommand::Ack {
                database,
                message,
                recipient,
                epoch,
                source,
            } => {
                let event = DomainEvent::MessageAcknowledged {
                    message_id: MessageId::new(message)?,
                    recipient: PrincipalId::new(recipient)?,
                    context_epoch: epoch,
                };
                let receipt = open_existing(&database)?.append(
                    source.identity(),
                    event,
                    Utc::now().to_rfc3339(),
                )?;
                print_json(
                    json!({"offline": true, "acknowledgment": "application_receipt_only", "receipt": receipt}),
                )?;
            }
        },
        Command::Contracts { command } => match command {
            ContractCommand::Export { directory } => {
                export_schemas(&directory)?;
                print_json(
                    json!({"exported": SCHEMA_FILES, "directory": directory, "typescript_generated": false}),
                )?;
            }
            ContractCommand::Check { directory } => {
                check_schemas(&directory)?;
                print_json(
                    json!({"checked": SCHEMA_FILES, "directory": directory, "drift": false}),
                )?;
            }
        },
        Command::Models { command } => {
            use admiralty_runtime::models::{
                CapacitySnapshot, ModelRegistry, RegistryFile, SelectionRequest,
            };
            match command {
                ModelCommand::List { registry } => {
                    let value = RegistryFile::new(registry)?.read()?;
                    print_json(serde_json::to_value(
                        admiralty_server::models::public_models(value),
                    )?)?;
                }
                ModelCommand::Replace {
                    registry,
                    file,
                    expected_revision,
                } => {
                    let desired: ModelRegistry = serde_json::from_slice(&read_bounded(&file)?)?;
                    desired.validate()?;
                    let saved =
                        RegistryFile::new(registry)?.replace(&expected_revision, desired.models)?;
                    print_json(serde_json::to_value(
                        admiralty_server::models::public_models(saved),
                    )?)?;
                }
                ModelCommand::Select {
                    registry,
                    request,
                    capacity,
                } => {
                    let request: SelectionRequest =
                        serde_json::from_slice(&read_bounded(&request)?)?;
                    let capacity: CapacitySnapshot =
                        serde_json::from_slice(&read_bounded(&capacity)?)?;
                    let value = RegistryFile::new(registry)?
                        .read()?
                        .select(&request, &capacity)?;
                    print_json(serde_json::to_value(value)?)?;
                }
            }
        }
        Command::Backup { database, output } => {
            let snapshot = open_existing(&database)?.backup(&output)?;
            print_json(
                json!({"offline": true, "backup": output, "watermark": snapshot.cursor, "schema_version": snapshot.schema_version}),
            )?;
        }
        Command::Recover(args) => print_json(native_recovery::run(args)?)?,
        Command::Release {
            command: ReleaseCommand::SourcePackage(args),
        } => exit_with(admiralty_qualify::source_package::run_package(args)?),
        Command::Release {
            command: ReleaseCommand::QualifyNative(args),
        } => exit_with(admiralty_qualify::native_qualify::run_qualify(args)?),
        Command::Release {
            command:
                ReleaseCommand::Install {
                    archive,
                    expected_archive_sha256,
                    expected_manifest_sha256,
                    destination,
                },
        } => {
            let receipt = match native_install::install_native_package(
                &archive,
                &expected_archive_sha256,
                &expected_manifest_sha256,
                &destination,
            ) {
                Ok(receipt) => receipt,
                Err(error) => {
                    if let Some(reconciliation) = error.reconciliation() {
                        print_json(
                            json!({"recorded_only":true,"installation_outcome":"unknown","installed_bytes":null,"reconciliation":reconciliation,"execution_granted":false,"acceptance_granted":false,"activated":false}),
                        )?;
                    }
                    return Err(Box::new(error));
                }
            };
            print_json(
                json!({"recorded_only":true,"receipt":receipt,"installed_bytes":true,"execution_granted":false,"acceptance_granted":false,"activated":false}),
            )?;
        }
        Command::Release {
            command:
                ReleaseCommand::Archive {
                    staged_dir,
                    manifest,
                    expected_manifest_sha256,
                    output,
                },
        } => {
            let expected: native_package::PackageManifest =
                serde_json::from_slice(&read_private_command_input(&manifest)?)
                    .map_err(|_| invalid("expected package manifest JSON is invalid"))?;
            let receipt = native_archive::archive_native_package(
                &staged_dir,
                &expected,
                &expected_manifest_sha256,
                &output,
            )?;
            print_json(
                json!({"recorded_only":true,"receipt":receipt,"source_commit_verified":false,
                "installed":false,"signed":false,"published":false,"execution_granted":false,
                "acceptance_granted":false,"native_execution_qualified":false,"activated":false}),
            )?;
        }
        Command::Release {
            command:
                ReleaseCommand::Stage {
                    input_root,
                    output,
                    allowlist,
                    version,
                    target,
                    source_commit,
                },
        } => {
            let inputs: Vec<native_package::PackageInput> =
                serde_json::from_slice(&read_private_command_input(&allowlist)?)?;
            let receipt = native_package::stage_native_package(
                &input_root,
                &output,
                &version,
                &target,
                &source_commit,
                &inputs,
            )?;
            print_json(
                json!({"recorded_only":true,"receipt":receipt,"source_commit_verified":false,
                "execution_granted":false,"acceptance_granted":false,"native_execution_qualified":false,"activated":false}),
            )?;
        }
        Command::Release {
            command:
                ReleaseCommand::Qualify {
                    binary,
                    assets,
                    repository,
                    output,
                    source_commit,
                    target,
                },
        } => {
            let binary = match binary {
                Some(path) => path,
                None => std::env::current_exe()?,
            };
            print_json(release_ops::qualify(&release_ops::QualifyRequest {
                binary: &binary,
                assets: &assets,
                repository: &repository,
                output: &output,
                source_commit: &source_commit,
                target: &target,
            })?)?;
        }
        Command::Release {
            command:
                ReleaseCommand::Activate {
                    releases_root,
                    version,
                },
        } => print_json(serde_json::to_value(release_ops::activate(
            &releases_root,
            &version,
        )?)?)?,
        Command::Release {
            command: ReleaseCommand::Rollback { releases_root },
        } => print_json(serde_json::to_value(release_ops::rollback(
            &releases_root,
        )?)?)?,
        Command::Logs {
            command:
                LogsCommand::Digest {
                    file,
                    budget_tokens,
                    min_level,
                    component,
                },
        } => {
            let digest = ops::digest_logs(
                file.as_deref(),
                usize::try_from(budget_tokens).unwrap_or(usize::MAX),
                min_level.as_deref(),
                &component,
            )?;
            let mut stdout = io::stdout().lock();
            writeln!(stdout, "{digest}")?;
        }
        Command::PreviewState { dir } => {
            let token = ops::init_preview_state(&dir)?;
            print_json(json!({"state_dir":dir,"token_file":token,"token_value_displayed":false}))?;
        }
        Command::Ready {
            listen,
            timeout_seconds,
        } => {
            let result = tokio::task::spawn_blocking(move || {
                ops::wait_ready(listen, std::time::Duration::from_secs(timeout_seconds))
            })
            .await?;
            let ready = result.ready;
            print_json(serde_json::to_value(result)?)?;
            if !ready {
                return Err(invalid(format!("{listen} did not report ready")));
            }
        }
        Command::Check { command } => {
            tokio::task::spawn_blocking(move || check_run::run(command)).await??;
        }
        Command::Provider { command } => {
            tokio::task::spawn_blocking(move || provider_cmd::run(command)).await??;
        }
        Command::Order { command } => {
            tokio::task::spawn_blocking(move || order_cmd::run(command)).await??;
        }
        Command::Harness { command } => {
            tokio::task::spawn_blocking(move || harness_cmd::run_harness(command)).await??;
        }
        Command::Project { command } => {
            tokio::task::spawn_blocking(move || harness_cmd::run_project(command)).await??;
        }
    }
    Ok(())
}

// Keep even short CLI operations independent of the fleet host's CPU count.
#[tokio::main(worker_threads = 2)]
async fn main() -> ExitCode {
    admiralty_telemetry::init_from_env("admiralty");
    match run(Cli::parse()).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("admiralty: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use admiralty_core::SchedulingState;

    #[test]
    fn cli_help_and_zero_sequence_are_side_effect_free() {
        assert!(Cli::try_parse_from(["admiralty", "--help"]).is_err());
        assert!(
            Cli::try_parse_from([
                "admiralty",
                "work",
                "submit",
                "--database",
                "unused",
                "--file",
                "unused",
                "--sequence",
                "0"
            ])
            .is_err()
        );
    }

    #[test]
    fn recovery_help_exposes_only_explicit_local_operations_and_bounded_paths() {
        let help = Cli::try_parse_from(["admiralty", "recover", "--help"])
            .err()
            .expect("help is returned before any file operation")
            .to_string();
        for name in ["backup", "verify", "rehearse", "restart-admission"] {
            assert!(help.contains(name), "missing recovery operation {name}");
        }
        assert!(
            Cli::try_parse_from([
                "admiralty",
                "recover",
                "verify",
                "--backup",
                "relative.sqlite",
                "--receipt",
                "/unused/receipt.json",
                "--objects",
                "/unused/objects",
            ])
            .is_err()
        );
        assert!(
            Cli::try_parse_from([
                "admiralty",
                "recover",
                "restart-admission",
                "--manifest",
                "/unused/manifest.json",
                "--observation",
                "/unused/observed.json",
                "--fence",
                "/unused/fence.json",
                "--externally-verified",
            ])
            .is_err(),
            "a CLI flag cannot grant external authority"
        );
    }

    #[test]
    fn isolated_demo_has_bounded_coordination_and_no_acceptance() -> CliResult<()> {
        let directory = private_tempdir("admiralty-demo-test-")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                directory.path().metadata()?.permissions().mode() & 0o777,
                0o700
            );
        }
        let store = Store::open(directory.path().join("demo.sqlite"))?;
        seed_demo(&store)?;
        let snapshot = store.snapshot()?;
        assert_eq!(snapshot.projection.tasks.len(), 3);
        assert!(
            snapshot
                .projection
                .tasks
                .values()
                .all(|view| view.contract.simulated)
        );
        for state in [
            SchedulingState::Running,
            SchedulingState::AwaitingVerification,
            SchedulingState::Blocked,
        ] {
            assert!(
                snapshot
                    .projection
                    .tasks
                    .values()
                    .any(|view| view.state == state)
            );
        }
        assert_eq!(snapshot.projection.messages.len(), 2);
        assert_eq!(snapshot.projection.acknowledgments.len(), 1);
        assert_eq!(snapshot.cursor.event_seq, "11");
        Ok(())
    }

    #[test]
    fn schema_check_detects_missing_and_modified_files() -> CliResult<()> {
        let directory = tempfile::tempdir()?;
        assert!(check_schemas(directory.path()).is_err());
        export_schemas(directory.path())?;
        check_schemas(directory.path())?;
        fs::write(directory.path().join(SCHEMA_FILES[0]), b"{}")?;
        assert!(check_schemas(directory.path()).is_err());
        Ok(())
    }

    fn public_contract_fixture<T>(fixtures: &Value, name: &str, closed: bool) -> CliResult<()>
    where
        T: serde::de::DeserializeOwned + serde::Serialize,
    {
        let value = fixtures[name].clone();
        let parsed: T = serde_json::from_value(value.clone())?;
        assert_eq!(
            serde_json::to_value(parsed)?,
            value,
            "Rust roundtrip: {name}"
        );
        let mut unknown = value;
        unknown["untrusted_extra"] = true.into();
        assert_eq!(
            serde_json::from_value::<T>(unknown).is_err(),
            closed,
            "preserve actual unknown-field behavior: {name}"
        );
        Ok(())
    }

    #[test]
    fn public_contract_fixtures_roundtrip_actual_rust_types_without_granting_trust() -> CliResult<()>
    {
        let fixtures: Value = serde_json::from_str(include_str!(
            "../../../packages/contracts/fixtures/public-roots.json"
        ))?;
        public_contract_fixture::<Workplan>(&fixtures, "Workplan", true)?;
        public_contract_fixture::<VerificationReceipt>(&fixtures, "VerificationReceipt", true)?;
        public_contract_fixture::<VerificationPolicy>(&fixtures, "VerificationPolicy", true)?;
        public_contract_fixture::<InterfaceContract>(&fixtures, "InterfaceContract", true)?;
        public_contract_fixture::<ConfigLayer>(&fixtures, "ConfigLayer", true)?;
        public_contract_fixture::<ConfigPatch>(&fixtures, "ConfigPatch", true)?;
        public_contract_fixture::<ConfigLayerReceipt>(&fixtures, "ConfigLayerReceipt", false)?;
        public_contract_fixture::<ProvenanceContribution>(
            &fixtures,
            "ProvenanceContribution",
            false,
        )?;
        public_contract_fixture::<IntakeBatch>(&fixtures, "IntakeBatch", true)?;
        public_contract_fixture::<SourceProvenance>(&fixtures, "SourceProvenance", true)?;
        public_contract_fixture::<IntakePreview>(&fixtures, "IntakePreview", true)?;
        public_contract_fixture::<WorkOrderRevision>(&fixtures, "WorkOrderRevision", true)?;
        public_contract_fixture::<RecordIntakeRequest>(&fixtures, "RecordIntakeRequest", true)?;
        public_contract_fixture::<RecordIntakeReceipt>(&fixtures, "RecordIntakeReceipt", true)?;
        public_contract_fixture::<DeliveryRequirement>(&fixtures, "DeliveryRequirement", true)?;
        public_contract_fixture::<DuplicateQuery>(&fixtures, "DuplicateQuery", true)?;
        public_contract_fixture::<DuplicatePage>(&fixtures, "DuplicatePage", true)?;
        public_contract_fixture::<admiralty_core::coordination::envelope::CoordinationEnvelopeV2>(
            &fixtures,
            "CoordinationEnvelopeV2",
            true,
        )?;
        public_contract_fixture::<admiralty_core::attempt_outcome::TaskAttemptOutcomeLedger>(
            &fixtures,
            "TaskAttemptOutcomeLedger",
            true,
        )?;
        public_contract_fixture::<admiralty_core::attempt_outcome::AttemptOutcomeProjection>(
            &fixtures,
            "AttemptOutcomeProjection",
            true,
        )?;
        public_contract_fixture::<admiralty_core::execution_requirements::ExecutionRequirementsV2>(
            &fixtures,
            "ExecutionRequirementsV2",
            true,
        )?;
        public_contract_fixture::<
            admiralty_core::execution_requirements::ExecutionRequirementsCapsuleBinding,
        >(&fixtures, "ExecutionRequirementsCapsuleBinding", true)?;
        public_contract_fixture::<admiralty_core::interface_compatibility::TaskInterfaceContractV2>(
            &fixtures,
            "TaskInterfaceContractV2",
            true,
        )?;
        public_contract_fixture::<admiralty_core::harness::HarnessOrderSpec>(
            &fixtures,
            "HarnessOrderSpec",
            true,
        )?;
        public_contract_fixture::<admiralty_core::harness::HarnessPlanProposal>(
            &fixtures,
            "HarnessPlanProposal",
            true,
        )?;
        public_contract_fixture::<admiralty_core::harness::HarnessOrderRecord>(
            &fixtures,
            "HarnessOrderRecord",
            true,
        )?;
        public_contract_fixture::<admiralty_core::harness::HarnessLaneRecord>(
            &fixtures,
            "HarnessLaneRecord",
            true,
        )?;
        public_contract_fixture::<admiralty_core::harness::HarnessAttemptRecord>(
            &fixtures,
            "HarnessAttemptRecord",
            true,
        )?;
        public_contract_fixture::<admiralty_core::harness::HarnessAgentEvent>(
            &fixtures,
            "HarnessAgentEvent",
            true,
        )?;
        public_contract_fixture::<admiralty_core::harness::HarnessAttemptVerdict>(
            &fixtures,
            "HarnessAttemptVerdict",
            true,
        )?;
        public_contract_fixture::<admiralty_core::harness::HarnessWorkerHandoff>(
            &fixtures,
            "HarnessWorkerHandoff",
            true,
        )?;
        public_contract_fixture::<admiralty_core::harness::HarnessSummary>(
            &fixtures,
            "HarnessSummary",
            true,
        )?;
        admiralty_core::coordination::envelope::CoordinationEnvelopeV2::parse(
            &serde_json::to_vec(&fixtures["CoordinationEnvelopeV2"])?,
        )?;
        // Exercise existing bounded parsers as well as serde; these pure
        // parsers do not authenticate a verifier or execute any task/check.
        admiralty_core::workplans::preview_workplan(&serde_json::to_vec(&fixtures["Workplan"])?)?;
        admiralty_core::verification::parse_receipt(&serde_json::to_vec(
            &fixtures["VerificationReceipt"],
        )?)?;
        admiralty_core::config::parse_layer(&serde_json::to_vec(&fixtures["ConfigLayer"])?)?;
        assert_eq!(
            fixtures["VerificationReceipt"]["producer"],
            "provider_claim"
        );
        assert!(fixtures["VerificationReceipt"]["checks"][0]["exit_code"].is_null());
        Ok(())
    }

    #[test]
    fn public_attempt_execution_interface_fixtures_require_domain_checks() -> CliResult<()> {
        use admiralty_core::{
            attempt_outcome::{
                AttemptOutcomeProjection, TaskAttemptOutcomeLedger, TaskSchedulingDimension,
            },
            execution_requirements::{
                ExecutionRequirementsCapsuleBinding, ExecutionRequirementsV2,
            },
            interface_compatibility::{ConsumerCompatibilityPolicy, TaskInterfaceContractV2},
        };
        let fixtures: Value = serde_json::from_str(include_str!(
            "../../../packages/contracts/fixtures/public-roots.json"
        ))?;
        let contract: TaskContract =
            serde_json::from_value(fixtures["Workplan"]["tasks"][0].clone())?;
        let ledger: TaskAttemptOutcomeLedger =
            serde_json::from_value(fixtures["TaskAttemptOutcomeLedger"].clone())?;
        ledger.validate()?;
        assert_eq!(ledger.current_contract_digest, content_digest(&contract)?);
        let projection: AttemptOutcomeProjection =
            serde_json::from_value(fixtures["AttemptOutcomeProjection"].clone())?;
        for ledger in projection.task_ledgers.values() {
            ledger.validate()?;
        }
        let requirements: ExecutionRequirementsV2 =
            serde_json::from_value(fixtures["ExecutionRequirementsV2"].clone())?;
        requirements.validate_against_contract(&contract)?;
        let binding: ExecutionRequirementsCapsuleBinding =
            serde_json::from_value(fixtures["ExecutionRequirementsCapsuleBinding"].clone())?;
        assert_eq!(binding, requirements.compile_capsule_binding(&contract)?);
        let interface: TaskInterfaceContractV2 =
            serde_json::from_value(fixtures["TaskInterfaceContractV2"].clone())?;
        interface.validate()?;

        // These are deserializable claims. Only domain checks/joined bindings
        // reject them; structural guards cannot confer execution or acceptance.
        let mut invalid = ledger;
        invalid.scheduling = TaskSchedulingDimension::Running;
        invalid.active_attempt_id = None;
        assert!(invalid.validate().is_err());
        let mut invalid = projection;
        invalid
            .task_ledgers
            .values_mut()
            .next()
            .expect("fixture ledger")
            .scheduling = TaskSchedulingDimension::Running;
        assert!(
            invalid
                .task_ledgers
                .values()
                .next()
                .expect("fixture ledger")
                .validate()
                .is_err()
        );
        let mut invalid = requirements.clone();
        invalid.deadline_utc = "2026-02-30T00:00:00Z".into();
        assert!(invalid.validate().is_err());
        let mut invalid = binding;
        invalid.requirements_digest = format!("sha256:{}", "b".repeat(64));
        assert_ne!(invalid, requirements.compile_capsule_binding(&contract)?);
        let mut invalid = interface;
        invalid.compatibility_policy = ConsumerCompatibilityPolicy::ExactProducerRevision {
            required_producer_revision: 2,
        };
        assert!(invalid.validate().is_err());

        let cases: Vec<Value> = serde_json::from_str(include_str!(
            "../../../packages/contracts/fixtures/decimal-u64.json"
        ))?;
        for case in cases {
            let value = case["value"].clone();
            let accepted = case["accepted"].as_bool().expect("fixture boolean");
            let mut execution = fixtures["ExecutionRequirementsV2"].clone();
            execution["runner"]["budget_requirement"]["amount"] = value.clone();
            let result = serde_json::from_value::<ExecutionRequirementsV2>(execution);
            assert_eq!(result.is_ok(), accepted, "execution budget wire: {value}");
            if let Ok(parsed) = result {
                assert_eq!(
                    serde_json::to_value(parsed)?["runner"]["budget_requirement"]["amount"],
                    value
                );
            }
            for superseded in [false, true] {
                let mut interface = fixtures["TaskInterfaceContractV2"].clone();
                if superseded {
                    interface["status"] =
                        json!({"state":"superseded", "superseded_by_interface_revision":value});
                } else {
                    interface["interface_revision"] = value.clone();
                }
                let result = serde_json::from_value::<TaskInterfaceContractV2>(interface);
                assert_eq!(result.is_ok(), accepted, "interface revision wire: {value}");
                if let Ok(parsed) = result {
                    let roundtrip = serde_json::to_value(parsed)?;
                    assert_eq!(
                        if superseded {
                            &roundtrip["status"]["superseded_by_interface_revision"]
                        } else {
                            &roundtrip["interface_revision"]
                        },
                        &value
                    );
                }
            }
        }
        Ok(())
    }

    #[test]
    fn public_intake_fixtures_bind_actual_source_without_issuing_authority() -> CliResult<()> {
        use admiralty_core::intake::{AuthorizedIntakeScope, IntakePolicy, SourcePayload};
        let fixtures: Value = serde_json::from_str(include_str!(
            "../../../packages/contracts/fixtures/public-roots.json"
        ))?;
        let request = admiralty_core::intake::parse_record_request(&serde_json::to_vec(
            &fixtures["RecordIntakeRequest"],
        )?)?;
        let policy = IntakePolicy::default();
        request.validate_with_policy(&policy)?;
        let preview: IntakePreview = serde_json::from_value(fixtures["IntakePreview"].clone())?;
        // Synthetic, independently constructed test context. Decoding a public
        // ScopeSnapshot is never how production obtains this trusted input.
        let scope = AuthorizedIntakeScope {
            principal: PrincipalId::new("authenticated-operator")?,
            project_id: Some(ProjectId::new("project")?),
            root_id: Some(RootId::new("root")?),
            authority_ref: "scope:intake".into(),
            authority_generation: 9_007_199_254_740_993,
        };
        let SourcePayload::InlineUtf8 { text } = &request.work_order.source_payload else {
            return Err(invalid("expected explicit inline fixture source"));
        };
        preview.verify_source(text.as_bytes(), &scope, &policy)?;
        let receipt: RecordIntakeReceipt =
            serde_json::from_value(fixtures["RecordIntakeReceipt"].clone())?;
        receipt.validate()?;
        assert_eq!(receipt.request_digest, content_digest(&request)?);
        assert_eq!(receipt.preview_manifest_digest, preview.manifest_digest);
        assert_eq!(receipt.task_bindings[0], request.selected_tasks[0].binding);
        let query: DuplicateQuery = serde_json::from_value(fixtures["DuplicateQuery"].clone())?;
        let page: DuplicatePage = serde_json::from_value(fixtures["DuplicatePage"].clone())?;
        page.validate_for(&query)?;

        let mut changed = request.clone();
        changed.policy_digest = format!("sha256:{}", "b".repeat(64));
        assert!(changed.validate_with_policy(&policy).is_err());
        let mut changed = preview.clone();
        changed.format = admiralty_core::intake::IntakeFormat::PlainText;
        assert!(
            changed
                .verify_source(text.as_bytes(), &scope, &policy)
                .is_err()
        );
        for field in ["authenticated", "execution_qualified", "acceptance_granted"] {
            let mut claim = fixtures["RecordIntakeRequest"].clone();
            claim[field] = true.into();
            assert!(serde_json::from_value::<RecordIntakeRequest>(claim).is_err());
        }
        Ok(())
    }

    #[test]
    fn public_intake_generation_matches_shared_positive_decimal_wire_cases() -> CliResult<()> {
        let fixtures: Value = serde_json::from_str(include_str!(
            "../../../packages/contracts/fixtures/public-roots.json"
        ))?;
        let cases: Vec<Value> = serde_json::from_str(include_str!(
            "../../../packages/contracts/fixtures/decimal-u64.json"
        ))?;
        for case in cases {
            let value = case["value"].clone();
            let accepted =
                case["accepted"].as_bool().expect("fixture boolean") && value != json!("0");
            let mut record = fixtures["RecordIntakeRequest"].clone();
            record["authority_generation"] = value.clone();
            record["work_order"]["scope"]["authority_generation"] = value.clone();
            let result = serde_json::from_value::<RecordIntakeRequest>(record);
            assert_eq!(result.is_ok(), accepted, "positive decimal: {value}");
            if let Ok(parsed) = result {
                assert_eq!(serde_json::to_value(parsed)?["authority_generation"], value);
            }
            let mut preview = fixtures["IntakePreview"].clone();
            preview["authorized_scope"]["authority_generation"] = value.clone();
            assert_eq!(
                serde_json::from_value::<IntakePreview>(preview).is_ok(),
                accepted,
                "nested positive decimal: {value}"
            );
        }
        Ok(())
    }

    #[test]
    fn shared_decimal_counter_fixtures_match_exact_rust_wire_range() -> CliResult<()> {
        use admiralty_core::interfaces::DecimalU64;
        let cases: Vec<Value> = serde_json::from_str(include_str!(
            "../../../packages/contracts/fixtures/decimal-u64.json"
        ))?;
        for case in cases {
            let value = case["value"].clone();
            let parsed = serde_json::from_value::<DecimalU64>(value.clone());
            assert_eq!(
                parsed.is_ok(),
                case["accepted"].as_bool().expect("fixture boolean"),
                "counter: {value}"
            );
            if let Ok(parsed) = parsed {
                assert_eq!(serde_json::to_value(parsed)?, value, "no counter rounding");
            }
        }
        let omitted: ConfigPatch = serde_json::from_value(json!({}))?;
        let explicit_nulls: ConfigPatch =
            serde_json::from_value(json!({"listen":null,"max_agents":null,
            "max_context_tokens":null,"nodes":null,"models":null,"denied_paths":null}))?;
        assert_eq!(omitted, explicit_nulls, "preserve optional serde behavior");
        Ok(())
    }

    #[test]
    fn invalid_task_and_oversized_inputs_fail_before_store_creation() -> CliResult<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("task.json");
        let mut contract = demo_contract("arbitrary-project", "bounded-task", vec![])?;
        contract.owned_paths = vec!["../foreign".into()];
        fs::write(&path, serde_json::to_vec(&contract)?)?;
        assert!(read_contract(&path).is_err());
        fs::write(&path, vec![b' '; MAX_JSON_BYTES as usize + 1])?;
        assert!(read_bounded(&path).is_err());
        assert!(!directory.path().join("store.sqlite").exists());
        Ok(())
    }

    #[test]
    fn missing_snapshot_database_is_not_created() -> CliResult<()> {
        let directory = tempfile::tempdir()?;
        let database = directory.path().join("missing.sqlite");
        assert!(open_existing(&database).is_err());
        assert!(!database.exists());
        Ok(())
    }
    fn diagnostic_fixture() -> Value {
        json!({"schema_version":1,"status":{
            "project_id":"recorded-project","root_id":"recorded-root","task_id":"recorded-task",
            "contract_revision":1,"contract_digest":format!("sha256:{}","a".repeat(64)),"authority_ref":"grant:recorded-task",
            "attempt_id":"attempt-one","owner":"recorded-owner","producer_id":"recorded-producer","producer_incarnation":"boot-one",
            "source_sequence":"9007199254740993","source_revision":"rev-1","source_tick":"10","state":"tool_wait",
            "ownership":"known","provider_liveness":"live","evidence_presence":"unknown","evidence_provenance":"unknown",
            "native_execution_qualified":false,"candidate_head":null,"receipt_digest":null},
            "policy":{"explicit_now":"10","stale_after":"5","previous_source":null}})
    }
    #[test]
    fn explain_command_reads_only_bounded_recorded_json_and_preserves_counters() -> CliResult<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("recorded.json");
        let bytes = serde_json::to_vec(&diagnostic_fixture())?;
        fs::write(&path, &bytes)?;
        let cli = Cli::try_parse_from([
            "admiralty",
            "explain",
            "--file",
            path.to_str()
                .ok_or_else(|| invalid("fixture path is UTF-8"))?,
        ])?;
        assert!(matches!(cli.command, Command::Explain { .. }));
        let result = explain_file(&path)?;
        let output = serde_json::to_value(result)?;
        assert_eq!(output["recorded_only"], true);
        assert_eq!(output["read_only"], true);
        assert_eq!(output["execution_granted"], false);
        assert_eq!(output["acceptance_granted"], false);
        assert_eq!(output["source"]["sequence"], "9007199254740993");
        assert_eq!(fs::read(&path)?, bytes);
        assert_eq!(fs::read_dir(directory.path())?.count(), 1);
        fs::write(&path, vec![b' '; MAX_JSON_BYTES as usize + 1])?;
        assert!(explain_file(&path).is_err());
        assert!(explain_file(directory.path()).is_err());
        Ok(())
    }
    #[cfg(unix)]
    #[test]
    fn explain_refuses_symlinks_and_special_files_before_reading() -> CliResult<()> {
        use std::os::unix::{fs::symlink, net::UnixListener};
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("recorded.json");
        fs::write(&path, serde_json::to_vec(&diagnostic_fixture())?)?;
        let link = directory.path().join("alias.json");
        symlink(&path, &link)?;
        assert!(explain_file(&link).is_err());
        let socket = directory.path().join("socket");
        let _listener = UnixListener::bind(&socket)?;
        assert!(explain_file(&socket).is_err());
        Ok(())
    }
}
