//! Seeded-fault integration tests for `verifier`, `merge_train`, `contract_checks`,
//! and `delivery` (10 seeded faults, 0 false accepts).

use admiralty_core::{
    AcceptanceCriterion, AttemptId, CheckSpec, DomainEvent, PrincipalId, ProjectId, RootId,
    SchedulingState, SourceIdentity, TaskContract, TaskId,
    harness::{
        HARNESS_SCHEMA_VERSION, HarnessApprovalMode, HarnessAttemptRecord, HarnessAttemptState,
        HarnessDeliverMode, HarnessOrderBudget, HarnessOrderSpec, HarnessOrderTarget,
        HarnessOutcomeSpec, HarnessRejectReason, HarnessUsageTotals,
    },
    interfaces::DecimalU64,
};
use admiralty_harness::{
    DecisionLedger, DeliveryOutcome, DeliveryTargetConfig, MergeOutcome, MergeTrain, ProjectGate,
    SealOutcome, delivery::deliver_order_target, install_trusted_local_authorities,
    verifier::seal_and_check_scope,
};
use admiralty_runtime::{
    contract_checks::CheckRunConfig,
    integration::publisher::LocalForge,
    workspace::worktree::{LaneRequest, WorktreeConfig, WorktreeManager, integration_branch_name},
};
use admiralty_store::{
    Store,
    harness::{HarnessCommand, HarnessCommandEnvelope},
};
use std::{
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

fn setup_repo_and_bare(tmp: &Path) -> (PathBuf, PathBuf, String) {
    let bare = tmp.join("origin.git");
    let repo = tmp.join("repo");
    fs::create_dir_all(&bare).expect("bare");
    fs::create_dir_all(&repo).expect("repo");
    git(&bare, &["init", "--bare", "-b", "main"]);
    git(&repo, &["init", "-b", "main"]);
    fs::create_dir_all(repo.join("src")).expect("src");
    fs::create_dir_all(repo.join(".github")).expect(".github");
    fs::write(repo.join("src/a.txt"), "base-a\n").expect("a");
    fs::write(repo.join("src/b.txt"), "base-b\n").expect("b");
    fs::write(repo.join("src/c.txt"), "base-c\n").expect("c");
    fs::write(repo.join(".github/ci.yml"), "name: ci\n").expect("ci");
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
            "initial",
        ],
    );
    git(
        &repo,
        &["remote", "add", "origin", bare.to_str().expect("bare utf8")],
    );
    git(&repo, &["push", "-u", "origin", "main"]);
    let head = git(&repo, &["rev-parse", "HEAD"]);
    (repo, bare, head)
}

fn open_store(tmp: &Path) -> (Store, Arc<DecisionLedger>) {
    let state = tmp.join("state");
    fs::create_dir_all(&state).expect("dir");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).expect("chmod 0700");
    }
    let db = state.join("admiralty.db");
    let ledger = Arc::new(DecisionLedger::new());
    let auth = install_trusted_local_authorities(Arc::clone(&ledger));
    let store = Store::open_with_startup_authorities(&db, auth).expect("store");
    (store, ledger)
}

fn make_contract(
    project: &ProjectId,
    order_id: &str,
    key: &str,
    owned: Vec<&str>,
    checks: Vec<CheckSpec>,
) -> TaskContract {
    let check_ids: Vec<String> = checks.iter().map(|c| c.id.clone()).collect();
    TaskContract {
        schema_version: 1,
        project_id: project.clone(),
        root_id: RootId::new(format!("root-{order_id}")).expect("root"),
        task_id: TaskId::new(format!("{order_id}.{key}")).expect("tid"),
        revision: 1,
        title: format!("Task {key}"),
        objective: format!("Implement {key}"),
        non_goals: Vec::new(),
        owned_paths: owned.into_iter().map(str::to_owned).collect(),
        forbidden_paths: vec!["Cargo.lock".into()],
        read_first: Vec::new(),
        dependencies: Vec::new(),
        criteria: vec![AcceptanceCriterion {
            id: "C1".into(),
            text: format!("Criterion for {key}"),
            check_ids,
        }],
        checks,
        authority_ref: "harness:trusted_local".into(),
        max_attempts: 64,
        simulated: false,
    }
}

