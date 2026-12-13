use admiralty_core::{AttemptId, ProjectId, RootId, TaskId, harness::*, interfaces::DecimalU64};
use admiralty_store::{
    Store,
    harness::{
        HarnessCommand, HarnessCommandEnvelope, HarnessQuery, HarnessQueryResult, worker_allowance,
    },
};
use std::collections::BTreeMap;

fn private_dir() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))
            .expect("0700 tempdir");
    }
    dir
}

fn sample_order_spec(order_id: &str) -> HarnessOrderSpec {
    HarnessOrderSpec {
        schema_version: HARNESS_SCHEMA_VERSION,
        order_id: order_id.into(),
        root_id: RootId::new(format!("root-{order_id}")).expect("root"),
        title: "Harness store persistence test".into(),
        request_text: "Persist order, lanes, attempts, verdicts, and events atomically.".into(),
        targets: vec![HarnessOrderTarget {
            project_id: ProjectId::new("admiralty").expect("project"),
            base_ref: "origin/main".into(),
            deliver: HarnessDeliverMode::PullRequest,
        }],
        outcomes: vec![HarnessOutcomeSpec {
            id: "O1".into(),
            text: "Persist order state".into(),
            source_quote: Some("Persist order".into()),
        }],
        budget: HarnessOrderBudget {
            max_cost_microusd: DecimalU64::new(1_000_000),
            max_input_tokens: DecimalU64::new(500_000),
            max_output_tokens: DecimalU64::new(100_000),
            max_wall_secs: 3_600,
            max_total_attempts: 10,
        },
        approval: HarnessApprovalMode::Review,
        requested_planner_profile: None,
        requested_worker_profile: None,
    }
}

fn sample_plan(order_id: &str) -> HarnessPlanProposal {
    let mut base_commits = BTreeMap::new();
    base_commits.insert("admiralty".into(), "a".repeat(40));
    HarnessPlanProposal {
        schema_version: HARNESS_SCHEMA_VERSION,
        order_id: order_id.into(),
        plan_revision: 1,
        base_commits,
        outcomes: sample_order_spec(order_id).outcomes,
        tasks: vec![HarnessPlannedTask {
            key: "t1".into(),
            kind: HarnessTaskKind::Feature,
            project_id: ProjectId::new("admiralty").expect("project"),
            title: "Task 1".into(),
            objective: "Implement t1".into(),
            non_goals: vec![],
            owned_paths: vec!["crates/admiralty-core/tests/t1.rs".into()],
            forbidden_paths: vec![],
            read_first: vec![],
            depends_on: vec![],
            cross_project_after: vec![],
            covers: vec!["O1".into()],
            criteria: vec![HarnessProposedCriterion {
                id: "C1".into(),
                text: "Passes".into(),
                check_ids: vec!["unit".into()],
            }],
            checks: vec![HarnessProposedCheck {
                id: "unit".into(),
                program: "cargo".into(),
                args: vec!["test".into()],
                cwd: ".".into(),
                timeout_secs: 60,
                on_base: HarnessBaseExpectation::Fail,
            }],
            difficulty: HarnessDifficulty::Simple,
            size: HarnessSizeEstimate {
                files: 1,
                changed_lines: 20,
            },
            required_capabilities: vec!["coding".into()],
            review: HarnessReviewMode::None,
        }],
        final_checks: vec![],
        assumptions: vec![],
        questions: vec![],
    }
}

fn env(command_id: &str, command: HarnessCommand) -> HarnessCommandEnvelope {
    HarnessCommandEnvelope {
        command_id: command_id.into(),
        observed_utc: "2026-12-01T12:00:00Z".into(),
        command,
    }
}

