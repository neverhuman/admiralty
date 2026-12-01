//! Exclusive, durable publication boundary. Worker proposals carry no credentials.
use admiralty_core::{ProjectId, publication::*};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
};

const JOURNAL_LIMIT: u64 = 16 * 1024 * 1024;
const ENTRY_LIMIT: usize = 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GatewayPolicy {
    pub project_id: ProjectId,
    pub repository: String,
    pub target_ref: String,
    pub authority_generation: DecimalU64,
    pub required_reviewers: Vec<String>,
    pub required_checks: Vec<String>,
    pub owner_only: bool,
    pub owners: Vec<String>,
}

/// Rebase is the sole supported method. There is no admin/force/auto-merge mode.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublicationRequest {
    pub intent_key: String,
    pub pull_request: u64,
    pub scope: PublicationScope,
    pub expected_head: String,
    pub expected_base: String,
}

#[derive(Clone, Debug)]
pub struct ForgeObservation {
    pub repository: String,
    pub target_ref: String,
    pub pull_request: u64,
    pub head: String,
    pub base: String,
    pub open: bool,
    pub approvals: Vec<ApprovalEvidence>,
    pub checks: Vec<CheckEvidence>,
}

/// Only an adapter with authoritative, request-bound evidence may return a
/// terminal result. An unchanged branch/open PR after a timeout is Unknown.
pub enum EffectObservation {
    Applied {
        head: String,
        commit: String,
        provenance: String,
    },
    NoEffect {
        provenance: String,
    },
    Unknown,
}

/// Trusted capability: implementations own forge reads and isolated write
/// credentials. Never construct an adapter from worker-supplied evidence.
pub trait Forge {
    fn observe(
        &mut self,
        repository: &str,
        pull: u64,
    ) -> std::result::Result<ForgeObservation, String>;
    fn merge_rebase(
        &mut self,
        repository: &str,
        request: &PublicationRequest,
    ) -> std::result::Result<(), String>;
    fn reconcile(
        &mut self,
        repository: &str,
        request: &PublicationRequest,
    ) -> std::result::Result<EffectObservation, String>;
    /// Opens a pull request for `head_branch -> base_branch` (never force-pushes).
    fn open_pull(
        &mut self,
        _repository: &str,
        _head_branch: &str,
        _base_branch: &str,
        _title: &str,
        _body: &str,
    ) -> std::result::Result<u64, String> {
        Err("open_pull is not supported by this forge implementation".into())
    }
}