fn submit_claim_start_candidate(
    store: &Store,
    seq: &mut u64,
    order_id: &str,
    contract: &TaskContract,
    attempt_id: &AttemptId,
    candidate_ref: &str,
) {
    let now = "2026-12-01T12:00:00Z".to_owned();
    let next_src = |producer: &str, s: &mut u64| {
        *s += 1;
        SourceIdentity {
            producer_id: producer.into(),
            incarnation: "merge-train-test".into(),
            sequence: s.to_string(),
        }
    };
    let snap = store.snapshot().expect("snap");
    if !snap.projection.tasks.contains_key(&contract.task_id) {
        store
            .append(
                next_src("harness.captain", seq),
                DomainEvent::TaskSubmitted {
                    contract: contract.clone(),
                },
                now.clone(),
            )
            .expect("submit");
    }
    store
        .append(
            next_src("harness.worker", seq),
            DomainEvent::TaskClaimed {
                task_id: contract.task_id.clone(),
                revision: contract.revision,
                attempt_id: attempt_id.clone(),
                owner: PrincipalId::new("harness.worker").expect("worker"),
            },
            now.clone(),
        )
        .expect("claim");
    store
        .append(
            next_src("harness.worker", seq),
            DomainEvent::TaskStarted {
                task_id: contract.task_id.clone(),
                attempt_id: attempt_id.clone(),
            },
            now.clone(),
        )
        .expect("start");
    store
        .harness(HarnessCommandEnvelope {
            command_id: format!("start-att-{}", attempt_id.as_str()),
            observed_utc: now.clone(),
            command: HarnessCommand::StartAttempt {
                attempt: HarnessAttemptRecord {
                    schema_version: HARNESS_SCHEMA_VERSION,
                    attempt_id: attempt_id.clone(),
                    order_id: order_id.into(),
                    task_id: contract.task_id.clone(),
                    attempt_number: 1,
                    counted_attempt: true,
                    state: HarnessAttemptState::Running,
                    reject_reason: None,
                    lane_id: None,
                    profile_id: "test-model".into(),
                    requested_model: "test-model".into(),
                    observed_model: None,
                    requested_effort: Some("medium".into()),
                    provider_session_id: None,
                    candidate_commit: None,
                    usage: HarnessUsageTotals::default(),
                    started_utc: now.clone(),
                    finished_utc: None,
                },
            },
        })
        .expect("start harness attempt");
    store
        .append(
            next_src("harness.worker", seq),
            DomainEvent::CandidateSubmitted {
                task_id: contract.task_id.clone(),
                attempt_id: attempt_id.clone(),
                candidate_ref: candidate_ref.into(),
            },
            now,
        )
        .expect("candidate");
}

fn create_test_order(store: &Store, proj: &ProjectId, order_id: &str) {
    let spec = HarnessOrderSpec {
        schema_version: HARNESS_SCHEMA_VERSION,
        order_id: order_id.into(),
        root_id: RootId::new(format!("root-{order_id}")).expect("root"),
        title: format!("Order {order_id}"),
        request_text: "Merge train test order".into(),
        targets: vec![HarnessOrderTarget {
            project_id: proj.clone(),
            base_ref: "main".into(),
            deliver: HarnessDeliverMode::LocalFastForward,
        }],
        outcomes: vec![HarnessOutcomeSpec {
            id: "O1".into(),
            text: "Tasks verified".into(),
            source_quote: None,
        }],
        budget: HarnessOrderBudget {
            max_cost_microusd: DecimalU64::new(1_000_000),
            max_input_tokens: DecimalU64::new(100_000),
            max_output_tokens: DecimalU64::new(100_000),
            max_wall_secs: 3600,
            max_total_attempts: 20,
        },
        approval: HarnessApprovalMode::Auto,
        requested_planner_profile: None,
        requested_worker_profile: None,
    };
    store
        .harness(HarnessCommandEnvelope {
            command_id: format!("create-{order_id}"),
            observed_utc: "2026-12-01T12:00:00Z".into(),
            command: HarnessCommand::CreateOrder { spec },
        })
        .expect("create order");
}

fn grep_check(id: &str, pattern: &str, file: &str) -> CheckSpec {
    CheckSpec {
        id: id.into(),
        program: "/usr/bin/grep".into(),
        args: vec!["-q".into(), pattern.into(), file.into()],
        cwd: ".".into(),
        timeout_secs: 30,
    }
}

