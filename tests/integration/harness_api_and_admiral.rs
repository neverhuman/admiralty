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
        admiral
            .build_captain_runner()
            .expect("captain")
            .submit_plan_tasks(order_id, 1)
            .expect("submit plan tasks");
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

#[tokio::test]
async fn stale_owner_commands_leave_the_worker_and_decisions_untouched() {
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
    let oid = "wo-cancel-cas";
    let aid = "att-live";
    let tid = "wo-cancel-cas.t1";
    let now = clock.now_utc().to_rfc3339();
    store
        .harness(HarnessCommandEnvelope {
            command_id: "seed-cancel".into(),
            observed_utc: now.clone(),
            command: HarnessCommand::CreateOrder {
                spec: order_spec(oid, "alpha"),
            },
        })
        .expect("create");
    let attempt = HarnessAttemptRecord {
        schema_version: HARNESS_SCHEMA_VERSION,
        attempt_id: AttemptId::new(aid).expect("aid"),
        order_id: oid.into(),
        task_id: TaskId::new(tid).expect("tid"),
        attempt_number: 1,
        counted_attempt: true,
        state: HarnessAttemptState::Running,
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
    let token = admiral.worker_tokens().issue_guarded(
        aid.into(),
        oid.into(),
        ProjectId::new("alpha").expect("project"),
        attempt.task_id.clone(),
        attempt.attempt_id.clone(),
        Vec::new(),
        Duration::from_secs(1800),
        clock.now_utc(),
    );
    store
        .harness(HarnessCommandEnvelope {
            command_id: "seed-cancel-worker".into(),
            observed_utc: now,
            command: HarnessCommand::StartAttempt { attempt },
        })
        .expect("worker");
    let request = |action: &str, body: Value| {
        Request::builder()
            .method(Method::POST)
            .uri(format!("/v2/harness/orders/{oid}/{action}"))
            .header(header::AUTHORIZATION, format!("Bearer {TEST_TOKEN}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .expect("request")
    };
    for (action, payload) in [
        (
            "cancel",
            json!({"command_id":"stale-cancel","expected_revision":"999"}),
        ),
        (
            "cancel",
            json!({"command_id":"stale-digest","expected_revision":"1",
            "origin":{"channel":"cli","subject_digest":"stale"}}),
        ),
        (
            "land",
            json!({"command_id":"stale-land","expected_revision":"999"}),
        ),
        (
            "land",
            json!({"command_id":"wrong-state","expected_revision":"1"}),
        ),
    ] {
        let command_id = payload["command_id"].as_str().expect("command").to_owned();
        let response = router
            .clone()
            .oneshot(request(action, payload))
            .await
            .expect("response");
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert!(
            admiral
                .worker_tokens()
                .authenticate(token.token(), clock.now_utc())
                .is_some()
        );
        assert!(matches!(
            store
                .harness_query(HarnessQuery::GetCommandReceipt { command_id })
                .expect("receipt"),
            HarnessQueryResult::CommandReceipt(None)
        ));
    }
    assert!(matches!(
        store.harness_query(HarnessQuery::ListDecisions {order_id: Some(oid.into())}).expect("decisions"),
        HarnessQueryResult::Decisions(rows) if rows.is_empty()
    ));
    let accepted = router
        .oneshot(request(
            "cancel",
            json!({
                "command_id": "current-cancel", "expected_revision": "1"
            }),
        ))
        .await
        .expect("accepted");
    assert_eq!(accepted.status(), StatusCode::OK);
    assert!(
        admiral
            .worker_tokens()
            .authenticate(token.token(), clock.now_utc())
            .is_none()
    );
}

#[test]
fn landing_checks_revision_and_replays_committed_receipt_after_state_change() {
    let tmp = TempDir::new().expect("tmp");
    let (store, _, _, clock, _, _) = build_test_harness(&tmp, OverlapPolicy::Warn);
    let oid = "wo-land-cas";
    let apply = |command_id: &str, command: HarnessCommand| {
        store.harness(HarnessCommandEnvelope {
            command_id: command_id.into(),
            observed_utc: clock.now_utc().to_rfc3339(),
            command,
        })
    };
    apply(
        "seed-land",
        HarnessCommand::CreateOrder {
            spec: order_spec(oid, "alpha"),
        },
    )
    .expect("create");
    let transition = |revision: u64, event| {
        apply(
            &format!("move-{revision}"),
            HarnessCommand::TransitionOrder {
                order_id: oid.into(),
                expected_revision: DecimalU64::new(revision),
                expected_captain_epoch: DecimalU64::new(1),
                event,
            },
        )
        .expect("transition")
    };
    transition(1, HarnessOrderEvent::StartPlanning);
    transition(
        2,
        HarnessOrderEvent::PlanReady {
            needs_review: false,
        },
    );
    transition(3, HarnessOrderEvent::AllTasksAccepted);
    transition(4, HarnessOrderEvent::IntegrationPassed);
    let land = |revision| {
        apply(
            "land-once",
            HarnessCommand::RequestLanding {
                order_id: oid.into(),
                expected_revision: DecimalU64::new(revision),
                reason: None,
                origin: None,
            },
        )
    };
    assert!(land(4).is_err());
    let first = land(5).expect("current revision");
    assert!(!first.duplicate);
    transition(5, HarnessOrderEvent::DeliverCompleted);
    let replay = land(5).expect("replay");
    assert!(replay.duplicate);
    assert_eq!(first.event_seq, replay.event_seq);
    assert!(land(6).is_err());
    assert!(matches!(
        store.harness_query(HarnessQuery::ListDecisions {order_id: Some(oid.into())}).expect("decisions"),
        HarnessQueryResult::Decisions(rows) if rows.len() == 1 && rows[0].kind == "land_requested"
    ));
}

#[test]
fn portfolio_what_if_matches_scheduler_under_host_guard_overlap_policies_and_large_history() {
    use admiralty_harness::CapacityWhatIfInput;

    let empty_input = CapacityWhatIfInput {
        target_order_id: None,
        extra_order: None,
        boost_priority: None,
        override_max_workers: None,
    };

    // 1. Serialize policy + unhealthy host guard parity
    let tmp_ser = TempDir::new().expect("tmp serialize");
    let (store_ser, admiral_ser, probe_ser, clock_ser, _, _) =
        build_test_harness(&tmp_ser, OverlapPolicy::Serialize);
    let seed_running = |store: &Store,
                        admiral: &Admiral,
                        clock: &FakeClock,
                        order_id: &str,
                        project: &str,
                        path: &str| {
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
        admiral
            .build_captain_runner()
            .expect("captain")
            .submit_plan_tasks(order_id, 1)
            .expect("submit plan tasks");
        clock.advance(Duration::from_secs(10));
    };

    seed_running(
        &store_ser,
        &admiral_ser,
        &clock_ser,
        "wo-ser-a",
        "alpha",
        "src/shared.rs",
    );
    seed_running(
        &store_ser,
        &admiral_ser,
        &clock_ser,
        "wo-ser-b",
        "alpha",
        "src/shared.rs",
    );
    seed_running(
        &store_ser,
        &admiral_ser,
        &clock_ser,
        "wo-ser-beta",
        "beta",
        "src/lib.rs",
    );

    let preview_ser = admiral_ser
        .portfolio_what_if(&empty_input)
        .expect("what-if serialize");
    assert!(!preview_ser.delayed_by_host_guard);
    assert_eq!(preview_ser.serialized_orders, vec!["wo-ser-b".to_owned()]);
    assert_eq!(
        preview_ser.baseline_granted_orders,
        vec!["wo-ser-a".to_owned(), "wo-ser-beta".to_owned()]
    );
    let shadow_ser = admiral_ser
        .shadow_compare_readiness()
        .expect("shadow serialize");
    assert!(shadow_ser.all_orders_match);
    assert!(shadow_ser.grants_match);
    let tick_ser = admiral_ser.schedule_tick().expect("tick serialize");
    assert_eq!(tick_ser.grants, preview_ser.baseline.grants);
    assert_eq!(tick_ser.serialized_orders, preview_ser.serialized_orders);

    // Unhealthy host: both what-if (even with override_max_workers) and scheduler return 0 grants.
    probe_ser.set(HostTelemetry {
        load_avg_1m_x100: 1600,
        cpu_count: 16,
        mem_available_bytes: 8 * 1024 * 1024 * 1024,
        disk_free_bytes: 100 * 1024 * 1024 * 1024,
    });
    let preview_unhealthy = admiral_ser
        .portfolio_what_if(&CapacityWhatIfInput {
            target_order_id: Some("wo-ser-a".into()),
            extra_order: None,
            boost_priority: Some(9),
            override_max_workers: Some(16),
        })
        .expect("what-if unhealthy");
    assert!(preview_unhealthy.delayed_by_host_guard);
    assert!(preview_unhealthy.baseline.grants.is_empty());
    assert!(preview_unhealthy.preview.grants.is_empty());
    assert!(preview_unhealthy.baseline_granted_orders.is_empty());
    assert!(preview_unhealthy.preview_granted_orders.is_empty());
    let shadow_unhealthy = admiral_ser
        .shadow_compare_readiness()
        .expect("shadow unhealthy");
    assert!(shadow_unhealthy.delayed_by_host_guard);
    assert!(shadow_unhealthy.all_orders_match);
    assert!(shadow_unhealthy.grants_match);
    assert!(shadow_unhealthy.scheduler_grants.is_empty());
    let tick_unhealthy = admiral_ser.schedule_tick().expect("tick unhealthy");
    assert!(tick_unhealthy.delayed_by_host_guard);
    assert!(tick_unhealthy.grants.is_empty());

    // 2. Ask policy: what-if excludes overlapping order AND stays strictly read-only (does NOT mutate to Blocked!).
    let tmp_ask = TempDir::new().expect("tmp ask");
    let (store_ask, admiral_ask, _, clock_ask, _, _) =
        build_test_harness(&tmp_ask, OverlapPolicy::Ask);
    seed_running(
        &store_ask,
        &admiral_ask,
        &clock_ask,
        "wo-ask-a",
        "alpha",
        "src/shared.rs",
    );
    seed_running(
        &store_ask,
        &admiral_ask,
        &clock_ask,
        "wo-ask-b",
        "alpha",
        "src/shared.rs",
    );
    let preview_ask = admiral_ask
        .portfolio_what_if(&empty_input)
        .expect("what-if ask");
    assert_eq!(preview_ask.serialized_orders, vec!["wo-ask-b".to_owned()]);
    assert_eq!(
        preview_ask.baseline_granted_orders,
        vec!["wo-ask-a".to_owned()]
    );
    assert_eq!(
        admiral_ask
            .query_order("wo-ask-b")
            .expect("query ask-b")
            .expect("exists")
            .state,
        admiralty_core::harness::HarnessOrderState::Running,
        "portfolio_what_if must stay read-only under OverlapPolicy::Ask"
    );
    let tick_ask = admiral_ask.schedule_tick().expect("tick ask");
    assert_eq!(tick_ask.grants, preview_ask.baseline.grants);
    assert_eq!(
        admiral_ask
            .query_order("wo-ask-b")
            .expect("query ask-b after tick")
            .expect("exists")
            .state,
        admiralty_core::harness::HarnessOrderState::Blocked
    );

    // 3. >256 non-running historical orders must not crowd out Running orders in portfolio_what_if.
    let tmp_hist = TempDir::new().expect("tmp hist");
    let (store_hist, admiral_hist, _, clock_hist, _, _) =
        build_test_harness(&tmp_hist, OverlapPolicy::Warn);
    seed_running(
        &store_hist,
        &admiral_hist,
        &clock_hist,
        "wo-live-running",
        "alpha",
        "src/lib.rs",
    );
    for i in 0..270 {
        let oid = format!("wo-queued-{i:03}");
        let now = clock_hist.now_utc().to_rfc3339();
        store_hist
            .harness(HarnessCommandEnvelope {
                command_id: format!("seed-hist-{i}"),
                observed_utc: now,
                command: HarnessCommand::CreateOrder {
                    spec: order_spec(&oid, "beta"),
                },
            })
            .expect("create queued");
        clock_hist.advance(Duration::from_secs(1));
    }
    let preview_hist = admiral_hist
        .portfolio_what_if(&empty_input)
        .expect("what-if >256 history");
    assert_eq!(
        preview_hist.baseline_granted_orders,
        vec!["wo-live-running".to_owned()],
        "portfolio_what_if must filter Running in SQL before the 256 limit"
    );
    let shadow_hist = admiral_hist
        .shadow_compare_readiness()
        .expect("shadow >256 history");
    assert!(shadow_hist.all_orders_match);
    assert!(shadow_hist.grants_match);
    assert_eq!(shadow_hist.per_order.len(), 1);
    assert_eq!(shadow_hist.per_order[0].order_id, "wo-live-running");
}

#[test]
fn missing_projection_plan_yields_zero_demand_and_shadow_compare_matches_captain() {
    use admiralty_harness::CapacityWhatIfInput;

    let tmp = TempDir::new().expect("tmp missing proj");
    let (store, admiral, _, clock, _, _) = build_test_harness(&tmp, OverlapPolicy::Warn);
    let oid = "wo-missing-proj";
    let now = clock.now_utc().to_rfc3339();
    store
        .harness(HarnessCommandEnvelope {
            command_id: "mp-create".into(),
            observed_utc: now.clone(),
            command: HarnessCommand::CreateOrder {
                spec: order_spec(oid, "alpha"),
            },
        })
        .expect("create");
    store
        .harness(HarnessCommandEnvelope {
            command_id: "mp-start-plan".into(),
            observed_utc: now.clone(),
            command: HarnessCommand::TransitionOrder {
                order_id: oid.into(),
                expected_revision: DecimalU64::new(1),
                expected_captain_epoch: DecimalU64::new(1),
                event: HarnessOrderEvent::StartPlanning,
            },
        })
        .expect("start plan");
    store
        .harness(HarnessCommandEnvelope {
            command_id: "mp-rec-plan".into(),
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
            command_id: "mp-approve".into(),
            observed_utc: now,
            command: HarnessCommand::ApprovePlan {
                order_id: oid.into(),
                plan_revision: 1,
                expected_revision: DecimalU64::new(2),
                expected_captain_epoch: DecimalU64::new(1),
            },
        })
        .expect("approve without submitting tasks");

    // Tasks are NOT yet in Store projection -> Captain cannot dispatch -> demand MUST be 0!
    let empty_input = CapacityWhatIfInput {
        target_order_id: None,
        extra_order: None,
        boost_priority: None,
        override_max_workers: None,
    };
    let shadow_before = admiral
        .shadow_compare_readiness()
        .expect("shadow before submit");
    assert!(shadow_before.all_orders_match);
    assert!(shadow_before.grants_match);
    assert_eq!(shadow_before.per_order.len(), 1);
    assert_eq!(shadow_before.per_order[0].admiral_ready_tasks, 0);
    assert_eq!(shadow_before.per_order[0].captain_dispatchable_tasks, 0);
    assert!(shadow_before.scheduler_grants.is_empty());
    assert!(shadow_before.what_if_baseline_grants.is_empty());

    let what_if_before = admiral
        .portfolio_what_if(&empty_input)
        .expect("what-if before submit");
    assert!(what_if_before.baseline.grants.is_empty());
    let tick_before = admiral.schedule_tick().expect("tick before submit");
    assert!(tick_before.grants.is_empty());

    // Once tasks are submitted into Store projection, Admiral, Captain, and what-if agree on 1 slot.
    admiral
        .build_captain_runner()
        .expect("captain")
        .submit_plan_tasks(oid, 1)
        .expect("submit tasks");

    let shadow_after = admiral
        .shadow_compare_readiness()
        .expect("shadow after submit");
    assert!(shadow_after.all_orders_match);
    assert!(shadow_after.grants_match);
    assert_eq!(shadow_after.per_order.len(), 1);
    assert_eq!(shadow_after.per_order[0].admiral_ready_tasks, 1);
    assert_eq!(shadow_after.per_order[0].captain_dispatchable_tasks, 1);
    assert_eq!(shadow_after.scheduler_grants.len(), 1);
    assert_eq!(shadow_after.scheduler_grants[0].order_id, oid);
    assert_eq!(
        shadow_after.what_if_baseline_grants,
        shadow_after.scheduler_grants
    );

    let tick_after = admiral.schedule_tick().expect("tick after submit");
    assert_eq!(tick_after.grants, shadow_after.scheduler_grants);
}

#[tokio::test]
async fn max_length_command_id_persists_origin_and_closed_store_surfaces_error() {
    let tmp = TempDir::new().expect("tmp max cmd");
    let (store, admiral, _, _, _, _) = build_test_harness(&tmp, OverlapPolicy::Warn);
    let router = app_with_harness_routes(
        store.clone(),
        server_config(),
        None,
        None,
        Some(Arc::clone(&admiral)),
    )
    .expect("router");

    // 1. Maximum 128-byte command_id MUST persist command_origin without exceeding Store limit.
    let max_cmd = "x".repeat(128);
    let payload = json!({
        "command_id": max_cmd,
        "project_id": "alpha",
        "title": "Max-length command id provenance test",
        "request_text": "Verify 128-byte command_id provenance is persisted cleanly.",
        "origin": {
            "channel": "jarvis_voice",
            "reference": "utterance-max-128",
            "sha256": "sha256:abcdef0123456789"
        }
    })
    .to_string();

    let first = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v2/harness/orders/from-text")
                .header(header::AUTHORIZATION, format!("Bearer {TEST_TOKEN}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(payload.clone()))
                .expect("req"),
        )
        .await
        .expect("resp");
    assert_eq!(first.status(), StatusCode::OK);
    let created: Value = serde_json::from_slice(
        &to_bytes(first.into_body(), 1024 * 1024)
            .await
            .expect("body"),
    )
    .expect("json");
    let order_id = created["order_id"].as_str().expect("order_id").to_owned();

    let decisions = match store
        .harness_query(HarnessQuery::ListDecisions {
            order_id: Some(order_id.clone()),
        })
        .expect("list decisions")
    {
        HarnessQueryResult::Decisions(rows) => rows,
        _ => Vec::new(),
    };
    let origin_rows: Vec<_> = decisions
        .iter()
        .filter(|d| d.kind == "command_origin")
        .collect();
    assert_eq!(
        origin_rows.len(),
        1,
        "expected exactly 1 command_origin row"
    );
    let origin_payload: Value =
        serde_json::from_str(&origin_rows[0].payload_json).expect("origin payload json");
    assert_eq!(origin_payload["command_id"], max_cmd);
    assert_eq!(origin_payload["origin"]["reference"], "utterance-max-128");

    // Exact retry is idempotent and preserves single provenance record.
    let retry = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v2/harness/orders/from-text")
                .header(header::AUTHORIZATION, format!("Bearer {TEST_TOKEN}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(payload))
                .expect("req"),
        )
        .await
        .expect("retry resp");
    assert_eq!(retry.status(), StatusCode::OK);
    let retry_json: Value = serde_json::from_slice(
        &to_bytes(retry.into_body(), 1024 * 1024)
            .await
            .expect("body"),
    )
    .expect("json");
    assert_eq!(retry_json["duplicate"], true);

    // 2. Provenance write failure MUST fail the entire SQLite transaction atomically:
    //    NO order created, NO primary receipt stored, and HTTP 409 Conflict returned!
    let failing_cmd = "cmd-origin-write-fail";
    let origin_decision_id = admiralty_store::harness::bounded_origin_decision_id(failing_cmd);
    store
        .harness(HarnessCommandEnvelope {
            command_id: "seed-origin-collision".into(),
            observed_utc: "2026-12-13T04:00:00Z".into(),
            command: HarnessCommand::RecordDecision {
                decision_id: origin_decision_id,
                order_id: order_id.clone(),
                task_id: None,
                decision_kind: "command_origin".into(),
                payload_json: json!({"action": "preexisting_conflict"}).to_string(),
            },
        })
        .expect("seed conflicting origin decision_id");
    let orders_before = admiral.query_orders(None, 256).expect("orders before");
    let failed = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v2/harness/orders/from-text")
                .header(header::AUTHORIZATION, format!("Bearer {TEST_TOKEN}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "command_id": failing_cmd,
                        "project_id": "alpha",
                        "title": "Should roll back atomically on provenance collision",
                        "request_text": "Provenance write error must roll back the primary mutation too.",
                        "origin": { "channel": "cli" }
                    })
                    .to_string(),
                ))
                .expect("req"),
        )
        .await
        .expect("failed origin resp");
    assert_eq!(failed.status(), StatusCode::CONFLICT);
    assert!(
        matches!(
            store
                .harness_query(HarnessQuery::GetCommandReceipt {
                    command_id: failing_cmd.into(),
                })
                .expect("receipt query"),
            HarnessQueryResult::CommandReceipt(None)
        ),
        "rolled-back atomic CommitWithOrigin must leave no primary receipt"
    );
    assert_eq!(
        admiral.query_orders(None, 256).expect("orders after").len(),
        orders_before.len(),
        "rolled-back atomic CommitWithOrigin must not persist a partial order"
    );

    // 3. Same atomic rollback holds on cancellation: conflicting provenance decision_id
    //    rolls back the transition AND leaves worker tokens and order state untouched!
    let cancel_cmd = "cmd-cancel-origin-collision";
    let cancel_origin_dec = admiralty_store::harness::bounded_origin_decision_id(cancel_cmd);
    store
        .harness(HarnessCommandEnvelope {
            command_id: "seed-cancel-origin-collision".into(),
            observed_utc: "2026-12-13T04:00:01Z".into(),
            command: HarnessCommand::RecordDecision {
                decision_id: cancel_origin_dec,
                order_id: order_id.clone(),
                task_id: None,
                decision_kind: "command_origin".into(),
                payload_json: json!({"action": "preexisting_cancel_conflict"}).to_string(),
            },
        })
        .expect("seed cancel collision");
    let failed_cancel = router
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/v2/harness/orders/{order_id}/cancel"))
                .header(header::AUTHORIZATION, format!("Bearer {TEST_TOKEN}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "command_id": cancel_cmd,
                        "expected_revision": "1",
                        "origin": { "channel": "cli" }
                    })
                    .to_string(),
                ))
                .expect("cancel req"),
        )
        .await
        .expect("cancel collision resp");
    assert_eq!(failed_cancel.status(), StatusCode::CONFLICT);
    assert_eq!(
        admiral
            .query_order(&order_id)
            .expect("query")
            .expect("exists")
            .state,
        admiralty_core::harness::HarnessOrderState::Draft,
        "failed atomic cancel provenance must roll back order state transition"
    );
    assert!(matches!(
        store
            .harness_query(HarnessQuery::GetCommandReceipt {
                command_id: cancel_cmd.into(),
            })
            .expect("receipt"),
        HarnessQueryResult::CommandReceipt(None)
    ));
}

