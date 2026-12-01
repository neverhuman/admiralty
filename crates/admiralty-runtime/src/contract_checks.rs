//! Linked-worktree-safe deterministic check runner for harness verification and
//! baseline discrimination.
//!
//! Unlike `trusted_checks.rs` (which requires `.git` to be a directory and caps
//! timeouts at 300s), this runner works identically in linked git worktrees
//! (where `.git` is a pointer file), honors project-declared build/cache env,
//! supports project timeout caps up to 3,600s, bounds output capture to 4 MiB,
//! and verifies `HEAD`, tree OID, and clean working tree before and after each
//! check to reject tree-mutating checks (**I4**).

use admiralty_core::{
    CheckSpec, content_digest, harness::HarnessCheckResult, interfaces::DecimalU64,
    safe_relative_path,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{self, Read},
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};
use thiserror::Error;

pub const DEFAULT_MAX_CHECK_TIMEOUT_SECS: u32 = 3_600;
pub const MAX_CHECK_OUTPUT_BYTES: usize = 4 * 1024 * 1024;
pub const INLINE_TAIL_LINES: usize = 60;
pub const INLINE_TAIL_MAX_BYTES: usize = 64 * 1024;

const TRUSTED_GIT_PATHS: &[&str] = &[
    "/usr/bin/git",
    "/bin/git",
    "/usr/local/bin/git",
    "/opt/homebrew/bin/git",
];

const ALLOWLISTED_HOST_ENV: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LANG",
    "LC_ALL",
    "TZ",
    "TMPDIR",
    "CARGO_HOME",
    "RUSTUP_HOME",
    "CARGO_TARGET_DIR",
    "CARGO_BUILD_JOBS",
    "CARGO_INCREMENTAL",
    "RUSTC_WRAPPER",
    "PNPM_HOME",
    "NVM_DIR",
];

#[derive(Debug, Error)]
pub enum ContractCheckError {
    #[error("git executable not found")]
    GitNotFound,
    #[error("invalid check configuration: {0}")]
    Invalid(String),
    #[error("disallowed check program `{0}`")]
    DisallowedProgram(String),
    #[error("checkout is dirty before checks started: {0}")]
    DirtyCheckout(String),
    #[error("check runner I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("git inspection failed: {0}")]
    Git(String),
}

#[derive(Clone, Debug)]
pub struct CheckRunConfig {
    pub max_timeout_secs: u32,
    pub project_env: BTreeMap<String, String>,
    pub allowed_programs: BTreeSet<String>,
    pub denied_programs: BTreeSet<String>,
    pub artifact_dir: Option<PathBuf>,
    pub require_clean_before: bool,
}

