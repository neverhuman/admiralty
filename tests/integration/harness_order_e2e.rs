//! Gate 1 offline end-to-end work-order test:
//! - 5-task diamond DAG (a -> b, c -> d -> e)
//! - Planner attempt 1 proposes invalid overlapping parallel paths (PL003) -> repaired on attempt 2
//! - Task `b`: fails check on tier-0 attempt 1 -> escalates to tier-1 and succeeds
//! - Task `c`: hits ProviderQuota on attempt 1 (does NOT burn attempt or escalate tier!) -> succeeds on tier-0
//! - Task `d`: violates owned_paths scope on attempt 1 -> retries and succeeds
//! - Mid-run restart injected between planning, partial execution, and completion (Store reopened cleanly)
//! - 30-minute fake-clock idle period produces ZERO model launches (I11)
//! - Final assertions: 5/5 Accepted in Store, 5 sealed commits with Agent-* trailers on delivered PR/base,
//!   zero remaining worktrees, main checkout untouched!

use admiralty_core::{
    AttemptId, CheckSpec, DomainEvent, PrincipalId, ProjectId, RootId, SchedulingState,
    SourceIdentity, TaskId,
    harness::{
        HARNESS_SCHEMA_VERSION, HarnessApprovalMode, HarnessAttemptRecord, HarnessAttemptState,
        HarnessBaseExpectation, HarnessDeliverMode, HarnessDifficulty, HarnessLintPolicy,
        HarnessOrderBudget, HarnessOrderEvent, HarnessOrderSpec, HarnessOrderState,
        HarnessOrderTarget, HarnessOutcomeSpec, HarnessPlanProposal, HarnessPlannedTask,
        HarnessProjectLintPolicy, HarnessProposedCheck, HarnessProposedCriterion,
        HarnessReviewMode, HarnessRole, HarnessSizeEstimate, HarnessTaskKind, HarnessUsageTotals,
    },
    interfaces::DecimalU64,
};
use admiralty_harness::{
    CaptainProjectContext, CaptainRunner, CaptainRuntimeConfig, DecisionLedger, DeliveryOutcome,
    FakeClock, LocalExecutor, ProcessLivenessProbe, ProjectGate, install_trusted_local_authorities,
    reconcile_startup,
    verifier::{ReviewerRunConfig, VerifyError, verify_candidate_in_clean_lane},
};
use admiralty_runtime::{
    contract_checks::CheckRunConfig,
    integration::publisher::LocalForge,
    models::{ModelRegistry, ModelSpec, Provider},
    providers::adapter::{
        AdapterRegistry, PermissionProfile, ProbeCapabilities, ProbeReport, ProbeStatus,
    },
    session::SessionLimits,
    workspace::worktree::{DetachedRequest, WorktreeConfig, WorktreeManager},
};
use admiralty_store::{
    Store,
    harness::{
        HarnessCommand, HarnessCommandEnvelope, HarnessQuery, HarnessQueryResult,
        HarnessRoleSpendState,
    },
};
use serde_json::json;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
    time::Duration,
};

