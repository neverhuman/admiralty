use admiralty_core::{ProjectId, RootId, harness::*, interfaces::DecimalU64};
use std::collections::BTreeMap;

fn base_spec() -> HarnessOrderSpec {
    HarnessOrderSpec {
        schema_version: HARNESS_SCHEMA_VERSION,
        order_id: "wo-lint".into(),
        root_id: RootId::new("root-lint").expect("valid root"),
        title: "Lint test order".into(),
        request_text: "Implement feature alpha and fix bug beta.".into(),
        targets: vec![HarnessOrderTarget {
            project_id: ProjectId::new("admiralty").expect("project"),
            base_ref: "origin/main".into(),
            deliver: HarnessDeliverMode::PullRequest,
        }],
        outcomes: vec![
            HarnessOutcomeSpec {
                id: "O1".into(),
                text: "Implement feature alpha".into(),
                source_quote: Some("Implement feature alpha".into()),
            },
            HarnessOutcomeSpec {
                id: "O2".into(),
                text: "Fix bug beta".into(),
                source_quote: Some("fix bug beta".into()),
            },
        ],
        budget: HarnessOrderBudget {
            max_cost_microusd: DecimalU64::new(10_000_000),
            max_input_tokens: DecimalU64::new(5_000_000),
            max_output_tokens: DecimalU64::new(1_000_000),
            max_wall_secs: 3_600,
            max_total_attempts: 20,
        },
        approval: HarnessApprovalMode::Review,
        requested_planner_profile: None,
        requested_worker_profile: None,
    }
}

fn task(key: &str, owned: &[&str], deps: &[&str], covers: &[&str]) -> HarnessPlannedTask {
    HarnessPlannedTask {
        key: key.into(),
        kind: HarnessTaskKind::Feature,
        project_id: ProjectId::new("admiralty").expect("project"),
        title: format!("Implement {key}"),
        objective: format!("Deliver {key} cleanly with tests"),
        non_goals: vec!["Do not change unrelated crates".into()],
        owned_paths: owned.iter().map(|s| (*s).to_owned()).collect(),
        forbidden_paths: vec![".github".into()],
        read_first: vec!["AGENTS.md".into()],
        depends_on: deps.iter().map(|s| (*s).to_owned()).collect(),
        cross_project_after: vec![],
        covers: covers.iter().map(|s| (*s).to_owned()).collect(),
        criteria: vec![HarnessProposedCriterion {
            id: "C1".into(),
            text: "Feature test passes".into(),
            check_ids: vec!["unit".into()],
        }],
        checks: vec![HarnessProposedCheck {
            id: "unit".into(),
            program: "admiralty".into(),
            args: vec![
                "check".into(),
                "run".into(),
                "--require-output".into(),
                "test ok".into(),
                "--".into(),
                "cargo".into(),
                "test".into(),
            ],
            cwd: ".".into(),
            timeout_secs: 300,
            on_base: HarnessBaseExpectation::Fail,
        }],
        difficulty: HarnessDifficulty::Simple,
        size: HarnessSizeEstimate {
            files: 2,
            changed_lines: 80,
        },
        required_capabilities: vec!["coding".into()],
        review: HarnessReviewMode::None,
    }
}

fn valid_proposal(spec: &HarnessOrderSpec) -> HarnessPlanProposal {
    let mut base_commits = BTreeMap::new();
    base_commits.insert("admiralty".into(), "a".repeat(40));
    HarnessPlanProposal {
        schema_version: HARNESS_SCHEMA_VERSION,
        order_id: spec.order_id.clone(),
        plan_revision: 1,
        base_commits,
        outcomes: spec.outcomes.clone(),
        tasks: vec![
            task(
                "alpha",
                &[
                    "crates/admiralty-core/src/alpha.rs",
                    "crates/admiralty-core/tests/alpha.rs",
                ],
                &[],
                &["O1"],
            ),
            task(
                "beta",
                &[
                    "crates/admiralty-core/src/beta.rs",
                    "crates/admiralty-core/tests/beta.rs",
                ],
                &[],
                &["O2"],
            ),
        ],
        final_checks: vec![HarnessProposedCheck {
            id: "matrix".into(),
            program: "pnpm".into(),
            args: vec!["check".into()],
            cwd: ".".into(),
            timeout_secs: 1800,
            on_base: HarnessBaseExpectation::Any,
        }],
        assumptions: vec![],
        questions: vec![],
    }
}

fn has_code(report: &HarnessLintReport, code: HarnessLintCode) -> bool {
    report.diagnostics.iter().any(|diag| diag.code == code)
}

#[test]
fn valid_parallel_plan_passes_lint_and_computes_topological_order() {
    let spec = base_spec();
    let proposal = valid_proposal(&spec);
    let report = lint_plan(&spec, &proposal, &HarnessLintPolicy::default());
    assert!(
        report.is_valid(),
        "unexpected errors: {:?}",
        report.diagnostics
    );
    assert_eq!(report.topological_order, vec!["alpha", "beta"]);
}