#[test]
fn harness_commands_enforce_idempotency_cas_and_i1_i2_uniqueness() {
    let dir = private_dir();
    let db = dir.path().join("admiralty.db");
    let store = Store::open(&db).expect("open store");

    // Create order + idempotent exact replay + conflicting command_id collision.
    let create = env(
        "cmd-create-1",
        HarnessCommand::CreateOrder {
            spec: sample_order_spec("wo-1"),
        },
    );
    let r1 = store.harness(create.clone()).expect("create order");
    assert!(!r1.duplicate);
    assert_eq!(r1.event_seq.get(), 1);

    let r1_dup = store.harness(create).expect("exact replay succeeds");
    assert!(r1_dup.duplicate);
    assert_eq!(r1_dup.event_seq, r1.event_seq);

    let collision = env(
        "cmd-create-1",
        HarnessCommand::CreateOrder {
            spec: sample_order_spec("wo-different"),
        },
    );
    assert!(
        store.harness(collision).is_err(),
        "command_id collision must fail"
    );

    // CAS on revision and captain_epoch.
    store
        .harness(env(
            "cmd-start-plan",
            HarnessCommand::TransitionOrder {
                order_id: "wo-1".into(),
                expected_revision: DecimalU64::new(1),
                expected_captain_epoch: DecimalU64::new(1),
                event: HarnessOrderEvent::StartPlanning,
            },
        ))
        .expect("draft -> planning");

    // Stale revision rejected.
    assert!(
        store
            .harness(env(
                "cmd-stale-cas",
                HarnessCommand::TransitionOrder {
                    order_id: "wo-1".into(),
                    expected_revision: DecimalU64::new(1),
                    expected_captain_epoch: DecimalU64::new(1),
                    event: HarnessOrderEvent::Pause,
                },
            ))
            .is_err()
    );

    // Reassign Captain bumps epoch; old epoch is rejected.
    store
        .harness(env(
            "cmd-reassign",
            HarnessCommand::ReassignCaptain {
                order_id: "wo-1".into(),
                expected_revision: DecimalU64::new(2),
                expected_captain_epoch: DecimalU64::new(1),
                reason: "handoff".into(),
            },
        ))
        .expect("captain reassigned");
    assert!(
        store
            .harness(env(
                "cmd-old-epoch",
                HarnessCommand::TransitionOrder {
                    order_id: "wo-1".into(),
                    expected_revision: DecimalU64::new(3),
                    expected_captain_epoch: DecimalU64::new(1),
                    event: HarnessOrderEvent::Pause,
                },
            ))
            .is_err()
    );

    // Record plan and approve at epoch 2.
    let mut base_commits = BTreeMap::new();
    base_commits.insert("admiralty".into(), "a".repeat(40));
    let proposal = HarnessPlanProposal {
        schema_version: HARNESS_SCHEMA_VERSION,
        order_id: "wo-1".into(),
        plan_revision: 1,
        base_commits,
        outcomes: sample_order_spec("wo-1").outcomes,
        tasks: vec![HarnessPlannedTask {
            key: "t1".into(),
            kind: HarnessTaskKind::Feature,
            project_id: ProjectId::new("admiralty").expect("project"),
            title: "Task 1".into(),
            objective: "Implement t1".into(),
            non_goals: vec![],
            owned_paths: vec!["crates/admiralty-core/tests/t1.rs".into()],
            forbidden_paths: vec![],
            read_first: vec![],
            depends_on: vec![],
            cross_project_after: vec![],
            covers: vec!["O1".into()],
            criteria: vec![HarnessProposedCriterion {
                id: "C1".into(),
                text: "Passes".into(),
                check_ids: vec!["unit".into()],
            }],
            checks: vec![HarnessProposedCheck {
                id: "unit".into(),
                program: "cargo".into(),
                args: vec!["test".into()],
                cwd: ".".into(),
                timeout_secs: 60,
                on_base: HarnessBaseExpectation::Fail,
            }],
            difficulty: HarnessDifficulty::Simple,
            size: HarnessSizeEstimate {
                files: 1,
                changed_lines: 20,
            },
            required_capabilities: vec!["coding".into()],
            review: HarnessReviewMode::None,
        }],
        final_checks: vec![],
        assumptions: vec![],
        questions: vec![],
    };
    store
        .harness(env(
            "cmd-plan",
            HarnessCommand::RecordPlan {
                proposal,
                authority_ref: "harness:trusted_local".into(),
                simulated: false,
            },
        ))
        .expect("record plan");
    store
        .harness(env(
            "cmd-approve",
            HarnessCommand::ApprovePlan {
                order_id: "wo-1".into(),
                plan_revision: 1,
                expected_revision: DecimalU64::new(3),
                expected_captain_epoch: DecimalU64::new(2),
            },
        ))
        .expect("approve plan");

    // Invariant I1: active worktree path & active branch uniqueness.
    let lane1 = HarnessLaneRecord {
        schema_version: HARNESS_SCHEMA_VERSION,
        lane_id: "lane-1".into(),
        order_id: "wo-1".into(),
        project_id: ProjectId::new("admiralty").expect("project"),
        task_id: Some(TaskId::new("wo-1.t1").expect("task")),
        attempt_number: 1,
        kind: HarnessLaneKind::Task,
        state: HarnessLaneState::Active,
        branch: "adm/wo-1/t/t1/a1".into(),
        worktree_path: "/tmp/wt/wo-1/t1-a1".into(),
        base_commit: "a".repeat(40),
        head_commit: None,
        created_utc: "2026-12-01T12:00:00Z".into(),
        updated_utc: "2026-12-01T12:00:00Z".into(),
    };
    store
        .harness(env(
            "cmd-lane-1",
            HarnessCommand::RegisterLane {
                lane: lane1.clone(),
            },
        ))
        .expect("register lane 1");

    let mut dup_path = lane1.clone();
    dup_path.lane_id = "lane-2".into();
    dup_path.branch = "adm/wo-1/t/t1/a2".into();
    assert!(
        store
            .harness(env(
                "cmd-lane-dup-path",
                HarnessCommand::RegisterLane { lane: dup_path }
            ))
            .is_err(),
        "I1 must reject duplicate active worktree_path"
    );

    let mut dup_branch = lane1.clone();
    dup_branch.lane_id = "lane-3".into();
    dup_branch.worktree_path = "/tmp/wt/wo-1/t1-a3".into();
    assert!(
        store
            .harness(env(
                "cmd-lane-dup-branch",
                HarnessCommand::RegisterLane { lane: dup_branch }
            ))
            .is_err(),
        "I1 must reject duplicate active (project, branch)"
    );

    // Retiring lane-1 releases the active path/branch uniqueness lock.
    store
        .harness(env(
            "cmd-lane-1-retire",
            HarnessCommand::UpdateLaneState {
                lane_id: "lane-1".into(),
                state: HarnessLaneState::Retired,
                head_commit: Some("b".repeat(40)),
            },
        ))
        .expect("retire lane 1");

    // Invariant I2: at most one active attempt per task.
    let att1 = HarnessAttemptRecord {
        schema_version: HARNESS_SCHEMA_VERSION,
        attempt_id: AttemptId::new("att-1").expect("att1"),
        order_id: "wo-1".into(),
        task_id: TaskId::new("wo-1.t1").expect("task"),
        attempt_number: 1,
        counted_attempt: true,
        state: HarnessAttemptState::Running,
        reject_reason: None,
        lane_id: Some("lane-1".into()),
        profile_id: "gpt-6-luna".into(),
        requested_model: "gpt-6-luna".into(),
        observed_model: None,
        requested_effort: Some("medium".into()),
        provider_session_id: None,
        candidate_commit: None,
        usage: HarnessUsageTotals::default(),
        started_utc: "2026-12-01T12:00:00Z".into(),
        finished_utc: None,
    };
    let HarnessQueryResult::Order(Some(active)) = store
        .harness_query(HarnessQuery::GetOrder {
            order_id: "wo-1".into(),
        })
        .expect("order")
    else {
        panic!("missing active order")
    };
    let reserve = |attempt, amount| HarnessCommand::ReserveWorker {
        attempt,
        expected_revision: active.revision.clone(),
        expected_captain_epoch: active.captain_epoch.clone(),
        ceiling_microusd: DecimalU64::new(amount),
    };
    let first = env("cmd-att-1", reserve(att1.clone(), 1_000_000));
    assert!(!store.harness(first.clone()).expect("reserve").duplicate);
    assert!(store.harness(first).expect("reserve replay").duplicate);
    let mut parallel = att1.clone();
    parallel.task_id = TaskId::new("wo-1.t2").expect("parallel task");
    parallel.attempt_id = AttemptId::new("att-other").expect("parallel attempt");
    assert!(
        store
            .harness(env("competing", reserve(parallel, 1_000_000)))
            .is_err()
    );
    let settle = |amount| {
        env(
            "usage-att-1",
            HarnessCommand::SettleWorker {
                attempt_id: att1.attempt_id.clone(),
                usage: HarnessUsageTotals {
                    cost_known: true,
                    cost_microusd: Some(DecimalU64::new(amount)),
                    ..Default::default()
                },
            },
        )
    };
    assert!(!store.harness(settle(750_001)).expect("settle").duplicate);
    assert!(
        store
            .harness(settle(750_001))
            .expect("settlement replay")
            .duplicate
    );
    assert!(store.harness(settle(1)).is_err());

    let mut att2 = att1.clone();
    att2.attempt_id = AttemptId::new("att-2").expect("att2");
    att2.attempt_number = 2;
    assert!(
        store
            .harness(env(
                "cmd-att-2-conflict",
                HarnessCommand::StartAttempt {
                    attempt: att2.clone()
                }
            ))
            .is_err(),
        "I2 must reject second active attempt for same task"
    );

    // Reject attempt 1 with ProviderQuota -> counted_attempt becomes false and attempt 2 is now allowed!
    store
        .harness(env(
            "cmd-att-1-quota",
            HarnessCommand::UpdateAttempt {
                attempt_id: AttemptId::new("att-1").expect("att1"),
                state: HarnessAttemptState::Rejected,
                reject_reason: Some(HarnessRejectReason::ProviderQuota),
                observed_model: None,
                provider_session_id: None,
                candidate_commit: None,
                finished_utc: Some("2026-12-01T12:01:00Z".into()),
            },
        ))
        .expect("reject attempt 1 on quota");

    assert!(
        store
            .harness(env("overspend", reserve(att2.clone(), 250_000)))
            .is_err()
    );
    store
        .harness(env("cmd-att-2-ok", reserve(att2, 249_999)))
        .expect("attempt 2 allowed once attempt 1 is non-active");

    // Verify backup, reopen, and event cursoring preserve all harness rows.
    let backup_path = dir.path().join("backup.db");
    store.backup(&backup_path).expect("online SQLite backup");
    drop(store);

    let reopened = Store::open(&backup_path).expect("reopen backup");
    let HarnessQueryResult::Order(Some(order)) = reopened
        .harness_query(HarnessQuery::GetOrder {
            order_id: "wo-1".into(),
        })
        .expect("get order")
    else {
        panic!("expected persisted order in backup");
    };
    assert_eq!(order.state, HarnessOrderState::Running);
    assert_eq!(order.captain_epoch.get(), 2);
    assert_eq!(order.active_plan_revision, 1);

    let HarnessQueryResult::Attempts(attempts) = reopened
        .harness_query(HarnessQuery::ListAttempts {
            order_id: "wo-1".into(),
            task_id: Some(TaskId::new("wo-1.t1").expect("task")),
        })
        .expect("list attempts")
    else {
        panic!("expected attempts");
    };
    assert_eq!(attempts.len(), 2);
    assert_eq!(worker_allowance(&order, &attempts[..1]), Some(249_999));
    assert_eq!(worker_allowance(&order, &attempts), None);
    let mut closed = attempts.clone();
    closed[1].state = HarnessAttemptState::Rejected;
    assert_eq!(
        worker_allowance(&order, &closed),
        None,
        "unknown spend blocks restart"
    );
    closed[1].usage.cost_known = true;
    closed[1].usage.cost_microusd = Some(DecimalU64::new(249_999));
    assert_eq!(worker_allowance(&order, &closed), None, "exactly exhausted");
    closed[1].usage.cost_microusd = Some(DecimalU64::new(u64::MAX));
    assert_eq!(worker_allowance(&order, &closed), None, "no wraparound");
    let mut capped = order.clone();
    capped.spec.budget.max_total_attempts = 1;
    assert_eq!(worker_allowance(&capped, &attempts[..1]), None);
    assert!(!attempts[0].counted_attempt, "quota failure must not count");
    assert_eq!(attempts[1].state, HarnessAttemptState::Running);

    let HarnessQueryResult::Events(events) = reopened
        .harness_query(HarnessQuery::ListEventsAfter {
            after_seq: 0,
            limit: 50,
        })
        .expect("list events")
    else {
        panic!("expected events");
    };
    assert!(events.len() >= 8);
    assert!(events.windows(2).all(|w| w[0].seq.get() < w[1].seq.get()));

    let HarnessQueryResult::SummaryCounts(counts) = reopened
        .harness_query(HarnessQuery::SummaryCounts)
        .expect("summary counts")
    else {
        panic!("expected summary counts");
    };
    assert_eq!(counts.active_orders, 1);
    assert_eq!(counts.active_attempts, 1);
    assert_eq!(counts.active_lanes, 0);
}