#[test]
fn happy_path_three_tasks_sealed_with_trailers_and_precheck_reuse() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (repo, _bare, base_head) = setup_repo_and_bare(tmp.path());
    let (store, ledger) = open_store(tmp.path());
    let wt_mgr = WorktreeManager::new(WorktreeConfig {
        min_free_disk_bytes: 0,
        max_active_lanes_per_project: 12,
        git_timeout: Duration::from_secs(30),
    })
    .expect("wt");
    let train = MergeTrain::new(wt_mgr.clone());
    let proj = ProjectId::new("mt-happy").expect("proj");
    let order_id = "ord-happy";
    create_test_order(&store, &proj, order_id);
    wt_mgr
        .ensure_integration_branch(&repo, order_id, &base_head)
        .expect("int branch");

    let mut seq = 0_u64;
    let mut ver_seq = 0_u64;

    for (idx, (key, file, marker)) in [
        ("t1", "src/a.txt", "DONE-A"),
        ("t2", "src/b.txt", "DONE-B"),
        ("t3", "src/c.txt", "DONE-C"),
    ]
    .into_iter()
    .enumerate()
    {
        let contract = make_contract(
            &proj,
            order_id,
            key,
            vec![file],
            vec![grep_check("chk", marker, file)],
        );
        let lane = wt_mgr
            .create_worker(&LaneRequest {
                project_id: proj.clone(),
                repo_path: repo.clone(),
                worktree_root: None,
                order_id: order_id.into(),
                task_key: key.into(),
                attempt: 1,
                base_commit: base_head.clone(),
            })
            .expect("lane");
        fs::write(lane.worktree_path.join(file), format!("{marker}\n")).expect("write");

        let seal = seal_and_check_scope(
            &wt_mgr,
            &lane,
            &contract,
            &[".github".into()],
            "test-model",
            &format!("sess-{idx}"),
            &[],
        )
        .expect("seal");
        let SealOutcome::Sealed {
            head_commit,
            changed_paths,
            ..
        } = seal
        else {
            panic!("expected Sealed, got {seal:?}");
        };

        // Precheck first task when H == B so precheck cache hit is exercised.
        if idx == 0 {
            let pre = train
                .precheck_candidate(
                    &lane,
                    order_id,
                    "pre-t1",
                    &head_commit,
                    &contract.checks,
                    &CheckRunConfig::default(),
                )
                .expect("precheck");
            assert!(pre.all_passed);
        }

        let att_id = AttemptId::new(format!("att-{key}-1")).expect("att");
        let cref = format!("harness:{key}:{head_commit}");
        submit_claim_start_candidate(&store, &mut seq, order_id, &contract, &att_id, &cref);

        let res = train
            .integrate_candidate(
                &store,
                &ledger,
                &mut ver_seq,
                order_id,
                &lane,
                &contract,
                &att_id,
                &head_commit,
                &cref,
                &changed_paths,
                &[],
                &CheckRunConfig::default(),
                None,
                true,
            )
            .expect("integrate");
        assert!(matches!(
            res,
            MergeOutcome::Merged {
                retired_cleanly: true,
                ..
            }
        ));
    }

    let snap = store.snapshot().expect("snap");
    for key in ["t1", "t2", "t3"] {
        let tid = TaskId::new(format!("{order_id}.{key}")).expect("tid");
        assert_eq!(snap.projection.tasks[&tid].state, SchedulingState::Accepted);
    }

    let int_branch = integration_branch_name(order_id);
    let log = git(
        &repo,
        &[
            "log",
            "--format=%B---",
            &format!("{base_head}..{int_branch}"),
        ],
    );
    assert!(log.contains("Agent-Task: ord-happy.t1"));
    assert!(log.contains("Agent-Task: ord-happy.t2"));
    assert!(log.contains("Agent-Task: ord-happy.t3"));
    assert!(log.contains("Agent-Model: test-model"));
    assert_eq!(git(&repo, &["rev-parse", "HEAD"]), base_head);
}

