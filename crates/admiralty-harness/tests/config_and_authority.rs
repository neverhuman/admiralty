use admiralty_core::{
    AcceptanceCriterion, AttemptId, CandidateDecisionEvidence, CheckSpec, DomainEvent,
    LifecycleAction, LifecycleCommand, PrincipalId, ProjectId, RootId, SourceIdentity,
    TaskContract, TaskId, content_digest, harness::*, interfaces::DecimalU64,
};
use admiralty_harness::{
    DecisionLedger, ExecutionProfile, HarnessConfig, ResourceProfile,
    authority::{HARNESS_CAPTAIN_PRODUCER, HARNESS_VERIFIER_PRODUCER},
    install_trusted_local_authorities,
};
use admiralty_store::{
    Store,
    harness::{HarnessCommand, HarnessCommandEnvelope},
};
use std::{fs, sync::Arc};

fn private_dir() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).expect("0700 tempdir");
    }
    dir
}

#[test]
fn example_harness_config_parses_and_enforces_private_file_and_secret_guards() {
    let example = include_str!("../../../configs/examples/harness.toml");
    let parsed = HarnessConfig::parse_str(example).expect("example harness.toml is valid");
    assert_eq!(parsed.execution_profile, ExecutionProfile::TrustedLocal);
    assert_eq!(parsed.projects.len(), 1);
    assert!(!parsed.projects[0].allow_bypass);
    assert!(!parsed.projects[0].auto_merge);

    // Worker resource profile remediates F8 (max_tasks: 32 -> EAGAIN).
    let worker_res = ResourceProfile::for_role(HarnessRole::Worker);
    assert_eq!(worker_res.max_tasks, 4_096);
    assert!(worker_res.memory_max_bytes >= 8 * 1024 * 1024 * 1024);

    // Embedded API key rejected.
    let leaky = format!("{example}\n# sk-live1234567890abcdef123456\n");
    assert!(HarnessConfig::parse_str(&leaky).is_err());

    // Bypass without explicit allow_bypass = true rejected.
    let bad_bypass = example.replace(
        "permissions = \"workspace_write\"",
        "permissions = \"bypass\"",
    );
    assert!(HarnessConfig::parse_str(&bad_bypass).is_err());

    // On Unix, world/group-readable config file rejected; 0600 accepted.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let dir = private_dir();
        let cfg_path = dir.path().join("harness.toml");
        fs::write(&cfg_path, example).expect("write cfg");
        fs::set_permissions(&cfg_path, fs::Permissions::from_mode(0o644)).expect("chmod 0644");
        assert!(HarnessConfig::load_private(&cfg_path).is_err());
        fs::set_permissions(&cfg_path, fs::Permissions::from_mode(0o600)).expect("chmod 0600");
        HarnessConfig::load_private(&cfg_path).expect("0600 config loads");
    }
}

