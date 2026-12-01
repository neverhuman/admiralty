use admiralty_core::{AttemptId, ProjectId, RootId, TaskId, harness::*, interfaces::DecimalU64};

fn sample_spec() -> HarnessOrderSpec {
    HarnessOrderSpec {
        schema_version: HARNESS_SCHEMA_VERSION,
        order_id: "wo-001".into(),
        root_id: RootId::new("root-wo-001").expect("valid root id"),
        title: "Add harness foundation".into(),
        request_text: "Add deterministic order transitions and static plan linting.".into(),
        targets: vec![HarnessOrderTarget {
            project_id: ProjectId::new("admiralty").expect("valid project"),
            base_ref: "origin/main".into(),
            deliver: HarnessDeliverMode::PullRequest,
        }],
        outcomes: vec![HarnessOutcomeSpec {
            id: "O1".into(),
            text: "Order state machine rejects illegal transitions".into(),
            source_quote: Some("deterministic order transitions".into()),
        }],
        budget: HarnessOrderBudget {
            max_cost_microusd: DecimalU64::new(5_000_000),
            max_input_tokens: DecimalU64::new(2_000_000),
            max_output_tokens: DecimalU64::new(500_000),
            max_wall_secs: 7_200,
            max_total_attempts: 24,
        },
        approval: HarnessApprovalMode::Review,
        requested_planner_profile: Some("fable-5-2".into()),
        requested_worker_profile: Some("gpt-6-luna".into()),
    }
}

#[test]
fn order_spec_validates_and_rejects_misquoted_source_quote() {
    let spec = sample_spec();
    spec.validate().expect("valid spec");

    let mut bad = spec.clone();
    bad.outcomes[0].source_quote = Some("nonexistent quote".into());
    assert!(bad.validate().is_err());

    let mut bad_ref = spec;
    bad_ref.targets[0].base_ref = "origin/main..HEAD".into();
    assert!(bad_ref.validate().is_err());
}

#[test]
fn order_state_machine_enforces_lifecycle_and_pause_block_restoration() {
    let (s, prev) = order_transition(
        HarnessOrderState::Draft,
        None,
        &HarnessOrderEvent::StartPlanning,
    )
    .expect("draft -> planning");
    assert_eq!((s, prev), (HarnessOrderState::Planning, None));

    let (s, prev) = order_transition(
        s,
        prev,
        &HarnessOrderEvent::PlanReady { needs_review: true },
    )
    .expect("planning -> plan_review");
    assert_eq!((s, prev), (HarnessOrderState::PlanReview, None));

    let (s, prev) =
        order_transition(s, prev, &HarnessOrderEvent::ApprovePlan).expect("review -> running");
    assert_eq!((s, prev), (HarnessOrderState::Running, None));

    // Pause remembers Running and Resume restores Running.
    let (s, prev) =
        order_transition(s, prev, &HarnessOrderEvent::Pause).expect("running -> paused");
    assert_eq!(
        (s, prev),
        (HarnessOrderState::Paused, Some(HarnessOrderState::Running))
    );
    let (s, prev) =
        order_transition(s, prev, &HarnessOrderEvent::Resume).expect("paused -> running");
    assert_eq!((s, prev), (HarnessOrderState::Running, None));

    // Block remembers Running and Unblock restores Running.
    let (s, prev) = order_transition(
        s,
        prev,
        &HarnessOrderEvent::Block {
            reason: "waiting on decision".into(),
        },
    )
    .expect("running -> blocked");
    assert_eq!(
        (s, prev),
        (HarnessOrderState::Blocked, Some(HarnessOrderState::Running))
    );
    let (s, prev) =
        order_transition(s, prev, &HarnessOrderEvent::Unblock).expect("blocked -> running");
    assert_eq!((s, prev), (HarnessOrderState::Running, None));

    // Integrating can loop back to Running for repair, then proceed to Delivered.
    let (s, prev) = order_transition(s, prev, &HarnessOrderEvent::AllTasksAccepted)
        .expect("running -> integrating");
    let (s, prev) = order_transition(s, prev, &HarnessOrderEvent::IntegrationRepairNeeded)
        .expect("integrating -> running");
    let (s, prev) = order_transition(s, prev, &HarnessOrderEvent::AllTasksAccepted)
        .expect("running -> integrating");
    let (s, prev) = order_transition(s, prev, &HarnessOrderEvent::IntegrationPassed)
        .expect("integrating -> delivering");
    let (s, prev) = order_transition(s, prev, &HarnessOrderEvent::DeliverCompleted)
        .expect("delivering -> delivered");
    assert_eq!((s, prev), (HarnessOrderState::Delivered, None));

    // Terminal state rejects every further transition.
    assert!(order_transition(s, prev, &HarnessOrderEvent::Cancel).is_err());
    assert!(
        order_transition(
            HarnessOrderState::Draft,
            None,
            &HarnessOrderEvent::ApprovePlan
        )
        .is_err()
    );
}