#[test]
fn pl002_detects_dependency_cycles_and_missing_dependencies() {
    let spec = base_spec();
    let mut cycle = valid_proposal(&spec);
    cycle.tasks[0].depends_on = vec!["beta".into()];
    cycle.tasks[1].depends_on = vec!["alpha".into()];
    let report = lint_plan(&spec, &cycle, &HarnessLintPolicy::default());
    assert!(!report.is_valid());
    assert!(has_code(
        &report,
        HarnessLintCode::Pl002DependencyCycleOrMissing
    ));

    let mut missing = valid_proposal(&spec);
    missing.tasks[0].depends_on = vec!["ghost".into()];
    let report = lint_plan(&spec, &missing, &HarnessLintPolicy::default());
    assert!(!report.is_valid());
    assert!(has_code(
        &report,
        HarnessLintCode::Pl002DependencyCycleOrMissing
    ));
}

#[test]
fn pl003_rejects_parallel_path_overlap_and_allows_ordered_overlap() {
    let spec = base_spec();
    let mut overlap = valid_proposal(&spec);
    overlap.tasks[1].owned_paths = vec![
        "crates/admiralty-core/src".into(),
        "crates/admiralty-core/tests/beta.rs".into(),
    ];
    let report = lint_plan(&spec, &overlap, &HarnessLintPolicy::default());
    assert!(!report.is_valid());
    assert!(has_code(&report, HarnessLintCode::Pl003ParallelPathOverlap));

    // Ordering beta after alpha resolves the parallel conflict.
    overlap.tasks[1].depends_on = vec!["alpha".into()];
    let report = lint_plan(&spec, &overlap, &HarnessLintPolicy::default());
    assert!(
        report.is_valid(),
        "ordered overlap should pass: {:?}",
        report.diagnostics
    );
}

#[test]
fn pl004_pl005_pl006_pl007_pl008_pl009_pl010_pl011_pl012_pl013_all_fire() {
    let spec = base_spec();
    let policy = HarnessLintPolicy::default();

    // PL004: protected path
    let mut p4 = valid_proposal(&spec);
    p4.tasks[0].owned_paths.push("Cargo.lock".into());
    assert!(has_code(
        &lint_plan(&spec, &p4, &policy),
        HarnessLintCode::Pl004ProtectedPathOwned
    ));

    // PL005: denied check program (`true` / `bash`)
    let mut p5 = valid_proposal(&spec);
    p5.tasks[0].checks[0].program = "true".into();
    assert!(has_code(
        &lint_plan(&spec, &p5, &policy),
        HarnessLintCode::Pl005DisallowedCheckProgram
    ));

    // PL006: invalid check cwd
    let mut p6 = valid_proposal(&spec);
    p6.tasks[0].checks[0].cwd = "../escape".into();
    assert!(has_code(
        &lint_plan(&spec, &p6, &policy),
        HarnessLintCode::Pl006CheckPathInvalid
    ));

    // PL007: missing outcome coverage
    let mut p7 = valid_proposal(&spec);
    p7.tasks[1].covers.clear();
    assert!(has_code(
        &lint_plan(&spec, &p7, &policy),
        HarnessLintCode::Pl007MissingOutcomeCoverage
    ));

    // PL008: blocking question
    let mut p8 = valid_proposal(&spec);
    p8.questions.push(HarnessOpenQuestion {
        id: "Q1".into(),
        question: "Which auth header?".into(),
        blocking: true,
        default_assumption: None,
    });
    assert!(has_code(
        &lint_plan(&spec, &p8, &policy),
        HarnessLintCode::Pl008BlockingQuestion
    ));

    // PL009: feature without test file or without on_base = fail
    let mut p9 = valid_proposal(&spec);
    p9.tasks[0].owned_paths = vec!["crates/admiralty-core/src/alpha.rs".into()];
    p9.tasks[0].checks[0].on_base = HarnessBaseExpectation::Any;
    assert!(has_code(
        &lint_plan(&spec, &p9, &policy),
        HarnessLintCode::Pl009MissingTestForFeatureOrBugfix
    ));

    // PL010: capsule budget exceeded
    let mut p10 = valid_proposal(&spec);
    p10.tasks[0].objective = "x".repeat(20_000);
    assert!(has_code(
        &lint_plan(&spec, &p10, &policy),
        HarnessLintCode::Pl010CapsuleBudgetExceeded
    ));

    // PL011: owned path cap exceeded
    let mut p11 = valid_proposal(&spec);
    p11.tasks[0].owned_paths = (0..15)
        .map(|i| format!("crates/admiralty-core/tests/f{i}.rs"))
        .collect();
    assert!(has_code(
        &lint_plan(&spec, &p11, &policy),
        HarnessLintCode::Pl011TaskCountOrPathCapExceeded
    ));

    // PL012 & PL013: warnings do NOT fail is_valid()
    let mut warn = valid_proposal(&spec);
    warn.tasks[0].size = HarnessSizeEstimate {
        files: 12,
        changed_lines: 600,
    };
    warn.tasks[0].title = "Implement alpha and cleanup".into();
    let report = lint_plan(&spec, &warn, &policy);
    assert!(report.is_valid(), "warnings alone must keep plan valid");
    assert!(has_code(&report, HarnessLintCode::Pl012SizeWarning));
    assert!(has_code(&report, HarnessLintCode::Pl013MultiOutcomeWarning));
}