#[test]
fn trusted_local_lifecycle_authority_requires_persisted_verifier_verdict() {
    let dir = private_dir();
    let db = dir.path().join("harness.db");
    let ledger = Arc::new(DecisionLedger::new());
    let store = Store::open_with_startup_authorities(
        &db,
        install_trusted_local_authorities(Arc::clone(&ledger)),
    )
    .expect("open store with trusted_local authority");

    let contract = TaskContract {
        schema_version: 1,
        project_id: ProjectId::new("admiralty").expect("project"),
        root_id: RootId::new("root-1").expect("root"),
        task_id: TaskId::new("wo-1.t1").expect("task"),
        revision: 1,
        title: "Verify authority".into(),
        objective: "Ensure unverified candidate decisions are denied".into(),
        non_goals: vec![],
        owned_paths: vec!["src/lib.rs".into()],
        forbidden_paths: vec![],
        read_first: vec![],
        dependencies: vec![],
        criteria: vec![AcceptanceCriterion {
            id: "C1".into(),
            text: "Check passes".into(),
            check_ids: vec!["unit".into()],
        }],
        checks: vec![CheckSpec {
            id: "unit".into(),
            program: "cargo".into(),
            args: vec!["test".into()],
            cwd: ".".into(),
            timeout_secs: 60,
        }],
        authority_ref: "harness:trusted_local".into(),
        max_attempts: 4,
        simulated: false,
    };
    let task_id = contract.task_id.clone();
    let attempt_id = AttemptId::new("att-1").expect("attempt");

    // Submit -> Claim -> Start -> Submit candidate.
    let src = |producer: &str, seq: &str| SourceIdentity {
        producer_id: producer.into(),
        incarnation: "inc-1".into(),
        sequence: seq.into(),
    };
    let ts = "2026-12-01T12:00:00Z";
    store
        .append(
            src(HARNESS_CAPTAIN_PRODUCER, "1"),
            DomainEvent::TaskSubmitted {
                contract: contract.clone(),
            },
            ts.to_owned(),
        )
        .expect("submit");
    store
        .append(
            src(HARNESS_CAPTAIN_PRODUCER, "2"),
            DomainEvent::TaskClaimed {
                task_id: task_id.clone(),
                revision: 1,
                attempt_id: attempt_id.clone(),
                owner: PrincipalId::new("worker.luna").expect("owner"),
            },
            ts.to_owned(),
        )
        .expect("claim");
    store
        .append(
            src(HARNESS_CAPTAIN_PRODUCER, "3"),
            DomainEvent::TaskStarted {
                task_id: task_id.clone(),
                attempt_id: attempt_id.clone(),
            },
            ts.to_owned(),
        )
        .expect("start");
    store
        .append(
            src(HARNESS_CAPTAIN_PRODUCER, "4"),
            DomainEvent::CandidateSubmitted {
                task_id: task_id.clone(),
                attempt_id: attempt_id.clone(),
                candidate_ref: "harness:lane-1".into(),
            },
            ts.to_owned(),
        )
        .expect("candidate submitted");

    let snap = store.snapshot().expect("snapshot");
    let task_digest = content_digest(&snap.projection.tasks[&task_id]).expect("task digest");
    let contract_digest = content_digest(&contract).expect("contract digest");

    let decide_cmd = LifecycleCommand {
        protocol_version: 2,
        task_id: task_id.clone(),
        expected_task_digest: task_digest.clone(),
        actor: PrincipalId::new(HARNESS_VERIFIER_PRODUCER).expect("verifier"),
        action: LifecycleAction::DecideCandidate {
            attempt_id: attempt_id.clone(),
            candidate_ref: "harness:lane-1".into(),
            accepted: true,
            evidence: CandidateDecisionEvidence {
                contract_digest,
                verification_policy_digest: format!("sha256:{}", "d".repeat(64)),
                receipt_digest: format!("sha256:{}", "c".repeat(64)),
                custody_digest: format!("sha256:{}", "e".repeat(64)),
                closure_digest: format!("sha256:{}", "f".repeat(64)),
                source_commit_sha: "a".repeat(40),
                source_tree_sha: "b".repeat(40),
                verifier: PrincipalId::new(HARNESS_VERIFIER_PRODUCER).expect("verifier"),
            },
        },
    };

    // Denied before verdict is in ledger, and denied if producer is worker.
    assert!(
        store
            .execute_lifecycle(
                src("worker.luna", "1"),
                decide_cmd.clone(),
                ts.to_owned(),
                None
            )
            .is_err()
    );
    assert!(
        store
            .execute_lifecycle(
                src(HARNESS_VERIFIER_PRODUCER, "1"),
                decide_cmd.clone(),
                ts.to_owned(),
                None
            )
            .is_err()
    );

    // Record order/attempt/verdict in harness tables, rebuild ledger from store, then accept!
    let spec = HarnessOrderSpec {
        schema_version: HARNESS_SCHEMA_VERSION,
        order_id: "wo-1".into(),
        root_id: RootId::new("root-1").expect("root"),
        title: "Authority order".into(),
        request_text: "Test authority ledger recovery.".into(),
        targets: vec![HarnessOrderTarget {
            project_id: ProjectId::new("admiralty").expect("project"),
            base_ref: "origin/main".into(),
            deliver: HarnessDeliverMode::PullRequest,
        }],
        outcomes: vec![HarnessOutcomeSpec {
            id: "O1".into(),
            text: "Recover ledger".into(),
            source_quote: None,
        }],
        budget: HarnessOrderBudget {
            max_cost_microusd: DecimalU64::new(100_000),
            max_input_tokens: DecimalU64::new(100_000),
            max_output_tokens: DecimalU64::new(10_000),
            max_wall_secs: 600,
            max_total_attempts: 4,
        },
        approval: HarnessApprovalMode::Auto,
        requested_planner_profile: None,
        requested_worker_profile: None,
    };
    store
        .harness(HarnessCommandEnvelope {
            command_id: "c1".into(),
            observed_utc: ts.into(),
            command: HarnessCommand::CreateOrder { spec },
        })
        .expect("create order");
    store
        .harness(HarnessCommandEnvelope {
            command_id: "c2".into(),
            observed_utc: ts.into(),
            command: HarnessCommand::StartAttempt {
                attempt: HarnessAttemptRecord {
                    schema_version: HARNESS_SCHEMA_VERSION,
                    attempt_id: attempt_id.clone(),
                    order_id: "wo-1".into(),
                    task_id: task_id.clone(),
                    attempt_number: 1,
                    counted_attempt: true,
                    state: HarnessAttemptState::Verifying,
                    reject_reason: None,
                    lane_id: Some("lane-1".into()),
                    profile_id: "gpt-6-luna".into(),
                    requested_model: "gpt-6-luna".into(),
                    observed_model: None,
                    requested_effort: None,
                    provider_session_id: None,
                    candidate_commit: Some("a".repeat(40)),
                    usage: HarnessUsageTotals::default(),
                    started_utc: ts.into(),
                    finished_utc: None,
                },
            },
        })
        .expect("start attempt");
    let verdict = HarnessAttemptVerdict {
        schema_version: HARNESS_SCHEMA_VERSION,
        verdict_id: "v-1".into(),
        order_id: "wo-1".into(),
        task_id: task_id.clone(),
        attempt_id: attempt_id.clone(),
        candidate_commit: "a".repeat(40),
        accepted: true,
        reject_reason: None,
        checks: vec![HarnessCheckResult {
            check_id: "unit".into(),
            exit_code: Some(0),
            passed: true,
            timed_out: false,
            duration_ms: DecimalU64::new(100),
            output_digest: format!("sha256:{}", "e".repeat(64)),
            output_tail: "ok".into(),
        }],
        changed_paths: vec!["src/lib.rs".into()],
        out_of_scope_paths: vec![],
        tree_mutated_by_check: false,
        summary: "verified".into(),
        decided_utc: ts.into(),
    };
    store
        .harness(HarnessCommandEnvelope {
            command_id: "c3".into(),
            observed_utc: ts.into(),
            command: HarnessCommand::RecordVerdict {
                verdict: verdict.clone(),
            },
        })
        .expect("record verdict");
    let rebuilt = DecisionLedger::from_store(&store).expect("rebuild ledger from store");
    assert_eq!(rebuilt.get(&task_id, &attempt_id), Some(verdict.clone()));

    ledger.record(verdict);
    store
        .execute_lifecycle(
            src(HARNESS_VERIFIER_PRODUCER, "2"),
            decide_cmd,
            ts.to_owned(),
            None,
        )
        .expect("authorized verifier acceptance succeeds");
}