#[tokio::test]
async fn overlap_attention_digest_survives_clock_advance_and_rejects_genuine_change() {
    let tmp = TempDir::new().expect("tmp overlap digest");
    let (store, admiral, _, clock, _, _) = build_test_harness(&tmp, OverlapPolicy::Warn);
    let router = app_with_harness_routes(
        store.clone(),
        server_config(),
        None,
        None,
        Some(Arc::clone(&admiral)),
    )
    .expect("router");

    for oid in ["wo-ov-a", "wo-ov-b"] {
        let now = clock.now_utc().to_rfc3339();
        store
            .harness(HarnessCommandEnvelope {
                command_id: format!("ov-create-{oid}"),
                observed_utc: now.clone(),
                command: HarnessCommand::CreateOrder {
                    spec: order_spec(oid, "alpha"),
                },
            })
            .expect("create");
        store
            .harness(HarnessCommandEnvelope {
                command_id: format!("ov-start-{oid}"),
                observed_utc: now.clone(),
                command: HarnessCommand::TransitionOrder {
                    order_id: oid.into(),
                    expected_revision: DecimalU64::new(1),
                    expected_captain_epoch: DecimalU64::new(1),
                    event: HarnessOrderEvent::StartPlanning,
                },
            })
            .expect("start");
        store
            .harness(HarnessCommandEnvelope {
                command_id: format!("ov-plan-{oid}"),
                observed_utc: now.clone(),
                command: HarnessCommand::RecordPlan {
                    proposal: plan_proposal(oid, "alpha", "src/shared.rs"),
                    authority_ref: "trusted_local:test".into(),
                    simulated: true,
                },
            })
            .expect("plan");
        store
            .harness(HarnessCommandEnvelope {
                command_id: format!("ov-approve-{oid}"),
                observed_utc: now,
                command: HarnessCommand::ApprovePlan {
                    order_id: oid.into(),
                    plan_revision: 1,
                    expected_revision: DecimalU64::new(2),
                    expected_captain_epoch: DecimalU64::new(1),
                },
            })
            .expect("approve");
        clock.advance(Duration::from_secs(5));
    }

    let summary_before = admiral.summary().expect("summary before");
    let overlap_item = summary_before
        .attention
        .iter()
        .find(|a| {
            a.order_id.as_deref() == Some("wo-ov-b") && a.attention_id.starts_with("overlap:")
        })
        .expect("overlap attention item")
        .clone();
    let digest = admiralty_core::hub_feed::attention_item_digest(&overlap_item);

    // Advance clock significantly; unchanged overlap digest MUST still be accepted (200 OK).
    clock.advance(Duration::from_secs(300));
    let ok_resp = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v2/harness/orders/wo-ov-b/note")
                .header(header::AUTHORIZATION, format!("Bearer {TEST_TOKEN}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "command_id": "cmd-ov-digest-after-tick",
                        "note": "Acknowledged overlap after clock advance",
                        "origin": {
                            "channel": "jarvis_voice",
                            "subject_digest": digest
                        }
                    })
                    .to_string(),
                ))
                .expect("req"),
        )
        .await
        .expect("resp");
    assert_eq!(ok_resp.status(), StatusCode::OK);

    // A genuine change in overlap state produces a different digest and MUST be rejected (409).
    let mut mutated_item = overlap_item.clone();
    mutated_item.detail.push_str(", src/new_conflict.rs");
    let stale_digest = admiralty_core::hub_feed::attention_item_digest(&mutated_item);
    assert_ne!(digest, stale_digest);
    let conflict_resp = router
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v2/harness/orders/wo-ov-b/note")
                .header(header::AUTHORIZATION, format!("Bearer {TEST_TOKEN}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "command_id": "cmd-ov-digest-stale",
                        "note": "Should conflict on changed detail",
                        "origin": {
                            "channel": "jarvis_voice",
                            "subject_digest": stale_digest
                        }
                    })
                    .to_string(),
                ))
                .expect("req"),
        )
        .await
        .expect("conflict resp");
    assert_eq!(conflict_resp.status(), StatusCode::CONFLICT);
}

