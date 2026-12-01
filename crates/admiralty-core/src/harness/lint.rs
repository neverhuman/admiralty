use crate::{
    compile_task_capsule,
    harness::{
        DEFAULT_MAX_CAPSULE_TOKENS, HarnessBaseExpectation, HarnessOrderSpec, HarnessPlanProposal,
        HarnessTaskKind, MAX_HARNESS_OWNED_PATHS, MAX_HARNESS_PLAN_TASKS, normalize_rel_path,
        paths_overlap, valid_safe_id,
    },
    safe_relative_path,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum HarnessLintSeverity {
    Error,
    Warning,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum HarnessLintCode {
    Pl001InvalidContract,
    Pl002DependencyCycleOrMissing,
    Pl003ParallelPathOverlap,
    Pl004ProtectedPathOwned,
    Pl005DisallowedCheckProgram,
    Pl006CheckPathInvalid,
    Pl007MissingOutcomeCoverage,
    Pl008BlockingQuestion,
    Pl009MissingTestForFeatureOrBugfix,
    Pl010CapsuleBudgetExceeded,
    Pl011TaskCountOrPathCapExceeded,
    Pl012SizeWarning,
    Pl013MultiOutcomeWarning,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HarnessLintDiagnostic {
    pub code: HarnessLintCode,
    pub severity: HarnessLintSeverity,
    pub task_key: Option<String>,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HarnessProjectLintPolicy {
    pub protected_paths: Vec<String>,
    pub granted_protected_paths: Vec<String>,
    pub allowed_check_programs: BTreeSet<String>,
    pub denied_check_programs: BTreeSet<String>,
    pub test_path_prefixes: Vec<String>,
    pub max_owned_paths: usize,
    pub max_check_timeout_secs: u32,
}

impl Default for HarnessProjectLintPolicy {
    fn default() -> Self {
        Self {
            protected_paths: vec![
                ".github".into(),
                "Cargo.lock".into(),
                "pnpm-lock.yaml".into(),
                "packages/contracts/generated".into(),
                "schemas".into(),
            ],
            granted_protected_paths: Vec::new(),
            allowed_check_programs: ["admiralty", "cargo", "pnpm", "git", "grep"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
            denied_check_programs: ["true", "echo", "test", "[", "sh", "bash", "zsh", ":"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
            test_path_prefixes: vec![
                "tests/".into(),
                "crates/".into(),
                "apps/dashboard/src/".into(),
            ],
            max_owned_paths: MAX_HARNESS_OWNED_PATHS,
            max_check_timeout_secs: 3_600,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HarnessLintPolicy {
    pub projects: BTreeMap<String, HarnessProjectLintPolicy>,
    pub max_tasks: usize,
    pub max_capsule_tokens: usize,
    pub require_base_fail_for_features: bool,
    pub warn_max_files: u16,
    pub warn_max_changed_lines: u32,
}

impl Default for HarnessLintPolicy {
    fn default() -> Self {
        Self {
            projects: BTreeMap::new(),
            max_tasks: MAX_HARNESS_PLAN_TASKS,
            max_capsule_tokens: DEFAULT_MAX_CAPSULE_TOKENS,
            require_base_fail_for_features: true,
            warn_max_files: 10,
            warn_max_changed_lines: 400,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HarnessLintReport {
    pub diagnostics: Vec<HarnessLintDiagnostic>,
    pub topological_order: Vec<String>,
}

impl HarnessLintReport {
    pub fn is_valid(&self) -> bool {
        !self
            .diagnostics
            .iter()
            .any(|diag| diag.severity == HarnessLintSeverity::Error)
    }

    pub fn errors(&self) -> impl Iterator<Item = &HarnessLintDiagnostic> {
        self.diagnostics
            .iter()
            .filter(|diag| diag.severity == HarnessLintSeverity::Error)
    }
}

fn push_diag(
    diagnostics: &mut Vec<HarnessLintDiagnostic>,
    code: HarnessLintCode,
    severity: HarnessLintSeverity,
    task_key: Option<&str>,
    message: impl Into<String>,
) {
    diagnostics.push(HarnessLintDiagnostic {
        code,
        severity,
        task_key: task_key.map(str::to_owned),
        message: message.into(),
    });
}

fn looks_like_test_path(path: &str, prefixes: &[String]) -> bool {
    let normalized = normalize_rel_path(path);
    let prefix_ok = prefixes.is_empty()
        || prefixes
            .iter()
            .any(|prefix| normalized.starts_with(&normalize_rel_path(prefix)));
    if !prefix_ok {
        return false;
    }
    normalized.contains("/tests/")
        || normalized.starts_with("tests/")
        || normalized.ends_with("_test.rs")
        || normalized.ends_with("_tests.rs")
        || normalized.ends_with(".test.ts")
        || normalized.ends_with(".test.tsx")
        || normalized.ends_with(".e2e.ts")
}

/// Runs deterministic static plan validation (`PL001`–`PL013`) with zero I/O.
pub fn lint_plan(
    spec: &HarnessOrderSpec,
    proposal: &HarnessPlanProposal,
    policy: &HarnessLintPolicy,
) -> HarnessLintReport {
    let mut diagnostics = Vec::new();
    let default_project_policy = HarnessProjectLintPolicy::default();

    if let Err(error) = spec.validate() {
        push_diag(
            &mut diagnostics,
            HarnessLintCode::Pl001InvalidContract,
            HarnessLintSeverity::Error,
            None,
            format!("order spec invalid: {error}"),
        );
    }
    if proposal.order_id != spec.order_id {
        push_diag(
            &mut diagnostics,
            HarnessLintCode::Pl001InvalidContract,
            HarnessLintSeverity::Error,
            None,
            "plan proposal order_id does not match order spec",
        );
    }
    if let Err(error) = proposal.validate_structure() {
        push_diag(
            &mut diagnostics,
            HarnessLintCode::Pl001InvalidContract,
            HarnessLintSeverity::Error,
            None,
            error.to_string(),
        );
    }
    if proposal.tasks.len() > policy.max_tasks {
        push_diag(
            &mut diagnostics,
            HarnessLintCode::Pl011TaskCountOrPathCapExceeded,
            HarnessLintSeverity::Error,
            None,
            format!(
                "plan has {} tasks, exceeding cap {}",
                proposal.tasks.len(),
                policy.max_tasks
            ),
        );
    }

    // PL008: blocking open questions prevent execution until resolved.
    for question in &proposal.questions {
        if question.blocking {
            push_diag(
                &mut diagnostics,
                HarnessLintCode::Pl008BlockingQuestion,
                HarnessLintSeverity::Error,
                None,
                format!(
                    "blocking open question {}: {}",
                    question.id, question.question
                ),
            );
        }
    }

    let target_projects: BTreeSet<&str> = spec
        .targets
        .iter()
        .map(|target| target.project_id.as_str())
        .collect();

    // Index tasks and run per-task contract, scope, check, test, and capsule checks.
    let mut by_key: BTreeMap<&str, usize> = BTreeMap::new();
    let mut covered_outcomes: BTreeSet<&str> = BTreeSet::new();

    for (idx, task) in proposal.tasks.iter().enumerate() {
        if !valid_safe_id(&task.key) {
            push_diag(
                &mut diagnostics,
                HarnessLintCode::Pl001InvalidContract,
                HarnessLintSeverity::Error,
                Some(&task.key),
                "task key must be a valid safe identifier",
            );
        }
        if by_key.insert(task.key.as_str(), idx).is_some() {
            push_diag(
                &mut diagnostics,
                HarnessLintCode::Pl001InvalidContract,
                HarnessLintSeverity::Error,
                Some(&task.key),
                "duplicate task key in plan proposal",
            );
        }
        if !target_projects.contains(task.project_id.as_str()) {
            push_diag(
                &mut diagnostics,
                HarnessLintCode::Pl001InvalidContract,
                HarnessLintSeverity::Error,
                Some(&task.key),
                format!(
                    "task targets unregistered project {}",
                    task.project_id.as_str()
                ),
            );
        }

        let proj_policy = policy
            .projects
            .get(task.project_id.as_str())
            .unwrap_or(&default_project_policy);

        if task.owned_paths.len() > proj_policy.max_owned_paths {
            push_diag(
                &mut diagnostics,
                HarnessLintCode::Pl011TaskCountOrPathCapExceeded,
                HarnessLintSeverity::Error,
                Some(&task.key),
                format!(
                    "task owns {} paths, exceeding limit {}",
                    task.owned_paths.len(),
                    proj_policy.max_owned_paths
                ),
            );
        }

        // PL004: protected paths cannot be owned unless explicitly granted.
        for owned in &task.owned_paths {
            for protected in &proj_policy.protected_paths {
                let explicitly_granted = proj_policy
                    .granted_protected_paths
                    .iter()
                    .any(|granted| paths_overlap(owned, granted));
                if !explicitly_granted && paths_overlap(owned, protected) {
                    push_diag(
                        &mut diagnostics,
                        HarnessLintCode::Pl004ProtectedPathOwned,
                        HarnessLintSeverity::Error,
                        Some(&task.key),
                        format!("owned path '{owned}' overlaps protected path '{protected}'"),
                    );
                }
            }
        }

        // PL005 & PL006: check program allow/deny and cwd validity.
        for check in &task.checks {
            let basename = check
                .program
                .rsplit('/')
                .next()
                .unwrap_or(check.program.as_str());
            if proj_policy.denied_check_programs.contains(basename)
                || proj_policy.denied_check_programs.contains(&check.program)
                || (!proj_policy.allowed_check_programs.is_empty()
                    && !proj_policy.allowed_check_programs.contains(&check.program))
            {
                push_diag(
                    &mut diagnostics,
                    HarnessLintCode::Pl005DisallowedCheckProgram,
                    HarnessLintSeverity::Error,
                    Some(&task.key),
                    format!(
                        "check '{}' uses disallowed program '{}'",
                        check.id, check.program
                    ),
                );
            }
            if !safe_relative_path(&check.cwd) || check.cwd.contains(':') {
                push_diag(
                    &mut diagnostics,
                    HarnessLintCode::Pl006CheckPathInvalid,
                    HarnessLintSeverity::Error,
                    Some(&task.key),
                    format!("check '{}' has invalid cwd '{}'", check.id, check.cwd),
                );
            }
            if check.timeout_secs == 0 || check.timeout_secs > proj_policy.max_check_timeout_secs {
                push_diag(
                    &mut diagnostics,
                    HarnessLintCode::Pl001InvalidContract,
                    HarnessLintSeverity::Error,
                    Some(&task.key),
                    format!(
                        "check '{}' timeout {}s outside 1..={}s",
                        check.id, check.timeout_secs, proj_policy.max_check_timeout_secs
                    ),
                );
            }
        }

        // PL009: Feature/Bugfix must own a test path and declare a base-failing check (when required).
        if matches!(
            task.kind,
            HarnessTaskKind::Feature | HarnessTaskKind::Bugfix
        ) {
            let owns_test = task
                .owned_paths
                .iter()
                .any(|path| looks_like_test_path(path, &proj_policy.test_path_prefixes));
            if !owns_test {
                push_diag(
                    &mut diagnostics,
                    HarnessLintCode::Pl009MissingTestForFeatureOrBugfix,
                    HarnessLintSeverity::Error,
                    Some(&task.key),
                    "feature/bugfix task must own at least one test file",
                );
            }
            if policy.require_base_fail_for_features
                && !task
                    .checks
                    .iter()
                    .any(|check| check.on_base == HarnessBaseExpectation::Fail)
            {
                push_diag(
                    &mut diagnostics,
                    HarnessLintCode::Pl009MissingTestForFeatureOrBugfix,
                    HarnessLintSeverity::Error,
                    Some(&task.key),
                    "feature/bugfix task must include at least one check with on_base = 'fail'",
                );
            }
        }

        // PL001 + PL010: Contract compilation and capsule token budget.
        match task.to_contract(
            &spec.root_id,
            &spec.order_id,
            "harness:trusted_local",
            false,
        ) {
            Ok(contract) => {
                if let Err(reason) =
                    compile_task_capsule(&contract, "plan-lint", policy.max_capsule_tokens)
                {
                    push_diag(
                        &mut diagnostics,
                        HarnessLintCode::Pl010CapsuleBudgetExceeded,
                        HarnessLintSeverity::Error,
                        Some(&task.key),
                        reason,
                    );
                }
            }
            Err(error) => {
                push_diag(
                    &mut diagnostics,
                    HarnessLintCode::Pl001InvalidContract,
                    HarnessLintSeverity::Error,
                    Some(&task.key),
                    error.to_string(),
                );
            }
        }

        // PL012 & PL013: advisory warnings.
        if task.size.files > policy.warn_max_files
            || task.size.changed_lines > policy.warn_max_changed_lines
        {
            push_diag(
                &mut diagnostics,
                HarnessLintCode::Pl012SizeWarning,
                HarnessLintSeverity::Warning,
                Some(&task.key),
                format!(
                    "task estimate ({} files, {} lines) exceeds recommended micro-task size",
                    task.size.files, task.size.changed_lines
                ),
            );
        }
        if task.covers.len() > 1 || task.title.to_ascii_lowercase().contains(" and ") {
            push_diag(
                &mut diagnostics,
                HarnessLintCode::Pl013MultiOutcomeWarning,
                HarnessLintSeverity::Warning,
                Some(&task.key),
                "task may bundle multiple outcomes; consider splitting",
            );
        }

        for outcome_id in &task.covers {
            covered_outcomes.insert(outcome_id.as_str());
        }
    }

    // Check final_checks against project allow/deny lists as well.
    for check in &proposal.final_checks {
        let basename = check
            .program
            .rsplit('/')
            .next()
            .unwrap_or(check.program.as_str());
        if default_project_policy
            .denied_check_programs
            .contains(basename)
        {
            push_diag(
                &mut diagnostics,
                HarnessLintCode::Pl005DisallowedCheckProgram,
                HarnessLintSeverity::Error,
                None,
                format!(
                    "final check '{}' uses disallowed program '{}'",
                    check.id, check.program
                ),
            );
        }
    }

    // PL007: outcome coverage + verbatim source_quote validation.
    for outcome in &spec.outcomes {
        if !covered_outcomes.contains(outcome.id.as_str()) {
            push_diag(
                &mut diagnostics,
                HarnessLintCode::Pl007MissingOutcomeCoverage,
                HarnessLintSeverity::Error,
                None,
                format!(
                    "required outcome '{}' is not covered by any task",
                    outcome.id
                ),
            );
        }
    }
    for outcome in &proposal.outcomes {
        if let Some(quote) = &outcome.source_quote
            && (quote.trim().is_empty() || !spec.request_text.contains(quote.as_str()))
        {
            push_diag(
                &mut diagnostics,
                HarnessLintCode::Pl007MissingOutcomeCoverage,
                HarnessLintSeverity::Error,
                None,
                format!(
                    "proposal outcome '{}' source_quote is not a verbatim substring of request_text",
                    outcome.id
                ),
            );
        }
    }

    // PL002: DAG validation (local + cross-project edges) via deterministic Kahn's sort.
    let mut in_degree: BTreeMap<&str, usize> = BTreeMap::new();
    let mut dependents: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    let mut all_deps: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for task in &proposal.tasks {
        in_degree.entry(task.key.as_str()).or_insert(0);
        all_deps.entry(task.key.as_str()).or_default();
        for dep in &task.depends_on {
            if let Some(&dep_idx) = by_key.get(dep.as_str()) {
                if proposal.tasks[dep_idx].project_id != task.project_id {
                    push_diag(
                        &mut diagnostics,
                        HarnessLintCode::Pl002DependencyCycleOrMissing,
                        HarnessLintSeverity::Error,
                        Some(&task.key),
                        format!(
                            "local depends_on '{dep}' belongs to another project; use cross_project_after"
                        ),
                    );
                }
                if all_deps
                    .entry(task.key.as_str())
                    .or_default()
                    .insert(dep.as_str())
                {
                    *in_degree.entry(task.key.as_str()).or_insert(0) += 1;
                    dependents
                        .entry(dep.as_str())
                        .or_default()
                        .insert(task.key.as_str());
                }
            } else {
                push_diag(
                    &mut diagnostics,
                    HarnessLintCode::Pl002DependencyCycleOrMissing,
                    HarnessLintSeverity::Error,
                    Some(&task.key),
                    format!("depends_on references missing task '{dep}'"),
                );
            }
        }
        for dep in &task.cross_project_after {
            if by_key.contains_key(dep.as_str()) {
                if all_deps
                    .entry(task.key.as_str())
                    .or_default()
                    .insert(dep.as_str())
                {
                    *in_degree.entry(task.key.as_str()).or_insert(0) += 1;
                    dependents
                        .entry(dep.as_str())
                        .or_default()
                        .insert(task.key.as_str());
                }
            } else {
                push_diag(
                    &mut diagnostics,
                    HarnessLintCode::Pl002DependencyCycleOrMissing,
                    HarnessLintSeverity::Error,
                    Some(&task.key),
                    format!("cross_project_after references missing task '{dep}'"),
                );
            }
        }
    }

    let mut ready: BTreeSet<&str> = in_degree
        .iter()
        .filter(|&(_, deg)| *deg == 0)
        .map(|(&key, _)| key)
        .collect();
    let mut topological_order = Vec::with_capacity(by_key.len());
    while let Some(next) = ready.pop_first() {
        topological_order.push(next.to_owned());
        if let Some(children) = dependents.get(next) {
            for &child in children {
                if let Some(deg) = in_degree.get_mut(child) {
                    *deg = deg.saturating_sub(1);
                    if *deg == 0 {
                        ready.insert(child);
                    }
                }
            }
        }
    }
    if topological_order.len() != by_key.len() {
        push_diag(
            &mut diagnostics,
            HarnessLintCode::Pl002DependencyCycleOrMissing,
            HarnessLintSeverity::Error,
            None,
            "plan dependency graph contains a cycle",
        );
    }

    // Compute transitive ancestors to enforce PL003 (disjoint owned_paths for parallel tasks).
    let mut ancestors: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for key in by_key.keys() {
        let mut visited = BTreeSet::new();
        let mut queue = VecDeque::new();
        if let Some(direct) = all_deps.get(key) {
            for &dep in direct {
                if visited.insert(dep) {
                    queue.push_back(dep);
                }
            }
        }
        while let Some(curr) = queue.pop_front() {
            if let Some(direct) = all_deps.get(curr) {
                for &dep in direct {
                    if visited.insert(dep) {
                        queue.push_back(dep);
                    }
                }
            }
        }
        ancestors.insert(*key, visited);
    }

    for i in 0..proposal.tasks.len() {
        for j in (i + 1)..proposal.tasks.len() {
            let a = &proposal.tasks[i];
            let b = &proposal.tasks[j];
            if a.project_id != b.project_id || a.key == b.key {
                continue;
            }
            let ordered = ancestors
                .get(a.key.as_str())
                .is_some_and(|set| set.contains(b.key.as_str()))
                || ancestors
                    .get(b.key.as_str())
                    .is_some_and(|set| set.contains(a.key.as_str()));
            if ordered {
                continue;
            }
            'pair: for pa in &a.owned_paths {
                for pb in &b.owned_paths {
                    if paths_overlap(pa, pb) {
                        push_diag(
                            &mut diagnostics,
                            HarnessLintCode::Pl003ParallelPathOverlap,
                            HarnessLintSeverity::Error,
                            Some(&a.key),
                            format!(
                                "parallel tasks '{}' and '{}' share overlapping owned paths '{}' and '{}'; add depends_on or split scope",
                                a.key, b.key, pa, pb
                            ),
                        );
                        break 'pair;
                    }
                }
            }
        }
    }

    HarnessLintReport {
        diagnostics,
        topological_order,
    }
}
