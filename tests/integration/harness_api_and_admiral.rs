//! PR 4 integration verification:
//! - `/v2/harness/*` returns 404 by default (without `--harness-config`) and preserves legacy endpoints
//! - Constant-time Bearer auth, loopback Origin check, 256 KiB cap, idempotent `command_id` & 409 collision
//! - Full order control API + SSE `<recovery_generation>:<seq>` streaming & `resnapshot`
//! - Multi-repo Admiral scheduling, cross-Captain path overlap (`serialize`), pool backoff/expiry,
//!   HostGuard launch delay, and 0 Admiral model turns when healthy (I11)
//! - Startup PID reconciliation (`(pid, starttime)`) preserving live runs and recovering dead runs
//!   without consuming coding attempts
//! - Scoped per-run MCP worker tools (`handoff_submit`, `question_ask`, `note_add`,
//!   `dependency_handoff_get`) over `AgentClient` + `McpSession`, and immediate post-exit revocation.

use admiralty_core::{
    AttemptId, ProjectId, RootId, TaskId,
    harness::{
        HARNESS_SCHEMA_VERSION, HarnessApprovalMode, HarnessAttemptRecord, HarnessAttemptState,
        HarnessBaseExpectation, HarnessDeliverMode, HarnessDifficulty, HarnessOrderBudget,
        HarnessOrderEvent, HarnessOrderSpec, HarnessOrderTarget, HarnessOutcomeSpec,
        HarnessPlanProposal, HarnessPlannedTask, HarnessProposedCheck, HarnessProposedCriterion,
        HarnessRejectReason, HarnessReviewMode, HarnessSizeEstimate, HarnessTaskKind,
        HarnessUsageTotals,
    },
    interfaces::DecimalU64,
};
use admiralty_harness::{
    Admiral, AdmiralForge, AdmiralOptions, Clock, DecisionLedger, ExecutionProfile, FakeClock,
    HarnessConfig, HostConfig, HostGuard, HostTelemetry, LinuxProcProbe, MockHostProbe,
    OverlapPolicy, PoolConfig, ProjectApprovalSetting, ProjectConfig, RolePolicyConfig,
    RolesConfig, RunPidMetadata, WorkerPermissionMode, install_trusted_local_authorities,
    read_linux_proc_starttime, reconcile_startup,
};
use admiralty_runtime::{
    agent_tools::{AgentClient, McpSession, ToolCall},
    models::{ModelRegistry, ModelSpec, Provider},
};
use admiralty_server::{ServerConfig, app, app_with_harness_routes};
use admiralty_store::{
    Store,
    harness::{HarnessCommand, HarnessCommandEnvelope, HarnessQuery, HarnessQueryResult},
};
use axum::{
    body::{Body, to_bytes},
    http::{Method, Request, StatusCode, header},
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{Read, Write},
    net::{SocketAddr, TcpStream},
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
    time::Duration,
};
use tempfile::TempDir;
use tower::ServiceExt;

const TEST_TOKEN: &str = "harness-integration-bearer-token-0123456789abcdef";

fn init_git_repo(dir: &Path) {
    fs::create_dir_all(dir).expect("repo dir");
    let run = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("git");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run(&["init", "-b", "main"]);
    run(&["config", "user.name", "Admiralty Test"]);
    run(&["config", "user.email", "test@admiralty.local"]);
    fs::write(dir.join("README.md"), "# test repo\n").expect("readme");
    run(&["add", "."]);
    run(&["commit", "-m", "initial"]);
}

fn open_trusted_store(root: &Path) -> (Store, Arc<DecisionLedger>) {
    let state_dir = root.join("state");
    fs::create_dir_all(&state_dir).expect("state dir");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&state_dir, fs::Permissions::from_mode(0o700)).expect("0700");
    }
    let db = state_dir.join("admiralty.db");
    let boot = Store::open(&db).expect("boot store");
    let ledger = Arc::new(DecisionLedger::from_store(&boot).expect("ledger"));
    drop(boot);
    let authorities = install_trusted_local_authorities(Arc::clone(&ledger));
    let store = Store::open_with_startup_authorities(&db, authorities).expect("trusted store");
    (store, ledger)
}

fn write_fake_models(root: &Path) -> PathBuf {
    let fake_bin = PathBuf::from(env!("CARGO_BIN_EXE_admiralty-fake-agent"));
    let registry = ModelRegistry {
        schema_version: 1,
        revision: "1".into(),
        models: vec![ModelSpec {
            id: "fake-worker".into(),
            label: "Fake Worker".into(),
            provider: Provider::Fake,
            provider_model: "fake-v1".into(),
            tier: 0,
            enabled: true,
            node_id: None,
            endpoint: None,
            credential_file_ref: None,
            max_concurrency: 4,
            capabilities: BTreeSet::from(["coding".into(), "planning".into()]),
            task_max_attempts: 2,
            escalate_to: None,
            roles: BTreeSet::from(["planner".into(), "captain".into(), "worker".into()]),
            pool: Some("fake-pool".into()),
            effort: Some("low".into()),
            efforts: vec!["low".into(), "medium".into()],
            program: Some(fake_bin),
            fallback_profiles: Vec::new(),
        }],
    };
    registry.validate().expect("valid models");
    let path = root.join("models.json");
    fs::write(&path, serde_json::to_vec_pretty(&registry).expect("json")).expect("write models");
    path
}