#[test]
fn preview_matches_scheduler_for_warn_backoff_expiry_zero_mutation_and_old_vs_candidate_shadow() {
    use admiralty_core::harness::{
        HarnessBaseExpectation, HarnessDifficulty, HarnessOutcomeSpec, HarnessPlanProposal,
        HarnessPlannedTask, HarnessProposedCheck, HarnessProposedCriterion, HarnessReviewMode,
        HarnessSizeEstimate, HarnessTaskKind, evaluate_order_readiness, select_dispatchable_tasks,
    };
    use admiralty_harness::CapacityWhatIfInput;

    let empty_input = CapacityWhatIfInput {
        target_order_id: None,
        extra_order: None,
        boost_priority: None,
        override_max_workers: None,
    };

    // 1. Warn policy + >256 historical non-running rows + +601s backoff expiry preview before tick
    //    + zero-mutation proof (attempts, lanes, event_seq, order states, repeated preview).
    let tmp = TempDir::new().expect("tmp warn+backoff");
    let (store, admiral, _, clock, _, _) = build_test_harness(&tmp, OverlapPolicy::Warn);

    let seed_running = |order_id: &str, project: &str, path: &str| {
        let now = clock.now_utc().to_rfc3339();
        store
            .harness(HarnessCommandEnvelope {
                command_id: format!("wb-create-{order_id}"),
                observed_utc: now.clone(),
                command: HarnessCommand::CreateOrder {
                    spec: order_spec(order_id, project),
                },
            })
            .expect("create");
        store
            .harness(HarnessCommandEnvelope {
                command_id: format!("wb-start-{order_id}"),
                observed_utc: now.clone(),
                command: HarnessCommand::TransitionOrder {
                    order_id: order_id.into(),
                    expected_revision: DecimalU64::new(1),
                    expected_captain_epoch: DecimalU64::new(1),
                    event: HarnessOrderEvent::StartPlanning,
                },
            })
            .expect("start");
        store
            .harness(HarnessCommandEnvelope {
                command_id: format!("wb-plan-{order_id}"),
                observed_utc: now.clone(),
                command: HarnessCommand::RecordPlan {
                    proposal: plan_proposal(order_id, project, path),
                    authority_ref: "trusted_local:test".into(),
                    simulated: true,
                },
            })
            .expect("plan");
        store
            .harness(HarnessCommandEnvelope {
                command_id: format!("wb-approve-{order_id}"),
                observed_utc: now,
                command: HarnessCommand::ApprovePlan {
                    order_id: order_id.into(),
                    plan_revision: 1,
                    expected_revision: DecimalU64::new(2),
                    expected_captain_epoch: DecimalU64::new(1),
                },
            })
            .expect("approve");
        admiral
            .build_captain_runner()
            .expect("captain")
            .submit_plan_tasks(order_id, 1)
            .expect("submit plan tasks");
        clock.advance(Duration::from_secs(5));
    };

    seed_running("wo-warn-a", "alpha", "src/shared.rs");
    seed_running("wo-warn-b", "alpha", "src/shared.rs");

    // Push 260 newer non-running orders to verify detect_overlaps & preview never drop Running orders.
    for i in 0..260 {
        let oid = format!("wo-done-hist-{i:03}");
        let now = clock.now_utc().to_rfc3339();
        store
            .harness(HarnessCommandEnvelope {
                command_id: format!("hist-create-{i}"),
                observed_utc: now,
                command: HarnessCommand::CreateOrder {
                    spec: order_spec(&oid, "beta"),
                },
            })
            .expect("create hist");
        clock.advance(Duration::from_secs(1));
    }

    let overlaps = admiral.detect_overlaps().expect("detect overlaps");
    assert_eq!(
        overlaps.len(),
        1,
        "detect_overlaps must not lose active overlaps behind 260 non-running orders"
    );

    // Record pool outage on fake-pool (600s backoff), then advance +601s BEFORE any schedule_tick!
    let pool_row = admiral
        .record_pool_outage("fake-pool", "429 quota")
        .expect("record outage");
    assert_eq!(pool_row.backoff_secs, 600);
    let preview_during_outage = admiral
        .portfolio_what_if(&empty_input)
        .expect("preview during outage");
    assert!(preview_during_outage.baseline.grants.is_empty());

    clock.advance(Duration::from_secs(601));
    // Inspect raw store pool row & cursor directly (DO NOT call `summary()`, which mutates/expires backoffs!).
    let pool_exhausted_until = |st: &Store| -> Option<String> {
        match st
            .harness_query(HarnessQuery::ListPools)
            .expect("list pools")
        {
            HarnessQueryResult::Pools(rows) => rows
                .into_iter()
                .find(|p| p.pool_id == "fake-pool")
                .and_then(|p| p.exhausted_until_utc),
            _ => None,
        }
    };
    let stored_deadline_before = pool_exhausted_until(&store);
    assert!(
        stored_deadline_before.is_some(),
        "expired backoff deadline must still be stored in SQLite prior to preview"
    );
    let (_, before_seq) = admiral.cursor_pair().expect("cursor before");
    let before_attempts = store
        .harness_query(HarnessQuery::ListActiveAttempts)
        .expect("attempts before");
    let before_lanes = store
        .harness_query(HarnessQuery::ListLanes { order_id: None })
        .expect("lanes before");

    // Preview AFTER +601s (before any mutating expire_pool_backoffs / schedule_tick):
    // must observe pool recovered, Warn policy allows BOTH overlapping orders, and ZERO mutations occur!
    let preview_recovered_1 = admiral
        .portfolio_what_if(&empty_input)
        .expect("preview recovered 1");
    let preview_recovered_2 = admiral
        .portfolio_what_if(&empty_input)
        .expect("preview recovered 2");
    assert_eq!(
        preview_recovered_1, preview_recovered_2,
        "repeated read-only previews must be deterministic and leave deficit unchanged"
    );
    assert!(preview_recovered_1.serialized_orders.is_empty());
    assert_eq!(
        preview_recovered_1.baseline_granted_orders,
        vec!["wo-warn-a".to_owned(), "wo-warn-b".to_owned()],
        "Warn policy must allow both overlapping orders and +601s expiry must clear pool outage in preview"
    );
    assert!(
        !preview_recovered_1
            .blocker_groups
            .iter()
            .any(|b| b.kind == admiralty_core::harness::HarnessAttentionKind::PoolOutage),
        "expired pool outage must not appear in preview blocker groups"
    );

    // Verify ZERO mutations to stored pool deadline, attempts, lanes, or Store event sequence during preview.
    assert_eq!(
        pool_exhausted_until(&store),
        stored_deadline_before,
        "portfolio_what_if must not mutate stored pool backoff row"
    );
    let (_, after_seq) = admiral.cursor_pair().expect("cursor after");
    assert_eq!(
        after_seq, before_seq,
        "portfolio_what_if must not append any store events"
    );
    assert_eq!(
        format!("{before_attempts:?}"),
        format!(
            "{:?}",
            store
                .harness_query(HarnessQuery::ListActiveAttempts)
                .expect("attempts after")
        )
    );
    assert_eq!(
        format!("{before_lanes:?}"),
        format!(
            "{:?}",
            store
                .harness_query(HarnessQuery::ListLanes { order_id: None })
                .expect("lanes after")
        )
    );

    // Live schedule_tick must match the read-only preview grants/skips identically AND clear the stored deadline!
    let tick_recovered = admiral.schedule_tick().expect("tick recovered");
    assert_eq!(tick_recovered.grants, preview_recovered_1.baseline.grants);
    assert_eq!(tick_recovered.skipped, preview_recovered_1.baseline.skipped);
    assert!(tick_recovered.serialized_orders.is_empty());
    assert!(
        pool_exhausted_until(&store).is_none(),
        "live schedule_tick must clear the expired pool backoff row"
    );

    // 2. Paired old-vs-candidate shadow comparison on identical snapshot covering:
    //    - diamond DAG (unmet dependencies excluded by candidate + Captain)
    //    - cyclic cross-project plan (cycle excluded by candidate + Captain)
    //    - partially submitted projection (missing task excluded by candidate + Captain)
    //    - mixed order with 1 accepted task + 1 active running task + 1 ready task
    //    Comparing actual `allocate_slots` grants AND skips on independent DeficitState clones!
    let tmp_sh = TempDir::new().expect("tmp shadow");
    let (store_sh, admiral_sh, _, clock_sh, _, _) =
        build_test_harness(&tmp_sh, OverlapPolicy::Warn);
    let make_task = |key: &str, path: &str, deps: &[&str], cross: &[&str]| HarnessPlannedTask {
        key: key.into(),
        kind: HarnessTaskKind::Feature,
        project_id: ProjectId::new("alpha").expect("pid"),
        title: format!("Task {key}"),
        objective: format!("Update {path}"),
        non_goals: Vec::new(),
        owned_paths: vec![path.into()],
        forbidden_paths: Vec::new(),
        read_first: Vec::new(),
        depends_on: deps.iter().map(|d| (*d).to_owned()).collect(),
        cross_project_after: cross.iter().map(|d| (*d).to_owned()).collect(),
        covers: vec!["O1".into()],
        criteria: vec![HarnessProposedCriterion {
            id: "C1".into(),
            text: "Done".into(),
            check_ids: vec!["chk1".into()],
        }],
        checks: vec![HarnessProposedCheck {
            id: "chk1".into(),
            program: "/bin/true".into(),
            args: Vec::new(),
            cwd: ".".into(),
            timeout_secs: 30,
            on_base: HarnessBaseExpectation::Pass,
        }],
        difficulty: HarnessDifficulty::Simple,
        size: HarnessSizeEstimate {
            files: 1,
            changed_lines: 5,
        },
        required_capabilities: vec!["coding".into()],
        review: HarnessReviewMode::None,
    };
    let make_proposal = |oid: &str, tasks: Vec<HarnessPlannedTask>| HarnessPlanProposal {
        schema_version: HARNESS_SCHEMA_VERSION,
        order_id: oid.into(),
        plan_revision: 1,
        base_commits: BTreeMap::from([("alpha".into(), "0".repeat(40))]),
        outcomes: vec![HarnessOutcomeSpec {
            id: "O1".into(),
            text: "Shadow comparison".into(),
            source_quote: None,
        }],
        assumptions: Vec::new(),
        questions: Vec::new(),
        tasks,
        final_checks: Vec::new(),
    };
    let seed_plan_order = |oid: &str, prop: HarnessPlanProposal, submit_tasks: bool| {
        let now = clock_sh.now_utc().to_rfc3339();
        store_sh
            .harness(HarnessCommandEnvelope {
                command_id: format!("sh-create-{oid}"),
                observed_utc: now.clone(),
                command: HarnessCommand::CreateOrder {
                    spec: order_spec(oid, "alpha"),
                },
            })
            .expect("create");
        store_sh
            .harness(HarnessCommandEnvelope {
                command_id: format!("sh-start-{oid}"),
                observed_utc: now.clone(),
                command: HarnessCommand::TransitionOrder {
                    order_id: oid.into(),
                    expected_revision: DecimalU64::new(1),
                    expected_captain_epoch: DecimalU64::new(1),
                    event: HarnessOrderEvent::StartPlanning,
                },
            })
            .expect("start");
        store_sh
            .harness(HarnessCommandEnvelope {
                command_id: format!("sh-plan-{oid}"),
                observed_utc: now.clone(),
                command: HarnessCommand::RecordPlan {
                    proposal: prop,
                    authority_ref: "trusted_local:test".into(),
                    simulated: true,
                },
            })
            .expect("plan");
        store_sh
            .harness(HarnessCommandEnvelope {
                command_id: format!("sh-approve-{oid}"),
                observed_utc: now,
                command: HarnessCommand::ApprovePlan {
                    order_id: oid.into(),
                    plan_revision: 1,
                    expected_revision: DecimalU64::new(2),
                    expected_captain_epoch: DecimalU64::new(1),
                },
            })
            .expect("approve");
        if submit_tasks {
            admiral_sh
                .build_captain_runner()
                .expect("captain")
                .submit_plan_tasks(oid, 1)
                .expect("submit");
        }
        clock_sh.advance(Duration::from_secs(5));
    };

    let diamond = make_proposal(
        "wo-diamond",
        vec![
            make_task("t1", "src/d1.rs", &[], &[]),
            make_task("t2", "src/d2.rs", &["t1"], &[]),
            make_task("t3", "src/d3.rs", &["t1"], &[]),
            make_task("t4", "src/d4.rs", &["t2", "t3"], &[]),
        ],
    );
    // Cross-project cycle submits cleanly as Ready tasks in Store while detect_plan_cycle catches it!
    let cyclic = make_proposal(
        "wo-cyclic",
        vec![
            make_task("c1", "src/c1.rs", &[], &["c2"]),
            make_task("c2", "src/c2.rs", &[], &["c1"]),
        ],
    );
    let partial = make_proposal(
        "wo-partial",
        vec![
            make_task("p1", "src/p1.rs", &[], &[]),
            make_task("p2", "src/p2.rs", &[], &[]),
        ],
    );
    let mixed = make_proposal(
        "wo-mixed",
        vec![
            make_task("m1", "src/m1.rs", &[], &[]),
            make_task("m2", "src/m2.rs", &[], &[]),
            make_task("m3", "src/m3.rs", &[], &[]),
        ],
    );

    seed_plan_order("wo-diamond", diamond.clone(), true);
    seed_plan_order("wo-cyclic", cyclic.clone(), true);
    seed_plan_order("wo-partial", partial.clone(), false);
    seed_plan_order("wo-mixed", mixed.clone(), true);

    // Partially submit only p1 (omit p2 from Store projection)
    let p1_contract = partial.tasks[0]
        .to_contract(
            &order_spec("wo-partial", "alpha").root_id,
            "wo-partial",
            "harness:trusted_local",
            true,
        )
        .expect("p1 contract");
    store_sh
        .append(
            admiralty_core::SourceIdentity {
                producer_id: "harness-captain".into(),
                incarnation: "order-wo-partial".into(),
                sequence: "1".into(),
            },
            admiralty_core::DomainEvent::TaskSubmitted {
                contract: p1_contract,
            },
            clock_sh.now_utc().to_rfc3339(),
        )
        .expect("submit p1 only");

    // In `wo-mixed`: record an accepted verdict + submitted candidate for m1 and a running
    // attempt on m2, leaving m3 as the sole ready task!
    let now_mix = clock_sh.now_utc().to_rfc3339();
    let m1_tid = TaskId::new("wo-mixed.m1").expect("m1 tid");
    let m2_tid = TaskId::new("wo-mixed.m2").expect("m2 tid");
    let m1_att_id = AttemptId::new("att-mix-m1").expect("m1 aid");
    let m2_att_id = AttemptId::new("att-mix-m2").expect("m2 aid");
    store_sh
        .harness(HarnessCommandEnvelope {
            command_id: "mix-m1-attempt".into(),
            observed_utc: now_mix.clone(),
            command: HarnessCommand::StartAttempt {
                attempt: HarnessAttemptRecord {
                    schema_version: HARNESS_SCHEMA_VERSION,
                    attempt_id: m1_att_id.clone(),
                    order_id: "wo-mixed".into(),
                    task_id: m1_tid.clone(),
                    attempt_number: 1,
                    counted_attempt: true,
                    state: HarnessAttemptState::Accepted,
                    reject_reason: None,
                    lane_id: None,
                    profile_id: "fake-worker".into(),
                    requested_model: "fake-v1".into(),
                    observed_model: None,
                    requested_effort: Some("low".into()),
                    provider_session_id: None,
                    candidate_commit: Some("0".repeat(40)),
                    usage: HarnessUsageTotals::default(),
                    started_utc: now_mix.clone(),
                    finished_utc: Some(now_mix.clone()),
                },
            },
        })
        .expect("m1 attempt");
    store_sh
        .harness(HarnessCommandEnvelope {
            command_id: "mix-m1-verdict".into(),
            observed_utc: now_mix.clone(),
            command: HarnessCommand::RecordVerdict {
                verdict: admiralty_core::harness::HarnessAttemptVerdict {
                    schema_version: HARNESS_SCHEMA_VERSION,
                    verdict_id: "verdict-mix-m1".into(),
                    order_id: "wo-mixed".into(),
                    task_id: m1_tid.clone(),
                    attempt_id: m1_att_id.clone(),
                    candidate_commit: "0".repeat(40),
                    accepted: true,
                    reject_reason: None,
                    checks: vec![admiralty_core::harness::HarnessCheckResult {
                        check_id: "chk1".into(),
                        exit_code: Some(0),
                        passed: true,
                        timed_out: false,
                        duration_ms: DecimalU64::new(5),
                        output_digest: "sha256:0000000000000000000000000000000000000000000000000000000000000000".into(),
                        output_tail: "ok".into(),
                    }],
                    changed_paths: vec!["src/m1.rs".into()],
                    out_of_scope_paths: Vec::new(),
                    tree_mutated_by_check: false,
                    summary: "m1 accepted".into(),
                    decided_utc: now_mix.clone(),
                },
            },
        })
        .expect("m1 verdict");
    store_sh
        .harness(HarnessCommandEnvelope {
            command_id: "mix-m2-attempt".into(),
            observed_utc: now_mix.clone(),
            command: HarnessCommand::StartAttempt {
                attempt: HarnessAttemptRecord {
                    schema_version: HARNESS_SCHEMA_VERSION,
                    attempt_id: m2_att_id.clone(),
                    order_id: "wo-mixed".into(),
                    task_id: m2_tid.clone(),
                    attempt_number: 1,
                    counted_attempt: true,
                    state: HarnessAttemptState::Running,
                    reject_reason: None,
                    lane_id: None,
                    profile_id: "fake-worker".into(),
                    requested_model: "fake-v1".into(),
                    observed_model: None,
                    requested_effort: Some("low".into()),
                    provider_session_id: None,
                    candidate_commit: None,
                    usage: HarnessUsageTotals::default(),
                    started_utc: now_mix.clone(),
                    finished_utc: None,
                },
            },
        })
        .expect("m2 attempt");
    // Advance m1 through TaskClaimed -> TaskStarted -> CandidateSubmitted and m2 through
    // TaskClaimed -> TaskStarted so Store projection reflects active/completed task states.
    let mut mix_seq = 10u64;
    let mut append_mix = |event: admiralty_core::DomainEvent| {
        mix_seq += 1;
        store_sh
            .append(
                admiralty_core::SourceIdentity {
                    producer_id: "harness-worker".into(),
                    incarnation: "order-wo-mixed".into(),
                    sequence: mix_seq.to_string(),
                },
                event,
                now_mix.clone(),
            )
            .expect("append mix");
    };
    append_mix(admiralty_core::DomainEvent::TaskClaimed {
        task_id: m1_tid.clone(),
        revision: 1,
        attempt_id: m1_att_id.clone(),
        owner: admiralty_core::PrincipalId::new("worker-m1").expect("pid"),
    });
    append_mix(admiralty_core::DomainEvent::TaskStarted {
        task_id: m1_tid.clone(),
        attempt_id: m1_att_id.clone(),
    });
    append_mix(admiralty_core::DomainEvent::CandidateSubmitted {
        task_id: m1_tid.clone(),
        attempt_id: m1_att_id,
        candidate_ref: "0".repeat(40),
    });
    append_mix(admiralty_core::DomainEvent::TaskClaimed {
        task_id: m2_tid.clone(),
        revision: 1,
        attempt_id: m2_att_id.clone(),
        owner: admiralty_core::PrincipalId::new("worker-m2").expect("pid"),
    });
    append_mix(admiralty_core::DomainEvent::TaskStarted {
        task_id: m2_tid,
        attempt_id: m2_att_id,
    });

    // Also verify an Accepted predecessor in task projection unlocks dependent task cleanly.
    let mut accepted_proj = store_sh.snapshot().expect("snapshot").projection.tasks;
    if let Some(m1_view) = accepted_proj.get_mut(&m1_tid) {
        m1_view.state = admiralty_core::SchedulingState::Accepted;
    }
    let mixed_with_dep = make_proposal(
        "wo-mixed",
        vec![
            make_task("m1", "src/m1.rs", &[], &[]),
            make_task("m2", "src/m2.rs", &[], &[]),
            make_task("m3", "src/m3.rs", &["m1"], &[]),
        ],
    );
    let accepted_rep = evaluate_order_readiness("wo-mixed", Some(&mixed_with_dep), &accepted_proj);
    assert_eq!(accepted_rep.accepted, 1);
    assert_eq!(accepted_rep.running, 1);
    assert_eq!(accepted_rep.dispatchable, 1);
    assert_eq!(accepted_rep.dispatchable_keys, vec!["m3"]);

    let snap = store_sh.snapshot().expect("snapshot");
    let pid_alpha = ProjectId::new("alpha").expect("pid");

    // Compute BOTH legacy (pre-#186 verdict/remaining fallback ignoring deps/cycles/projection)
    // and candidate (`evaluate_order_readiness`) demands on the EXACT SAME snapshot,
    // and run `allocate_slots` on two independent `DeficitState` clones!
    let proposals = [
        ("wo-diamond", &diamond, 0usize),
        ("wo-cyclic", &cyclic, 0usize),
        ("wo-partial", &partial, 0usize),
        ("wo-mixed", &mixed, 1usize),
    ];
    let mut legacy_demands = Vec::new();
    let mut candidate_demands = Vec::new();
    for (oid, prop, active_workers) in proposals {
        let accepted_verdicts: BTreeSet<String> = match store_sh
            .harness_query(HarnessQuery::ListVerdicts {
                order_id: Some(oid.into()),
            })
            .expect("verdicts")
        {
            HarnessQueryResult::Verdicts(rows) => rows
                .into_iter()
                .filter(|v| v.accepted)
                .map(|v| v.task_id.as_str().to_owned())
                .collect(),
            _ => BTreeSet::new(),
        };
        let legacy_remaining = prop
            .tasks
            .iter()
            .filter(|t| {
                t.task_id_for_order(oid)
                    .map(|tid| !accepted_verdicts.contains(tid.as_str()))
                    .unwrap_or(true)
            })
            .count()
            .saturating_sub(active_workers);
        let cand_report = evaluate_order_readiness(oid, Some(prop), &snap.projection.tasks);
        let captain_keys: Vec<&str> = select_dispatchable_tasks(prop, &snap.projection.tasks, oid)
            .into_iter()
            .map(|t| t.key.as_str())
            .collect();
        assert_eq!(
            cand_report.dispatchable,
            captain_keys.len(),
            "candidate evaluator must match Captain on {oid}"
        );
        legacy_demands.push(admiralty_core::harness::OrderDemand {
            order_id: oid.into(),
            project_id: pid_alpha.clone(),
            pool_id: Some("fake-pool".into()),
            priority: 1,
            ready_tasks: u16::try_from(legacy_remaining).unwrap_or(u16::MAX),
            active_workers: u16::try_from(active_workers).unwrap_or(u16::MAX),
            oldest_waiting_secs: 10,
        });
        candidate_demands.push(admiralty_core::harness::OrderDemand {
            order_id: oid.into(),
            project_id: pid_alpha.clone(),
            pool_id: Some("fake-pool".into()),
            priority: 1,
            ready_tasks: cand_report.dispatchable_u16(),
            active_workers: u16::try_from(active_workers).unwrap_or(u16::MAX),
            oldest_waiting_secs: 10,
        });
    }

    let mut alloc_cfg = admiralty_core::harness::AllocatorConfig {
        host_max_workers: 6,
        aging_secs: 300,
        project_max_lanes: BTreeMap::from([(pid_alpha.clone(), 6)]),
        pool_max_concurrent: BTreeMap::from([("fake-pool".into(), 6)]),
    };
    let active_usage = admiralty_core::harness::ActiveUsage {
        host_active_workers: 1,
        project_active_lanes: BTreeMap::from([(pid_alpha, 1)]),
        pool_active_workers: BTreeMap::from([("fake-pool".into(), 1)]),
        exhausted_pools: BTreeSet::new(),
    };
    let mut legacy_deficit = admiralty_core::harness::DeficitState::default();
    let mut candidate_deficit = admiralty_core::harness::DeficitState::default();
    let legacy_alloc = admiralty_core::harness::allocate_slots(
        &legacy_demands,
        &active_usage,
        &alloc_cfg,
        &mut legacy_deficit,
    );
    let candidate_alloc = admiralty_core::harness::allocate_slots(
        &candidate_demands,
        &active_usage,
        &alloc_cfg,
        &mut candidate_deficit,
    );

    let legacy_by_order: BTreeMap<&str, u16> = legacy_alloc
        .grants
        .iter()
        .map(|g| (g.order_id.as_str(), g.slots))
        .collect();
    let cand_by_order: BTreeMap<&str, u16> = candidate_alloc
        .grants
        .iter()
        .map(|g| (g.order_id.as_str(), g.slots))
        .collect();

    // Record exact intentional differences between legacy and candidate allocations:
    // 1. `wo-cyclic`: legacy falsely grants slot(s); candidate grants 0 (skipped: NoReadyTasks).
    assert!(legacy_by_order.get("wo-cyclic").copied().unwrap_or(0) >= 1);
    assert_eq!(cand_by_order.get("wo-cyclic").copied().unwrap_or(0), 0);
    assert_eq!(
        candidate_alloc.skipped.get("wo-cyclic"),
        Some(&admiralty_core::harness::AllocationSkipReason::NoReadyTasks)
    );
    // 2. `wo-diamond` (only t1 dispatchable) & `wo-partial` (only p1 in projection):
    //    candidate bounds grants strictly to 1 each (no over-allocation for blocked/missing tasks).
    assert_eq!(cand_by_order.get("wo-diamond").copied(), Some(1));
    assert_eq!(cand_by_order.get("wo-partial").copied(), Some(1));
    // 3. `wo-mixed` (1 accepted + 1 active running + 1 ready): BOTH legacy and candidate agree on 1!
    assert_eq!(legacy_by_order.get("wo-mixed").copied(), Some(1));
    assert_eq!(cand_by_order.get("wo-mixed").copied(), Some(1));

    // Also verify tight capacity (host_max_workers=2 -> 1 free slot): zero unexplained skips.
    alloc_cfg.host_max_workers = 2;
    let tight_cand = admiralty_core::harness::allocate_slots(
        &candidate_demands,
        &active_usage,
        &alloc_cfg,
        &mut admiralty_core::harness::DeficitState::default(),
    );
    assert_eq!(tight_cand.grants.iter().map(|g| g.slots).sum::<u16>(), 1);
    assert!(tight_cand.skipped.contains_key("wo-cyclic"));

    // Live Admiral shadow comparison confirms 100% agreement across Admiral, Captain, scheduler, and what-if!
    let shadow = admiral_sh
        .shadow_compare_readiness()
        .expect("shadow compare");
    assert!(shadow.all_orders_match);
    assert!(shadow.grants_match);
    let by_oid: BTreeMap<&str, (u16, u16)> = shadow
        .per_order
        .iter()
        .map(|r| {
            (
                r.order_id.as_str(),
                (r.admiral_ready_tasks, r.captain_dispatchable_tasks),
            )
        })
        .collect();
    assert_eq!(by_oid.get("wo-diamond"), Some(&(1, 1)));
    assert_eq!(by_oid.get("wo-cyclic"), Some(&(0, 0)));
    assert_eq!(by_oid.get("wo-partial"), Some(&(1, 1)));
    assert_eq!(by_oid.get("wo-mixed"), Some(&(1, 1)));
}