fn git(cwd: &Path, args: &[&str]) -> String {
    let out = Command::new("/usr/bin/git")
        .args(args)
        .current_dir(cwd)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C")
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn setup_gate1_repo(tmp: &Path) -> (PathBuf, PathBuf, String) {
    let bare = tmp.join("origin.git");
    let repo = tmp.join("repo");
    fs::create_dir_all(&bare).expect("bare");
    fs::create_dir_all(&repo).expect("repo");
    git(&bare, &["init", "--bare", "-b", "main"]);
    git(&repo, &["init", "-b", "main"]);
    fs::create_dir_all(repo.join("src")).expect("src");
    fs::create_dir_all(repo.join("tests")).expect("tests");
    fs::write(repo.join("src/mod_a.txt"), "init-a\n").expect("a");
    fs::write(repo.join("src/mod_b.txt"), "init-b\n").expect("b");
    fs::write(repo.join("src/mod_c.txt"), "init-c\n").expect("c");
    fs::write(repo.join("src/mod_d.txt"), "init-d\n").expect("d");
    fs::write(repo.join("src/mod_e.txt"), "init-e\n").expect("e");
    fs::write(repo.join("tests/spec.txt"), "init-tests\n").expect("tests");
    git(&repo, &["add", "."]);
    git(
        &repo,
        &[
            "-c",
            "user.name=Owner",
            "-c",
            "user.email=owner@example.com",
            "commit",
            "--no-gpg-sign",
            "-m",
            "gate1 initial",
        ],
    );
    git(
        &repo,
        &["remote", "add", "origin", bare.to_str().expect("bare")],
    );
    git(&repo, &["push", "-u", "origin", "main"]);
    let head = git(&repo, &["rev-parse", "HEAD"]);
    (repo, bare, head)
}

fn build_task(
    proj: &ProjectId,
    key: &str,
    owned: Vec<&str>,
    deps: Vec<&str>,
    covers: Vec<&str>,
    check_pattern: &str,
    check_file: &str,
) -> HarnessPlannedTask {
    HarnessPlannedTask {
        key: key.into(),
        kind: HarnessTaskKind::Feature,
        project_id: proj.clone(),
        title: format!("Implement module {key}"),
        objective: format!("Update {check_file} with marker {check_pattern}"),
        non_goals: vec!["Do not touch unrelated modules".into()],
        owned_paths: owned.into_iter().map(str::to_owned).collect(),
        forbidden_paths: vec!["Cargo.lock".into()],
        read_first: vec![check_file.into()],
        depends_on: deps.into_iter().map(str::to_owned).collect(),
        cross_project_after: Vec::new(),
        covers: covers.into_iter().map(str::to_owned).collect(),
        criteria: vec![HarnessProposedCriterion {
            id: format!("C-{key}"),
            text: format!("{check_file} contains {check_pattern}"),
            check_ids: vec![format!("chk-{key}")],
        }],
        checks: vec![HarnessProposedCheck {
            id: format!("chk-{key}"),
            program: "/usr/bin/grep".into(),
            args: vec!["-q".into(), check_pattern.into(), check_file.into()],
            cwd: ".".into(),
            timeout_secs: 30,
            on_base: HarnessBaseExpectation::Fail,
        }],
        difficulty: HarnessDifficulty::Simple,
        size: HarnessSizeEstimate {
            files: 2,
            changed_lines: 20,
        },
        required_capabilities: vec!["coding".into()],
        review: HarnessReviewMode::None,
    }
}

fn build_models_and_probes(fake_bin: &Path) -> (ModelRegistry, BTreeMap<String, ProbeReport>) {
    let adapters = AdapterRegistry::standard().with_fake();
    let adapter = adapters.get(&Provider::Fake).expect("fake adapter");
    let probe = adapter.probe(fake_bin, Duration::from_secs(5));

    let make_model = |id: &str, tier: i32, escalate: Option<&str>, pool: &str| ModelSpec {
        id: id.into(),
        label: id.into(),
        provider: Provider::Fake,
        provider_model: format!("fake/{id}"),
        tier,
        enabled: true,
        node_id: None,
        endpoint: None,
        credential_file_ref: None,
        max_concurrency: 4,
        capabilities: BTreeSet::from(["coding".into(), "planning".into()]),
        task_max_attempts: 1,
        escalate_to: escalate.map(str::to_owned),
        roles: BTreeSet::from(["worker".into(), "planner".into()]),
        pool: Some(pool.into()),
        effort: Some("medium".into()),
        efforts: vec!["low".into(), "medium".into(), "high".into()],
        program: Some(fake_bin.to_path_buf()),
        fallback_profiles: Vec::new(),
    };

    let models = ModelRegistry {
        schema_version: 1,
        revision: "1".into(),
        models: vec![
            make_model("worker-t0", 0, Some("worker-t1"), "pool-t0"),
            make_model("worker-t1", 1, None, "pool-t1"),
            make_model("planner-strong", 2, None, "pool-plan"),
        ],
    };
    models.validate().expect("valid models");

    let mut probes = BTreeMap::new();
    probes.insert("worker-t0".into(), probe.clone());
    probes.insert("worker-t1".into(), probe.clone());
    probes.insert("planner-strong".into(), probe);
    (models, probes)
}

#[test]
fn gate1_five_task_diamond_e2e_with_repair_escalation_quota_scope_restart_and_zero_idle_turns() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (repo, bare, base_head) = setup_gate1_repo(tmp.path());
    let state_dir = tmp.path().join("state");
    fs::create_dir_all(&state_dir).expect("state dir");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&state_dir, fs::Permissions::from_mode(0o700)).expect("chmod 0700");
    }
    let db_path = state_dir.join("admiralty.db");

    let proj = ProjectId::new("gate1-proj").expect("proj");
    let order_id = "wo-gate1";
    let outcomes = vec![
        HarnessOutcomeSpec {
            id: "O1".into(),
            text: "Foundation module A ready".into(),
            source_quote: Some("deliver module A".into()),
        },
        HarnessOutcomeSpec {
            id: "O2".into(),
            text: "Parallel branches B and C implemented".into(),
            source_quote: Some("branches B and C".into()),
        },
        HarnessOutcomeSpec {
            id: "O3".into(),
            text: "Join module D integrates B and C".into(),
            source_quote: Some("join in module D".into()),
        },
        HarnessOutcomeSpec {
            id: "O4".into(),
            text: "Final module E ships everything".into(),
            source_quote: Some("finalize in module E".into()),
        },
    ];
    let spec = HarnessOrderSpec {
        schema_version: HARNESS_SCHEMA_VERSION,
        order_id: order_id.into(),
        root_id: RootId::new("root-gate1").expect("root"),
        title: "Gate 1 five-task diamond".into(),
        request_text: "Please deliver module A, then parallel branches B and C, then join in module D, and finalize in module E.".into(),
        targets: vec![HarnessOrderTarget {
            project_id: proj.clone(),
            base_ref: "main".into(),
            deliver: HarnessDeliverMode::PullRequest,
        }],
        outcomes: outcomes.clone(),
        budget: HarnessOrderBudget {
            max_cost_microusd: DecimalU64::new(50_000_000),
            max_input_tokens: DecimalU64::new(5_000_000),
            max_output_tokens: DecimalU64::new(5_000_000),
            max_wall_secs: 7200,
            max_total_attempts: 25,
        },
        approval: HarnessApprovalMode::Auto,
        requested_planner_profile: Some("planner-strong".into()),
        requested_worker_profile: None,
    };

    // Invalid plan (attempt 1): parallel tasks b and c BOTH own src/mod_b.txt -> PL003 error!
    let mut base_commits = BTreeMap::new();
    base_commits.insert(proj.as_str().to_owned(), base_head.clone());

    let invalid_plan = HarnessPlanProposal {
        schema_version: HARNESS_SCHEMA_VERSION,
        order_id: order_id.into(),
        plan_revision: 1,
        base_commits: base_commits.clone(),
        outcomes: outcomes.clone(),
        tasks: vec![
            build_task(
                &proj,
                "a",
                vec!["src/mod_a.txt", "tests/a_test.rs"],
                vec![],
                vec!["O1"],
                "READY_A",
                "src/mod_a.txt",
            ),
            build_task(
                &proj,
                "b",
                vec!["src/mod_b.txt", "tests/b_test.rs"],
                vec!["a"],
                vec!["O2"],
                "READY_B",
                "src/mod_b.txt",
            ),
            // Overlaps src/mod_b.txt with parallel task b!
            build_task(
                &proj,
                "c",
                vec!["src/mod_b.txt", "src/mod_c.txt", "tests/c_test.rs"],
                vec!["a"],
                vec!["O2"],
                "READY_C",
                "src/mod_c.txt",
            ),
            build_task(
                &proj,
                "d",
                vec!["src/mod_d.txt", "tests/d_test.rs"],
                vec!["b", "c"],
                vec!["O3"],
                "READY_D",
                "src/mod_d.txt",
            ),
            build_task(
                &proj,
                "e",
                vec!["src/mod_e.txt", "tests/e_test.rs"],
                vec!["d"],
                vec!["O4"],
                "READY_E",
                "src/mod_e.txt",
            ),
        ],
        final_checks: vec![],
        assumptions: vec!["Gate 1 deterministic test".into()],
        questions: vec![],
    };

    // Repaired valid 5-task diamond plan (attempt 2): strictly disjoint parallel owned_paths!
    let valid_plan = HarnessPlanProposal {
        schema_version: HARNESS_SCHEMA_VERSION,
        order_id: order_id.into(),
        plan_revision: 1,
        base_commits,
        outcomes,
        tasks: vec![
            build_task(
                &proj,
                "a",
                vec!["src/mod_a.txt", "tests/a_test.rs"],
                vec![],
                vec!["O1"],
                "READY_A",
                "src/mod_a.txt",
            ),
            build_task(
                &proj,
                "b",
                vec!["src/mod_b.txt", "tests/b_test.rs"],
                vec!["a"],
                vec!["O2"],
                "READY_B",
                "src/mod_b.txt",
            ),
            build_task(
                &proj,
                "c",
                vec!["src/mod_c.txt", "tests/c_test.rs"],
                vec!["a"],
                vec!["O2"],
                "READY_C",
                "src/mod_c.txt",
            ),
            build_task(
                &proj,
                "d",
                vec!["src/mod_d.txt", "tests/d_test.rs"],
                vec!["b", "c"],
                vec!["O3"],
                "READY_D",
                "src/mod_d.txt",
            ),
            build_task(
                &proj,
                "e",
                vec!["src/mod_e.txt", "tests/e_test.rs"],
                vec!["d"],
                vec!["O4"],
                "READY_E",
                "src/mod_e.txt",
            ),
        ],
        final_checks: vec![HarnessProposedCheck {
            id: "final-all".into(),
            program: "/usr/bin/grep".into(),
            args: vec!["-q".into(), "READY_E".into(), "src/mod_e.txt".into()],
            cwd: ".".into(),
            timeout_secs: 30,
            on_base: HarnessBaseExpectation::Any,
        }],
        assumptions: vec!["Repaired parallel paths".into()],
        questions: vec![],
    };

    // Script file read by `admiralty-fake-agent` matching exact role/task/attempt/model env!
    let scripts_json = json!([
        {
            "match_env": {"ADMIRALTY_PLAN_ATTEMPT": "1"},
            "session_id": "plan-s1",
            "actions": [
                {"op": "write_file", "path": ".admiralty/out/plan.json", "content": serde_json::to_string(&invalid_plan).expect("invalid plan json")},
                {"op": "completed", "ok": true}
            ],
            "exit_code": 0
        },
        {
            "match_env": {"ADMIRALTY_PLAN_ATTEMPT": "2"},
            "session_id": "plan-s2",
            "actions": [
                {"op": "write_file", "path": ".admiralty/out/plan.json", "content": serde_json::to_string(&valid_plan).expect("valid plan json")},
                {"op": "completed", "ok": true}
            ],
            "exit_code": 0
        },
        {
            "match_env": {"ADMIRALTY_TASK_KEY": "a", "ADMIRALTY_ATTEMPT_NUMBER": "1"},
            "session_id": "wrk-a-1",
            "actions": [
                {"op": "write_file", "path": "src/mod_a.txt", "content": "READY_A\n"},
                {"op": "write_file", "path": "tests/a_test.rs", "content": "// test a\n"},
                {"op": "usage", "input_tokens": 100, "output_tokens": 40},
                {"op": "completed", "ok": true}
            ],
            "exit_code": 0
        },
        {
            // Task B attempt 1 (tier 0): writes WRONG content -> check fails -> escalates to worker-t1!
            "match_env": {"ADMIRALTY_TASK_KEY": "b", "ADMIRALTY_ATTEMPT_NUMBER": "1", "ADMIRALTY_MODEL_ID": "worker-t0"},
            "session_id": "wrk-b-1",
            "actions": [
                {"op": "write_file", "path": "src/mod_b.txt", "content": "BROKEN_B\n"},
                {"op": "completed", "ok": true}
            ],
            "exit_code": 0
        },
        {
            // Task B attempt 2: MUST be escalated to worker-t1!
            "match_env": {"ADMIRALTY_TASK_KEY": "b", "ADMIRALTY_ATTEMPT_NUMBER": "2", "ADMIRALTY_MODEL_ID": "worker-t1"},
            "session_id": "wrk-b-2",
            "actions": [
                {"op": "write_file", "path": "src/mod_b.txt", "content": "READY_B\n"},
                {"op": "write_file", "path": "tests/b_test.rs", "content": "// test b\n"},
                {"op": "completed", "ok": true}
            ],
            "exit_code": 0
        },
        {
            // Task C attempt 1 (tier 0): ProviderQuota -> MUST NOT consume attempt or escalate tier!
            "match_env": {"ADMIRALTY_TASK_KEY": "c", "ADMIRALTY_ATTEMPT_NUMBER": "1", "ADMIRALTY_MODEL_ID": "worker-t0"},
            "session_id": "wrk-c-1",
            "actions": [
                {"op": "rate_limited", "detail": "429 quota exceeded", "retry_after_secs": 30}
            ],
            "exit_code": 1
        },
        {
            // Task C attempt 2: MUST STILL run on worker-t0 (proving quota non-consumption I10)!
            "match_env": {"ADMIRALTY_TASK_KEY": "c", "ADMIRALTY_ATTEMPT_NUMBER": "2", "ADMIRALTY_MODEL_ID": "worker-t0"},
            "session_id": "wrk-c-2",
            "actions": [
                {"op": "write_file", "path": "src/mod_c.txt", "content": "READY_C\n"},
                {"op": "write_file", "path": "tests/c_test.rs", "content": "// test c\n"},
                {"op": "completed", "ok": true}
            ],
            "exit_code": 0
        },
        {
            // Task D attempt 1: writes OUT OF SCOPE (src/mod_a.txt) -> rejected with ScopeViolation!
            "match_env": {"ADMIRALTY_TASK_KEY": "d", "ADMIRALTY_ATTEMPT_NUMBER": "1"},
            "session_id": "wrk-d-1",
            "actions": [
                {"op": "write_file", "path": "src/mod_a.txt", "content": "STRAY_EDIT\n"},
                {"op": "write_file", "path": "src/mod_d.txt", "content": "READY_D\n"},
                {"op": "completed", "ok": true}
            ],
            "exit_code": 0
        },
        {
            // Task D attempt 2: stays strictly inside scope -> Accepted!
            "match_env": {"ADMIRALTY_TASK_KEY": "d", "ADMIRALTY_ATTEMPT_NUMBER": "2"},
            "session_id": "wrk-d-2",
            "actions": [
                {"op": "write_file", "path": "src/mod_d.txt", "content": "READY_D\n"},
                {"op": "write_file", "path": "tests/d_test.rs", "content": "// test d\n"},
                {"op": "completed", "ok": true}
            ],
            "exit_code": 0
        },
        {
            "match_env": {"ADMIRALTY_TASK_KEY": "e", "ADMIRALTY_ATTEMPT_NUMBER": "1"},
            "session_id": "wrk-e-1",
            "actions": [
                {"op": "write_file", "path": "src/mod_e.txt", "content": "READY_E\n"},
                {"op": "write_file", "path": "tests/e_test.rs", "content": "// test e\n"},
                {"op": "completed", "ok": true}
            ],
            "exit_code": 0
        }
    ]);
    let script_file = tmp.path().join("gate1_scripts.json");
    fs::write(
        &script_file,
        serde_json::to_string_pretty(&scripts_json).expect("scripts"),
    )
    .expect("write scripts");

    let fake_bin = PathBuf::from(env!("CARGO_BIN_EXE_admiralty-fake-agent"));
    let (models, probes) = build_models_and_probes(&fake_bin);
    let clock = Arc::new(FakeClock::from_epoch_secs(1_796_126_400));

    let build_runner = || -> CaptainRunner {
        let boot = Store::open(&db_path).expect("boot store");
        let ledger = Arc::new(DecisionLedger::from_store(&boot).expect("rebuild ledger"));
        drop(boot);
        let auth = install_trusted_local_authorities(Arc::clone(&ledger));
        let store = Store::open_with_startup_authorities(&db_path, auth).expect("open store");

        let adapters = Arc::new(AdapterRegistry::standard().with_fake());
        let executor = Arc::new(
            LocalExecutor::new(
                state_dir.clone(),
                adapters,
                SessionLimits::harness_default(),
                Vec::new(),
            )
            .expect("exec"),
        );
        let wt_mgr = WorktreeManager::new(WorktreeConfig {
            min_free_disk_bytes: 0,
            max_active_lanes_per_project: 12,
            git_timeout: Duration::from_secs(30),
        })
        .expect("wt");

        let mut allowed_progs = BTreeSet::new();
        allowed_progs.insert("/usr/bin/grep".into());
        allowed_progs.insert("grep".into());

        let mut lint_projects = BTreeMap::new();
        lint_projects.insert(
            proj.as_str().to_owned(),
            HarnessProjectLintPolicy {
                allowed_check_programs: allowed_progs.clone(),
                ..HarnessProjectLintPolicy::default()
            },
        );
        let lint_policy = HarnessLintPolicy {
            projects: lint_projects,
            ..HarnessLintPolicy::default()
        };

        let mut worker_env = BTreeMap::new();
        worker_env.insert(
            "FAKE_AGENT_SCRIPT".into(),
            script_file.to_string_lossy().into_owned(),
        );

        let proj_ctx = CaptainProjectContext {
            project_id: proj.clone(),
            repo_path: repo.clone(),
            forge: admiralty_harness::ProjectForge::Github,
            repository_slug: "neverhuman/admiralty".into(),
            remote_name: "origin".into(),
            base_ref: "main".into(),
            worktree_root: None,
            permissions: PermissionProfile::WorkspaceWrite,
            allow_bypass: false,
            protected_paths: vec![".github".into(), "Cargo.lock".into()],
            allowed_check_programs: vec!["/usr/bin/grep".into(), "grep".into()],
            snapshot_exclude: Vec::new(),
            infra_exit_codes: BTreeSet::new(),
            integration_checks: Vec::new(),
            final_checks: vec![CheckSpec {
                id: "proj-final".into(),
                program: "/usr/bin/grep".into(),
                args: vec!["-q".into(), "READY_A".into(), "src/mod_a.txt".into()],
                cwd: ".".into(),
                timeout_secs: 30,
            }],
            check_config: CheckRunConfig {
                allowed_programs: allowed_progs,
                ..CheckRunConfig::default()
            },
            worker_env,
            auth_env_passthrough: Vec::new(),
            auto_merge: true,
            worker_deadline: Duration::from_secs(60),
        };

        let cfg = CaptainRuntimeConfig {
            models: models.clone(),
            probes: probes.clone(),
            planner_model_id: "planner-strong".into(),
            planner_effort: "high".into(),
            captain_model_id: None,
            captain_effort: "medium".into(),
            worker_default_effort: "medium".into(),
            lint_policy,
            run_baseline: true,
            max_plan_repairs: 2,
            max_attempts_per_task: 4,
            max_parallel_workers: 2,
            simulated: false,
        };

        CaptainRunner::new(
            store,
            ledger,
            wt_mgr,
            executor,
            Arc::new(ProjectGate::new()),
            Arc::clone(&clock) as Arc<dyn admiralty_harness::Clock>,
            cfg,
            vec![proj_ctx],
        )
        .expect("captain runner")
    };

    let mut forge = LocalForge::new(bare.clone());

    // Phase 1: Submit + Plan (attempt 1 rejected by PL003 -> repaired cleanly on attempt 2!)
    {
        let captain1 = build_runner();
        captain1.submit_order(spec).expect("submit order");
        let (planned, _proposal, planner_runs) = captain1.plan_order(order_id).expect("plan order");
        assert_eq!(planner_runs, 2, "invalid plan should repair on attempt 2");
        assert_eq!(planned.state, HarnessOrderState::Running);

        // Execute first 2 worker steps, then simulate a daemon crash/restart by dropping captain1!
        let partial = captain1
            .run_to_completion(order_id, Some(&mut forge), Some(2))
            .expect("partial run");
        assert_eq!(partial.final_state, "running");
    }

    // Phase 2: Reopen Store + rebuild DecisionLedger + CaptainRunner mid-run and finish!
    let captain2 = build_runner();
    let final_report = captain2
        .run_to_completion(order_id, Some(&mut forge), None)
        .expect("resumed run to completion");
    assert_eq!(final_report.final_state, "delivered");
    assert_eq!(final_report.tasks_accepted, 5);
    assert_eq!(final_report.deliveries.len(), 1);
    assert!(matches!(
        &final_report.deliveries[0],
        DeliveryOutcome::DeliveredPullRequest { pull, .. } if pull.merged && pull.pr_number == 1
    ));

    // Verify 30-minute fake-clock idle period executes ZERO model launches (I11)!
    let launches_before_idle = captain2.total_model_launches();
    for _ in 0..30 {
        clock.advance(Duration::from_secs(60));
        let st = captain2.idle_tick(order_id).expect("idle tick");
        assert_eq!(st, HarnessOrderState::Delivered);
    }
    assert_eq!(
        captain2.total_model_launches(),
        launches_before_idle,
        "30-minute idle period MUST produce 0 model launches"
    );
    drop(captain2);

    // Inspect Store & Git assertions:
    // 1. All 5 tasks Accepted in Store projection
    // 2. Task `c` attempt 1 has counted_attempt == false (quota non-consumption I10)
    // 3. Task `b` attempt 2 ran on escalated `worker-t1`
    // 4. Bare origin `main` received all 5 sealed commits with Agent-* trailers
    // 5. Zero remaining worktrees under `.agent/worktrees` and primary checkout untouched (I11)!
    let verify_store = Store::open(&db_path).expect("reopen verify store");
    let snap = verify_store.snapshot().expect("snap");
    for key in ["a", "b", "c", "d", "e"] {
        let tid = TaskId::new(format!("{order_id}.{key}")).expect("tid");
        assert_eq!(
            snap.projection.tasks[&tid].state,
            SchedulingState::Accepted,
            "task {key} must be Accepted"
        );
    }
    let HarnessQueryResult::Attempts(attempts) = verify_store
        .harness_query(HarnessQuery::ListAttempts {
            order_id: order_id.into(),
            task_id: None,
        })
        .expect("attempts")
    else {
        panic!("expected attempts");
    };
    let c1 = attempts
        .iter()
        .find(|a| a.task_id.as_str() == "wo-gate1.c" && a.attempt_number == 1)
        .expect("c attempt 1");
    assert!(
        !c1.counted_attempt,
        "ProviderQuota must NOT consume attempt (I10)"
    );
    let c2 = attempts
        .iter()
        .find(|a| a.task_id.as_str() == "wo-gate1.c" && a.attempt_number == 2)
        .expect("c attempt 2");
    assert_eq!(
        c2.profile_id, "worker-t0",
        "ProviderQuota must NOT escalate tier"
    );
    let b2 = attempts
        .iter()
        .find(|a| a.task_id.as_str() == "wo-gate1.b" && a.attempt_number == 2)
        .expect("b attempt 2");
    assert_eq!(
        b2.profile_id, "worker-t1",
        "CheckFailed at tier cap must escalate to worker-t1"
    );

    // Verify bare origin main has 5 sealed commits with trailers
    let commit_count = git(
        &bare,
        &[
            "rev-list",
            "--count",
            &format!("{base_head}..refs/heads/main"),
        ],
    );
    assert_eq!(commit_count, "5");
    let bare_log = git(
        &bare,
        &[
            "log",
            "--format=%B",
            &format!("{base_head}..refs/heads/main"),
        ],
    );
    for key in ["a", "b", "c", "d", "e"] {
        assert!(
            bare_log.contains(&format!("Agent-Task: wo-gate1.{key}")),
            "missing Agent-Task trailer for {key}"
        );
    }

    // Zero active harness worktrees left behind + main checkout clean and untouched!
    let wt_list = git(&repo, &["worktree", "list", "--porcelain"]);
    assert_eq!(
        wt_list
            .lines()
            .filter(|l| l.starts_with("worktree "))
            .count(),
        1,
        "all temporary harness worktrees must be retired:\n{wt_list}"
    );
    assert_eq!(git(&repo, &["rev-parse", "HEAD"]), base_head);
    assert_eq!(git(&repo, &["status", "--porcelain=v1"]), "");
}