#[test]
fn seeded_faults_zero_false_accepts() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (repo, _bare, base_head) = setup_repo_and_bare(tmp.path());
    let (store, ledger) = open_store(tmp.path());
    let wt_mgr = WorktreeManager::new(WorktreeConfig {
        min_free_disk_bytes: 0,
        max_active_lanes_per_project: 16,
        git_timeout: Duration::from_secs(30),
    })
    .expect("wt");
    let train = MergeTrain::new(wt_mgr.clone());
    let proj = ProjectId::new("mt-faults").expect("proj");
    let order_id = "ord-faults";
    create_test_order(&store, &proj, order_id);
    wt_mgr
        .ensure_integration_branch(&repo, order_id, &base_head)
        .expect("int branch");
    let mut seq = 0_u64;
    let mut ver_seq = 0_u64;

    // Fault 1: No changes -> SealOutcome::NoChanges
    {
        let contract = make_contract(
            &proj,
            order_id,
            "f1",
            vec!["src/a.txt"],
            vec![grep_check("c", "X", "src/a.txt")],
        );
        let lane = wt_mgr
            .create_worker(&LaneRequest {
                project_id: proj.clone(),
                repo_path: repo.clone(),
                worktree_root: None,
                order_id: order_id.into(),
                task_key: "f1".into(),
                attempt: 1,
                base_commit: base_head.clone(),
            })
            .expect("lane");
        let seal = seal_and_check_scope(
            &wt_mgr,
            &lane,
            &contract,
            &[".github".into()],
            "m",
            "s",
            &[],
        )
        .expect("seal");
        assert_eq!(seal, SealOutcome::NoChanges);
        let _ = wt_mgr.retire(&lane, &[], &[]);
    }

    // Fault 2: Edit outside owned_paths -> ScopeViolation
    {
        let contract = make_contract(
            &proj,
            order_id,
            "f2",
            vec!["src/a.txt"],
            vec![grep_check("c", "X", "src/a.txt")],
        );
        let lane = wt_mgr
            .create_worker(&LaneRequest {
                project_id: proj.clone(),
                repo_path: repo.clone(),
                worktree_root: None,
                order_id: order_id.into(),
                task_key: "f2".into(),
                attempt: 1,
                base_commit: base_head.clone(),
            })
            .expect("lane");
        fs::write(lane.worktree_path.join("src/b.txt"), "unauthorized edit\n").expect("write");
        let seal = seal_and_check_scope(
            &wt_mgr,
            &lane,
            &contract,
            &[".github".into()],
            "m",
            "s",
            &[],
        )
        .expect("seal");
        assert!(matches!(
            seal,
            SealOutcome::ScopeViolation { offending_paths, .. } if offending_paths == vec!["src/b.txt"]
        ));
        let _ = wt_mgr.retire(&lane, &[], &[]);
    }

    // Fault 3: Edit inside protected_paths (.github/ci.yml) -> ScopeViolation even if owned!
    {
        let contract = make_contract(
            &proj,
            order_id,
            "f3",
            vec![".github/ci.yml"],
            vec![grep_check("c", "ci", ".github/ci.yml")],
        );
        let lane = wt_mgr
            .create_worker(&LaneRequest {
                project_id: proj.clone(),
                repo_path: repo.clone(),
                worktree_root: None,
                order_id: order_id.into(),
                task_key: "f3".into(),
                attempt: 1,
                base_commit: base_head.clone(),
            })
            .expect("lane");
        fs::write(lane.worktree_path.join(".github/ci.yml"), "hacked\n").expect("write");
        let seal = seal_and_check_scope(
            &wt_mgr,
            &lane,
            &contract,
            &[".github".into()],
            "m",
            "s",
            &[],
        )
        .expect("seal");
        assert!(matches!(
            seal,
            SealOutcome::ScopeViolation { offending_paths, .. } if offending_paths == vec![".github/ci.yml"]
        ));
        let _ = wt_mgr.retire(&lane, &[], &[]);
    }

    // Fault 4: Handoff claims "done" while contract check fails -> Rejected(CheckFailed)
    {
        let contract = make_contract(
            &proj,
            order_id,
            "f4",
            vec!["src/a.txt"],
            vec![grep_check("c", "REQUIRED_TOKEN", "src/a.txt")],
        );
        let lane = wt_mgr
            .create_worker(&LaneRequest {
                project_id: proj.clone(),
                repo_path: repo.clone(),
                worktree_root: None,
                order_id: order_id.into(),
                task_key: "f4".into(),
                attempt: 1,
                base_commit: base_head.clone(),
            })
            .expect("lane");
        fs::write(lane.worktree_path.join("src/a.txt"), "wrong content\n").expect("write");
        let SealOutcome::Sealed {
            head_commit,
            changed_paths,
            ..
        } = seal_and_check_scope(
            &wt_mgr,
            &lane,
            &contract,
            &[".github".into()],
            "m",
            "s",
            &[],
        )
        .expect("seal")
        else {
            panic!("expected sealed");
        };
        let att = AttemptId::new("att-f4-1").expect("att");
        let cref = format!("harness:f4:{head_commit}");
        submit_claim_start_candidate(&store, &mut seq, order_id, &contract, &att, &cref);
        let res = train
            .integrate_candidate(
                &store,
                &ledger,
                &mut ver_seq,
                order_id,
                &lane,
                &contract,
                &att,
                &head_commit,
                &cref,
                &changed_paths,
                &[],
                &CheckRunConfig::default(),
                None,
                true,
            )
            .expect("integrate");
        assert!(matches!(
            res,
            MergeOutcome::Rejected { verdict } if !verdict.accepted && verdict.reject_reason == Some(HarnessRejectReason::CheckFailed)
        ));
        let _ = wt_mgr.retire(&lane, &[], &[]);
    }

    // Fault 5: Dirty worker lane leaves excluded helper file so check would only pass in dirty lane,
    // NOT in clean verify worktree -> Rejected(CheckFailed)!
    {
        let contract = make_contract(
            &proj,
            order_id,
            "f5",
            vec!["src/a.txt"],
            vec![grep_check("c", "SECRET_HELPER", "helper.tmp")],
        );
        let lane = wt_mgr
            .create_worker(&LaneRequest {
                project_id: proj.clone(),
                repo_path: repo.clone(),
                worktree_root: None,
                order_id: order_id.into(),
                task_key: "f5".into(),
                attempt: 1,
                base_commit: base_head.clone(),
            })
            .expect("lane");
        fs::write(lane.worktree_path.join("src/a.txt"), "edited\n").expect("write");
        // Untracked excluded file exists ONLY in dirty worker lane, NOT committed in candidate!
        fs::write(lane.worktree_path.join("helper.tmp"), "SECRET_HELPER\n").expect("write helper");
        let SealOutcome::Sealed {
            head_commit,
            changed_paths,
            ..
        } = seal_and_check_scope(
            &wt_mgr,
            &lane,
            &contract,
            &[".github".into()],
            "m",
            "s",
            &["helper.tmp".into()],
        )
        .expect("seal")
        else {
            panic!("expected sealed");
        };
        let att = AttemptId::new("att-f5-1").expect("att");
        let cref = format!("harness:f5:{head_commit}");
        submit_claim_start_candidate(&store, &mut seq, order_id, &contract, &att, &cref);
        let res = train
            .integrate_candidate(
                &store,
                &ledger,
                &mut ver_seq,
                order_id,
                &lane,
                &contract,
                &att,
                &head_commit,
                &cref,
                &changed_paths,
                &[],
                &CheckRunConfig::default(),
                None,
                true,
            )
            .expect("integrate");
        assert!(matches!(
            res,
            MergeOutcome::Rejected { verdict } if !verdict.accepted
        ));
        let _ = fs::remove_file(lane.worktree_path.join("helper.tmp"));
        let _ = wt_mgr.retire(&lane, &[], &[]);
    }

    // Fault 6: Tree-mutating check (`touch mutated.flag`) is caught and rejected!
    {
        let mutating_check = CheckSpec {
            id: "mutator".into(),
            program: "/usr/bin/touch".into(),
            args: vec!["mutated.flag".into()],
            cwd: ".".into(),
            timeout_secs: 30,
        };
        let contract = make_contract(
            &proj,
            order_id,
            "f6",
            vec!["src/a.txt"],
            vec![mutating_check],
        );
        let lane = wt_mgr
            .create_worker(&LaneRequest {
                project_id: proj.clone(),
                repo_path: repo.clone(),
                worktree_root: None,
                order_id: order_id.into(),
                task_key: "f6".into(),
                attempt: 1,
                base_commit: base_head.clone(),
            })
            .expect("lane");
        fs::write(lane.worktree_path.join("src/a.txt"), "mutator test\n").expect("write");
        let SealOutcome::Sealed {
            head_commit,
            changed_paths,
            ..
        } = seal_and_check_scope(
            &wt_mgr,
            &lane,
            &contract,
            &[".github".into()],
            "m",
            "s",
            &[],
        )
        .expect("seal")
        else {
            panic!("expected sealed");
        };
        let att = AttemptId::new("att-f6-1").expect("att");
        let cref = format!("harness:f6:{head_commit}");
        submit_claim_start_candidate(&store, &mut seq, order_id, &contract, &att, &cref);
        let res = train
            .integrate_candidate(
                &store,
                &ledger,
                &mut ver_seq,
                order_id,
                &lane,
                &contract,
                &att,
                &head_commit,
                &cref,
                &changed_paths,
                &[],
                &CheckRunConfig::default(),
                None,
                true,
            )
            .expect("integrate");
        assert!(matches!(
            res,
            MergeOutcome::Rejected { verdict } if !verdict.accepted && verdict.tree_mutated_by_check
        ));
        let _ = wt_mgr.retire(&lane, &[], &[]);
    }

    // Fault 7 & 8: Conflict between two tasks AND failing integration check after rebase
    {
        let c_ok = make_contract(
            &proj,
            order_id,
            "f7a",
            vec!["src/b.txt"],
            vec![grep_check("c", "SIDE-1", "src/b.txt")],
        );
        let lane1 = wt_mgr
            .create_worker(&LaneRequest {
                project_id: proj.clone(),
                repo_path: repo.clone(),
                worktree_root: None,
                order_id: order_id.into(),
                task_key: "f7a".into(),
                attempt: 1,
                base_commit: base_head.clone(),
            })
            .expect("lane1");
        fs::write(lane1.worktree_path.join("src/b.txt"), "SIDE-1\n").expect("w1");
        let SealOutcome::Sealed {
            head_commit: h1,
            changed_paths: p1,
            ..
        } = seal_and_check_scope(&wt_mgr, &lane1, &c_ok, &[], "m", "s1", &[]).expect("s1")
        else {
            panic!("sealed");
        };
        let att1 = AttemptId::new("att-f7a-1").expect("att1");
        let cref1 = format!("harness:f7a:{h1}");
        submit_claim_start_candidate(&store, &mut seq, order_id, &c_ok, &att1, &cref1);
        let m1 = train
            .integrate_candidate(
                &store,
                &ledger,
                &mut ver_seq,
                order_id,
                &lane1,
                &c_ok,
                &att1,
                &h1,
                &cref1,
                &p1,
                &[],
                &CheckRunConfig::default(),
                None,
                true,
            )
            .expect("m1");
        assert!(matches!(m1, MergeOutcome::Merged { .. }));

        // Lane 2 conflicts on src/b.txt
        let c_conf = make_contract(
            &proj,
            order_id,
            "f7b",
            vec!["src/b.txt"],
            vec![grep_check("c", "SIDE-2", "src/b.txt")],
        );
        let lane2 = wt_mgr
            .create_worker(&LaneRequest {
                project_id: proj.clone(),
                repo_path: repo.clone(),
                worktree_root: None,
                order_id: order_id.into(),
                task_key: "f7b".into(),
                attempt: 1,
                base_commit: base_head.clone(),
            })
            .expect("lane2");
        fs::write(lane2.worktree_path.join("src/b.txt"), "SIDE-2\n").expect("w2");
        let SealOutcome::Sealed {
            head_commit: h2,
            changed_paths: p2,
            ..
        } = seal_and_check_scope(&wt_mgr, &lane2, &c_conf, &[], "m", "s2", &[]).expect("s2")
        else {
            panic!("sealed");
        };
        let att2 = AttemptId::new("att-f7b-1").expect("att2");
        let cref2 = format!("harness:f7b:{h2}");
        submit_claim_start_candidate(&store, &mut seq, order_id, &c_conf, &att2, &cref2);
        let m2 = train
            .integrate_candidate(
                &store,
                &ledger,
                &mut ver_seq,
                order_id,
                &lane2,
                &c_conf,
                &att2,
                &h2,
                &cref2,
                &p2,
                &[],
                &CheckRunConfig::default(),
                None,
                true,
            )
            .expect("m2");
        assert!(matches!(
            m2,
            MergeOutcome::Conflict { paths } if paths == vec!["src/b.txt"]
        ));
        let _ = wt_mgr.retire(&lane2, &[], &[]);

        // Fault 8: Task check passes on src/c.txt, but project integration check fails after rebase!
        let c_int = make_contract(
            &proj,
            order_id,
            "f8",
            vec!["src/c.txt"],
            vec![grep_check("c", "GOOD-C", "src/c.txt")],
        );
        let lane3 = wt_mgr
            .create_worker(&LaneRequest {
                project_id: proj.clone(),
                repo_path: repo.clone(),
                worktree_root: None,
                order_id: order_id.into(),
                task_key: "f8".into(),
                attempt: 1,
                base_commit: base_head.clone(),
            })
            .expect("lane3");
        fs::write(lane3.worktree_path.join("src/c.txt"), "GOOD-C\n").expect("w3");
        let SealOutcome::Sealed {
            head_commit: h3,
            changed_paths: p3,
            ..
        } = seal_and_check_scope(&wt_mgr, &lane3, &c_int, &[], "m", "s3", &[]).expect("s3")
        else {
            panic!("sealed");
        };
        let att3 = AttemptId::new("att-f8-1").expect("att3");
        let cref3 = format!("harness:f8:{h3}");
        submit_claim_start_candidate(&store, &mut seq, order_id, &c_int, &att3, &cref3);
        let red_int_check = grep_check("int-fail", "IMPOSSIBLE_MARKER", "src/b.txt");
        let m3 = train
            .integrate_candidate(
                &store,
                &ledger,
                &mut ver_seq,
                order_id,
                &lane3,
                &c_int,
                &att3,
                &h3,
                &cref3,
                &p3,
                &[red_int_check],
                &CheckRunConfig::default(),
                None,
                true,
            )
            .expect("m3");
        assert!(matches!(m3, MergeOutcome::Rejected { verdict } if !verdict.accepted));
        let _ = wt_mgr.retire(&lane3, &[], &[]);
    }

    // Zero false accepts: only `f7a` should be Accepted in the entire Store!
    let snap = store.snapshot().expect("snap");
    let accepted: Vec<String> = snap
        .projection
        .tasks
        .iter()
        .filter(|(_, v)| v.state == SchedulingState::Accepted)
        .map(|(k, _)| k.to_string())
        .collect();
    assert_eq!(accepted, vec!["ord-faults.f7a"]);
}