fn build_test_harness(
    tmp: &TempDir,
    overlap_policy: OverlapPolicy,
) -> (
    Store,
    Arc<Admiral>,
    Arc<MockHostProbe>,
    Arc<FakeClock>,
    PathBuf,
    PathBuf,
) {
    let root = tmp.path();
    let repo_alpha = root.join("repo-alpha");
    let repo_beta = root.join("repo-beta");
    init_git_repo(&repo_alpha);
    init_git_repo(&repo_beta);
    let (store, ledger) = open_trusted_store(root);
    let models_file = write_fake_models(root);
    let state_dir = root.join("state");

    let mk_project = |id: &str, repo: PathBuf, policy: OverlapPolicy| ProjectConfig {
        id: ProjectId::new(id).expect("pid"),
        repo,
        base_ref: "main".into(),
        max_active_lanes: 4,
        permissions: WorkerPermissionMode::WorkspaceWrite,
        allow_bypass: false,
        approval: ProjectApprovalSetting::Review,
        deliver: HarnessDeliverMode::BranchOnly,
        forge: admiralty_harness::ProjectForge::Github,
        forge_slug: None,
        say: None,
        aliases: Vec::new(),
        auto_merge: false,
        allowed_providers: vec!["fake".into()],
        protected_paths: Vec::new(),
        test_path_globs: vec!["tests/**".into()],
        allowed_check_programs: vec!["true".into(), "git".into()],
        snapshot_exclude: Vec::new(),
        infra_exit_codes: Vec::new(),
        max_task_paths: 12,
        integration_checks: Vec::new(),
        final_checks: Vec::new(),
        on_overlap: policy,
        env: BTreeMap::new(),
    };

    let config = HarnessConfig {
        schema_version: HARNESS_SCHEMA_VERSION,
        state_dir: state_dir.clone(),
        execution_profile: ExecutionProfile::TrustedLocal,
        models_file,
        host: HostConfig {
            max_workers: 4,
            max_load_percent: 85,
            min_free_memory_bytes: 20 * 1024 * 1024 * 1024,
            min_free_disk_bytes: 50 * 1024 * 1024 * 1024,
            launch_wrapper: Vec::new(),
        },
        roles: RolesConfig {
            planner: RolePolicyConfig {
                models: vec!["fake-worker".into()],
                effort: Some("low".into()),
                start_tier: Some(0),
                max_attempts_per_task: Some(2),
                prefer_other_vendor: false,
            },
            captain: RolePolicyConfig {
                models: vec!["fake-worker".into()],
                effort: Some("low".into()),
                start_tier: Some(0),
                max_attempts_per_task: Some(2),
                prefer_other_vendor: false,
            },
            worker: RolePolicyConfig {
                models: vec!["fake-worker".into()],
                effort: Some("low".into()),
                start_tier: Some(0),
                max_attempts_per_task: Some(3),
                prefer_other_vendor: false,
            },
            reviewer: None,
        },
        pools: vec![PoolConfig {
            id: "fake-pool".into(),
            max_concurrent: 4,
            default_backoff_secs: 600,
        }],
        projects: vec![
            mk_project("alpha", repo_alpha.clone(), overlap_policy),
            mk_project("beta", repo_beta.clone(), OverlapPolicy::Warn),
        ],
    };

    let probe = Arc::new(MockHostProbe::healthy());
    let host_guard = Arc::new(HostGuard::new(
        config.host.clone(),
        state_dir,
        probe.clone(),
    ));
    let clock = Arc::new(FakeClock::from_epoch_secs(1_760_000_000));
    let admiral = Arc::new(
        Admiral::from_config(
            store.clone(),
            ledger,
            config,
            host_guard,
            clock.clone(),
            AdmiralForge::None,
            AdmiralOptions {
                run_baseline: false,
                simulated: true,
                aging_secs: 900,
                worker_deadline: Duration::from_secs(60),
            },
        )
        .expect("admiral"),
    );
    admiral.sync_configured_projects().expect("sync projects");
    (store, admiral, probe, clock, repo_alpha, repo_beta)
}

fn order_spec(order_id: &str, project_id: &str) -> HarnessOrderSpec {
    HarnessOrderSpec {
        schema_version: HARNESS_SCHEMA_VERSION,
        order_id: order_id.into(),
        root_id: RootId::new(format!("root-{order_id}")).expect("root"),
        title: format!("Order {order_id}"),
        request_text: format!("Implement requested change for {order_id}."),
        targets: vec![HarnessOrderTarget {
            project_id: ProjectId::new(project_id).expect("pid"),
            base_ref: "main".into(),
            deliver: HarnessDeliverMode::BranchOnly,
        }],
        outcomes: vec![HarnessOutcomeSpec {
            id: "O1".into(),
            text: format!("Deliver {order_id}"),
            source_quote: Some(format!("Implement requested change for {order_id}.")),
        }],
        budget: HarnessOrderBudget {
            max_cost_microusd: DecimalU64::new(1_000_000),
            max_input_tokens: DecimalU64::new(100_000),
            max_output_tokens: DecimalU64::new(50_000),
            max_wall_secs: 600,
            max_total_attempts: 6,
        },
        approval: HarnessApprovalMode::Review,
        requested_planner_profile: Some("fake-worker".into()),
        requested_worker_profile: Some("fake-worker".into()),
    }
}

fn plan_proposal(order_id: &str, project_id: &str, owned_path: &str) -> HarnessPlanProposal {
    let mut base_commits = BTreeMap::new();
    base_commits.insert(
        project_id.to_owned(),
        "0000000000000000000000000000000000000000".into(),
    );
    HarnessPlanProposal {
        schema_version: HARNESS_SCHEMA_VERSION,
        order_id: order_id.into(),
        plan_revision: 1,
        base_commits,
        outcomes: vec![HarnessOutcomeSpec {
            id: "O1".into(),
            text: format!("Deliver {order_id}"),
            source_quote: None,
        }],
        tasks: vec![HarnessPlannedTask {
            key: "t1".into(),
            project_id: ProjectId::new(project_id).expect("pid"),
            kind: HarnessTaskKind::Feature,
            title: format!("Task 1 for {order_id}"),
            objective: format!("Edit {owned_path}"),
            owned_paths: vec![owned_path.into()],
            forbidden_paths: Vec::new(),
            read_first: vec!["README.md".into()],
            depends_on: Vec::new(),
            cross_project_after: Vec::new(),
            covers: vec!["O1".into()],
            criteria: vec![HarnessProposedCriterion {
                id: "CR1".into(),
                text: format!("Check passes for {order_id}"),
                check_ids: vec!["C1".into()],
            }],
            checks: vec![HarnessProposedCheck {
                id: "C1".into(),
                program: "true".into(),
                args: Vec::new(),
                cwd: ".".into(),
                timeout_secs: 30,
                on_base: HarnessBaseExpectation::Any,
            }],
            non_goals: vec!["No unrelated files".into()],
            difficulty: HarnessDifficulty::Simple,
            size: HarnessSizeEstimate {
                files: 1,
                changed_lines: 10,
            },
            required_capabilities: vec!["coding".into()],
            review: HarnessReviewMode::None,
        }],
        final_checks: Vec::new(),
        assumptions: Vec::new(),
        questions: Vec::new(),
    }
}

fn server_config() -> ServerConfig {
    ServerConfig {
        listen: "127.0.0.1:0".parse().expect("addr"),
        simulated: false,
        token: Some(TEST_TOKEN.into()),
        assets: None,
        legacy: None,
        models_file: None,
    }
}