struct AlwaysDeadProbe;

impl ProcessLivenessProbe for AlwaysDeadProbe {
    fn is_alive(&self, _pid: u32, _expected_starttime: Option<u64>) -> bool {
        false
    }
}

fn uncapped_codex_model_and_probe() -> (ModelSpec, ProbeReport) {
    let model = ModelSpec {
        id: "codex-uncapped".into(),
        label: "Codex Uncapped".into(),
        provider: Provider::CodexCli,
        provider_model: "gpt-5.4".into(),
        tier: 0,
        enabled: true,
        node_id: None,
        endpoint: None,
        credential_file_ref: None,
        max_concurrency: 2,
        capabilities: BTreeSet::from(["coding".into(), "planning".into()]),
        task_max_attempts: 1,
        escalate_to: None,
        roles: BTreeSet::from([
            "worker".into(),
            "planner".into(),
            "captain".into(),
            "reviewer".into(),
        ]),
        pool: Some("pool-codex".into()),
        effort: Some("medium".into()),
        efforts: vec!["medium".into()],
        program: Some(PathBuf::from("/usr/bin/codex")),
        fallback_profiles: Vec::new(),
    };
    let probe = ProbeReport {
        provider: Provider::CodexCli,
        program: PathBuf::from("/usr/bin/codex"),
        status: ProbeStatus::Ready,
        observed_version: Some("codex-cli 0.172.0".into()),
        capabilities: ProbeCapabilities {
            stream_json: true,
            supports_resume: true,
            supports_output_schema: true,
            supports_budget_cap: false,
            supports_turn_cap: false,
            supports_mcp_config: false,
            supported_permissions: BTreeSet::from([
                PermissionProfile::ReadOnly,
                PermissionProfile::WorkspaceWrite,
            ]),
            detected_flags: BTreeSet::new(),
        },
        notes: Vec::new(),
    };
    (model, probe)
}