impl Default for CheckRunConfig {
    fn default() -> Self {
        Self {
            max_timeout_secs: DEFAULT_MAX_CHECK_TIMEOUT_SECS,
            project_env: BTreeMap::new(),
            allowed_programs: BTreeSet::new(),
            denied_programs: ["true", "echo", "test", "[", "sh", "bash", "zsh", ":"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
            artifact_dir: None,
            require_clean_before: true,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContractCheckOutcome {
    pub results: Vec<HarnessCheckResult>,
    pub all_passed: bool,
    pub head_before: String,
    pub head_after: String,
    pub tree_before: String,
    pub tree_after: String,
    pub tree_mutated: bool,
    pub environment_digest: String,
}

/// Runs `checks` serially via argv in `checkout` (primary checkout or linked worktree).
/// Never uses a shell. Captures bounded 4 MiB output, computes SHA-256 digests,
/// and rejects any check that mutates `HEAD`, the git tree, or working tree files.
pub fn run_contract_checks(
    checkout: &Path,
    checks: &[CheckSpec],
    config: &CheckRunConfig,
) -> Result<ContractCheckOutcome, ContractCheckError> {
    if !checkout.is_absolute() || !checkout.is_dir() {
        return Err(ContractCheckError::Invalid(
            "checkout must be an existing absolute directory".into(),
        ));
    }
    if checks.is_empty() {
        return Err(ContractCheckError::Invalid(
            "at least one check is required".into(),
        ));
    }
    let git_bin = find_trusted_git()?;
    let (head_before, tree_before, status_before) = inspect_git_state(&git_bin, checkout)?;
    if config.require_clean_before && !status_before.is_empty() {
        return Err(ContractCheckError::DirtyCheckout(status_before));
    }

    if let Some(dir) = &config.artifact_dir {
        fs::create_dir_all(dir)?;
    }

    let env_map = build_check_environment(&config.project_env)?;
    let env_keys: Vec<(&String, &String)> = env_map.iter().collect();
    let environment_digest = content_digest(&env_keys)
        .map_err(|err| ContractCheckError::Invalid(format!("env digest error: {err}")))?;

    let mut results = Vec::with_capacity(checks.len());
    let mut tree_mutated = false;

    for check in checks {
        validate_check(check, config)?;
        let work_dir = resolve_confined_cwd(checkout, &check.cwd)?;
        let timeout = Duration::from_secs(u64::from(
            check.timeout_secs.min(config.max_timeout_secs).max(1),
        ));

        let started = Instant::now();
        let (exit_code, timed_out, combined) =
            exec_bounded_argv(&check.program, &check.args, &work_dir, &env_map, timeout)?;
        let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

        if let Some(dir) = &config.artifact_dir {
            let safe_name: String = check
                .id
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.') {
                        c
                    } else {
                        '_'
                    }
                })
                .collect();
            let _ = fs::write(dir.join(format!("{safe_name}.log")), &combined);
        }

        let output_digest = sha256_prefixed(&combined);
        let output_tail = bounded_tail(&combined, INLINE_TAIL_LINES, INLINE_TAIL_MAX_BYTES);

        let (head_now, tree_now, status_now) = inspect_git_state(&git_bin, checkout)?;
        let check_mutated =
            head_now != head_before || tree_now != tree_before || status_now != status_before;
        if check_mutated {
            tree_mutated = true;
        }

        let passed = !timed_out && exit_code == Some(0) && !check_mutated;
        results.push(HarnessCheckResult {
            check_id: check.id.clone(),
            exit_code,
            passed,
            timed_out,
            duration_ms: DecimalU64::new(duration_ms),
            output_digest,
            output_tail,
        });
    }

    let (head_after, tree_after, status_after) = inspect_git_state(&git_bin, checkout)?;
    if head_after != head_before || tree_after != tree_before || status_after != status_before {
        tree_mutated = true;
    }
    let all_passed = !tree_mutated && results.iter().all(|r| r.passed);

    Ok(ContractCheckOutcome {
        results,
        all_passed,
        head_before,
        head_after,
        tree_before,
        tree_after,
        tree_mutated,
        environment_digest,
    })
}

fn validate_check(check: &CheckSpec, config: &CheckRunConfig) -> Result<(), ContractCheckError> {
    if check.id.trim().is_empty() || check.program.trim().is_empty() {
        return Err(ContractCheckError::Invalid(
            "check id and program must be non-empty".into(),
        ));
    }
    if check.program.contains('\0') || check.args.iter().any(|arg| arg.contains('\0')) {
        return Err(ContractCheckError::Invalid(
            "check program/args contain NUL byte".into(),
        ));
    }
    let basename = check
        .program
        .rsplit('/')
        .next()
        .unwrap_or(check.program.as_str());
    if config.denied_programs.contains(basename) || config.denied_programs.contains(&check.program)
    {
        return Err(ContractCheckError::DisallowedProgram(check.program.clone()));
    }
    if !config.allowed_programs.is_empty()
        && !config.allowed_programs.contains(&check.program)
        && !config.allowed_programs.contains(basename)
    {
        return Err(ContractCheckError::DisallowedProgram(check.program.clone()));
    }
    if !safe_relative_path(&check.cwd) || check.cwd.contains(':') {
        return Err(ContractCheckError::Invalid(format!(
            "check cwd `{}` is not a safe relative path",
            check.cwd
        )));
    }
    Ok(())
}

fn resolve_confined_cwd(checkout: &Path, rel_cwd: &str) -> Result<PathBuf, ContractCheckError> {
    let joined = if rel_cwd == "." {
        checkout.to_path_buf()
    } else {
        let rel = Path::new(rel_cwd);
        if rel.is_absolute()
            || rel
                .components()
                .any(|c| matches!(c, Component::ParentDir | Component::RootDir))
        {
            return Err(ContractCheckError::Invalid(format!(
                "check cwd escapes checkout: {rel_cwd}"
            )));
        }
        checkout.join(rel)
    };
    let canon_checkout = fs::canonicalize(checkout)?;
    let canon_cwd = fs::canonicalize(&joined)?;
    if !canon_cwd.starts_with(&canon_checkout) || !canon_cwd.is_dir() {
        return Err(ContractCheckError::Invalid(format!(
            "check cwd escapes checkout via symlink: {}",
            joined.display()
        )));
    }
    Ok(canon_cwd)
}

fn build_check_environment(
    project_env: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>, ContractCheckError> {
    let mut map = BTreeMap::new();
    for key in ALLOWLISTED_HOST_ENV {
        if let Ok(val) = std::env::var(key) {
            map.insert((*key).to_owned(), val);
        }
    }
    map.insert("GIT_TERMINAL_PROMPT".into(), "0".into());
    map.insert("LC_ALL".into(), "C".into());
    map.insert("CI".into(), "1".into());
    for (k, v) in project_env {
        if k.is_empty() || k.contains('=') || k.contains('\0') || v.contains('\0') {
            return Err(ContractCheckError::Invalid(format!(
                "invalid project env var `{k}`"
            )));
        }
        map.insert(k.clone(), v.clone());
    }
    Ok(map)
}

fn exec_bounded_argv(
    program: &str,
    args: &[String],
    cwd: &Path,
    env: &BTreeMap<String, String>,
    timeout: Duration,
) -> Result<(Option<i32>, bool, Vec<u8>), ContractCheckError> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_clear()
        .envs(env);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) => {
            let msg = format!("failed to spawn `{program}`: {err}\n");
            return Ok((Some(127), false, msg.into_bytes()));
        }
    };

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let half_cap = MAX_CHECK_OUTPUT_BYTES / 2;
    let out_h = thread::spawn(move || read_bounded(stdout_pipe, half_cap));
    let err_h = thread::spawn(move || read_bounded(stderr_pipe, half_cap));

    let deadline = Instant::now() + timeout;
    let mut timed_out = false;
    let status = loop {
        if let Some(st) = child.try_wait()? {
            break Some(st);
        }
        if Instant::now() >= deadline {
            timed_out = true;
            kill_child_group(&mut child);
            break child.wait().ok();
        }
        thread::sleep(Duration::from_millis(10));
    };

    let mut combined = out_h.join().unwrap_or_default();
    let stderr_bytes = err_h.join().unwrap_or_default();
    if !stderr_bytes.is_empty() {
        if !combined.is_empty() && !combined.ends_with(b"\n") {
            combined.push(b'\n');
        }
        combined.extend_from_slice(&stderr_bytes);
    }

    Ok((status.and_then(|s| s.code()), timed_out, combined))
}