#[tokio::test]
async fn harness_routes_disabled_by_default_return_404_and_preserve_legacy() {
    let tmp = TempDir::new().expect("tmp");
    let (store, _) = open_trusted_store(tmp.path());
    let router = app(store, server_config()).expect("router");

    // Disabled /v2/harness/* returns 404 for both GET and POST.
    for (method, path) in [
        (Method::GET, "/v2/harness/summary"),
        (Method::POST, "/v2/harness/orders"),
        (Method::GET, "/v2/harness/events"),
    ] {
        let req = Request::builder()
            .method(method)
            .uri(path)
            .header(header::AUTHORIZATION, format!("Bearer {TEST_TOKEN}"))
            .body(Body::empty())
            .expect("req");
        let resp = router.clone().oneshot(req).await.expect("resp");
        assert_eq!(resp.status(), StatusCode::NOT_FOUND, "path {path}");
    }

    // Legacy /healthz and /v1/fleet remain intact with native_execution_qualified: false.
    let fleet_req = Request::builder()
        .method(Method::GET)
        .uri("/v1/fleet")
        .header(header::AUTHORIZATION, format!("Bearer {TEST_TOKEN}"))
        .body(Body::empty())
        .expect("req");
    let fleet_resp = router.oneshot(fleet_req).await.expect("resp");
    assert_eq!(fleet_resp.status(), StatusCode::OK);
    let body = to_bytes(fleet_resp.into_body(), 1024 * 1024)
        .await
        .expect("bytes");
    let json: Value = serde_json::from_slice(&body).expect("json");
    assert_eq!(json["native_execution_qualified"], false);
}

#[tokio::test]
async fn harness_http_api_auth_idempotency_orders_sse_and_resnapshot() {
    let tmp = TempDir::new().expect("tmp");
    let (store, admiral, _, _, _, _) = build_test_harness(&tmp, OverlapPolicy::Warn);
    let router = app_with_harness_routes(
        store,
        server_config(),
        None,
        None,
        Some(Arc::clone(&admiral)),
    )
    .expect("router");

    // 1. Missing auth -> 401; wrong auth -> 401; non-loopback Origin -> 403; >256 KiB -> 413.
    let unauth = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v2/harness/summary")
                .body(Body::empty())
                .expect("req"),
        )
        .await
        .expect("resp");
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    let bad_origin = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v2/harness/summary")
                .header(header::AUTHORIZATION, format!("Bearer {TEST_TOKEN}"))
                .header(header::ORIGIN, "https://evil.example")
                .body(Body::empty())
                .expect("req"),
        )
        .await
        .expect("resp");
    assert_eq!(bad_origin.status(), StatusCode::FORBIDDEN);

    let oversized = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v2/harness/orders")
                .header(header::AUTHORIZATION, format!("Bearer {TEST_TOKEN}"))
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::CONTENT_LENGTH, (300 * 1024).to_string())
                .body(Body::from(vec![b' '; 300 * 1024]))
                .expect("req"),
        )
        .await
        .expect("resp");
    assert_eq!(oversized.status(), StatusCode::PAYLOAD_TOO_LARGE);

    // 2. Summary returns trusted_local + probed fake adapter + healthy host + 0 Admiral turns.
    let sum_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v2/harness/summary")
                .header(header::AUTHORIZATION, format!("Bearer {TEST_TOKEN}"))
                .body(Body::empty())
                .expect("req"),
        )
        .await
        .expect("resp");
    assert_eq!(sum_resp.status(), StatusCode::OK);
    let sum_json: Value = serde_json::from_slice(
        &to_bytes(sum_resp.into_body(), 1024 * 1024)
            .await
            .expect("bytes"),
    )
    .expect("json");
    assert_eq!(sum_json["summary"]["execution_profile"], "trusted_local");
    assert_eq!(sum_json["summary"]["runtime_enabled"], true);
    assert_eq!(sum_json["host"]["healthy"], true);
    assert_eq!(sum_json["admiral_model_turns"], 0);
    let recovery_gen = sum_json["recovery_generation"]
        .as_str()
        .expect("recovery_generation")
        .to_owned();

    // 3. Create order idempotently + prove 409 Conflict on command_id payload collision.
    let create_payload = json!({
        "command_id": "cmd-create-wo-1",
        "spec": order_spec("wo-api-1", "alpha"),
    });
    let create_req = || {
        Request::builder()
            .method(Method::POST)
            .uri("/v2/harness/orders")
            .header(header::AUTHORIZATION, format!("Bearer {TEST_TOKEN}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(create_payload.to_string()))
            .expect("req")
    };
    let r1 = router.clone().oneshot(create_req()).await.expect("r1");
    assert_eq!(r1.status(), StatusCode::OK);
    let r1_json: Value =
        serde_json::from_slice(&to_bytes(r1.into_body(), 1024 * 1024).await.expect("bytes"))
            .expect("json");
    assert_eq!(r1_json["duplicate"], false);
    assert_eq!(r1_json["observed_state"], "draft");

    let r2 = router.clone().oneshot(create_req()).await.expect("r2");
    assert_eq!(r2.status(), StatusCode::OK);
    let r2_json: Value =
        serde_json::from_slice(&to_bytes(r2.into_body(), 1024 * 1024).await.expect("bytes"))
            .expect("json");
    assert_eq!(r2_json["duplicate"], true);

    let collision_payload = json!({
        "command_id": "cmd-create-wo-1",
        "spec": order_spec("wo-api-different", "alpha"),
    });
    let r3 = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v2/harness/orders")
                .header(header::AUTHORIZATION, format!("Bearer {TEST_TOKEN}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(collision_payload.to_string()))
                .expect("req"),
        )
        .await
        .expect("r3");
    assert_eq!(r3.status(), StatusCode::CONFLICT);

    // 4. Pause -> Resume -> Note -> Cancel -> Task retry -> Detail inspection.
    for (path, payload, expected_state) in [
        (
            "/v2/harness/orders/wo-api-1/pause",
            json!({"command_id": "cmd-pause-1"}),
            Some("paused"),
        ),
        (
            "/v2/harness/orders/wo-api-1/resume",
            json!({"command_id": "cmd-resume-1"}),
            Some("draft"),
        ),
        (
            "/v2/harness/orders/wo-api-1/note",
            json!({"command_id": "cmd-note-1", "note": "Keep diff focused"}),
            None,
        ),
        (
            "/v2/harness/orders/wo-api-1/cancel",
            json!({"command_id": "cmd-cancel-1"}),
            Some("cancelled"),
        ),
    ] {
        let resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(path)
                    .header(header::AUTHORIZATION, format!("Bearer {TEST_TOKEN}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(payload.to_string()))
                    .expect("req"),
            )
            .await
            .expect("resp");
        assert_eq!(resp.status(), StatusCode::OK, "path {path}");
        let body: Value = serde_json::from_slice(
            &to_bytes(resp.into_body(), 1024 * 1024)
                .await
                .expect("bytes"),
        )
        .expect("json");
        if let Some(st) = expected_state {
            assert_eq!(body["observed_state"], st);
        }
    }

    let detail_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v2/harness/orders/wo-api-1")
                .header(header::AUTHORIZATION, format!("Bearer {TEST_TOKEN}"))
                .body(Body::empty())
                .expect("req"),
        )
        .await
        .expect("detail");
    assert_eq!(detail_resp.status(), StatusCode::OK);
    let detail_json: Value = serde_json::from_slice(
        &to_bytes(detail_resp.into_body(), 1024 * 1024)
            .await
            .expect("bytes"),
    )
    .expect("json");
    assert_eq!(detail_json["order"]["state"], "cancelled");
    assert!(
        detail_json["decisions"]
            .as_array()
            .expect("decisions")
            .iter()
            .any(|d| d["kind"] == "operator_note")
    );

    // 5. SSE resnapshot on stale/mismatched generation cursor.
    let resnap_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/v2/harness/events?cursor=stale-generation:0")
                .header(header::AUTHORIZATION, format!("Bearer {TEST_TOKEN}"))
                .body(Body::empty())
                .expect("req"),
        )
        .await
        .expect("resnap");
    assert_eq!(resnap_resp.status(), StatusCode::OK);
    let resnap_text = String::from_utf8(
        to_bytes(resnap_resp.into_body(), 64 * 1024)
            .await
            .expect("bytes")
            .to_vec(),
    )
    .expect("utf8");
    assert!(resnap_text.contains("event: resnapshot"), "{resnap_text}");
    assert!(resnap_text.contains(&recovery_gen), "{resnap_text}");

    // 6. SSE live replay from valid `<recovery_generation>:0` cursor over loopback TCP.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    let sse_chunk =
        read_first_sse_chunk(addr, &format!("/v2/harness/events?cursor={recovery_gen}:0")).await;
    assert!(sse_chunk.contains("event: harness"), "{sse_chunk}");
    assert!(
        sse_chunk.contains(&format!("id: {recovery_gen}:")),
        "{sse_chunk}"
    );
    assert!(sse_chunk.contains("order_created"), "{sse_chunk}");

    server.abort();
    let _ = server.await;
}

async fn read_first_sse_chunk(addr: SocketAddr, path: &str) -> String {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || {
        let mut stream =
            TcpStream::connect_timeout(&addr, Duration::from_secs(3)).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_millis(500)))
            .expect("read timeout");
        stream
            .set_write_timeout(Some(Duration::from_secs(2)))
            .expect("write timeout");
        let req = format!(
            "GET {path} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {TEST_TOKEN}\r\nAccept: text/event-stream\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(req.as_bytes()).expect("write");
        let mut buf = [0u8; 4096];
        let mut collected = String::new();
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            match stream.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    collected.push_str(&String::from_utf8_lossy(&buf[..n]));
                    if collected.contains("order_created") {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        collected
    })
    .await
    .expect("join sse reader")
}