fn make_fake_role_model(id: &str, tier: i32, fake_bin: &Path) -> ModelSpec {
    ModelSpec {
        id: id.into(),
        label: id.into(),
        provider: Provider::Fake,
        provider_model: format!("fake/{id}"),
        tier,
        enabled: true,
        node_id: None,
        endpoint: None,
        credential_file_ref: None,
        max_concurrency: 2,
        capabilities: BTreeSet::from(["coding".into(), "planning".into()]),
        task_max_attempts: 1,
        escalate_to: None,
        roles: BTreeSet::from([
            "worker".into(),
            "planner".into(),
            "captain".into(),
            "reviewer".into(),
        ]),
        pool: Some(format!("pool-{id}")),
        effort: Some("medium".into()),
        efforts: vec!["low".into(), "medium".into(), "high".into()],
        program: Some(fake_bin.to_path_buf()),
        fallback_profiles: Vec::new(),
    }
}

#[test]
fn multi_role_budget_accounting_settles_failures_and_enforces_order_ceiling() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (repo, bare, base_head) = setup_gate1_repo(tmp.path());
    let state_dir = tmp.path().join("state");
    fs::create_dir_all(&state_dir).expect("state dir");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&state_dir, fs::Permissions::from_mode(0o700)).expect("chmod 0700");
    }
    let db_path = state_dir.join("budget.db");

    let proj = ProjectId::new("budget-proj").expect("proj");
    let order_id = "wo-budget";
    let outcomes = vec![HarnessOutcomeSpec {
        id: "O1".into(),
        text: "Module A updated".into(),
        source_quote: Some("deliver module A".into()),
    }];
    let spec = HarnessOrderSpec {
        schema_version: HARNESS_SCHEMA_VERSION,
        order_id: order_id.into(),
        root_id: RootId::new("root-budget").expect("root"),
        title: "Multi-role budget qualification".into(),
        request_text: "Please deliver module A under strict $1.00 budget across all roles.".into(),
        targets: vec![HarnessOrderTarget {
            project_id: proj.clone(),
            base_ref: "main".into(),
            deliver: HarnessDeliverMode::LocalFastForward,
        }],
        outcomes: outcomes.clone(),
        budget: HarnessOrderBudget {
            max_cost_microusd: DecimalU64::new(1_000_000),
            max_input_tokens: DecimalU64::new(500_000),
            max_output_tokens: DecimalU64::new(500_000),
            max_wall_secs: 3600,
            max_total_attempts: 10,
        },
        approval: HarnessApprovalMode::Auto,
        requested_planner_profile: Some("planner-1".into()),
        requested_worker_profile: Some("worker-1".into()),
    };

    let mut base_commits = BTreeMap::new();
    base_commits.insert(proj.as_str().to_owned(), base_head.clone());

    let invalid_plan = HarnessPlanProposal {
        schema_version: HARNESS_SCHEMA_VERSION,
        order_id: order_id.into(),
        plan_revision: 1,
        base_commits: base_commits.clone(),
        outcomes: outcomes.clone(),
        tasks: vec![
            build_task(
                &proj,
                "a",
                vec!["src/mod_a.txt"],
                vec![],
                vec!["O1"],
                "READY_A",
                "src/mod_a.txt",
            ),
            // Overlaps src/mod_a.txt -> PL003 failure on planner attempt 1.
            build_task(
                &proj,
                "b",
                vec!["src/mod_a.txt"],
                vec![],
                vec!["O1"],
                "READY_B",
                "src/mod_b.txt",
            ),
        ],
        final_checks: Vec::new(),
        assumptions: vec!["Invalid overlap plan".into()],
        questions: Vec::new(),
    };
    let valid_plan = HarnessPlanProposal {
        schema_version: HARNESS_SCHEMA_VERSION,
        order_id: order_id.into(),
        plan_revision: 1,
        base_commits,
        outcomes,
        tasks: vec![build_task(
            &proj,
            "a",
            vec!["src/mod_a.txt", "tests/a_test.rs"],
            vec![],
            vec!["O1"],
            "READY_A",
            "src/mod_a.txt",
        )],
        final_checks: Vec::new(),
        assumptions: vec!["Repaired single task plan".into()],
        questions: Vec::new(),
    };

    let scripts_json = json!([
        {
            // Planner attempt 1 fails PL003 after spending 150_000 microusd.
            "match_env": {"ADMIRALTY_PLAN_ATTEMPT": "1"},
            "session_id": "plan-fail-1",
            "actions": [
                {"op": "write_file", "path": ".admiralty/out/plan.json", "content": serde_json::to_string(&invalid_plan).expect("invalid plan")},
                {"op": "usage", "input_tokens": 50, "output_tokens": 20, "cost_microusd": 150000, "cumulative": true},
                {"op": "completed", "ok": true}
            ],
            "exit_code": 0
        },
        {
            // Planner attempt 2 succeeds after spending 100_000 microusd (ceiling must be 850_000).
            "match_env": {"ADMIRALTY_PLAN_ATTEMPT": "2"},
            "session_id": "plan-ok-2",
            "actions": [
                {"op": "write_file", "path": ".admiralty/out/plan.json", "content": serde_json::to_string(&valid_plan).expect("valid plan")},
                {"op": "usage", "input_tokens": 40, "output_tokens": 20, "cost_microusd": 100000, "cumulative": true},
                {"op": "completed", "ok": true}
            ],
            "exit_code": 0
        },
        {
            // Worker attempt 1 hits ProviderQuota after spending 200_000 microusd (settled on failure!).
            "match_env": {"ADMIRALTY_TASK_KEY": "a", "ADMIRALTY_ATTEMPT_NUMBER": "1"},
            "session_id": "wrk-quota-1",
            "actions": [
                {"op": "usage", "input_tokens": 60, "output_tokens": 10, "cost_microusd": 200000, "cumulative": true},
                {"op": "rate_limited", "detail": "429 quota exceeded", "retry_after_secs": 30}
            ],
            "exit_code": 1
        },
        {
            // Worker attempt 2 writes broken content -> CheckFailed -> triggers AskCaptain! Spends 150_000.
            "match_env": {"ADMIRALTY_TASK_KEY": "a", "ADMIRALTY_ATTEMPT_NUMBER": "2"},
            "session_id": "wrk-fail-2",
            "actions": [
                {"op": "write_file", "path": "src/mod_a.txt", "content": "BROKEN_A\n"},
                {"op": "usage", "input_tokens": 80, "output_tokens": 30, "cost_microusd": 150000, "cumulative": true},
                {"op": "completed", "ok": true}
            ],
            "exit_code": 0
        },
        {
            // Worker attempt 3 succeeds after Captain ReviseTask guidance! Spends 180_000.
            "match_env": {"ADMIRALTY_TASK_KEY": "a", "ADMIRALTY_ATTEMPT_NUMBER": "3"},
            "session_id": "wrk-ok-3",
            "actions": [
                {"op": "write_file", "path": "src/mod_a.txt", "content": "READY_A\n"},
                {"op": "write_file", "path": "tests/a_test.rs", "content": "// test a\n"},
                {"op": "usage", "input_tokens": 70, "output_tokens": 30, "cost_microusd": 180000, "cumulative": true},
                {"op": "completed", "ok": true}
            ],
            "exit_code": 0
        },
        {
            // Captain decision job (matches when neither PLAN_ATTEMPT nor TASK_KEY is set).
            "match_env": {"ADMIRALTY_ROLE_TEST": "budget"},
            "session_id": "cap-dec-1",
            "actions": [
                {"op": "write_file", "path": ".admiralty/out/decision.json", "content": "{\"action\":\"revise_task\",\"rationale\":\"write exact marker\",\"updated_objective\":\"write READY_A\",\"extra_note\":\"Write READY_A to src/mod_a.txt\"}"},
                {"op": "usage", "input_tokens": 30, "output_tokens": 20, "cost_microusd": 120000, "cumulative": true},
                {"op": "completed", "ok": true}
            ],
            "exit_code": 0
        }
    ]);
    let script_file = tmp.path().join("budget_scripts.json");
    fs::write(
        &script_file,
        serde_json::to_string_pretty(&scripts_json).expect("scripts"),
    )
    .expect("write scripts");

    let fake_bin = PathBuf::from(env!("CARGO_BIN_EXE_admiralty-fake-agent"));
    let adapters = Arc::new(AdapterRegistry::standard().with_fake());
    let fake_probe = adapters
        .get(&Provider::Fake)
        .expect("fake")
        .probe(&fake_bin, Duration::from_secs(5));

    let mut worker_model = make_fake_role_model("worker-1", 0, &fake_bin);
    worker_model.task_max_attempts = 2;
    let models = ModelRegistry {
        schema_version: 1,
        revision: "1".into(),
        models: vec![
            worker_model,
            make_fake_role_model("planner-1", 1, &fake_bin),
            make_fake_role_model("captain-1", 2, &fake_bin),
        ],
    };
    models.validate().expect("valid models");
    let probes = BTreeMap::from([
        ("worker-1".into(), fake_probe.clone()),
        ("planner-1".into(), fake_probe.clone()),
        ("captain-1".into(), fake_probe.clone()),
    ]);

    let boot = Store::open(&db_path).expect("boot");
    let ledger = Arc::new(DecisionLedger::from_store(&boot).expect("ledger"));
    drop(boot);
    let store = Store::open_with_startup_authorities(
        &db_path,
        install_trusted_local_authorities(Arc::clone(&ledger)),
    )
    .expect("store");
    let executor = Arc::new(
        LocalExecutor::new(
            state_dir.clone(),
            Arc::clone(&adapters),
            SessionLimits::harness_default(),
            Vec::new(),
        )
        .expect("executor"),
    );
    let wt_mgr = WorktreeManager::new(WorktreeConfig {
        min_free_disk_bytes: 0,
        max_active_lanes_per_project: 8,
        git_timeout: Duration::from_secs(30),
    })
    .expect("wt_mgr");

    let allowed_progs = BTreeSet::from(["/usr/bin/grep".into(), "grep".into()]);
    let lint_policy = HarnessLintPolicy {
        projects: BTreeMap::from([(
            proj.as_str().to_owned(),
            HarnessProjectLintPolicy {
                allowed_check_programs: allowed_progs.clone(),
                ..HarnessProjectLintPolicy::default()
            },
        )]),
        ..HarnessLintPolicy::default()
    };
    let worker_env = BTreeMap::from([
        (
            "FAKE_AGENT_SCRIPT".into(),
            script_file.to_string_lossy().into_owned(),
        ),
        ("ADMIRALTY_ROLE_TEST".into(), "budget".into()),
    ]);
    let proj_ctx = CaptainProjectContext {
        project_id: proj.clone(),
        repo_path: repo.clone(),
        forge: admiralty_harness::ProjectForge::Github,
        repository_slug: "neverhuman/admiralty".into(),
        remote_name: "origin".into(),
        base_ref: "main".into(),
        worktree_root: None,
        permissions: PermissionProfile::WorkspaceWrite,
        allow_bypass: false,
        protected_paths: vec![".github".into()],
        allowed_check_programs: vec!["/usr/bin/grep".into(), "grep".into()],
        snapshot_exclude: Vec::new(),
        infra_exit_codes: BTreeSet::new(),
        integration_checks: Vec::new(),
        final_checks: Vec::new(),
        check_config: CheckRunConfig {
            allowed_programs: allowed_progs,
            ..CheckRunConfig::default()
        },
        worker_env,
        auth_env_passthrough: Vec::new(),
        auto_merge: true,
        worker_deadline: Duration::from_secs(60),
    };
    let clock = Arc::new(FakeClock::from_epoch_secs(1_796_126_400));
    let captain = CaptainRunner::new(
        store.clone(),
        Arc::clone(&ledger),
        wt_mgr.clone(),
        Arc::clone(&executor),
        Arc::new(ProjectGate::new()),
        clock,
        CaptainRuntimeConfig {
            models,
            probes,
            planner_model_id: "planner-1".into(),
            planner_effort: "medium".into(),
            captain_model_id: Some("captain-1".into()),
            captain_effort: "medium".into(),
            worker_default_effort: "medium".into(),
            lint_policy,
            run_baseline: true,
            max_plan_repairs: 2,
            max_attempts_per_task: 1,
            max_parallel_workers: 1,
            simulated: false,
        },
        vec![proj_ctx],
    )
    .expect("captain");

    let mut forge = LocalForge::new(bare);
    captain.submit_order(spec).expect("submit");
    let (_planned, _proposal, planner_runs) = captain.plan_order(order_id).expect("plan");
    assert_eq!(planner_runs, 2);

    let report = captain
        .run_to_completion(order_id, Some(&mut forge), None)
        .expect("run");
    assert_eq!(report.final_state, "delivered");
    assert_eq!(report.tasks_accepted, 1);
    assert_eq!(report.worker_launches, 3);
    assert_eq!(report.decision_runs, 1);

    // Verify exact ceilings & settled costs across Planner, Captain, and Worker!
    let HarnessQueryResult::RoleSpend(role_runs) = store
        .harness_query(HarnessQuery::ListRoleSpend {
            order_id: order_id.into(),
        })
        .expect("role spend")
    else {
        panic!("expected role spend");
    };
    assert_eq!(role_runs.len(), 3);
    assert_eq!(role_runs[0].role, HarnessRole::Planner);
    assert_eq!(role_runs[0].state, HarnessRoleSpendState::Settled);
    assert_eq!(role_runs[0].ceiling_microusd.get(), 1_000_000);
    assert_eq!(
        role_runs[0]
            .usage
            .cost_microusd
            .as_ref()
            .map(DecimalU64::get),
        Some(150_000)
    );
    assert_eq!(role_runs[1].role, HarnessRole::Planner);
    assert_eq!(role_runs[1].ceiling_microusd.get(), 850_000);
    assert_eq!(
        role_runs[1]
            .usage
            .cost_microusd
            .as_ref()
            .map(DecimalU64::get),
        Some(100_000)
    );
    assert_eq!(role_runs[2].role, HarnessRole::Captain);
    assert_eq!(role_runs[2].ceiling_microusd.get(), 400_000);
    assert_eq!(
        role_runs[2]
            .usage
            .cost_microusd
            .as_ref()
            .map(DecimalU64::get),
        Some(120_000)
    );

    let HarnessQueryResult::Attempts(attempts) = store
        .harness_query(HarnessQuery::ListAttempts {
            order_id: order_id.into(),
            task_id: None,
        })
        .expect("attempts")
    else {
        panic!("expected attempts");
    };
    assert_eq!(attempts.len(), 3);
    let costs: Vec<Option<u64>> = attempts
        .iter()
        .map(|a| a.usage.cost_microusd.as_ref().map(DecimalU64::get))
        .collect();
    assert_eq!(costs, vec![Some(200_000), Some(150_000), Some(180_000)]);

    // Exercise Reviewer role budget reservation, settlement on request_changes,
    // budget exhaustion block, and uncapped provider block.
    let rev_order_id = "wo-rev-budget";
    let rev_spec = HarnessOrderSpec {
        schema_version: HARNESS_SCHEMA_VERSION,
        order_id: rev_order_id.into(),
        root_id: RootId::new("root-rev-budget").expect("root"),
        title: "Reviewer budget".into(),
        request_text: "Verify reviewer budget accounting".into(),
        targets: vec![HarnessOrderTarget {
            project_id: proj.clone(),
            base_ref: "main".into(),
            deliver: HarnessDeliverMode::LocalFastForward,
        }],
        outcomes: vec![HarnessOutcomeSpec {
            id: "O1".into(),
            text: "Reviewed".into(),
            source_quote: None,
        }],
        budget: HarnessOrderBudget {
            max_cost_microusd: DecimalU64::new(500_000),
            max_input_tokens: DecimalU64::new(100_000),
            max_output_tokens: DecimalU64::new(100_000),
            max_wall_secs: 3600,
            max_total_attempts: 4,
        },
        approval: HarnessApprovalMode::Auto,
        requested_planner_profile: None,
        requested_worker_profile: None,
    };
    let now = "2026-12-01T12:00:00Z";
    store
        .harness(HarnessCommandEnvelope {
            command_id: "rev-create".into(),
            observed_utc: now.into(),
            command: HarnessCommand::CreateOrder { spec: rev_spec },
        })
        .expect("create rev order");
    store
        .harness(HarnessCommandEnvelope {
            command_id: "rev-plan".into(),
            observed_utc: now.into(),
            command: HarnessCommand::TransitionOrder {
                order_id: rev_order_id.into(),
                expected_revision: DecimalU64::new(1),
                expected_captain_epoch: DecimalU64::new(1),
                event: HarnessOrderEvent::StartPlanning,
            },
        })
        .expect("planning");
    store
        .harness(HarnessCommandEnvelope {
            command_id: "rev-running".into(),
            observed_utc: now.into(),
            command: HarnessCommand::TransitionOrder {
                order_id: rev_order_id.into(),
                expected_revision: DecimalU64::new(2),
                expected_captain_epoch: DecimalU64::new(1),
                event: HarnessOrderEvent::PlanReady {
                    needs_review: false,
                },
            },
        })
        .expect("running");

    let rev_att = AttemptId::new("att-rev-1").expect("att");
    let rev_task = build_task(
        &proj,
        "r1",
        vec!["src/mod_a.txt"],
        vec![],
        vec!["O1"],
        "READY_A",
        "src/mod_a.txt",
    );
    let rev_contract = rev_task
        .to_contract(
            &RootId::new("root-rev-budget").expect("root"),
            rev_order_id,
            "harness:trusted_local",
            false,
        )
        .expect("contract");
    store
        .harness(HarnessCommandEnvelope {
            command_id: "start-attempt-att-rev-1".into(),
            observed_utc: now.into(),
            command: HarnessCommand::ReserveWorker {
                attempt: HarnessAttemptRecord {
                    schema_version: HARNESS_SCHEMA_VERSION,
                    attempt_id: rev_att.clone(),
                    order_id: rev_order_id.into(),
                    task_id: rev_contract.task_id.clone(),
                    attempt_number: 1,
                    counted_attempt: true,
                    state: HarnessAttemptState::Running,
                    reject_reason: None,
                    lane_id: None,
                    profile_id: "worker-1".into(),
                    requested_model: "fake/worker-1".into(),
                    observed_model: None,
                    requested_effort: Some("medium".into()),
                    provider_session_id: None,
                    candidate_commit: None,
                    usage: HarnessUsageTotals::default(),
                    started_utc: now.into(),
                    finished_utc: None,
                },
                expected_revision: DecimalU64::new(3),
                expected_captain_epoch: DecimalU64::new(1),
                ceiling_microusd: DecimalU64::new(500_000),
            },
        })
        .expect("reserve rev worker");
    store
        .harness(HarnessCommandEnvelope {
            command_id: "usage-att-rev-1".into(),
            observed_utc: now.into(),
            command: HarnessCommand::SettleWorker {
                attempt_id: rev_att.clone(),
                usage: HarnessUsageTotals {
                    cost_known: true,
                    cost_microusd: Some(DecimalU64::new(300_000)),
                    ..Default::default()
                },
            },
        })
        .expect("settle rev worker");

    let rev_script_file = tmp.path().join("reviewer_script.json");
    fs::write(
        &rev_script_file,
        serde_json::to_string_pretty(&json!([
            {
                "match_env": {"ADMIRALTY_REVIEWER_TEST": "1"},
                "session_id": "rev-s1",
                "actions": [
                    {"op": "write_file", "path": ".admiralty/out/review.json", "content": "{\"verdict\":\"request_changes\",\"summary\":\"needs cleanup\",\"findings\":[{\"severity\":\"high\",\"path\":\"src/mod_a.txt\",\"detail\":\"missing doc\"}]}"},
                    {"op": "usage", "input_tokens": 25, "output_tokens": 15, "cost_microusd": 200000, "cumulative": true},
                    {"op": "completed", "ok": true}
                ],
                "exit_code": 0
            }
        ]))
        .expect("rev script"),
    )
    .expect("write rev script");

    let rev_head = git(&repo, &["rev-parse", "refs/heads/main"]);
    let rev_tree = git(&repo, &["rev-parse", "refs/heads/main^{tree}"]);
    let rev_lane = wt_mgr
        .create_detached(&DetachedRequest {
            project_id: proj.clone(),
            repo_path: repo.clone(),
            worktree_root: None,
            order_id: rev_order_id.into(),
            kind: admiralty_core::harness::HarnessLaneKind::Verify,
            slot_name: "rev-budget".into(),
            commit: rev_head.clone(),
        })
        .expect("create verify lane");
    let check_cfg = CheckRunConfig {
        allowed_programs: BTreeSet::from(["/usr/bin/grep".into(), "grep".into()]),
        ..CheckRunConfig::default()
    };
    let rev_env = BTreeMap::from([
        (
            "FAKE_AGENT_SCRIPT".into(),
            rev_script_file.to_string_lossy().into_owned(),
        ),
        ("ADMIRALTY_REVIEWER_TEST".into(), "1".into()),
    ]);

    // 1. Uncapped reviewer provider fails closed before launch!
    let (codex_model, codex_probe) = uncapped_codex_model_and_probe();
    let uncapped_err = verify_candidate_in_clean_lane(
        &store,
        &ledger,
        &rev_lane.worktree_path,
        rev_order_id,
        &rev_contract,
        &rev_att,
        &rev_head,
        &rev_tree,
        &["src/mod_a.txt".into()],
        &rev_contract.checks,
        &check_cfg,
        None,
        Some(&ReviewerRunConfig {
            executor: &executor,
            model: &codex_model,
            effort: "medium",
            probe: &codex_probe,
            project_env: rev_env.clone(),
            deadline: Duration::from_secs(30),
        }),
    )
    .expect_err("uncapped reviewer must be blocked");
    assert!(
        matches!(uncapped_err, VerifyError::Invalid(ref msg) if msg.contains("cannot enforce the spending limit")),
        "unexpected error: {uncapped_err:?}"
    );

    // 2. Capped reviewer reserves exact 200_000, spends 200_000, and rejects candidate.
    let reviewer_model = make_fake_role_model("reviewer-1", 1, &fake_bin);
    let verified = verify_candidate_in_clean_lane(
        &store,
        &ledger,
        &rev_lane.worktree_path,
        rev_order_id,
        &rev_contract,
        &rev_att,
        &rev_head,
        &rev_tree,
        &["src/mod_a.txt".into()],
        &rev_contract.checks,
        &check_cfg,
        None,
        Some(&ReviewerRunConfig {
            executor: &executor,
            model: &reviewer_model,
            effort: "medium",
            probe: &fake_probe,
            project_env: rev_env.clone(),
            deadline: Duration::from_secs(30),
        }),
    )
    .expect("capped reviewer run");
    assert!(!verified.verdict.accepted);

    let HarnessQueryResult::RoleSpend(rev_runs) = store
        .harness_query(HarnessQuery::ListRoleSpend {
            order_id: rev_order_id.into(),
        })
        .expect("rev role spend")
    else {
        panic!("expected rev role spend");
    };
    assert_eq!(rev_runs.len(), 1);
    assert_eq!(rev_runs[0].role, HarnessRole::Reviewer);
    assert_eq!(rev_runs[0].ceiling_microusd.get(), 200_000);
    assert_eq!(
        rev_runs[0]
            .usage
            .cost_microusd
            .as_ref()
            .map(DecimalU64::get),
        Some(200_000)
    );

    // 3. Remaining order budget is now 0 -> second reviewer invocation fails closed!
    let rev_att_2 = AttemptId::new("att-rev-2").expect("att2");
    let exhausted_err = verify_candidate_in_clean_lane(
        &store,
        &ledger,
        &rev_lane.worktree_path,
        rev_order_id,
        &rev_contract,
        &rev_att_2,
        &rev_head,
        &rev_tree,
        &["src/mod_a.txt".into()],
        &rev_contract.checks,
        &check_cfg,
        None,
        Some(&ReviewerRunConfig {
            executor: &executor,
            model: &reviewer_model,
            effort: "medium",
            probe: &fake_probe,
            project_env: rev_env,
            deadline: Duration::from_secs(30),
        }),
    )
    .expect_err("exhausted budget must block reviewer");
    assert!(
        matches!(exhausted_err, VerifyError::Invalid(ref msg) if msg.contains("budget exhausted")),
        "unexpected error: {exhausted_err:?}"
    );
    let _ = wt_mgr.retire(&rev_lane, &[], &[]);
}

