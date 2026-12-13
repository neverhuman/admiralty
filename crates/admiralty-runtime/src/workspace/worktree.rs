//! Linked git worktree manager for parallel, isolated autonomous agent lanes.
//!
//! Enforces invariants I1 (serialized common-dir writes, unique lane paths &
//! branches), I6 (never deletes dirty/unmerged/occupied work; plain `git
//! worktree remove` without `--force`; quarantine on doubt), and I11 (never
//! modifies the owner's primary checkout).

use admiralty_core::{ProjectId, harness::HarnessLaneKind};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeSet, HashMap},
    fs::{self, OpenOptions},
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};
use thiserror::Error;

const TRUSTED_GIT_PATHS: &[&str] = &[
    "/usr/bin/git",
    "/bin/git",
    "/usr/local/bin/git",
    "/opt/homebrew/bin/git",
];
const MAX_GIT_OUTPUT_BYTES: usize = 8 * 1024 * 1024;
const DEFAULT_MIN_FREE_DISK_BYTES: u64 = 50 * 1024 * 1024 * 1024;
const DEFAULT_MAX_ACTIVE_LANES: u16 = 8;
const DEFAULT_GIT_TIMEOUT_SECS: u64 = 60;

#[derive(Debug, Error)]
pub enum WorktreeError {
    #[error("trusted git executable not found")]
    GitNotFound,
    #[error("invalid worktree argument: {0}")]
    Invalid(String),
    #[error("symlink refused in worktree path: {0}")]
    SymlinkRefused(PathBuf),
    #[error("lane path already exists: {0}")]
    LaneExists(PathBuf),
    #[error("insufficient free disk space ({available} bytes < {required} bytes)")]
    InsufficientDisk { available: u64, required: u64 },
    #[error("active lane cap reached for project ({active}/{max})")]
    LaneCapReached { active: usize, max: u16 },
    #[error("git command failed ({args}): {detail}")]
    GitFailed { args: String, detail: String },
    #[error("git command timed out after {secs}s ({args})")]
    GitTimeout { args: String, secs: u64 },
    #[error("compare-and-swap ref update rejected for {ref_name}")]
    CasRefConflict { ref_name: String },
    #[error("worktree I/O error: {0}")]
    Io(#[from] io::Error),
}

#[derive(Clone, Debug)]
pub struct WorktreeConfig {
    pub min_free_disk_bytes: u64,
    pub max_active_lanes_per_project: u16,
    pub git_timeout: Duration,
}

impl Default for WorktreeConfig {
    fn default() -> Self {
        Self {
            min_free_disk_bytes: DEFAULT_MIN_FREE_DISK_BYTES,
            max_active_lanes_per_project: DEFAULT_MAX_ACTIVE_LANES,
            git_timeout: Duration::from_secs(DEFAULT_GIT_TIMEOUT_SECS),
        }
    }
}

#[derive(Clone, Debug)]
pub struct LaneRequest {
    pub project_id: ProjectId,
    pub repo_path: PathBuf,
    pub worktree_root: Option<PathBuf>,
    pub order_id: String,
    pub task_key: String,
    pub attempt: u32,
    pub base_commit: String,
}

#[derive(Clone, Debug)]
pub struct DetachedRequest {
    pub project_id: ProjectId,
    pub repo_path: PathBuf,
    pub worktree_root: Option<PathBuf>,
    pub order_id: String,
    pub kind: HarnessLaneKind,
    pub slot_name: String,
    pub commit: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagedLane {
    pub project_id: ProjectId,
    pub repo_path: PathBuf,
    pub worktree_path: PathBuf,
    pub branch: Option<String>,
    pub base_commit: String,
    pub kind: HarnessLaneKind,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotResult {
    pub head_commit: String,
    pub tree_oid: String,
    pub committed_snapshot: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangedPath {
    pub status: String,
    pub path: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RebaseOutcome {
    Rebased { commit: String, tree: String },
    Conflict { paths: Vec<String> },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RetireOutcome {
    Retired,
    Quarantined { reason: String },
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReconcileReport {
    pub missing_on_disk: Vec<PathBuf>,
    pub untracked_on_disk: Vec<PathBuf>,
    pub registered_ok: Vec<PathBuf>,
}

/// Canonical integration branch name for a work order.
pub fn integration_branch_name(order_id: &str) -> String {
    format!("adm/wo-{order_id}/int")
}

/// Canonical task attempt branch name.
pub fn task_branch_name(order_id: &str, task_key: &str, attempt: u32) -> String {
    format!("adm/wo-{order_id}/t/{task_key}/a{attempt}")
}

/// Canonical superseding pull-request branch name (never force-pushed).
pub fn pr_branch_name(order_id: &str, ordinal: u32) -> String {
    format!("adm/wo-{order_id}/pr-{ordinal}")
}

/// Thread-safe linked git worktree manager with per-repository common-dir locking.
#[derive(Clone, Debug)]
pub struct WorktreeManager {
    git_bin: PathBuf,
    config: WorktreeConfig,
    repo_locks: Arc<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>>,
}

impl WorktreeManager {
    pub fn new(config: WorktreeConfig) -> Result<Self, WorktreeError> {
        let git_bin = find_trusted_git()?;
        Ok(Self {
            git_bin,
            config,
            repo_locks: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    pub fn config(&self) -> &WorktreeConfig {
        &self.config
    }

    fn repo_lock(&self, repo_path: &Path) -> Result<Arc<Mutex<()>>, WorktreeError> {
        let key = fs::canonicalize(repo_path).unwrap_or_else(|_| repo_path.to_path_buf());
        let mut map = self
            .repo_locks
            .lock()
            .map_err(|_| WorktreeError::Invalid("worktree repo lock poisoned".into()))?;
        Ok(Arc::clone(
            map.entry(key).or_insert_with(|| Arc::new(Mutex::new(()))),
        ))
    }

    /// Creates a new isolated worker lane on branch `adm/wo-<order>/t/<key>/a<attempt>`.
    pub fn create_worker(&self, req: &LaneRequest) -> Result<ManagedLane, WorktreeError> {
        validate_slug(&req.order_id, "order_id")?;
        validate_slug(&req.task_key, "task_key")?;
        if req.attempt == 0 {
            return Err(WorktreeError::Invalid("attempt must be >= 1".into()));
        }
        validate_repo_path(&req.repo_path)?;
        let root = resolve_worktree_root(&req.repo_path, req.worktree_root.as_deref())?;
        let branch = task_branch_name(&req.order_id, &req.task_key, req.attempt);
        let lane_dir = root
            .join(format!("wo-{}", req.order_id))
            .join(format!("t-{}-a{}", req.task_key, req.attempt));

        let repo_lock = self.repo_lock(&req.repo_path)?;
        let _guard = repo_lock
            .lock()
            .map_err(|_| WorktreeError::Invalid("repo mutex poisoned".into()))?;

        self.check_ref_format(&req.repo_path, &branch)?;
        let base_oid = self.resolve_commit(&req.repo_path, &req.base_commit)?;
        ensure_no_symlinks_under(&req.repo_path, &root)?;
        self.check_disk_free(&req.repo_path, &root)?;
        self.check_lane_cap(&req.repo_path, &root)?;
        self.ensure_info_exclude(&req.repo_path)?;

        let order_dir = root.join(format!("wo-{}", req.order_id));
        create_dir_no_symlink(&order_dir)?;
        if lane_dir.symlink_metadata().is_ok() {
            return Err(WorktreeError::LaneExists(lane_dir));
        }

        let lane_str = lane_dir
            .to_str()
            .ok_or_else(|| WorktreeError::Invalid("non-UTF8 lane path".into()))?;
        self.run_git(
            &req.repo_path,
            &["worktree", "add", "-b", &branch, lane_str, &base_oid],
        )?;

        Ok(ManagedLane {
            project_id: req.project_id.clone(),
            repo_path: req.repo_path.clone(),
            worktree_path: lane_dir,
            branch: Some(branch),
            base_commit: base_oid,
            kind: HarnessLaneKind::Task,
        })
    }

    /// Creates a detached worktree lane (for `plan` or `verify-<slot>`).
    pub fn create_detached(&self, req: &DetachedRequest) -> Result<ManagedLane, WorktreeError> {
        validate_slug(&req.order_id, "order_id")?;
        validate_slug(&req.slot_name, "slot_name")?;
        validate_repo_path(&req.repo_path)?;
        let root = resolve_worktree_root(&req.repo_path, req.worktree_root.as_deref())?;
        let dir_name = match req.kind {
            HarnessLaneKind::Plan => {
                if req.slot_name == "plan" {
                    "plan".to_owned()
                } else {
                    format!("plan-{}", req.slot_name)
                }
            }
            HarnessLaneKind::Verify => format!("verify-{}", req.slot_name),
            _ => req.slot_name.clone(),
        };
        let lane_dir = root.join(format!("wo-{}", req.order_id)).join(dir_name);

        let repo_lock = self.repo_lock(&req.repo_path)?;
        let _guard = repo_lock
            .lock()
            .map_err(|_| WorktreeError::Invalid("repo mutex poisoned".into()))?;

        let commit_oid = self.resolve_commit(&req.repo_path, &req.commit)?;
        ensure_no_symlinks_under(&req.repo_path, &root)?;
        self.check_disk_free(&req.repo_path, &root)?;
        self.check_lane_cap(&req.repo_path, &root)?;
        self.ensure_info_exclude(&req.repo_path)?;

        let order_dir = root.join(format!("wo-{}", req.order_id));
        create_dir_no_symlink(&order_dir)?;
        if lane_dir.symlink_metadata().is_ok() {
            return Err(WorktreeError::LaneExists(lane_dir));
        }

        let lane_str = lane_dir
            .to_str()
            .ok_or_else(|| WorktreeError::Invalid("non-UTF8 lane path".into()))?;
        self.run_git(
            &req.repo_path,
            &["worktree", "add", "--detach", lane_str, &commit_oid],
        )?;

        Ok(ManagedLane {
            project_id: req.project_id.clone(),
            repo_path: req.repo_path.clone(),
            worktree_path: lane_dir,
            branch: None,
            base_commit: commit_oid,
            kind: req.kind,
        })
    }

    /// Creates or resolves `refs/heads/adm/wo-<order>/int` at `base_commit` without touching the main checkout.
    pub fn ensure_integration_branch(
        &self,
        repo_path: &Path,
        order_id: &str,
        base_commit: &str,
    ) -> Result<(String, String), WorktreeError> {
        validate_slug(order_id, "order_id")?;
        validate_repo_path(repo_path)?;
        let branch = integration_branch_name(order_id);
        let ref_name = format!("refs/heads/{branch}");

        let repo_lock = self.repo_lock(repo_path)?;
        let _guard = repo_lock
            .lock()
            .map_err(|_| WorktreeError::Invalid("repo mutex poisoned".into()))?;

        self.check_ref_format(repo_path, &branch)?;
        let base_oid = self.resolve_commit(repo_path, base_commit)?;
        if let Ok(existing) = self.run_git(repo_path, &["rev-parse", "--verify", &ref_name]) {
            return Ok((branch, existing.trim().to_owned()));
        }
        self.run_git(
            repo_path,
            &[
                "update-ref",
                &ref_name,
                &base_oid,
                "0000000000000000000000000000000000000000",
            ],
        )?;
        Ok((branch, base_oid))
    }

    /// Snapshots any uncommitted changes in a lane into a commit with `Agent-*` trailers.
    /// Runs inside the lane worktree only (does NOT acquire the common-dir repo lock).
    pub fn snapshot(
        &self,
        lane: &ManagedLane,
        message: &str,
        trailers: &[(String, String)],
        snapshot_exclude: &[String],
    ) -> Result<SnapshotResult, WorktreeError> {
        let status_bytes = self.run_git_raw(
            &lane.worktree_path,
            &["status", "--porcelain=v1", "-z", "-uall"],
        )?;
        let mut committed = false;
        let paths_to_stage = filter_porcelain_paths(&status_bytes, snapshot_exclude);
        if !paths_to_stage.is_empty() {
            // Stage explicitly enumerated paths in bounded batches so `snapshot_exclude`
            // entries matching `.gitignore`d directories never fail `git add :(exclude)`.
            for chunk in paths_to_stage.chunks(256) {
                let mut add_args: Vec<&str> = Vec::with_capacity(chunk.len() + 3);
                add_args.push("add");
                add_args.push("-A");
                add_args.push("--");
                for path in chunk {
                    add_args.push(path.as_str());
                }
                self.run_git(&lane.worktree_path, &add_args)?;
            }

            // Only commit if something is actually staged after excludes.
            let staged = self.run_git(
                &lane.worktree_path,
                &["diff", "--cached", "--name-only", "-z"],
            )?;
            if !staged.is_empty() {
                let mut full_msg = message.trim().to_owned();
                if full_msg.is_empty() {
                    full_msg = "harness: snapshot of uncommitted work".to_owned();
                }
                if !trailers.is_empty() {
                    full_msg.push_str("\n\n");
                    for (key, value) in trailers {
                        full_msg.push_str(&format!("{key}: {value}\n"));
                    }
                }
                self.run_git(
                    &lane.worktree_path,
                    &[
                        "-c",
                        "core.hooksPath=/dev/null",
                        "-c",
                        "user.name=Admiralty Harness",
                        "-c",
                        "user.email=harness@admiralty.local",
                        "commit",
                        "--no-gpg-sign",
                        "-m",
                        &full_msg,
                    ],
                )?;
                committed = true;
            }
        }
        let head_commit = self
            .run_git(&lane.worktree_path, &["rev-parse", "HEAD"])?
            .trim()
            .to_owned();
        let tree_oid = self
            .run_git(&lane.worktree_path, &["rev-parse", "HEAD^{tree}"])?
            .trim()
            .to_owned();
        Ok(SnapshotResult {
            head_commit,
            tree_oid,
            committed_snapshot: committed,
        })
    }

    /// Computes exact changed paths (`git diff --name-status -z --no-renames <base> <head>`).
    pub fn changed_paths(
        &self,
        lane: &ManagedLane,
        base: &str,
        head: &str,
    ) -> Result<Vec<ChangedPath>, WorktreeError> {
        let raw = self.run_git_raw(
            &lane.worktree_path,
            &["diff", "--name-status", "-z", "--no-renames", base, head],
        )?;
        let mut parts = raw.split(|&b| b == 0).filter(|slice| !slice.is_empty());
        let mut out = Vec::new();
        while let Some(status_bytes) = parts.next() {
            let Some(path_bytes) = parts.next() else {
                return Err(WorktreeError::Invalid(
                    "malformed git diff --name-status -z output".into(),
                ));
            };
            out.push(ChangedPath {
                status: String::from_utf8_lossy(status_bytes).into_owned(),
                path: String::from_utf8_lossy(path_bytes).into_owned(),
            });
        }
        Ok(out)
    }

    /// Replays `base..tip` onto `onto` inside a detached verify worktree.
    /// On conflict, aborts the rebase cleanly and returns [`RebaseOutcome::Conflict`].
    pub fn rebase_onto(
        &self,
        verify_lane: &ManagedLane,
        onto: &str,
        base: &str,
        tip: &str,
    ) -> Result<RebaseOutcome, WorktreeError> {
        // Ensure clean detached checkout at tip before rebasing.
        self.run_git(&verify_lane.worktree_path, &["checkout", "--detach", tip])?;
        self.run_git(&verify_lane.worktree_path, &["clean", "-fd"])?;

        let rebase_res = self.run_git(
            &verify_lane.worktree_path,
            &[
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "user.name=Admiralty Harness",
                "-c",
                "user.email=harness@admiralty.local",
                "rebase",
                "--onto",
                onto,
                base,
            ],
        );

        match rebase_res {
            Ok(_) => {
                let commit = self
                    .run_git(&verify_lane.worktree_path, &["rev-parse", "HEAD"])?
                    .trim()
                    .to_owned();
                let tree = self
                    .run_git(&verify_lane.worktree_path, &["rev-parse", "HEAD^{tree}"])?
                    .trim()
                    .to_owned();
                Ok(RebaseOutcome::Rebased { commit, tree })
            }
            Err(_) => {
                let conflicted = self
                    .run_git_raw(
                        &verify_lane.worktree_path,
                        &["diff", "--name-only", "--diff-filter=U", "-z"],
                    )
                    .unwrap_or_default();
                let mut paths: Vec<String> = conflicted
                    .split(|&b| b == 0)
                    .filter(|s| !s.is_empty())
                    .map(|s| String::from_utf8_lossy(s).into_owned())
                    .collect();
                paths.sort();
                paths.dedup();
                // Always abort the rebase so the verify worktree is left clean.
                let _ = self.run_git(&verify_lane.worktree_path, &["rebase", "--abort"]);
                let _ = self.run_git(&verify_lane.worktree_path, &["checkout", "--detach", onto]);
                let _ = self.run_git(&verify_lane.worktree_path, &["clean", "-fd"]);
                Ok(RebaseOutcome::Conflict { paths })
            }
        }
    }

    /// Compare-and-swap ref advance under the per-repository lock.
    pub fn advance_ref(
        &self,
        repo_path: &Path,
        ref_name: &str,
        new_oid: &str,
        old_oid: &str,
    ) -> Result<(), WorktreeError> {
        validate_repo_path(repo_path)?;
        let repo_lock = self.repo_lock(repo_path)?;
        let _guard = repo_lock
            .lock()
            .map_err(|_| WorktreeError::Invalid("repo mutex poisoned".into()))?;

        let result = self.run_git(repo_path, &["update-ref", ref_name, new_oid, old_oid]);
        match result {
            Ok(_) => Ok(()),
            Err(WorktreeError::GitFailed { detail, .. })
                if detail.contains("cannot lock ref")
                    || detail.contains("is at")
                    || detail.contains("expected") =>
            {
                Err(WorktreeError::CasRefConflict {
                    ref_name: ref_name.to_owned(),
                })
            }
            Err(other) => Err(other),
        }
    }

    /// Safely retires a lane using plain `git worktree remove` (NEVER `--force`, NEVER `rm -rf`).
    ///
    /// - Refuses and quarantines if any live process has its CWD inside the lane (Linux `/proc/*/cwd`).
    /// - Auto-snapshots uncommitted changes on branch lanes so work is never lost (I6).
    /// - Verifies the branch ref exists before removing the worktree.
    /// - On any failure or doubt, returns [`RetireOutcome::Quarantined`] without deleting.
    pub fn retire(
        &self,
        lane: &ManagedLane,
        trailers: &[(String, String)],
        snapshot_exclude: &[String],
    ) -> Result<RetireOutcome, WorktreeError> {
        if !lane.worktree_path.exists() {
            return Ok(RetireOutcome::Quarantined {
                reason: format!(
                    "lane directory does not exist on disk: {}",
                    lane.worktree_path.display()
                ),
            });
        }

        if let Some(pid) = find_live_cwd_occupant(&lane.worktree_path) {
            return Ok(RetireOutcome::Quarantined {
                reason: format!(
                    "live process pid {pid} has working directory inside lane {}",
                    lane.worktree_path.display()
                ),
            });
        }

        if let Some(branch) = &lane.branch {
            // Preserve any uncommitted changes before removing the worktree.
            if let Err(err) = self.snapshot(
                lane,
                "harness: pre-retire snapshot",
                trailers,
                snapshot_exclude,
            ) {
                return Ok(RetireOutcome::Quarantined {
                    reason: format!("pre-retire snapshot failed: {err}"),
                });
            }
            let status = self
                .run_git(&lane.worktree_path, &["status", "--porcelain=v1"])
                .unwrap_or_else(|_| "status-failed".into());
            if !status.trim().is_empty() {
                return Ok(RetireOutcome::Quarantined {
                    reason: "lane remained dirty after pre-retire snapshot".into(),
                });
            }
            let ref_name = format!("refs/heads/{branch}");
            if self
                .run_git(&lane.repo_path, &["rev-parse", "--verify", &ref_name])
                .is_err()
            {
                return Ok(RetireOutcome::Quarantined {
                    reason: format!("lane branch ref missing: {ref_name}"),
                });
            }
        }

        let repo_lock = self.repo_lock(&lane.repo_path)?;
        let _guard = repo_lock
            .lock()
            .map_err(|_| WorktreeError::Invalid("repo mutex poisoned".into()))?;

        // Re-check occupancy inside lock immediately before remove.
        if let Some(pid) = find_live_cwd_occupant(&lane.worktree_path) {
            return Ok(RetireOutcome::Quarantined {
                reason: format!(
                    "live process pid {pid} entered lane before removal: {}",
                    lane.worktree_path.display()
                ),
            });
        }

        let lane_str = lane
            .worktree_path
            .to_str()
            .ok_or_else(|| WorktreeError::Invalid("non-UTF8 lane path".into()))?;
        // Plain `git worktree remove` — NEVER `--force`!
        match self.run_git(&lane.repo_path, &["worktree", "remove", lane_str]) {
            Ok(_) => Ok(RetireOutcome::Retired),
            Err(err) => Ok(RetireOutcome::Quarantined {
                reason: format!("plain git worktree remove refused: {err}"),
            }),
        }
    }

    /// Reconciles `git worktree list --porcelain -z` and filesystem entries against `known` lanes.
    /// Reports drift only; NEVER deletes anything.
    pub fn reconcile(
        &self,
        repo_path: &Path,
        worktree_root: Option<&Path>,
        known: &[PathBuf],
    ) -> Result<ReconcileReport, WorktreeError> {
        validate_repo_path(repo_path)?;
        let root = resolve_worktree_root(repo_path, worktree_root)?;
        let listed = self.list_git_worktrees(repo_path)?;
        let canon_root = fs::canonicalize(&root).unwrap_or_else(|_| root.clone());

        let mut git_lanes: BTreeSet<PathBuf> = BTreeSet::new();
        for wt in listed {
            let canon = fs::canonicalize(&wt).unwrap_or(wt);
            if canon.starts_with(&canon_root) {
                git_lanes.insert(canon);
            }
        }

        let mut disk_lanes: BTreeSet<PathBuf> = BTreeSet::new();
        if canon_root.is_dir()
            && let Ok(orders) = fs::read_dir(&canon_root)
        {
            for order_entry in orders.flatten() {
                let order_path = order_entry.path();
                if order_path.is_dir()
                    && let Ok(lanes) = fs::read_dir(&order_path)
                {
                    for lane_entry in lanes.flatten() {
                        let lane_path = lane_entry.path();
                        if lane_path.is_dir() {
                            disk_lanes.insert(fs::canonicalize(&lane_path).unwrap_or(lane_path));
                        }
                    }
                }
            }
        }

        let known_set: BTreeSet<PathBuf> = known
            .iter()
            .map(|p| fs::canonicalize(p).unwrap_or_else(|_| p.clone()))
            .collect();

        let mut report = ReconcileReport::default();
        for k in &known_set {
            if k.exists() && git_lanes.contains(k) {
                report.registered_ok.push(k.clone());
            } else {
                report.missing_on_disk.push(k.clone());
            }
        }

        for candidate in git_lanes.union(&disk_lanes) {
            if !known_set.contains(candidate) {
                report.untracked_on_disk.push(candidate.clone());
            }
        }
        report.missing_on_disk.sort();
        report.untracked_on_disk.sort();
        report.registered_ok.sort();
        Ok(report)
    }

    /// Recursively measures disk usage in bytes of a lane worktree (skipping symlinks).
    pub fn disk_bytes(&self, lane: &ManagedLane) -> Result<u64, WorktreeError> {
        dir_size_bytes(&lane.worktree_path)
    }

    fn check_ref_format(&self, repo_path: &Path, branch: &str) -> Result<(), WorktreeError> {
        self.run_git(repo_path, &["check-ref-format", "--branch", branch])
            .map(|_| ())
    }

    fn resolve_commit(&self, repo_path: &Path, rev: &str) -> Result<String, WorktreeError> {
        let target = format!("{rev}^{{commit}}");
        let oid = self.run_git(repo_path, &["rev-parse", "--verify", &target])?;
        Ok(oid.trim().to_owned())
    }

    fn check_disk_free(&self, repo_path: &Path, root: &Path) -> Result<(), WorktreeError> {
        if self.config.min_free_disk_bytes == 0 {
            return Ok(());
        }
        let probe_path = existing_ancestor(root).unwrap_or(repo_path);
        #[cfg(unix)]
        {
            let stat = rustix::fs::statvfs(probe_path).map_err(|err| {
                WorktreeError::Io(io::Error::from_raw_os_error(err.raw_os_error()))
            })?;
            #[allow(clippy::unnecessary_cast)]
            let avail = (stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64);
            if avail < self.config.min_free_disk_bytes {
                return Err(WorktreeError::InsufficientDisk {
                    available: avail,
                    required: self.config.min_free_disk_bytes,
                });
            }
        }
        #[cfg(not(unix))]
        let _ = probe_path;
        Ok(())
    }

    fn check_lane_cap(&self, repo_path: &Path, root: &Path) -> Result<(), WorktreeError> {
        let listed = self.list_git_worktrees(repo_path)?;
        let canon_root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        let active = listed
            .into_iter()
            .filter(|wt| {
                let canon = fs::canonicalize(wt).unwrap_or_else(|_| wt.clone());
                canon.starts_with(&canon_root)
            })
            .count();
        if active >= usize::from(self.config.max_active_lanes_per_project) {
            return Err(WorktreeError::LaneCapReached {
                active,
                max: self.config.max_active_lanes_per_project,
            });
        }
        Ok(())
    }

    fn list_git_worktrees(&self, repo_path: &Path) -> Result<Vec<PathBuf>, WorktreeError> {
        let raw = self.run_git_raw(repo_path, &["worktree", "list", "--porcelain", "-z"])?;
        let mut out = Vec::new();
        for entry in raw.split(|&b| b == 0) {
            if let Some(rest) = entry.strip_prefix(b"worktree ") {
                let path_str = String::from_utf8_lossy(rest).into_owned();
                if !path_str.is_empty() {
                    out.push(PathBuf::from(path_str));
                }
            }
        }
        Ok(out)
    }

    fn ensure_info_exclude(&self, repo_path: &Path) -> Result<(), WorktreeError> {
        let common_dir_raw = self.run_git(repo_path, &["rev-parse", "--git-common-dir"])?;
        let common_dir = PathBuf::from(common_dir_raw.trim());
        let common_abs = if common_dir.is_absolute() {
            common_dir
        } else {
            repo_path.join(common_dir)
        };
        let info_dir = common_abs.join("info");
        fs::create_dir_all(&info_dir)?;
        let exclude_path = info_dir.join("exclude");
        let existing = fs::read_to_string(&exclude_path).unwrap_or_default();
        let mut to_append = String::new();
        for pattern in [".agent/", ".admiralty/"] {
            if !existing.lines().any(|line| line.trim() == pattern) {
                to_append.push_str(pattern);
                to_append.push('\n');
            }
        }
        if !to_append.is_empty() {
            let mut file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&exclude_path)?;
            if !existing.is_empty() && !existing.ends_with('\n') {
                file.write_all(b"\n")?;
            }
            file.write_all(to_append.as_bytes())?;
            file.sync_data()?;
        }
        Ok(())
    }

    fn run_git(&self, cwd: &Path, args: &[&str]) -> Result<String, WorktreeError> {
        let bytes = self.run_git_raw(cwd, args)?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    fn run_git_raw(&self, cwd: &Path, args: &[&str]) -> Result<Vec<u8>, WorktreeError> {
        let mut cmd = Command::new(&self.git_bin);
        cmd.args(args)
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("LC_ALL", "C");
        let mut child = cmd.spawn()?;
        let stdout_pipe = child.stdout.take();
        let stderr_pipe = child.stderr.take();
        let out_handle =
            thread::spawn(move || read_bounded_bytes(stdout_pipe, MAX_GIT_OUTPUT_BYTES));
        let err_handle = thread::spawn(move || read_bounded_bytes(stderr_pipe, 256 * 1024));

        let deadline = Instant::now() + self.config.git_timeout;
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break Some(status);
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            thread::sleep(Duration::from_millis(5));
        };

        let stdout = out_handle.join().unwrap_or_default();
        let stderr = err_handle.join().unwrap_or_default();
        let Some(status) = status else {
            return Err(WorktreeError::GitTimeout {
                args: args.join(" "),
                secs: self.config.git_timeout.as_secs(),
            });
        };
        if !status.success() {
            return Err(WorktreeError::GitFailed {
                args: args.join(" "),
                detail: String::from_utf8_lossy(&stderr).trim().to_owned(),
            });
        }
        Ok(stdout)
    }
}

fn find_trusted_git() -> Result<PathBuf, WorktreeError> {
    for path in TRUSTED_GIT_PATHS {
        let p = Path::new(path);
        if p.is_file() {
            return Ok(p.to_path_buf());
        }
    }
    Err(WorktreeError::GitNotFound)
}

fn validate_slug(value: &str, field: &str) -> Result<(), WorktreeError> {
    if value.is_empty()
        || value.len() > 64
        || value == "."
        || value == ".."
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
    {
        return Err(WorktreeError::Invalid(format!(
            "{field} must be a safe slug [A-Za-z0-9_.-] (1..=64)"
        )));
    }
    Ok(())
}

fn validate_repo_path(repo_path: &Path) -> Result<(), WorktreeError> {
    if !repo_path.is_absolute()
        || repo_path
            .components()
            .any(|c| matches!(c, Component::ParentDir))
    {
        return Err(WorktreeError::Invalid(
            "repo_path must be a normalized absolute path".into(),
        ));
    }
    let meta = fs::symlink_metadata(repo_path)?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(WorktreeError::SymlinkRefused(repo_path.to_path_buf()));
    }
    Ok(())
}

fn resolve_worktree_root(
    repo_path: &Path,
    override_root: Option<&Path>,
) -> Result<PathBuf, WorktreeError> {
    let root = match override_root {
        Some(custom) => {
            if !custom.is_absolute()
                || custom
                    .components()
                    .any(|c| matches!(c, Component::ParentDir))
            {
                return Err(WorktreeError::Invalid(
                    "worktree_root must be a normalized absolute path".into(),
                ));
            }
            custom.to_path_buf()
        }
        None => repo_path.join(".agent").join("worktrees"),
    };
    Ok(root)
}

fn ensure_no_symlinks_under(repo_path: &Path, root: &Path) -> Result<(), WorktreeError> {
    // Check every ancestor of `root` (allowing standard macOS /tmp and /var root-owned symlinks).
    for ancestor in root.ancestors() {
        if let Ok(meta) = fs::symlink_metadata(ancestor)
            && meta.file_type().is_symlink()
        {
            #[cfg(unix)]
            let allowed_system_alias = {
                use std::os::unix::fs::MetadataExt;
                let canon = fs::canonicalize(ancestor).ok();
                meta.uid() == 0
                    && ((ancestor == Path::new("/tmp")
                        && canon.as_deref() == Some(Path::new("/private/tmp")))
                        || (ancestor == Path::new("/var")
                            && canon.as_deref() == Some(Path::new("/private/var"))))
            };
            #[cfg(not(unix))]
            let allowed_system_alias = false;
            if !allowed_system_alias {
                return Err(WorktreeError::SymlinkRefused(ancestor.to_path_buf()));
            }
        }
    }
    // Also verify the repo path itself and any `.agent` component beneath it.
    if let Ok(rel) = root.strip_prefix(repo_path) {
        let mut cursor = repo_path.to_path_buf();
        for comp in rel.components() {
            cursor.push(comp);
            if let Ok(meta) = fs::symlink_metadata(&cursor)
                && meta.file_type().is_symlink()
            {
                return Err(WorktreeError::SymlinkRefused(cursor));
            }
        }
    }
    Ok(())
}

fn create_dir_no_symlink(path: &Path) -> Result<(), WorktreeError> {
    let mut cursor = PathBuf::new();
    for comp in path.components() {
        cursor.push(comp);
        match fs::symlink_metadata(&cursor) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    #[cfg(unix)]
                    let allowed_alias = {
                        use std::os::unix::fs::MetadataExt;
                        let canon = fs::canonicalize(&cursor).ok();
                        meta.uid() == 0
                            && ((cursor == Path::new("/tmp")
                                && canon.as_deref() == Some(Path::new("/private/tmp")))
                                || (cursor == Path::new("/var")
                                    && canon.as_deref() == Some(Path::new("/private/var"))))
                    };
                    #[cfg(not(unix))]
                    let allowed_alias = false;
                    if !allowed_alias {
                        return Err(WorktreeError::SymlinkRefused(cursor));
                    }
                } else if !meta.is_dir() {
                    return Err(WorktreeError::Invalid(format!(
                        "expected directory at {}",
                        cursor.display()
                    )));
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                fs::create_dir(&cursor)?;
            }
            Err(err) => return Err(WorktreeError::Io(err)),
        }
    }
    Ok(())
}

fn existing_ancestor(path: &Path) -> Option<&Path> {
    path.ancestors().find(|ancestor| ancestor.exists())
}

fn read_bounded_bytes<R: Read>(pipe: Option<R>, limit: usize) -> Vec<u8> {
    let Some(pipe) = pipe else {
        return Vec::new();
    };
    let mut buf = Vec::new();
    let _ = pipe.take(limit as u64).read_to_end(&mut buf);
    buf
}

fn dir_size_bytes(path: &Path) -> Result<u64, WorktreeError> {
    let mut total = 0_u64;
    let mut stack = vec![path.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let meta = entry.metadata()?;
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                stack.push(entry.path());
            } else if meta.is_file() {
                total = total.saturating_add(meta.len());
            }
        }
    }
    Ok(total)
}

#[cfg(target_os = "linux")]
fn find_live_cwd_occupant(lane_path: &Path) -> Option<u32> {
    let canon_lane = fs::canonicalize(lane_path).unwrap_or_else(|_| lane_path.to_path_buf());
    let self_pid = std::process::id();
    let entries = fs::read_dir("/proc").ok()?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid_str) = name.to_str() else {
            continue;
        };
        let Ok(pid) = pid_str.parse::<u32>() else {
            continue;
        };
        if pid == self_pid {
            continue;
        }
        let cwd_link = entry.path().join("cwd");
        let Ok(target) = fs::read_link(cwd_link) else {
            continue;
        };
        if target == canon_lane || target.starts_with(&canon_lane) {
            return Some(pid);
        }
    }
    None
}

#[cfg(not(target_os = "linux"))]
fn find_live_cwd_occupant(_lane_path: &Path) -> Option<u32> {
    None
}

/// Parses `git status --porcelain=v1 -z` bytes and drops paths matched by `excludes`.
fn filter_porcelain_paths(status_bytes: &[u8], excludes: &[String]) -> Vec<String> {
    let mut paths = Vec::new();
    let mut parts = status_bytes.split(|&b| b == 0).peekable();
    while let Some(entry) = parts.next() {
        if entry.len() < 4 {
            continue;
        }
        let x = entry[0];
        let y = entry[1];
        let path_str = String::from_utf8_lossy(&entry[3..]).into_owned();
        let is_rename_or_copy = matches!(x, b'R' | b'C') || matches!(y, b'R' | b'C');
        let orig_path = if is_rename_or_copy {
            parts
                .next()
                .map(|raw| String::from_utf8_lossy(raw).into_owned())
        } else {
            None
        };
        if !path_str.is_empty() && !matches_any_exclude(&path_str, excludes) {
            paths.push(path_str);
        }
        if let Some(orig) = orig_path
            && !orig.is_empty()
            && !matches_any_exclude(&orig, excludes)
        {
            paths.push(orig);
        }
    }
    paths
}

fn matches_any_exclude(path: &str, excludes: &[String]) -> bool {
    let norm = path.trim_start_matches("./");
    excludes.iter().any(|raw| {
        let pat = raw.trim().trim_start_matches("./");
        if pat.is_empty() || pat.contains('\0') {
            return false;
        }
        if let Some(dir) = pat.strip_suffix('/') {
            return norm == dir || norm.starts_with(&format!("{dir}/"));
        }
        if let Some(suffix) = pat.strip_prefix("**/") {
            return simple_glob_match(suffix, norm)
                || norm.split('/').enumerate().any(|(idx, _)| {
                    simple_glob_match(
                        suffix,
                        &norm.split('/').skip(idx).collect::<Vec<_>>().join("/"),
                    )
                });
        }
        simple_glob_match(pat, norm)
            || (!pat.contains('*') && !pat.contains('?') && norm.starts_with(&format!("{pat}/")))
    })
}

fn simple_glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let mut pi = 0usize;
    let mut ti = 0usize;
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            pi += 1;
            star_ti = ti;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

#[cfg(test)]
mod snapshot_filter_tests {
    use super::*;

    #[test]
    fn excludes_directories_and_globs_without_dropping_other_files() {
        let raw = b"?? src/lib.rs\0?? target/debug/app\0 M Cargo.toml\0?? notes.log\0";
        let kept = filter_porcelain_paths(
            raw,
            &["target/".into(), "*.log".into(), "node_modules/".into()],
        );
        assert_eq!(kept, vec!["src/lib.rs", "Cargo.toml"]);
    }
}