#[derive(Debug, thiserror::Error)]
pub enum GatewayError {
    #[error("publication storage: {0}")]
    Io(#[from] std::io::Error),
    #[error("publication journal: {0}")]
    Json(#[from] serde_json::Error),
    #[error("publication contract: {0}")]
    Contract(#[from] PublicationError),
    #[error("publication denied: {0}")]
    Denied(String),
    #[error("publication service requires restart after uncertain persistence")]
    Poisoned,
}
pub type Result<T> = std::result::Result<T, GatewayError>;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GatewayEntry {
    pub request: PublicationRequest,
    pub caller: String,
    pub intent: PublicationIntent,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Journal {
    version: u32,
    policy: GatewayPolicy,
    entries: Vec<GatewayEntry>,
}

pub struct PublicationGateway<F> {
    root: PathBuf,
    _lock: File,
    journal: Journal,
    forge: F,
    poisoned: bool,
}

fn denied(message: &str) -> GatewayError {
    GatewayError::Denied(message.into())
}

pub(crate) fn private_directory(path: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(denied("private directory required"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.mode() & 0o077 != 0 || metadata.uid() != rustix::process::geteuid().as_raw() {
            return Err(denied("directory must be owned by publisher and mode 0700"));
        }
    }
    Ok(())
}

fn pending(entry: &GatewayEntry) -> bool {
    !matches!(
        entry.intent.stage,
        IntentStage::ReconciledSuccess | IntentStage::ReconciledNoEffect
    )
}

impl<F: Forge> PublicationGateway<F> {
    /// The directory must be private, outside worker workspaces, and shared by
    /// every publisher for this repository/target. A second owner fails closed.
    pub fn open(root: &Path, policy: GatewayPolicy, forge: F) -> Result<Self> {
        private_directory(root)?;
        if !valid_repository(&policy.repository) || policy.authority_generation.parse().is_err() {
            return Err(denied("invalid repository or generation"));
        }
        let lock_path = root.join("publisher.lock");
        if fs::symlink_metadata(&lock_path)
            .is_ok_and(|m| !m.is_file() || m.file_type().is_symlink())
        {
            return Err(denied("invalid lock file"));
        }
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options
                .mode(0o600)
                .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
        }
        let lock = options.open(lock_path)?;
        lock.try_lock_exclusive()?;
        let path = root.join("journal.json");
        let journal = match fs::symlink_metadata(&path) {
            Ok(metadata) => {
                if !metadata.is_file()
                    || metadata.file_type().is_symlink()
                    || metadata.len() > JOURNAL_LIMIT
                {
                    return Err(denied("invalid or oversized journal"));
                }
                let mut bytes = Vec::new();
                File::open(path)?
                    .take(JOURNAL_LIMIT + 1)
                    .read_to_end(&mut bytes)?;
                if bytes.len() as u64 > JOURNAL_LIMIT {
                    return Err(denied("oversized journal"));
                }
                serde_json::from_slice::<Journal>(&bytes)?
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Journal {
                version: 1,
                policy: policy.clone(),
                entries: Vec::new(),
            },
            Err(e) => return Err(e.into()),
        };
        if journal.version != 1 || journal.policy != policy || journal.entries.len() > ENTRY_LIMIT {
            return Err(denied(
                "journal policy changed; retain target custody and use rotate_policy",
            ));
        }
        let mut keys = std::collections::BTreeSet::new();
        let mut occupied = false;
        for entry in &journal.entries {
            if !keys.insert(&entry.request.intent_key) || (pending(entry) && occupied) {
                return Err(denied("journal has duplicate keys or target slots"));
            }
            occupied |= pending(entry);
            if entry.intent.scope != entry.request.scope
                || entry.intent.intent_key != entry.request.intent_key
                || entry.intent.expected_head != entry.request.expected_head
                || entry.intent.expected_base != entry.request.expected_base
                || entry.intent.scope.project_id != policy.project_id
                || entry.intent.scope.target_ref != policy.target_ref
                || entry.request.pull_request == 0
                || !matches!(
                    entry.intent.stage,
                    IntentStage::Ambiguous
                        | IntentStage::ReconciledSuccess
                        | IntentStage::ReconciledNoEffect
                )
            {
                return Err(denied("inconsistent journal binding"));
            }
            reduce_publication_intent(
                Some(&entry.intent),
                &entry.intent,
                entry.intent.effect_receipt.as_ref(),
            )?;
        }
        let mut gateway = Self {
            root: root.to_path_buf(),
            _lock: lock,
            journal,
            forge,
            poisoned: false,
        };
        gateway.persist()?;
        Ok(gateway)
    }

    fn healthy(&self) -> Result<()> {
        if self.poisoned {
            Err(GatewayError::Poisoned)
        } else {
            Ok(())
        }
    }

    fn persist(&mut self) -> Result<()> {
        let result = (|| {
            private_directory(&self.root)?;
            let bytes = serde_json::to_vec(&self.journal)?;
            if bytes.len() as u64 > JOURNAL_LIMIT {
                return Err(denied("journal capacity exhausted"));
            }
            let mut staged = tempfile::NamedTempFile::new_in(&self.root)?;
            staged.write_all(&bytes)?;
            staged.as_file().sync_all()?;
            staged
                .persist(self.root.join("journal.json"))
                .map_err(|e| e.error)?;
            File::open(&self.root)?.sync_all()?;
            Ok(())
        })();
        if result.is_err() {
            self.poisoned = true;
        }
        result
    }

    /// Policy is supervisor-owned. Rotation preserves unresolved occupancy even
    /// when the old executor's generation is revoked. Repository/target custody
    /// cannot be changed by rotating a policy.
    pub fn rotate_policy(&mut self, policy: GatewayPolicy) -> Result<()> {
        self.healthy()?;
        let old = &self.journal.policy;
        if policy.repository != old.repository
            || policy.target_ref != old.target_ref
            || policy.project_id != old.project_id
            || policy.authority_generation.parse()? <= old.authority_generation.parse()?
        {
            return Err(denied(
                "policy rotation requires a newer generation on the same target",
            ));
        }
        self.journal.policy = policy;
        self.persist()
    }

    /// Assessment and execution use exactly the core admission predicate. The
    /// caller identity must come from the supervisor's authenticated session.
    pub fn assess(
        &mut self,
        request: &PublicationRequest,
        caller: &str,
    ) -> Result<PublicationProposal> {
        self.assess_inner(request, caller, false)
    }

    fn assess_inner(
        &mut self,
        request: &PublicationRequest,
        caller: &str,
        dispatch: bool,
    ) -> Result<PublicationProposal> {
        self.healthy()?;
        let policy = &self.journal.policy;
        if request.pull_request == 0
            || request.scope.project_id != policy.project_id
            || request.scope.target_ref != policy.target_ref
            || request.scope.authority_generation != policy.authority_generation
        {
            return Err(denied("request scope or authority is stale"));
        }
        let observation = self
            .forge
            .observe(&policy.repository, request.pull_request)
            .map_err(GatewayError::Denied)?;
        if observation.repository != policy.repository
            || observation.target_ref != policy.target_ref
            || observation.pull_request != request.pull_request
            || !observation.open
        {
            return Err(denied(
                "forge observation is for a different target or closed PR",
            ));
        }
        let snapshot = PublicationSnapshot {
            current_head: Some(observation.head),
            current_base: Some(observation.base),
            expected_head: Some(request.expected_head.clone()),
            expected_base: Some(request.expected_base.clone()),
            required_reviewers: policy.required_reviewers.clone(),
            approvals: observation
                .approvals
                .into_iter()
                .filter(|a| policy.required_reviewers.contains(&a.reviewer))
                .collect(),
            required_checks: policy.required_checks.clone(),
            checks: observation.checks,
            owner_only: policy.owner_only,
            caller_is_owner: policy.owners.iter().any(|o| o == caller),
            unresolved_intent: self
                .journal
                .entries
                .iter()
                .any(|e| pending(e) && (!dispatch || e.request != *request)),
        };
        let digest = publication_request_digest(
            &request.scope,
            &snapshot,
            &request.intent_key,
            &policy.authority_generation,
        )?;
        Ok(propose_publication(
            &request.scope,
            &snapshot,
            &request.intent_key,
            &digest,
            &policy.authority_generation,
        ))
    }

    pub fn entries(&self) -> &[GatewayEntry] {
        &self.journal.entries
    }

    /// A retry never invokes the forge twice, even after a process restart.
    /// Persist uncertainty BEFORE crossing the external action boundary.
    pub fn publish(&mut self, request: &PublicationRequest, caller: &str) -> Result<GatewayEntry> {
        self.healthy()?;
        if let Some(old) = self
            .journal
            .entries
            .iter()
            .find(|e| e.request.intent_key == request.intent_key)
        {
            return if old.request == *request && old.caller == caller {
                Ok(old.clone())
            } else {
                Err(PublicationError::KeyCollision.into())
            };
        }
        if self.journal.entries.len() >= ENTRY_LIMIT {
            return Err(denied("journal capacity exhausted"));
        }
        let proposed = self.assess(request, caller)?;
        let Some(intent) = proposed.intent else {
            return Err(denied(&format!("{:?}", proposed.reasons)));
        };
        // Read evidence again immediately before reserving the action slot.
        if self.assess(request, caller)?.intent.as_ref() != Some(&intent) {
            return Err(denied("admission evidence changed at action boundary"));
        }
        let proposed = reduce_publication_intent(None, &intent, None)?;
        let mut claimed = proposed.clone();
        claimed.stage = IntentStage::Claimed;
        let claimed = reduce_publication_intent(Some(&proposed), &claimed, None)?;
        let mut ambiguous = claimed.clone();
        ambiguous.stage = IntentStage::Ambiguous;
        let intent = reduce_publication_intent(Some(&claimed), &ambiguous, None)?;
        self.journal.entries.push(GatewayEntry {
            request: request.clone(),
            caller: caller.into(),
            intent,
        });
        self.persist()?;
        let current = self.assess_inner(request, caller, true)?;
        if current.intent.as_ref().map(|i| &i.admission_snapshot)
            != Some(
                &self
                    .journal
                    .entries
                    .last()
                    .ok_or_else(|| denied("missing intent"))?
                    .intent
                    .admission_snapshot,
            )
        {
            return Err(denied(
                "admission evidence changed after intent persistence",
            ));
        }
        // Success/failure of the RPC is not reconciliation evidence. A timeout,
        // rejected call or lost reply all retain their durable slot until read.
        let _reply = self
            .forge
            .merge_rebase(&self.journal.policy.repository, request);
        self.reconcile(&request.intent_key)
    }

    pub fn reconcile(&mut self, key: &str) -> Result<GatewayEntry> {
        self.healthy()?;
        let index = self
            .journal
            .entries
            .iter()
            .position(|e| e.request.intent_key == key)
            .ok_or_else(|| denied("unknown intent"))?;
        let entry = self.journal.entries[index].clone();
        if !pending(&entry) {
            return Ok(entry);
        }
        let observation = self
            .forge
            .reconcile(&self.journal.policy.repository, &entry.request);
        let (effect_occurred, observed_head, provenance_ref) = match observation {
            Ok(EffectObservation::Applied {
                head,
                commit,
                provenance,
            }) if head == entry.request.expected_head => (true, commit, provenance),
            Ok(EffectObservation::NoEffect { provenance }) => {
                (false, entry.request.expected_base.clone(), provenance)
            }
            _ => return Ok(entry),
        };
        let intent = &entry.intent;
        let receipt = ReconciliationReceipt {
            intent_key: intent.intent_key.clone(),
            request_digest: intent.request_digest.clone(),
            scope: intent.scope.clone(),
            expected_head: intent.expected_head.clone(),
            expected_base: intent.expected_base.clone(),
            authority_generation: intent.authority_generation.clone(),
            observed_head,
            effect_occurred,
            provenance_ref,
        };
        let reconciled = reduce_publication_intent(Some(intent), intent, Some(&receipt))?;
        self.journal.entries[index].intent = reconciled;
        self.persist()?;
        Ok(self.journal.entries[index].clone())
    }
}

pub(crate) fn valid_repository(repository: &str) -> bool {
    let parts: Vec<_> = repository.split('/').collect();
    parts.len() == 2
        && parts.iter().all(|p| {
            !p.is_empty()
                && p.len() <= 100
                && *p != "."
                && *p != ".."
                && p.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        })
}

/// Real GitHub CLI (`gh`) forge implementation using argv-only commands,
/// rebase-only exact-head merges (`--rebase --match-head-commit`), and bounded capture.
#[derive(Clone, Debug)]
pub struct GhForge {
    pub gh_program: PathBuf,
    pub working_dir: PathBuf,
}

impl GhForge {
    pub fn new(working_dir: PathBuf) -> Self {
        Self {
            gh_program: PathBuf::from("/usr/bin/gh"),
            working_dir,
        }
    }

    fn run_gh(&self, args: &[&str]) -> std::result::Result<String, String> {
        let out = std::process::Command::new(&self.gh_program)
            .args(args)
            .current_dir(&self.working_dir)
            .stdin(std::process::Stdio::null())
            .env("GH_PROMPT_DISABLED", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .map_err(|err| format!("failed to spawn gh: {err}"))?;
        if !out.status.success() {
            return Err(format!(
                "gh {:?} failed (code {:?}): {}",
                args,
                out.status.code(),
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }
}

impl Forge for GhForge {
    fn observe(
        &mut self,
        repository: &str,
        pull: u64,
    ) -> std::result::Result<ForgeObservation, String> {
        let pr_str = pull.to_string();
        let raw = self.run_gh(&[
            "pr",
            "view",
            &pr_str,
            "--repo",
            repository,
            "--json",
            "state,headRefOid,baseRefName,baseRefOid,reviews,statusCheckRollup",
        ])?;
        let val: serde_json::Value =
            serde_json::from_str(&raw).map_err(|e| format!("invalid gh pr view json: {e}"))?;
        let head = val
            .get("headRefOid")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_owned();
        let base_ref = val
            .get("baseRefName")
            .and_then(|v| v.as_str())
            .unwrap_or("main")
            .to_owned();
        let base_oid = val
            .get("baseRefOid")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_owned();
        let open = val.get("state").and_then(|v| v.as_str()) == Some("OPEN");

        let mut checks = Vec::new();
        if let Some(arr) = val.get("statusCheckRollup").and_then(|v| v.as_array()) {
            for item in arr {
                let name = item
                    .get("name")
                    .or_else(|| item.get("context"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_owned();
                let conclusion = item
                    .get("conclusion")
                    .or_else(|| item.get("state"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let state = match conclusion {
                    "SUCCESS" | "NEUTRAL" | "SKIPPED" => CheckState::Passed,
                    "PENDING" | "IN_PROGRESS" | "QUEUED" | "" => CheckState::Pending,
                    "FAILURE" | "ERROR" | "TIMED_OUT" | "CANCELLED" => CheckState::Failed,
                    _ => CheckState::Unknown,
                };
                if !name.is_empty() {
                    checks.push(CheckEvidence {
                        check_id: name.clone(),
                        head: head.clone(),
                        state,
                        provenance_ref: format!("gh:{repository}#{pull}:{name}"),
                    });
                }
            }
        }
        Ok(ForgeObservation {
            repository: repository.to_owned(),
            target_ref: format!("refs/heads/{base_ref}"),
            pull_request: pull,
            head,
            base: base_oid,
            open,
            approvals: Vec::new(),
            checks,
        })
    }

    fn merge_rebase(
        &mut self,
        repository: &str,
        request: &PublicationRequest,
    ) -> std::result::Result<(), String> {
        let pr_str = request.pull_request.to_string();
        // Strictly rebase-only with exact head SHA match — no squash, merge commit, or admin bypass.
        self.run_gh(&[
            "pr",
            "merge",
            &pr_str,
            "--repo",
            repository,
            "--rebase",
            "--match-head-commit",
            &request.expected_head,
            "--delete-branch",
        ])?;
        Ok(())
    }

    fn reconcile(
        &mut self,
        repository: &str,
        request: &PublicationRequest,
    ) -> std::result::Result<EffectObservation, String> {
        let pr_str = request.pull_request.to_string();
        let raw = self.run_gh(&[
            "pr",
            "view",
            &pr_str,
            "--repo",
            repository,
            "--json",
            "state,headRefOid,mergeCommit",
        ])?;
        let val: serde_json::Value =
            serde_json::from_str(&raw).map_err(|e| format!("invalid gh reconcile json: {e}"))?;
        let state = val.get("state").and_then(|v| v.as_str()).unwrap_or("");
        let head = val
            .get("headRefOid")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_owned();
        if state == "MERGED" {
            let commit = val
                .get("mergeCommit")
                .and_then(|m| m.get("oid"))
                .and_then(|v| v.as_str())
                .unwrap_or(&head)
                .to_owned();
            Ok(EffectObservation::Applied {
                head,
                commit,
                provenance: format!("gh:{repository}#{}", request.pull_request),
            })
        } else if state == "CLOSED" {
            Ok(EffectObservation::NoEffect {
                provenance: format!("gh:{repository}#{}:closed", request.pull_request),
            })
        } else {
            Ok(EffectObservation::Unknown)
        }
    }

    fn open_pull(
        &mut self,
        repository: &str,
        head_branch: &str,
        base_branch: &str,
        title: &str,
        body: &str,
    ) -> std::result::Result<u64, String> {
        let mut tmp = tempfile::NamedTempFile::new()
            .map_err(|e| format!("failed to create pr body temp file: {e}"))?;
        tmp.write_all(body.as_bytes())
            .map_err(|e| format!("failed to write pr body: {e}"))?;
        let body_path = tmp.path().to_string_lossy().into_owned();
        let out = self.run_gh(&[
            "pr",
            "create",
            "--repo",
            repository,
            "--head",
            head_branch,
            "--base",
            base_branch,
            "--title",
            title,
            "--body-file",
            &body_path,
        ])?;
        let url = out.trim();
        let num_str = url
            .rsplit('/')
            .next()
            .ok_or_else(|| format!("unexpected gh pr create output: {url}"))?;
        num_str
            .parse::<u64>()
            .map_err(|_| format!("unable to parse PR number from `{url}`"))
    }
}

/// Deterministic offline forge backed by a local bare git repository for CI and Gate 1 tests.
///
/// Supports opening pull requests, rebase fast-forward merges, base drift simulation,
/// and lost-response reconciliation without network access.
#[derive(Clone, Debug)]
pub struct LocalPullRequest {
    pub number: u64,
    pub repository: String,
    pub head_branch: String,
    pub base_branch: String,
    pub head_oid: String,
    pub base_oid: String,
    pub title: String,
    pub body: String,
    pub open: bool,
    pub merged_commit: Option<String>,
}

#[derive(Clone, Debug)]
pub struct LocalForge {
    pub bare_repo: PathBuf,
    pub pulls: std::collections::BTreeMap<u64, LocalPullRequest>,
    pub next_pr: u64,
    pub simulate_lost_merge_response: bool,
    pub required_checks_green: Vec<String>,
}

impl LocalForge {
    pub fn new(bare_repo: PathBuf) -> Self {
        Self {
            bare_repo,
            pulls: std::collections::BTreeMap::new(),
            next_pr: 1,
            simulate_lost_merge_response: false,
            required_checks_green: Vec::new(),
        }
    }

    fn git(&self, args: &[&str]) -> std::result::Result<String, String> {
        let git_bin = [
            "/usr/bin/git",
            "/bin/git",
            "/usr/local/bin/git",
            "/opt/homebrew/bin/git",
        ]
        .into_iter()
        .find(|p| Path::new(p).is_file())
        .ok_or_else(|| "git not found".to_owned())?;
        let out = std::process::Command::new(git_bin)
            .args(args)
            .current_dir(&self.bare_repo)
            .stdin(std::process::Stdio::null())
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("LC_ALL", "C")
            .output()
            .map_err(|e| format!("git spawn failed: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
    }
}

impl Forge for LocalForge {
    fn open_pull(
        &mut self,
        repository: &str,
        head_branch: &str,
        base_branch: &str,
        title: &str,
        body: &str,
    ) -> std::result::Result<u64, String> {
        let head_ref = format!("refs/heads/{head_branch}");
        let base_ref = format!("refs/heads/{base_branch}");
        let head_oid = self.git(&["rev-parse", "--verify", &head_ref])?;
        let base_oid = self.git(&["rev-parse", "--verify", &base_ref])?;
        let number = self.next_pr;
        self.next_pr += 1;
        self.pulls.insert(
            number,
            LocalPullRequest {
                number,
                repository: repository.to_owned(),
                head_branch: head_branch.to_owned(),
                base_branch: base_branch.to_owned(),
                head_oid,
                base_oid,
                title: title.to_owned(),
                body: body.to_owned(),
                open: true,
                merged_commit: None,
            },
        );
        Ok(number)
    }

    fn observe(
        &mut self,
        repository: &str,
        pull: u64,
    ) -> std::result::Result<ForgeObservation, String> {
        let pr = self
            .pulls
            .get(&pull)
            .ok_or_else(|| format!("unknown local pull request #{pull}"))?;
        let base_ref = format!("refs/heads/{}", pr.base_branch);
        let live_base = self
            .git(&["rev-parse", "--verify", &base_ref])
            .unwrap_or_else(|_| pr.base_oid.clone());
        let checks = self
            .required_checks_green
            .iter()
            .map(|name| CheckEvidence {
                check_id: name.clone(),
                head: pr.head_oid.clone(),
                state: CheckState::Passed,
                provenance_ref: format!("local:{repository}#{pull}:{name}"),
            })
            .collect();
        Ok(ForgeObservation {
            repository: repository.to_owned(),
            target_ref: base_ref,
            pull_request: pull,
            head: pr.head_oid.clone(),
            base: live_base,
            open: pr.open,
            approvals: Vec::new(),
            checks,
        })
    }

    fn merge_rebase(
        &mut self,
        _repository: &str,
        request: &PublicationRequest,
    ) -> std::result::Result<(), String> {
        let pr = self
            .pulls
            .get(&request.pull_request)
            .cloned()
            .ok_or_else(|| format!("unknown local pull request #{}", request.pull_request))?;
        if !pr.open {
            return Err("pull request is already closed".into());
        }
        if pr.head_oid != request.expected_head {
            return Err("expected head mismatch".into());
        }
        let base_ref = format!("refs/heads/{}", pr.base_branch);
        let live_base = self.git(&["rev-parse", "--verify", &base_ref])?;
        if live_base != request.expected_base {
            return Err(
                "base branch moved; rebase onto latest base and open superseding PR".into(),
            );
        }
        // Verify fast-forward ancestry (rebase-only — never creates a merge commit or force-pushes).
        self.git(&["merge-base", "--is-ancestor", &live_base, &pr.head_oid])
            .map_err(|_| "head is not rebased on top of current base".to_owned())?;
        self.git(&["update-ref", &base_ref, &pr.head_oid, &live_base])?;
        if let Some(entry) = self.pulls.get_mut(&request.pull_request) {
            entry.open = false;
            entry.merged_commit = Some(pr.head_oid);
        }
        if self.simulate_lost_merge_response {
            return Err("simulated transport timeout after remote merge applied".into());
        }
        Ok(())
    }

    fn reconcile(
        &mut self,
        repository: &str,
        request: &PublicationRequest,
    ) -> std::result::Result<EffectObservation, String> {
        let Some(pr) = self.pulls.get(&request.pull_request) else {
            return Ok(EffectObservation::Unknown);
        };
        if let Some(commit) = &pr.merged_commit {
            Ok(EffectObservation::Applied {
                head: pr.head_oid.clone(),
                commit: commit.clone(),
                provenance: format!("local:{repository}#{}", pr.number),
            })
        } else if !pr.open {
            Ok(EffectObservation::NoEffect {
                provenance: format!("local:{repository}#{}:closed", pr.number),
            })
        } else {
            Ok(EffectObservation::Unknown)
        }
    }
}