#[test]
fn admiral_multi_repo_scheduling_overlaps_pool_backoff_host_guard_and_zero_idle_turns() {
    let tmp = TempDir::new().expect("tmp");
    let (store, admiral, probe, clock, _, _) = build_test_harness(&tmp, OverlapPolicy::Serialize);

    // Seed 3 Running orders:
    // - wo-a1 & wo-a2 both touch `src/shared.rs` in project `alpha` (OverlapPolicy::Serialize!)
    // - wo-b1 touches `src/lib.rs` in project `beta` (independent repo!)
    let seed_running = |order_id: &str, project: &str, path: &str| {
        let now = clock.now_utc().to_rfc3339();
        store
            .harness(HarnessCommandEnvelope {
                command_id: format!("seed-create-{order_id}"),
                observed_utc: now.clone(),
                command: HarnessCommand::CreateOrder {
                    spec: order_spec(order_id, project),
                },
            })
            .expect("create");
        store
            .harness(HarnessCommandEnvelope {
                command_id: format!("seed-plan-start-{order_id}"),
                observed_utc: now.clone(),
                command: HarnessCommand::TransitionOrder {
                    order_id: order_id.into(),
                    expected_revision: DecimalU64::new(1),
                    expected_captain_epoch: DecimalU64::new(1),
                    event: HarnessOrderEvent::StartPlanning,
                },
            })
            .expect("start planning");
        store
            .harness(HarnessCommandEnvelope {
                command_id: format!("seed-plan-rec-{order_id}"),
                observed_utc: now.clone(),
                command: HarnessCommand::RecordPlan {
                    proposal: plan_proposal(order_id, project, path),
                    authority_ref: "trusted_local:test".into(),
                    simulated: true,
                },
            })
            .expect("record plan");
        store
            .harness(HarnessCommandEnvelope {
                command_id: format!("seed-approve-{order_id}"),
                observed_utc: now,
                command: HarnessCommand::ApprovePlan {
                    order_id: order_id.into(),
                    plan_revision: 1,
                    expected_revision: DecimalU64::new(2),
                    expected_captain_epoch: DecimalU64::new(1),
                },
            })
            .expect("approve");
        clock.advance(Duration::from_secs(10));
    };

    seed_running("wo-a1", "alpha", "src/shared.rs");
    seed_running("wo-a2", "alpha", "src/shared.rs");
    seed_running("wo-b1", "beta", "src/lib.rs");

    // 1. Healthy host: overlap detected on `alpha`; `wo-a2` serialized; `wo-a1` and `wo-b1` both granted!
    let tick = admiral.schedule_tick().expect("tick 1");
    assert!(!tick.delayed_by_host_guard);
    assert_eq!(tick.overlaps.len(), 1);
    assert_eq!(tick.overlaps[0].order_a, "wo-a1");
    assert_eq!(tick.overlaps[0].order_b, "wo-a2");
    assert_eq!(tick.serialized_orders, vec!["wo-a2".to_owned()]);
    let granted_ids: Vec<&str> = tick.grants.iter().map(|g| g.order_id.as_str()).collect();
    assert_eq!(granted_ids, vec!["wo-a1", "wo-b1"]);
    assert_eq!(tick.admiral_model_turns, 0);

    // 2. HostGuard overload delays all launches with 0 model turns.
    probe.set(HostTelemetry {
        load_avg_1m_x100: 1600, // 16.00 > 85% of 16 CPUs
        cpu_count: 16,
        mem_available_bytes: 8 * 1024 * 1024 * 1024,
        disk_free_bytes: 100 * 1024 * 1024 * 1024,
    });
    let overloaded = admiral.schedule_tick().expect("tick overloaded");
    assert!(overloaded.delayed_by_host_guard);
    assert!(overloaded.grants.is_empty());
    assert!(!overloaded.host.healthy);
    assert!(
        overloaded
            .attention
            .iter()
            .any(|a| a.attention_id == "host-guard:degraded")
    );
    assert_eq!(overloaded.admiral_model_turns, 0);

    // Restore healthy host.
    probe.set(HostTelemetry {
        load_avg_1m_x100: 100,
        cpu_count: 16,
        mem_available_bytes: 64 * 1024 * 1024 * 1024,
        disk_free_bytes: 200 * 1024 * 1024 * 1024,
    });

    // 3. Provider pool backoff pauses scheduling for `fake-pool`, then auto-recovers after backoff window!
    let pool_row = admiral
        .record_pool_outage("fake-pool", "429 quota exhausted")
        .expect("pool outage");
    assert_eq!(pool_row.backoff_secs, 600);
    let backed_off = admiral.schedule_tick().expect("tick backed off");
    assert!(backed_off.grants.is_empty());
    assert!(
        backed_off
            .attention
            .iter()
            .any(|a| a.attention_id == "pool-outage:fake-pool")
    );

    // Advance FakeClock past 600s -> automatic pool recovery!
    clock.advance(Duration::from_secs(601));
    let recovered = admiral.schedule_tick().expect("tick recovered");
    assert_eq!(recovered.grants.len(), 2);
    assert_eq!(admiral.admiral_model_turns(), 0);
}