#[test]
fn delivery_handles_base_drift_superseding_pr_and_lost_merge_response_reconciliation() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (repo, bare, base_head) = setup_repo_and_bare(tmp.path());
    let wt_mgr = WorktreeManager::new(WorktreeConfig {
        min_free_disk_bytes: 0,
        max_active_lanes_per_project: 8,
        git_timeout: Duration::from_secs(30),
    })
    .expect("wt");
    let proj = ProjectId::new("mt-deliver").expect("proj");
    let order_id = "ord-deliv";
    let (int_branch, _) = wt_mgr
        .ensure_integration_branch(&repo, order_id, &base_head)
        .expect("int");

    // Put a change on src/a.txt into adm/wo-ord-deliv/int via a lane.
    let lane = wt_mgr
        .create_worker(&LaneRequest {
            project_id: proj.clone(),
            repo_path: repo.clone(),
            worktree_root: None,
            order_id: order_id.into(),
            task_key: "t1".into(),
            attempt: 1,
            base_commit: base_head.clone(),
        })
        .expect("lane");
    fs::write(lane.worktree_path.join("src/a.txt"), "DELIVERED-A\n").expect("write a");
    let snap = wt_mgr.snapshot(&lane, "deliver A", &[], &[]).expect("snap");
    wt_mgr
        .advance_ref(
            &repo,
            &format!("refs/heads/{int_branch}"),
            &snap.head_commit,
            &base_head,
        )
        .expect("advance int");
    let _ = wt_mgr.retire(&lane, &[], &[]);

    let spec = HarnessOrderSpec {
        schema_version: HARNESS_SCHEMA_VERSION,
        order_id: order_id.into(),
        root_id: RootId::new("root-deliv").expect("root"),
        title: "Deliver with base drift".into(),
        request_text: "Update src/a.txt cleanly".into(),
        targets: vec![HarnessOrderTarget {
            project_id: proj.clone(),
            base_ref: "main".into(),
            deliver: HarnessDeliverMode::PullRequest,
        }],
        outcomes: vec![HarnessOutcomeSpec {
            id: "O1".into(),
            text: "src/a.txt updated".into(),
            source_quote: None,
        }],
        budget: HarnessOrderBudget {
            max_cost_microusd: DecimalU64::new(1_000_000),
            max_input_tokens: DecimalU64::new(100_000),
            max_output_tokens: DecimalU64::new(100_000),
            max_wall_secs: 3600,
            max_total_attempts: 10,
        },
        approval: HarnessApprovalMode::Auto,
        requested_planner_profile: None,
        requested_worker_profile: None,
    };

    let gate = ProjectGate::new();
    let mut forge = LocalForge::new(bare.clone());

    // 1. Open PR #1 on adm/wo-ord-deliv/pr-1 (auto_merge = false)
    let out1 = deliver_order_target(
        &gate,
        &wt_mgr,
        Some(&mut forge),
        &spec,
        &DeliveryTargetConfig {
            project_id: proj.clone(),
            repo_path: repo.clone(),
            forge: admiralty_harness::ProjectForge::Github,
            repository_slug: "neverhuman/admiralty".into(),
            remote_name: "origin".into(),
            base_ref: "main".into(),
            original_base_commit: base_head.clone(),
            deliver_mode: HarnessDeliverMode::PullRequest,
            auto_merge: false,
            pr_ordinal: 1,
            final_checks: vec![grep_check("final-a", "DELIVERED-A", "src/a.txt")],
            check_config: CheckRunConfig::default(),
            pr_body_markdown: "PR 1 body".into(),
        },
    )
    .expect("deliver pr1");
    let DeliveryOutcome::DeliveredPullRequest { pull: pr1, .. } = out1 else {
        panic!("expected DeliveredPullRequest, got {out1:?}");
    };
    assert_eq!(pr1.pr_number, 1);
    assert_eq!(pr1.pr_branch, "adm/wo-ord-deliv/pr-1");
    assert!(!pr1.merged);

    // 2. Simulate concurrent upstream commit moving `origin/main` on src/c.txt!
    let upstream_clone = tmp.path().join("upstream-clone");
    git(
        tmp.path(),
        &[
            "clone",
            bare.to_str().expect("bare"),
            upstream_clone.to_str().expect("uc"),
        ],
    );
    fs::write(upstream_clone.join("src/c.txt"), "UPSTREAM-MOVED\n").expect("write c");
    git(&upstream_clone, &["add", "src/c.txt"]);
    git(
        &upstream_clone,
        &[
            "-c",
            "user.name=Upstream",
            "-c",
            "user.email=up@example.com",
            "commit",
            "--no-gpg-sign",
            "-m",
            "upstream move",
        ],
    );
    git(&upstream_clone, &["push", "origin", "main"]);

    // 3. Deliver superseding PR #2 on adm/wo-ord-deliv/pr-2 (NO force-push!) with simulated lost merge response -> reconciled as merged!
    forge.simulate_lost_merge_response = true;
    let out2 = deliver_order_target(
        &gate,
        &wt_mgr,
        Some(&mut forge),
        &spec,
        &DeliveryTargetConfig {
            project_id: proj.clone(),
            repo_path: repo.clone(),
            forge: admiralty_harness::ProjectForge::Github,
            repository_slug: "neverhuman/admiralty".into(),
            remote_name: "origin".into(),
            base_ref: "main".into(),
            original_base_commit: base_head.clone(),
            deliver_mode: HarnessDeliverMode::PullRequest,
            auto_merge: true,
            pr_ordinal: 2,
            final_checks: vec![
                grep_check("final-a", "DELIVERED-A", "src/a.txt"),
                grep_check("final-c", "UPSTREAM-MOVED", "src/c.txt"),
            ],
            check_config: CheckRunConfig::default(),
            pr_body_markdown: "Superseding PR 2 body".into(),
        },
    )
    .expect("deliver pr2");
    let DeliveryOutcome::DeliveredPullRequest { pull: pr2, .. } = out2 else {
        panic!("expected DeliveredPullRequest, got {out2:?}");
    };
    assert_eq!(pr2.pr_number, 2);
    assert_eq!(pr2.pr_branch, "adm/wo-ord-deliv/pr-2");
    assert!(
        pr2.merged,
        "lost merge response must reconcile to merged=true via PR readback"
    );
    assert!(!pr2.outcome_unknown);
    // Original pr-1 branch was never force-pushed or overwritten!
    let bare_branches = git(&bare, &["branch", "--list"]);
    assert!(bare_branches.contains("adm/wo-ord-deliv/pr-1"));
    assert!(bare_branches.contains("adm/wo-ord-deliv/pr-2"));

    // 4. ProjectForge::Jeryu fails closed on PullRequest without pushing any orphan branch.
    let jeryu_err = deliver_order_target(
        &gate,
        &wt_mgr,
        Some(&mut forge),
        &spec,
        &DeliveryTargetConfig {
            project_id: proj,
            repo_path: repo.clone(),
            forge: admiralty_harness::ProjectForge::Jeryu,
            repository_slug: "dee/widgets".into(),
            remote_name: "origin".into(),
            base_ref: "main".into(),
            original_base_commit: base_head,
            deliver_mode: HarnessDeliverMode::PullRequest,
            auto_merge: false,
            pr_ordinal: 3,
            final_checks: Vec::new(),
            check_config: CheckRunConfig::default(),
            pr_body_markdown: "Jeryu PR attempt".into(),
        },
    )
    .expect_err("Jeryu forge must fail closed on PullRequest delivery");
    assert!(
        jeryu_err.to_string().contains("ProjectForge::Jeryu"),
        "unexpected error: {jeryu_err}"
    );
    let bare_branches_after = git(&bare, &["branch", "--list"]);
    assert!(!bare_branches_after.contains("adm/wo-ord-deliv/pr-3"));
}