fn open_store_after_restart(db_path: &Path, ledger: Option<&Arc<DecisionLedger>>) -> Store {
    // Under parallel `cargo test`, a sibling test's `fork()` before `execve()`
    // can briefly retain an `O_CLOEXEC` lock fd for a few milliseconds.
    for attempt in 0..20 {
        let res = match ledger {
            Some(l) => Store::open_with_startup_authorities(
                db_path,
                install_trusted_local_authorities(Arc::clone(l)),
            ),
            None => Store::open(db_path),
        };
        match res {
            Ok(store) => return store,
            Err(admiralty_store::StoreError::AlreadyOwned) if attempt < 19 => {
                std::thread::sleep(Duration::from_millis(15));
            }
            Err(err) => panic!("open store failed: {err:?}"),
        }
    }
    unreachable!("loop returns or panics")
}

#[test]
fn budget_blocks_uncapped_providers_and_unknown_usage_after_restart() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (repo, bare, base_head) = setup_gate1_repo(tmp.path());
    let state_dir = tmp.path().join("state");
    fs::create_dir_all(&state_dir).expect("state dir");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&state_dir, fs::Permissions::from_mode(0o700)).expect("chmod 0700");
    }
    let db_path = state_dir.join("restart-budget.db");
    let proj = ProjectId::new("restart-proj").expect("proj");
    let fake_bin = PathBuf::from(env!("CARGO_BIN_EXE_admiralty-fake-agent"));
    let adapters = Arc::new(AdapterRegistry::standard().with_fake());
    let fake_probe = adapters
        .get(&Provider::Fake)
        .expect("fake")
        .probe(&fake_bin, Duration::from_secs(5));
    let (codex_model, codex_probe) = uncapped_codex_model_and_probe();
    let allowed_progs = BTreeSet::from(["/usr/bin/grep".into(), "grep".into()]);

    let script_file = tmp.path().join("restart_scripts.json");
    fs::write(
        &script_file,
        serde_json::to_string_pretty(&json!([
            {
                "match_env": {"ADMIRALTY_TASK_KEY": "a"},
                "session_id": "wrk-fail-1",
                "actions": [
                    {"op": "write_file", "path": "src/mod_a.txt", "content": "BROKEN\n"},
                    {"op": "usage", "input_tokens": 10, "output_tokens": 10, "cost_microusd": 100000, "cumulative": true},
                    {"op": "completed", "ok": true}
                ],
                "exit_code": 0
            }
        ]))
        .expect("script"),
    )
    .expect("write script");

    let build_captain = |planner_id: &str, worker_id: Option<&str>, captain_id: Option<&str>| {
        let boot = open_store_after_restart(&db_path, None);
        let ledger = Arc::new(DecisionLedger::from_store(&boot).expect("ledger"));
        drop(boot);
        let store = open_store_after_restart(&db_path, Some(&ledger));
        let executor = Arc::new(
            LocalExecutor::new(
                state_dir.clone(),
                Arc::clone(&adapters),
                SessionLimits::harness_default(),
                Vec::new(),
            )
            .expect("exec"),
        );
        let wt_mgr = WorktreeManager::new(WorktreeConfig {
            min_free_disk_bytes: 0,
            max_active_lanes_per_project: 8,
            git_timeout: Duration::from_secs(30),
        })
        .expect("wt");
        let mut model_list = vec![
            make_fake_role_model("fake-worker", 0, &fake_bin),
            make_fake_role_model("fake-planner", 1, &fake_bin),
            codex_model.clone(),
        ];
        if worker_id == Some("codex-uncapped") {
            model_list.retain(|m| m.id != "fake-worker");
        }
        let models = ModelRegistry {
            schema_version: 1,
            revision: "1".into(),
            models: model_list,
        };
        models.validate().expect("models");
        let probes = BTreeMap::from([
            ("fake-worker".into(), fake_probe.clone()),
            ("fake-planner".into(), fake_probe.clone()),
            ("codex-uncapped".into(), codex_probe.clone()),
        ]);
        let lint_policy = HarnessLintPolicy {
            projects: BTreeMap::from([(
                proj.as_str().to_owned(),
                HarnessProjectLintPolicy {
                    allowed_check_programs: allowed_progs.clone(),
                    ..HarnessProjectLintPolicy::default()
                },
            )]),
            ..HarnessLintPolicy::default()
        };
        let proj_ctx = CaptainProjectContext {
            project_id: proj.clone(),
            repo_path: repo.clone(),
            forge: admiralty_harness::ProjectForge::Github,
            repository_slug: "neverhuman/admiralty".into(),
            remote_name: "origin".into(),
            base_ref: "main".into(),
            worktree_root: None,
            permissions: PermissionProfile::WorkspaceWrite,
            allow_bypass: false,
            protected_paths: vec![".github".into()],
            allowed_check_programs: vec!["/usr/bin/grep".into(), "grep".into()],
            snapshot_exclude: Vec::new(),
            infra_exit_codes: BTreeSet::new(),
            integration_checks: Vec::new(),
            final_checks: Vec::new(),
            check_config: CheckRunConfig {
                allowed_programs: allowed_progs.clone(),
                ..CheckRunConfig::default()
            },
            worker_env: BTreeMap::from([(
                "FAKE_AGENT_SCRIPT".into(),
                script_file.to_string_lossy().into_owned(),
            )]),
            auth_env_passthrough: Vec::new(),
            auto_merge: true,
            worker_deadline: Duration::from_secs(60),
        };
        CaptainRunner::new(
            store,
            ledger,
            wt_mgr,
            executor,
            Arc::new(ProjectGate::new()),
            Arc::new(FakeClock::from_epoch_secs(1_796_126_400)),
            CaptainRuntimeConfig {
                models,
                probes,
                planner_model_id: planner_id.into(),
                planner_effort: "medium".into(),
                captain_model_id: captain_id.map(str::to_owned),
                captain_effort: "medium".into(),
                worker_default_effort: "medium".into(),
                lint_policy,
                run_baseline: false,
                max_plan_repairs: 1,
                max_attempts_per_task: 1,
                max_parallel_workers: 1,
                simulated: false,
            },
            vec![proj_ctx],
        )
        .expect("captain")
    };

    let make_spec = |oid: &str, planner: Option<&str>, worker: Option<&str>| HarnessOrderSpec {
        schema_version: HARNESS_SCHEMA_VERSION,
        order_id: oid.into(),
        root_id: RootId::new(format!("root-{oid}")).expect("root"),
        title: format!("Budget test {oid}"),
        request_text: "Update module A".into(),
        targets: vec![HarnessOrderTarget {
            project_id: proj.clone(),
            base_ref: "main".into(),
            deliver: HarnessDeliverMode::LocalFastForward,
        }],
        outcomes: vec![HarnessOutcomeSpec {
            id: "O1".into(),
            text: "Updated".into(),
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
        requested_planner_profile: planner.map(str::to_owned),
        requested_worker_profile: worker.map(str::to_owned),
    };

    // 1. Uncapped planner provider blocks cleanly before any model launch!
    let cap_plan = build_captain("codex-uncapped", None, None);
    cap_plan
        .submit_order(make_spec("wo-uncapped-plan", Some("codex-uncapped"), None))
        .expect("submit");
    assert!(cap_plan.plan_order("wo-uncapped-plan").is_err());
    assert_eq!(cap_plan.total_model_launches(), 0);
    drop(cap_plan);
    {
        let st = open_store_after_restart(&db_path, None);
        let HarnessQueryResult::Order(Some(ord)) = st
            .harness_query(HarnessQuery::GetOrder {
                order_id: "wo-uncapped-plan".into(),
            })
            .expect("get")
        else {
            panic!("missing order");
        };
        assert_eq!(ord.state, HarnessOrderState::Blocked);
        assert!(
            ord.blocked_reason
                .as_deref()
                .is_some_and(|r| r.contains("planner provider cannot enforce the spending limit"))
        );
    }

    // Helper seeding a Running order with one Ready task `a` directly in Store.
    let seed_running_order = |oid: &str, worker_profile: Option<&str>| {
        let st = open_store_after_restart(&db_path, None);
        let spec = make_spec(oid, Some("fake-planner"), worker_profile);
        let now = "2026-12-01T12:00:00Z";
        st.harness(HarnessCommandEnvelope {
            command_id: format!("seed-create-{oid}"),
            observed_utc: now.into(),
            command: HarnessCommand::CreateOrder { spec: spec.clone() },
        })
        .expect("create");
        st.harness(HarnessCommandEnvelope {
            command_id: format!("seed-plan-{oid}"),
            observed_utc: now.into(),
            command: HarnessCommand::TransitionOrder {
                order_id: oid.into(),
                expected_revision: DecimalU64::new(1),
                expected_captain_epoch: DecimalU64::new(1),
                event: HarnessOrderEvent::StartPlanning,
            },
        })
        .expect("planning");
        let task = build_task(
            &proj,
            "a",
            vec!["src/mod_a.txt"],
            vec![],
            vec!["O1"],
            "READY_A",
            "src/mod_a.txt",
        );
        let proposal = HarnessPlanProposal {
            schema_version: HARNESS_SCHEMA_VERSION,
            order_id: oid.into(),
            plan_revision: 1,
            base_commits: BTreeMap::from([(proj.as_str().to_owned(), base_head.clone())]),
            outcomes: spec.outcomes.clone(),
            tasks: vec![task.clone()],
            final_checks: Vec::new(),
            assumptions: Vec::new(),
            questions: Vec::new(),
        };
        st.harness(HarnessCommandEnvelope {
            command_id: format!("seed-record-plan-{oid}"),
            observed_utc: now.into(),
            command: HarnessCommand::RecordPlan {
                proposal,
                authority_ref: "harness:trusted_local".into(),
                simulated: false,
            },
        })
        .expect("record plan");
        st.harness(HarnessCommandEnvelope {
            command_id: format!("seed-approve-plan-{oid}"),
            observed_utc: now.into(),
            command: HarnessCommand::ApprovePlan {
                order_id: oid.into(),
                plan_revision: 1,
                expected_revision: DecimalU64::new(2),
                expected_captain_epoch: DecimalU64::new(1),
            },
        })
        .expect("approve plan");
        let contract = task
            .to_contract(&spec.root_id, oid, "harness:trusted_local", false)
            .expect("contract");
        st.append(
            SourceIdentity {
                producer_id: "harness.captain".into(),
                incarnation: format!("seed-{oid}"),
                sequence: "1".into(),
            },
            DomainEvent::TaskSubmitted {
                contract: contract.clone(),
            },
            now.into(),
        )
        .expect("submit task");
        let wt_mgr = WorktreeManager::new(WorktreeConfig {
            min_free_disk_bytes: 0,
            max_active_lanes_per_project: 8,
            git_timeout: Duration::from_secs(30),
        })
        .expect("wt");
        wt_mgr
            .ensure_integration_branch(&repo, oid, &base_head)
            .expect("int branch");
        contract
    };

    let mut forge = LocalForge::new(bare);

    // 2. Uncapped worker provider blocks cleanly with 0 worker launches!
    seed_running_order("wo-uncapped-worker", Some("codex-uncapped"));
    let cap_wrk = build_captain("fake-planner", Some("codex-uncapped"), None);
    let rep_wrk = cap_wrk
        .run_to_completion("wo-uncapped-worker", Some(&mut forge), None)
        .expect("run");
    assert_eq!(rep_wrk.final_state, "blocked");
    assert_eq!(rep_wrk.worker_launches, 0);
    drop(cap_wrk);

    // 3. Uncapped captain provider blocks cleanly after worker failure without launching captain!
    seed_running_order("wo-uncapped-cap", Some("fake-worker"));
    let cap_dec = build_captain("fake-planner", Some("fake-worker"), Some("codex-uncapped"));
    let rep_dec = cap_dec
        .run_to_completion("wo-uncapped-cap", Some(&mut forge), None)
        .expect("run");
    assert_eq!(rep_dec.final_state, "blocked");
    assert_eq!(rep_dec.worker_launches, 1);
    assert_eq!(rep_dec.decision_runs, 0);
    drop(cap_dec);
    {
        let st = open_store_after_restart(&db_path, None);
        let HarnessQueryResult::Order(Some(ord)) = st
            .harness_query(HarnessQuery::GetOrder {
                order_id: "wo-uncapped-cap".into(),
            })
            .expect("get")
        else {
            panic!("missing order");
        };
        assert!(
            ord.blocked_reason
                .as_deref()
                .is_some_and(|r| r.contains("captain provider cannot enforce the spending limit")),
            "unexpected reason: {:?}",
            ord.blocked_reason
        );
    }

    // 4. Dead worker crash -> reconcile_startup -> Store reopen -> unknown usage HOLDS spending!
    let crash_contract = seed_running_order("wo-crash-unknown", Some("fake-worker"));
    {
        let ledger = Arc::new(DecisionLedger::new());
        let st = open_store_after_restart(&db_path, Some(&ledger));
        let dead_att = AttemptId::new("att-crash-1").expect("att");
        let now = "2026-12-01T12:00:00Z";
        st.append(
            SourceIdentity {
                producer_id: "harness.worker".into(),
                incarnation: "crash-order".into(),
                sequence: "1".into(),
            },
            DomainEvent::TaskClaimed {
                task_id: crash_contract.task_id.clone(),
                revision: 1,
                attempt_id: dead_att.clone(),
                owner: PrincipalId::new("harness.worker").expect("owner"),
            },
            now.into(),
        )
        .expect("claim");
        st.append(
            SourceIdentity {
                producer_id: "harness.worker".into(),
                incarnation: "crash-order".into(),
                sequence: "2".into(),
            },
            DomainEvent::TaskStarted {
                task_id: crash_contract.task_id.clone(),
                attempt_id: dead_att.clone(),
            },
            now.into(),
        )
        .expect("start");
        st.harness(HarnessCommandEnvelope {
            command_id: "start-attempt-att-crash-1".into(),
            observed_utc: now.into(),
            command: HarnessCommand::ReserveWorker {
                attempt: HarnessAttemptRecord {
                    schema_version: HARNESS_SCHEMA_VERSION,
                    attempt_id: dead_att,
                    order_id: "wo-crash-unknown".into(),
                    task_id: crash_contract.task_id,
                    attempt_number: 1,
                    counted_attempt: true,
                    state: HarnessAttemptState::Running,
                    reject_reason: None,
                    lane_id: None,
                    profile_id: "fake-worker".into(),
                    requested_model: "fake/fake-worker".into(),
                    observed_model: None,
                    requested_effort: Some("medium".into()),
                    provider_session_id: None,
                    candidate_commit: None,
                    usage: HarnessUsageTotals::default(),
                    started_utc: now.into(),
                    finished_utc: None,
                },
                expected_revision: DecimalU64::new(3),
                expected_captain_epoch: DecimalU64::new(1),
                ceiling_microusd: DecimalU64::new(1_000_000),
            },
        })
        .expect("reserve dead attempt");

        let rec = reconcile_startup(&st, &state_dir, &AlwaysDeadProbe, "2026-12-01T12:05:00Z")
            .expect("reconcile");
        assert_eq!(rec.recovered_dead, vec!["att-crash-1".to_owned()]);
    }
    // Reopen Store after restart: dead attempt has cost_known == false -> MUST block with 0 launches!
    let cap_after_crash = build_captain("fake-planner", Some("fake-worker"), None);
    let rep_crash = cap_after_crash
        .run_to_completion("wo-crash-unknown", Some(&mut forge), None)
        .expect("run after crash");
    assert_eq!(rep_crash.final_state, "blocked");
    assert_eq!(rep_crash.worker_launches, 0);
    drop(cap_after_crash);

    // 5. Unknown role spend after restart also HOLDS spending with 0 launches!
    seed_running_order("wo-role-unknown", Some("fake-worker"));
    {
        let st = open_store_after_restart(&db_path, None);
        let now = "2026-12-01T12:00:00Z";
        st.harness(HarnessCommandEnvelope {
            command_id: "reserve-role-capdec-wo-role-unknown-a-d1".into(),
            observed_utc: now.into(),
            command: HarnessCommand::ReserveRoleSpend {
                run_id: "capdec-wo-role-unknown-a-d1".into(),
                order_id: "wo-role-unknown".into(),
                role: HarnessRole::Captain,
                profile_id: "claude-1".into(),
                verifying_attempt_id: None,
                expected_revision: DecimalU64::new(3),
                expected_captain_epoch: DecimalU64::new(1),
                ceiling_microusd: DecimalU64::new(1_000_000),
            },
        })
        .expect("reserve role");
        st.harness(HarnessCommandEnvelope {
            command_id: "usage-role-capdec-wo-role-unknown-a-d1".into(),
            observed_utc: now.into(),
            command: HarnessCommand::SettleRoleSpend {
                run_id: "capdec-wo-role-unknown-a-d1".into(),
                usage: HarnessUsageTotals {
                    cost_known: false,
                    cost_microusd: None,
                    ..Default::default()
                },
            },
        })
        .expect("settle unknown role cost");
    }
    let cap_role_unknown = build_captain("fake-planner", Some("fake-worker"), None);
    let rep_role = cap_role_unknown
        .run_to_completion("wo-role-unknown", Some(&mut forge), None)
        .expect("run after role unknown");
    assert_eq!(rep_role.final_state, "blocked");
    assert_eq!(rep_role.worker_launches, 0);
}