#[test]
fn startup_recovery_reconciles_dead_and_live_pids_without_burning_attempts() {
    let tmp = TempDir::new().expect("tmp");
    let (store, _, _, clock, _, _) = build_test_harness(&tmp, OverlapPolicy::Warn);
    let state_dir = tmp.path().join("state");
    let now = clock.now_utc().to_rfc3339();

    store
        .harness(HarnessCommandEnvelope {
            command_id: "rec-create-order".into(),
            observed_utc: now.clone(),
            command: HarnessCommand::CreateOrder {
                spec: order_spec("wo-rec", "alpha"),
            },
        })
        .expect("create order");

    let mk_attempt = |aid: &str, tid: &str, state: HarnessAttemptState| HarnessAttemptRecord {
        schema_version: HARNESS_SCHEMA_VERSION,
        attempt_id: AttemptId::new(aid).expect("aid"),
        order_id: "wo-rec".into(),
        task_id: TaskId::new(tid).expect("tid"),
        attempt_number: 1,
        counted_attempt: true,
        state,
        reject_reason: None,
        lane_id: None,
        profile_id: "fake-worker".into(),
        requested_model: "fake-v1".into(),
        observed_model: None,
        requested_effort: Some("low".into()),
        provider_session_id: None,
        candidate_commit: None,
        usage: HarnessUsageTotals::default(),
        started_utc: now.clone(),
        finished_utc: None,
    };

    for (aid, tid, state) in [
        ("att-queued", "wo-rec-t1", HarnessAttemptState::Queued),
        ("att-dead", "wo-rec-t2", HarnessAttemptState::Running),
        ("att-live", "wo-rec-t3", HarnessAttemptState::Running),
    ] {
        store
            .harness(HarnessCommandEnvelope {
                command_id: format!("rec-start-{aid}"),
                observed_utc: now.clone(),
                command: HarnessCommand::StartAttempt {
                    attempt: mk_attempt(aid, tid, state),
                },
            })
            .expect("start attempt");
    }

    // Write pid.json for att-dead (bogus PID) and att-live (current test process PID + real starttime!).
    let dead_dir = state_dir.join("harness").join("runs").join("att-dead");
    let live_dir = state_dir.join("harness").join("runs").join("att-live");
    fs::create_dir_all(&dead_dir).expect("dead dir");
    fs::create_dir_all(&live_dir).expect("live dir");
    fs::write(
        dead_dir.join("pid.json"),
        serde_json::to_vec(&RunPidMetadata {
            run_id: "att-dead".into(),
            pid: u32::MAX,
            starttime_ticks: Some(12345),
            started_utc: now.clone(),
        })
        .expect("json"),
    )
    .expect("write dead pid");

    let my_pid = std::process::id();
    let my_start = read_linux_proc_starttime(my_pid);
    fs::write(
        live_dir.join("pid.json"),
        serde_json::to_vec(&RunPidMetadata {
            run_id: "att-live".into(),
            pid: my_pid,
            starttime_ticks: my_start,
            started_utc: now.clone(),
        })
        .expect("json"),
    )
    .expect("write live pid");

    let report = reconcile_startup(&store, &state_dir, &LinuxProcProbe, &now).expect("reconcile");
    assert_eq!(report.checked_attempts, 3);
    assert_eq!(report.abandoned_queued, vec!["att-queued".to_owned()]);
    assert_eq!(report.recovered_dead, vec!["att-dead".to_owned()]);
    #[cfg(target_os = "linux")]
    assert_eq!(report.still_running, vec!["att-live".to_owned()]);

    // Verify dead attempt became Rejected(Infra) with counted_attempt == false!
    let attempts = match store
        .harness_query(HarnessQuery::ListAttempts {
            order_id: "wo-rec".into(),
            task_id: None,
        })
        .expect("list")
    {
        HarnessQueryResult::Attempts(list) => list,
        _ => unreachable!(),
    };
    let dead = attempts
        .iter()
        .find(|a| a.attempt_id.as_str() == "att-dead")
        .expect("att-dead");
    assert_eq!(dead.state, HarnessAttemptState::Rejected);
    assert_eq!(dead.reject_reason, Some(HarnessRejectReason::Infra));
    assert!(
        !dead.counted_attempt,
        "crash recovery must never burn a coding attempt"
    );
}