#[cfg(unix)]
fn kill_child_group(child: &mut std::process::Child) {
    if let Ok(raw) = i32::try_from(child.id())
        && let Some(pgid) = rustix::process::Pid::from_raw(raw)
    {
        let _ = rustix::process::kill_process_group(pgid, rustix::process::Signal::TERM);
        let grace = Instant::now() + Duration::from_millis(300);
        while Instant::now() < grace {
            if matches!(child.try_wait(), Ok(Some(_))) {
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let _ = rustix::process::kill_process_group(pgid, rustix::process::Signal::KILL);
    }
    let _ = child.kill();
}

#[cfg(not(unix))]
fn kill_child_group(child: &mut std::process::Child) {
    let _ = child.kill();
}

fn read_bounded<R: Read>(pipe: Option<R>, limit: usize) -> Vec<u8> {
    let Some(pipe) = pipe else {
        return Vec::new();
    };
    let mut buf = Vec::new();
    let _ = pipe.take(limit as u64).read_to_end(&mut buf);
    buf
}

fn inspect_git_state(
    git_bin: &Path,
    checkout: &Path,
) -> Result<(String, String, String), ContractCheckError> {
    let head = run_git(git_bin, checkout, &["rev-parse", "HEAD"])?;
    let tree = run_git(git_bin, checkout, &["rev-parse", "HEAD^{tree}"])?;
    let status = run_git(git_bin, checkout, &["status", "--porcelain=v1"])?;
    Ok((head, tree, status))
}

fn run_git(git_bin: &Path, cwd: &Path, args: &[&str]) -> Result<String, ContractCheckError> {
    let out = Command::new(git_bin)
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C")
        .output()?;
    if !out.status.success() {
        return Err(ContractCheckError::Git(
            String::from_utf8_lossy(&out.stderr).trim().to_owned(),
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

fn find_trusted_git() -> Result<PathBuf, ContractCheckError> {
    for path in TRUSTED_GIT_PATHS {
        let p = Path::new(path);
        if p.is_file() {
            return Ok(p.to_path_buf());
        }
    }
    Err(ContractCheckError::GitNotFound)
}

fn sha256_prefixed(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(7 + 64);
    out.push_str("sha256:");
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

pub fn bounded_tail(bytes: &[u8], max_lines: usize, max_bytes: usize) -> String {
    let text = String::from_utf8_lossy(bytes);
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(max_lines);
    let mut joined = lines[start..].join("\n");
    if joined.len() > max_bytes {
        let mut idx = joined.len() - max_bytes;
        while !joined.is_char_boundary(idx) && idx < joined.len() {
            idx += 1;
        }
        joined = joined[idx..].to_owned();
    }
    joined
}
