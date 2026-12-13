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
    CheckSpec, ProjectId, RootId, SchedulingState, TaskId,
    harness::{
        HARNESS_SCHEMA_VERSION, HarnessApprovalMode, HarnessBaseExpectation, HarnessDeliverMode,
        HarnessDifficulty, HarnessLintPolicy, HarnessOrderBudget, HarnessOrderSpec,
        HarnessOrderState, HarnessOrderTarget, HarnessOutcomeSpec, HarnessPlanProposal,
        HarnessPlannedTask, HarnessProjectLintPolicy, HarnessProposedCheck,
        HarnessProposedCriterion, HarnessReviewMode, HarnessSizeEstimate, HarnessTaskKind,
    },
    interfaces::DecimalU64,
};
use admiralty_harness::{
    CaptainProjectContext, CaptainRunner, CaptainRuntimeConfig, DecisionLedger, DeliveryOutcome,
    FakeClock, LocalExecutor, ProjectGate, install_trusted_local_authorities,
};
use admiralty_runtime::{
    contract_checks::CheckRunConfig,
    integration::publisher::LocalForge,
    models::{ModelRegistry, ModelSpec, Provider},
    providers::adapter::{AdapterRegistry, PermissionProfile, ProbeReport},
    session::SessionLimits,
    workspace::worktree::{WorktreeConfig, WorktreeManager},
};
use admiralty_store::{
    Store,
    harness::{HarnessQuery, HarnessQueryResult},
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