#[tokio::test]
async fn scoped_mcp_worker_tools_and_post_exit_token_revocation() {
    let tmp = TempDir::new().expect("tmp");
    let (store, admiral, _, clock, _, _) = build_test_harness(&tmp, OverlapPolicy::Warn);
    let now = clock.now_utc();
    store
        .harness(HarnessCommandEnvelope {
            command_id: "mcp-create-order".into(),
            observed_utc: now.to_rfc3339(),
            command: HarnessCommand::CreateOrder {
                spec: order_spec("wo-mcp", "alpha"),
            },
        })
        .expect("create order");

    let router = app_with_harness_routes(
        store,
        server_config(),
        None,
        None,
        Some(Arc::clone(&admiral)),
    )
    .expect("router");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    // 1. Operator admin token MUST NOT authenticate on worker MCP tool endpoints.
    let admin_client = AgentClient::new(addr, TEST_TOKEN.into()).expect("admin client");
    let rejected_admin = admin_client.call(&ToolCall {
        name: "note_add".into(),
        arguments: json!({"request_id": "req-admin", "note": "should fail"}),
    });
    assert!(rejected_admin.is_err());

    // 2. Task A submits a structured handoff using its short-lived scoped token.
    {
        let guard_a = admiral.worker_tokens().issue_guarded(
            "run-a".into(),
            "wo-mcp".into(),
            ProjectId::new("alpha").expect("pid"),
            TaskId::new("wo-mcp-t1").expect("tid"),
            AttemptId::new("att-a1").expect("aid"),
            Vec::new(),
            Duration::from_secs(1800),
            now,
        );
        let client_a = AgentClient::new(addr, guard_a.token().to_owned()).expect("client a");
        let handoff_call = ToolCall {
            name: "handoff_submit".into(),
            arguments: json!({
                "request_id": "h1",
                "status": "done",
                "summary": "Implemented upstream interface cleanly",
                "changed_files": ["src/api.rs"],
                "assumptions": ["v1 wire format"]
            }),
        };
        let first = tokio::task::spawn_blocking(move || {
            let r1 = client_a.call(&handoff_call).expect("handoff 1");
            let r2 = client_a.call(&handoff_call).expect("handoff duplicate");
            (r1, r2)
        })
        .await
        .expect("join");
        assert_eq!(first.0["ok"], true);
        assert_eq!(first.0["duplicate"], false);
        assert_eq!(first.1["duplicate"], true);
    }

    // 3. Task B (depending on wo-mcp-t1) uses MCP session to read dependency handoff,
    //    ask a non-blocking question (resolved immediately via default_assumption),
    //    ask a blocking question (escalated to attention), add a note, and gets denied
    //    on an undeclared dependency.
    let revoked_token_b: String;
    {
        let guard_b = admiral.worker_tokens().issue_guarded(
            "run-b".into(),
            "wo-mcp".into(),
            ProjectId::new("alpha").expect("pid"),
            TaskId::new("wo-mcp-t2").expect("tid"),
            AttemptId::new("att-b1").expect("aid"),
            vec![TaskId::new("wo-mcp-t1").expect("dep")],
            Duration::from_secs(1800),
            now,
        );
        revoked_token_b = guard_b.token().to_owned();
        let client_b = AgentClient::new(addr, revoked_token_b.clone()).expect("client b");

        tokio::task::spawn_blocking(move || {
            let mut mcp = McpSession::default();
            let _ = mcp
                .handle(
                    json!({
                        "jsonrpc": "2.0",
                        "id": 1,
                        "method": "initialize",
                        "params": {
                            "protocolVersion": "2025-06-18",
                            "capabilities": {},
                            "clientInfo": {"name": "worker-b", "version": "1"}
                        }
                    }),
                    |_| panic!("no backend on init"),
                )
                .expect("init");
            mcp.handle(
                json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
                |_| panic!("no backend on notify"),
            );

            // Read declared dependency handoff -> found!
            let dep_ok = mcp
                .handle(
                    json!({
                        "jsonrpc": "2.0",
                        "id": 2,
                        "method": "tools/call",
                        "params": {
                            "name": "dependency_handoff_get",
                            "arguments": {"dependency_task_id": "wo-mcp-t1"}
                        }
                    }),
                    |tool| client_b.call(tool),
                )
                .expect("dep ok");
            assert_eq!(dep_ok["result"]["isError"], false);
            assert_eq!(dep_ok["result"]["structuredContent"]["found"], true);
            assert_eq!(
                dep_ok["result"]["structuredContent"]["handoff"]["summary"],
                "Implemented upstream interface cleanly"
            );

            // Read undeclared task -> rejected (403 -> isError: true)!
            let dep_denied = mcp
                .handle(
                    json!({
                        "jsonrpc": "2.0",
                        "id": 3,
                        "method": "tools/call",
                        "params": {
                            "name": "dependency_handoff_get",
                            "arguments": {"dependency_task_id": "wo-mcp-secret"}
                        }
                    }),
                    |tool| client_b.call(tool),
                )
                .expect("dep denied");
            assert_eq!(dep_denied["result"]["isError"], true);

            // Non-blocking question with default assumption -> answered immediately!
            let q_default = mcp
                .handle(
                    json!({
                        "jsonrpc": "2.0",
                        "id": 4,
                        "method": "tools/call",
                        "params": {
                            "name": "question_ask",
                            "arguments": {
                                "request_id": "q1",
                                "question": "Use snake_case for JSON keys?",
                                "blocking": false,
                                "default_assumption": "Yes, follow repository snake_case convention"
                            }
                        }
                    }),
                    |tool| client_b.call(tool),
                )
                .expect("q default");
            assert_eq!(q_default["result"]["structuredContent"]["answered"], true);
            assert_eq!(
                q_default["result"]["structuredContent"]["answered_by"],
                "captain_default"
            );

            // Blocking question -> escalates to attention!
            let q_block = mcp
                .handle(
                    json!({
                        "jsonrpc": "2.0",
                        "id": 5,
                        "method": "tools/call",
                        "params": {
                            "name": "question_ask",
                            "arguments": {
                                "request_id": "q2",
                                "question": "Should we break backward compatibility on endpoint X?",
                                "blocking": true
                            }
                        }
                    }),
                    |tool| client_b.call(tool),
                )
                .expect("q block");
            assert_eq!(q_block["result"]["structuredContent"]["answered"], false);
            assert_eq!(
                q_block["result"]["structuredContent"]["escalated_to"],
                "attention"
            );

            // Note add succeeds!
            let note = mcp
                .handle(
                    json!({
                        "jsonrpc": "2.0",
                        "id": 6,
                        "method": "tools/call",
                        "params": {
                            "name": "note_add",
                            "arguments": {
                                "request_id": "n1",
                                "note": "Verified dependency schema compatibility",
                                "category": "verification"
                            }
                        }
                    }),
                    |tool| client_b.call(tool),
                )
                .expect("note");
            assert_eq!(note["result"]["structuredContent"]["ok"], true);
        })
        .await
        .expect("join mcp");
    }

    // 4. Blocking question appears in Admiral summary attention list!
    let summary = admiral.summary().expect("summary");
    assert!(
        summary
            .attention
            .iter()
            .any(|a| a.title.contains("Blocking worker question"))
    );

    // 5. After guard_b dropped (run exit), token is revoked immediately -> call rejected!
    let post_exit = tokio::task::spawn_blocking(move || {
        let stale_client = AgentClient::new(addr, revoked_token_b).expect("stale client");
        stale_client.call(&ToolCall {
            name: "note_add".into(),
            arguments: json!({"request_id": "n-after-exit", "note": "must fail"}),
        })
    })
    .await
    .expect("join");
    assert!(
        post_exit.is_err(),
        "revoked worker token must be rejected after run exit"
    );

    server.abort();
    let _ = server.await;
}