#[test]
fn role_spend_reservations_settlement_and_restart_unknown_cost_blocking() {
    let dir = private_dir();
    let db = dir.path().join("role-spend.db");
    let store = Store::open(&db).expect("open store");
    let spec = sample_order_spec("wo-roles");

    store
        .harness(env("create", HarnessCommand::CreateOrder { spec }))
        .expect("create order");
    store
        .harness(env(
            "to-planning",
            HarnessCommand::TransitionOrder {
                order_id: "wo-roles".into(),
                expected_revision: DecimalU64::new(1),
                expected_captain_epoch: DecimalU64::new(1),
                event: HarnessOrderEvent::StartPlanning,
            },
        ))
        .expect("start planning");

    // 1. Planner reserves full $1.00 (1_000_000 microusd) while in Planning state.
    let plan_r1 = env(
        "reserve-role-plan-wo-roles-r2-a1",
        HarnessCommand::ReserveRoleSpend {
            run_id: "plan-wo-roles-r2-a1".into(),
            order_id: "wo-roles".into(),
            role: HarnessRole::Planner,
            profile_id: "planner-strong".into(),
            verifying_attempt_id: None,
            expected_revision: DecimalU64::new(2),
            expected_captain_epoch: DecimalU64::new(1),
            ceiling_microusd: DecimalU64::new(1_000_000),
        },
    );
    assert!(
        !store
            .harness(plan_r1.clone())
            .expect("reserve plan a1")
            .duplicate
    );
    assert!(store.harness(plan_r1).expect("replay plan a1").duplicate);

    // Concurrent second planner launch while first is Running MUST fail.
    assert!(
        store
            .harness(env(
                "reserve-role-plan-wo-roles-r2-a2",
                HarnessCommand::ReserveRoleSpend {
                    run_id: "plan-wo-roles-r2-a2".into(),
                    order_id: "wo-roles".into(),
                    role: HarnessRole::Planner,
                    profile_id: "planner-strong".into(),
                    verifying_attempt_id: None,
                    expected_revision: DecimalU64::new(2),
                    expected_captain_epoch: DecimalU64::new(1),
                    ceiling_microusd: DecimalU64::new(1_000_000),
                },
            ))
            .is_err()
    );

    // Settle failed planner attempt 1 for 150_000 microusd; replay idempotent, conflict rejected.
    let settle_p1 = |cost| {
        env(
            "usage-role-plan-wo-roles-r2-a1",
            HarnessCommand::SettleRoleSpend {
                run_id: "plan-wo-roles-r2-a1".into(),
                usage: HarnessUsageTotals {
                    cost_known: true,
                    cost_microusd: Some(DecimalU64::new(cost)),
                    ..Default::default()
                },
            },
        )
    };
    assert!(
        !store
            .harness(settle_p1(150_000))
            .expect("settle plan a1")
            .duplicate
    );
    assert!(
        store
            .harness(settle_p1(150_000))
            .expect("replay settle a1")
            .duplicate
    );
    assert!(store.harness(settle_p1(1)).is_err());

    // Repair round 2 cannot claim stale 1_000_000 ceiling; must claim exact 850_000.
    assert!(
        store
            .harness(env(
                "reserve-role-plan-wo-roles-r2-a2-bad",
                HarnessCommand::ReserveRoleSpend {
                    run_id: "plan-wo-roles-r2-a2-bad".into(),
                    order_id: "wo-roles".into(),
                    role: HarnessRole::Planner,
                    profile_id: "planner-strong".into(),
                    verifying_attempt_id: None,
                    expected_revision: DecimalU64::new(2),
                    expected_captain_epoch: DecimalU64::new(1),
                    ceiling_microusd: DecimalU64::new(1_000_000),
                },
            ))
            .is_err()
    );
    store
        .harness(env(
            "reserve-role-plan-wo-roles-r2-a2",
            HarnessCommand::ReserveRoleSpend {
                run_id: "plan-wo-roles-r2-a2".into(),
                order_id: "wo-roles".into(),
                role: HarnessRole::Planner,
                profile_id: "planner-strong".into(),
                verifying_attempt_id: None,
                expected_revision: DecimalU64::new(2),
                expected_captain_epoch: DecimalU64::new(1),
                ceiling_microusd: DecimalU64::new(850_000),
            },
        ))
        .expect("reserve plan a2 at exact 850_000");
    store
        .harness(env(
            "usage-role-plan-wo-roles-r2-a2",
            HarnessCommand::SettleRoleSpend {
                run_id: "plan-wo-roles-r2-a2".into(),
                usage: HarnessUsageTotals {
                    cost_known: true,
                    cost_microusd: Some(DecimalU64::new(100_000)),
                    ..Default::default()
                },
            },
        ))
        .expect("settle plan a2");

    // Approve plan -> Running (remaining balance = 750_000).
    let proposal = sample_plan("wo-roles");
    store
        .harness(env(
            "record-plan",
            HarnessCommand::RecordPlan {
                proposal,
                authority_ref: "harness:trusted_local".into(),
                simulated: true,
            },
        ))
        .expect("record plan");
    store
        .harness(env(
            "approve-plan",
            HarnessCommand::ApprovePlan {
                order_id: "wo-roles".into(),
                plan_revision: 1,
                expected_revision: DecimalU64::new(2),
                expected_captain_epoch: DecimalU64::new(1),
            },
        ))
        .expect("approve plan");

    // 2. Worker must see 750_000 (not 1_000_000) after planner spend.
    let att1 = HarnessAttemptRecord {
        schema_version: HARNESS_SCHEMA_VERSION,
        attempt_id: AttemptId::new("att-r-1").expect("att1"),
        order_id: "wo-roles".into(),
        task_id: TaskId::new("wo-roles.t1").expect("task"),
        attempt_number: 1,
        counted_attempt: true,
        state: HarnessAttemptState::Running,
        reject_reason: None,
        lane_id: None,
        profile_id: "worker-t0".into(),
        requested_model: "fake/worker-t0".into(),
        observed_model: None,
        requested_effort: Some("medium".into()),
        provider_session_id: None,
        candidate_commit: None,
        usage: HarnessUsageTotals::default(),
        started_utc: "2026-12-01T12:00:00Z".into(),
        finished_utc: None,
    };
    assert!(
        store
            .harness(env(
                "start-att-bad",
                HarnessCommand::ReserveWorker {
                    attempt: att1.clone(),
                    expected_revision: DecimalU64::new(3),
                    expected_captain_epoch: DecimalU64::new(1),
                    ceiling_microusd: DecimalU64::new(1_000_000),
                },
            ))
            .is_err()
    );
    store
        .harness(env(
            "start-att-1",
            HarnessCommand::ReserveWorker {
                attempt: att1.clone(),
                expected_revision: DecimalU64::new(3),
                expected_captain_epoch: DecimalU64::new(1),
                ceiling_microusd: DecimalU64::new(750_000),
            },
        ))
        .expect("reserve worker at 750_000");

    // 3. Reviewer CANNOT reserve while worker attempt has not settled cost yet!
    assert!(
        store
            .harness(env(
                "reserve-role-review-early",
                HarnessCommand::ReserveRoleSpend {
                    run_id: "review-early".into(),
                    order_id: "wo-roles".into(),
                    role: HarnessRole::Reviewer,
                    profile_id: "reviewer-1".into(),
                    verifying_attempt_id: Some(att1.attempt_id.clone()),
                    expected_revision: DecimalU64::new(3),
                    expected_captain_epoch: DecimalU64::new(1),
                    ceiling_microusd: DecimalU64::new(750_000),
                },
            ))
            .is_err()
    );

    // Once worker settles 250_000 (remaining = 500_000), Reviewer CAN reserve for that attempt!
    store
        .harness(env(
            "usage-att-r-1",
            HarnessCommand::SettleWorker {
                attempt_id: att1.attempt_id.clone(),
                usage: HarnessUsageTotals {
                    cost_known: true,
                    cost_microusd: Some(DecimalU64::new(250_000)),
                    ..Default::default()
                },
            },
        ))
        .expect("settle worker");
    store
        .harness(env(
            "reserve-role-review-att-r-1-deadbeef",
            HarnessCommand::ReserveRoleSpend {
                run_id: "review-att-r-1-deadbeef".into(),
                order_id: "wo-roles".into(),
                role: HarnessRole::Reviewer,
                profile_id: "reviewer-1".into(),
                verifying_attempt_id: Some(att1.attempt_id.clone()),
                expected_revision: DecimalU64::new(3),
                expected_captain_epoch: DecimalU64::new(1),
                ceiling_microusd: DecimalU64::new(500_000),
            },
        ))
        .expect("reserve reviewer at 500_000");
    store
        .harness(env(
            "usage-role-review-att-r-1-deadbeef",
            HarnessCommand::SettleRoleSpend {
                run_id: "review-att-r-1-deadbeef".into(),
                usage: HarnessUsageTotals {
                    cost_known: true,
                    cost_microusd: Some(DecimalU64::new(125_000)),
                    ..Default::default()
                },
            },
        ))
        .expect("settle reviewer");

    // Reject attempt 1 so Captain decision can reserve remaining 375_000.
    store
        .harness(env(
            "reject-att-r-1",
            HarnessCommand::UpdateAttempt {
                attempt_id: att1.attempt_id.clone(),
                state: HarnessAttemptState::Rejected,
                reject_reason: Some(HarnessRejectReason::CheckFailed),
                observed_model: None,
                provider_session_id: None,
                candidate_commit: None,
                finished_utc: Some("2026-12-01T12:05:00Z".into()),
            },
        ))
        .expect("reject att1");

    // 4. Captain decision reserves 375_000 and settles with UNKNOWN cost (missing usage).
    store
        .harness(env(
            "reserve-role-capdec-wo-roles-t1-d1",
            HarnessCommand::ReserveRoleSpend {
                run_id: "capdec-wo-roles-t1-d1".into(),
                order_id: "wo-roles".into(),
                role: HarnessRole::Captain,
                profile_id: "captain-1".into(),
                verifying_attempt_id: None,
                expected_revision: DecimalU64::new(3),
                expected_captain_epoch: DecimalU64::new(1),
                ceiling_microusd: DecimalU64::new(375_000),
            },
        ))
        .expect("reserve captain at 375_000");
    store
        .harness(env(
            "usage-role-capdec-wo-roles-t1-d1",
            HarnessCommand::SettleRoleSpend {
                run_id: "capdec-wo-roles-t1-d1".into(),
                usage: HarnessUsageTotals {
                    cost_known: false,
                    cost_microusd: None,
                    ..Default::default()
                },
            },
        ))
        .expect("settle captain with unknown cost");

    // 5. Backup + reopen: role spend rows persist and unknown cost holds ALL further spend!
    let backup_path = dir.path().join("role-spend-backup.db");
    store.backup(&backup_path).expect("backup");
    drop(store);

    let reopened = Store::open(&backup_path).expect("reopen");
    let HarnessQueryResult::RoleSpend(runs) = reopened
        .harness_query(HarnessQuery::ListRoleSpend {
            order_id: "wo-roles".into(),
        })
        .expect("list role spend")
    else {
        panic!("expected role spend rows");
    };
    assert_eq!(runs.len(), 4);
    assert_eq!(runs[0].role, HarnessRole::Planner);
    assert_eq!(runs[2].role, HarnessRole::Reviewer);
    assert_eq!(runs[3].role, HarnessRole::Captain);
    assert!(!runs[3].usage.cost_known);

    let mut att2 = att1;
    att2.attempt_id = AttemptId::new("att-r-2").expect("att2");
    att2.attempt_number = 2;
    assert!(
        reopened
            .harness(env(
                "start-att-2-blocked",
                HarnessCommand::ReserveWorker {
                    attempt: att2,
                    expected_revision: DecimalU64::new(3),
                    expected_captain_epoch: DecimalU64::new(1),
                    ceiling_microusd: DecimalU64::new(375_000),
                },
            ))
            .is_err(),
        "unknown captain cost must continue blocking worker launches after restart"
    );
}