#[test]
fn attempt_transitions_and_retry_policy_preserve_quota_non_consumption() {
    let s = attempt_transition(HarnessAttemptState::Queued, HarnessAttemptState::Preparing)
        .expect("queued -> preparing");
    let s = attempt_transition(s, HarnessAttemptState::Running).expect("preparing -> running");
    let s = attempt_transition(s, HarnessAttemptState::Exited).expect("running -> exited");
    let s = attempt_transition(s, HarnessAttemptState::Verifying).expect("exited -> verifying");
    let s = attempt_transition(s, HarnessAttemptState::Accepted).expect("verifying -> accepted");
    assert_eq!(s, HarnessAttemptState::Accepted);
    assert!(attempt_transition(s, HarnessAttemptState::Rejected).is_err());

    assert!(!HarnessRejectReason::ProviderQuota.consumes_attempt());
    assert!(!HarnessRejectReason::ProviderAuth.consumes_attempt());
    assert!(!HarnessRejectReason::ProviderCrash.consumes_attempt());
    assert!(!HarnessRejectReason::Infra.consumes_attempt());
    assert!(!HarnessRejectReason::MergeConflict.consumes_attempt());
    assert!(HarnessRejectReason::CheckFailed.consumes_attempt());
    assert!(HarnessRejectReason::ScopeViolation.consumes_attempt());

    assert_eq!(
        next_retry_action(
            HarnessRejectReason::ProviderQuota,
            6,
            3,
            2,
            6,
            Some("sol"),
            Some("codex-pro"),
        ),
        HarnessRetryDecision::WaitForPool {
            pool_id: "codex-pro".into()
        }
    );
    assert_eq!(
        next_retry_action(
            HarnessRejectReason::MergeConflict,
            1,
            1,
            2,
            6,
            Some("sol"),
            Some("codex-pro"),
        ),
        HarnessRetryDecision::SpawnConflictResolver
    );
    assert_eq!(
        next_retry_action(
            HarnessRejectReason::CheckFailed,
            2,
            2,
            2,
            6,
            Some("sol"),
            Some("codex-pro"),
        ),
        HarnessRetryDecision::Escalate {
            next_profile_id: "sol".into()
        }
    );
    assert_eq!(
        next_retry_action(
            HarnessRejectReason::CheckFailed,
            6,
            1,
            2,
            6,
            Some("sol"),
            Some("codex-pro"),
        ),
        HarnessRetryDecision::AskCaptain
    );
}

#[test]
fn verdict_rejects_accepted_with_failing_check_or_scope_violation_or_tree_mutation() {
    let valid = HarnessAttemptVerdict {
        schema_version: HARNESS_SCHEMA_VERSION,
        verdict_id: "verdict-1".into(),
        order_id: "wo-001".into(),
        task_id: TaskId::new("wo-001.t1").expect("task id"),
        attempt_id: AttemptId::new("att-1").expect("attempt id"),
        candidate_commit: "a".repeat(40),
        accepted: true,
        reject_reason: None,
        checks: vec![HarnessCheckResult {
            check_id: "unit".into(),
            exit_code: Some(0),
            passed: true,
            timed_out: false,
            duration_ms: DecimalU64::new(1250),
            output_digest: format!("sha256:{}", "b".repeat(64)),
            output_tail: "test ok".into(),
        }],
        changed_paths: vec!["crates/admiralty-core/src/harness/order.rs".into()],
        out_of_scope_paths: vec![],
        tree_mutated_by_check: false,
        summary: "all checks passed on clean verify tree".into(),
        decided_utc: "2026-12-01T12:00:00Z".into(),
    };
    valid.validate().expect("valid accepted verdict");

    let mut mutated = valid.clone();
    mutated.tree_mutated_by_check = true;
    assert!(mutated.validate().is_err());

    let mut oos = valid.clone();
    oos.out_of_scope_paths = vec!["Cargo.lock".into()];
    assert!(oos.validate().is_err());

    let mut failed_check = valid;
    failed_check.checks[0].passed = false;
    assert!(failed_check.validate().is_err());
}