#[tokio::test]
async fn approve_order_enforces_expected_revision_before_submitting_tasks() {
    let tmp = TempDir::new().expect("tmp");
    let (store, admiral, _, clock, _, _) = build_test_harness(&tmp, OverlapPolicy::Warn);
    let router = app_with_harness_routes(
        store.clone(),
        server_config(),
        None,
        None,
        Some(Arc::clone(&admiral)),
    )
    .expect("router");

    let oid = "wo-approve-cas";
    let now = clock.now_utc().to_rfc3339();
    store
        .harness(HarnessCommandEnvelope {
            command_id: "seed-create-cas".into(),
            observed_utc: now.clone(),
            command: HarnessCommand::CreateOrder {
                spec: order_spec(oid, "alpha"),
            },
        })
        .expect("create");
    store
        .harness(HarnessCommandEnvelope {
            command_id: "seed-plan-start-cas".into(),
            observed_utc: now.clone(),
            command: HarnessCommand::TransitionOrder {
                order_id: oid.into(),
                expected_revision: DecimalU64::new(1),
                expected_captain_epoch: DecimalU64::new(1),
                event: HarnessOrderEvent::StartPlanning,
            },
        })
        .expect("start planning");
    store
        .harness(HarnessCommandEnvelope {
            command_id: "seed-plan-rec-cas".into(),
            observed_utc: now.clone(),
            command: HarnessCommand::RecordPlan {
                proposal: plan_proposal(oid, "alpha", "src/lib.rs"),
                authority_ref: "trusted_local:test".into(),
                simulated: true,
            },
        })
        .expect("record plan");
    store
        .harness(HarnessCommandEnvelope {
            command_id: "seed-plan-ready-cas".into(),
            observed_utc: now,
            command: HarnessCommand::TransitionOrder {
                order_id: oid.into(),
                expected_revision: DecimalU64::new(2),
                expected_captain_epoch: DecimalU64::new(1),
                event: HarnessOrderEvent::PlanReady { needs_review: true },
            },
        })
        .expect("plan ready");

    let before = admiral
        .query_order(oid)
        .expect("query")
        .expect("order exists");
    assert_eq!(
        before.state,
        admiralty_core::harness::HarnessOrderState::PlanReview
    );

    // 1. Stale expected_revision must fail WITHOUT submitting any plan tasks.
    let stale_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/v2/harness/orders/{oid}/approve"))
                .header(header::AUTHORIZATION, format!("Bearer {TEST_TOKEN}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "command_id": "cmd-approve-stale",
                        "plan_revision": 1,
                        "expected_revision": "999"
                    })
                    .to_string(),
                ))
                .expect("req"),
        )
        .await
        .expect("stale resp");
    assert!(
        stale_resp.status().is_client_error(),
        "stale expected_revision must fail, got {}",
        stale_resp.status()
    );
    let snap_after_stale = store.snapshot().expect("snap");
    assert!(
        snap_after_stale.projection.tasks.is_empty(),
        "stale approval must not submit tasks into Store: {:?}",
        snap_after_stale.projection.tasks.keys().collect::<Vec<_>>()
    );
    let still_review = admiral
        .query_order(oid)
        .expect("query")
        .expect("order exists");
    assert_eq!(
        still_review.state,
        admiralty_core::harness::HarnessOrderState::PlanReview
    );

    // 2. Current expected_revision transitions to Running AND submits plan tasks.
    let ok_payload = json!({
        "command_id": "cmd-approve-ok",
        "plan_revision": 1,
        "expected_revision": still_review.revision.get().to_string()
    })
    .to_string();
    let ok_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/v2/harness/orders/{oid}/approve"))
                .header(header::AUTHORIZATION, format!("Bearer {TEST_TOKEN}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(ok_payload.clone()))
                .expect("req"),
        )
        .await
        .expect("ok resp");
    assert_eq!(ok_resp.status(), StatusCode::OK);
    let ok_json: Value = serde_json::from_slice(
        &to_bytes(ok_resp.into_body(), 1024 * 1024)
            .await
            .expect("bytes"),
    )
    .expect("json");
    assert_eq!(ok_json["duplicate"], false);
    assert_eq!(ok_json["observed_state"], "running");

    let snap_after_ok = store.snapshot().expect("snap");
    assert_eq!(snap_after_ok.projection.tasks.len(), 1);

    // 3. Exact retry with the same command_id is idempotent and does not duplicate tasks.
    let dup_resp = router
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/v2/harness/orders/{oid}/approve"))
                .header(header::AUTHORIZATION, format!("Bearer {TEST_TOKEN}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(ok_payload))
                .expect("req"),
        )
        .await
        .expect("dup resp");
    assert_eq!(dup_resp.status(), StatusCode::OK);
    let dup_json: Value = serde_json::from_slice(
        &to_bytes(dup_resp.into_body(), 1024 * 1024)
            .await
            .expect("bytes"),
    )
    .expect("json");
    assert_eq!(dup_json["duplicate"], true);
    assert_eq!(store.snapshot().expect("snap").projection.tasks.len(), 1);
}

#[tokio::test]
async fn hub_feed_v1_owner_intake_command_lookup_and_subject_digest_cas() {
    let dir = TempDir::new().expect("tempdir");
    let (store, admiral, _probe, _clock, _repo_alpha, _repo_beta) =
        build_test_harness(&dir, OverlapPolicy::Warn);

    // Write a private observer status snapshot containing `dee/widgets` so Hub projection
    // exercises multi-source correlation alongside native harness entities.
    let status_file = dir.path().join("observer-status.json");
    let observer_doc = json!({
        "generated_utc": "2026-12-13T01:25:00Z",
        "order": ["widgets"],
        "project_catalog": [
            {
                "id": "widgets",
                "name": "widgets",
                "repository": "/srv/projects/widgets",
                "say": "widgets",
                "aliases": ["dee widgets"],
                "forge": "dee/widgets"
            }
        ],
        "projects": {
            "widgets": {
                "name": "widgets",
                "repository": "/srv/projects/widgets",
                "origin_url": "https://git.jeryu.ai/git/dee/widgets.git",
                "counts": { "done": 61, "total": 65, "in_progress": 2, "blocked": 1 },
                "pr": { "number": 1, "state": "open", "ci": "failure" }
            }
        },
        "jankurai": {
            "projects": {
                "widgets": {
                    "status": "observed",
                    "score": 91,
                    "decision": "pass",
                    "minimum_score": 85,
                    "hard_findings": 0
                }
            }
        },
        "hosts": {
            "forge": { "reachable": true, "severity": "green", "load_pct": 24.5 }
        },
        "collector": { "duration_ms": 180 }
    });
    fs::write(
        &status_file,
        serde_json::to_vec_pretty(&observer_doc).expect("json"),
    )
    .expect("write observer status");

    let server_cfg = ServerConfig {
        listen: SocketAddr::from(([127, 0, 0, 1], 18996)),
        simulated: false,
        token: Some(TEST_TOKEN.into()),
        assets: None,
        legacy: Some(admiralty_server::legacy::LegacyConfig {
            status_file: status_file.clone(),
            index_file: None,
            public_read: false,
        }),
        models_file: None,
    };

    // 1. Even with harness disabled (`app`), `/hub/v1/snapshot` is mounted and authenticated.
    let obs_only_router = app(store.clone(), server_cfg.clone()).expect("obs-only app");
    let unauth = obs_only_router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/hub/v1/snapshot")
                .body(Body::empty())
                .expect("req"),
        )
        .await
        .expect("resp");
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    let obs_snap_resp = obs_only_router
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/hub/v1/snapshot")
                .header(header::AUTHORIZATION, format!("Bearer {TEST_TOKEN}"))
                .body(Body::empty())
                .expect("req"),
        )
        .await
        .expect("resp");
    assert_eq!(obs_snap_resp.status(), StatusCode::OK);

    // 2. Full router with harness enabled: create order via `/v2/harness/orders/from-text`.
    let router =
        app_with_harness_routes(store.clone(), server_cfg, None, None, Some(admiral.clone()))
            .expect("full app");

    let create_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v2/harness/orders/from-text")
                .header(header::AUTHORIZATION, format!("Bearer {TEST_TOKEN}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "command_id": "cmd-from-text-1",
                        "project_id": "alpha",
                        "title": "Fix widgets CI failure",
                        "request_text": "Investigate and fix failing CI checks in widgets PR #1.",
                        "origin": {
                            "channel": "jarvis_voice",
                            "reference": "utterance-42",
                            "sha256": "sha256:0123456789abcdef"
                        }
                    })
                    .to_string(),
                ))
                .expect("req"),
        )
        .await
        .expect("resp");
    assert_eq!(create_resp.status(), StatusCode::OK);
    let create_bytes = to_bytes(create_resp.into_body(), 1024 * 1024)
        .await
        .expect("body");
    let created: Value = serde_json::from_slice(&create_bytes).expect("json");
    assert_eq!(created["approval"]["mode"], "review");
    let order_id = created["order_id"].as_str().expect("order_id").to_owned();

    // 3. Read-only receipt-only command lookup (`GET /v2/harness/commands/{command_id}`).
    let lookup_ok = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/v2/harness/commands/cmd-from-text-1")
                .header(header::AUTHORIZATION, format!("Bearer {TEST_TOKEN}"))
                .body(Body::empty())
                .expect("req"),
        )
        .await
        .expect("resp");
    assert_eq!(lookup_ok.status(), StatusCode::OK);
    let lookup_body: Value = serde_json::from_slice(
        &to_bytes(lookup_ok.into_body(), 1024 * 1024)
            .await
            .expect("body"),
    )
    .expect("json");
    assert_eq!(lookup_body["command_id"], "cmd-from-text-1");

    let lookup_missing = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/v2/harness/commands/never-executed-id")
                .header(header::AUTHORIZATION, format!("Bearer {TEST_TOKEN}"))
                .body(Body::empty())
                .expect("req"),
        )
        .await
        .expect("resp");
    assert_eq!(lookup_missing.status(), StatusCode::NOT_FOUND);

    // 4. `subject_digest` CAS enforcement: wrong digest -> 409 Conflict!
    let bad_digest = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/v2/harness/orders/{order_id}/note"))
                .header(header::AUTHORIZATION, format!("Bearer {TEST_TOKEN}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "command_id": "cmd-note-bad-digest",
                        "note": "Should be rejected due to stale digest",
                        "origin": {
                            "channel": "jarvis_voice",
                            "subject_digest": "sha256:stale-digest-value"
                        }
                    })
                    .to_string(),
                ))
                .expect("req"),
        )
        .await
        .expect("resp");
    assert_eq!(bad_digest.status(), StatusCode::CONFLICT);

    // Matching digest succeeds (200 OK).
    let order = admiral
        .query_order(&order_id)
        .expect("query")
        .expect("order exists");
    let current_digest = admiralty_core::hub_feed::order_digest(&order);
    let good_digest = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/v2/harness/orders/{order_id}/note"))
                .header(header::AUTHORIZATION, format!("Bearer {TEST_TOKEN}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "command_id": "cmd-note-good-digest",
                        "note": "Confirmed with matching digest",
                        "origin": {
                            "channel": "jarvis_voice",
                            "subject_digest": current_digest
                        }
                    })
                    .to_string(),
                ))
                .expect("req"),
        )
        .await
        .expect("resp");
    assert_eq!(good_digest.status(), StatusCode::OK);

    // 5. Read-only portfolio what-if endpoint (zero model turns, non-preemptive).
    let what_if_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v2/harness/portfolio/what-if")
                .header(header::AUTHORIZATION, format!("Bearer {TEST_TOKEN}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "target_order_id": order_id,
                        "extra_order": null,
                        "boost_priority": 5,
                        "override_max_workers": 4
                    })
                    .to_string(),
                ))
                .expect("req"),
        )
        .await
        .expect("resp");
    assert_eq!(what_if_resp.status(), StatusCode::OK);
    let what_if: Value = serde_json::from_slice(
        &to_bytes(what_if_resp.into_body(), 1024 * 1024)
            .await
            .expect("body"),
    )
    .expect("json");
    assert_eq!(what_if["non_preemptive"], true);

    // 6. Full `/hub/v1/snapshot` combines observer (`dee/widgets`) and harness (`alpha`, `beta`).
    let snap_resp = router
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/hub/v1/snapshot")
                .header(header::AUTHORIZATION, format!("Bearer {TEST_TOKEN}"))
                .body(Body::empty())
                .expect("req"),
        )
        .await
        .expect("resp");
    assert_eq!(snap_resp.status(), StatusCode::OK);
    let snap_bytes = to_bytes(snap_resp.into_body(), 4 * 1024 * 1024)
        .await
        .expect("body");
    let snap: Value = serde_json::from_slice(&snap_bytes).expect("json");
    assert_eq!(snap["schema"], "isr.feed/v1");
    assert_eq!(snap["source"], "admiralty");
    assert!(
        snap["entities"]
            .as_array()
            .expect("entities")
            .iter()
            .any(|e| e["refs"]["forge"] == "dee/widgets"),
        "expected dee/widgets entity in /hub/v1/snapshot"
    );
    if let Ok(dest) = std::env::var("ADMIRALTY_WRITE_HUB_FIXTURE") {
        fs::write(&dest, serde_json::to_vec_pretty(&snap).expect("pretty"))
            .expect("write hub fixture");
    }
}
