//! C1–C9 offline provider adapter conformance kit + LocalExecutor & FakeAgent tests.

use admiralty_core::harness::{HarnessAgentEventPayload, HarnessRejectReason, HarnessRole};
use admiralty_harness::{
    executor::{Executor, LocalExecutor, RunStateSummary, StartRunRequest},
    smoke::{SmokeOptions, run_provider_smoke},
};
use admiralty_runtime::{
    models::{ModelSpec, Provider},
    providers::adapter::{
        AdapterError, AdapterRegistry, AgentLaunchRequest, ExitClass, ExitInfo,
        FORBIDDEN_WORKER_ENV_VARS, PermissionProfile, ProbeCommandOutput, ProbeRunner, ProbeStatus,
        ProviderAdapter, SessionMode,
    },
    session::{OutputStream, SessionLimits},
};
use serde_json::json;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    path::{Path, PathBuf},
    process::Command,
    sync::Arc,
    thread,
    time::Duration,
};

struct FixtureProbeRunner {
    version: ProbeCommandOutput,
    help: ProbeCommandOutput,
}

impl ProbeRunner for FixtureProbeRunner {
    fn run_probe(
        &self,
        _program: &Path,
        args: &[&str],
        _timeout: Duration,
    ) -> io::Result<ProbeCommandOutput> {
        if args.contains(&"--version") || args.contains(&"-V") {
            Ok(self.version.clone())
        } else {
            Ok(self.help.clone())
        }
    }
}

fn ok_out(stdout: &str) -> ProbeCommandOutput {
    ProbeCommandOutput {
        exit_code: Some(0),
        stdout: stdout.into(),
        stderr: String::new(),
    }
}

fn fixture_for(provider: &Provider) -> (&'static str, &'static str, PathBuf) {
    match provider {
        Provider::CodexCli => (
            "codex-cli 0.172.0\n",
            "Usage: codex exec [OPTIONS] [PROMPT]\n  -c, --config <k=v>\n  -m, --model <M>\n  -s, --sandbox <S>\n  -C, --cd <D>\n  --json\n  --color <C>\n  --ephemeral\n  --output-schema <F>\n  --add-dir <D>\n  --dangerously-bypass-approvals-and-sandbox\nCommands:\n  resume\n",
            PathBuf::from("/usr/bin/codex"),
        ),
        Provider::ClaudeCli => (
            "2.1.316 (Claude Code)\n",
            "Usage: claude [options]\n  -p, --print\n  --output-format <fmt>\n  --verbose\n  --permission-mode <m>\n  --permission-prompts <t>\n  --model <m>\n  --effort <e>\n  --max-budget-usd <n>\n  --max-turns <n>\n  --mcp-config <f>\n  --strict-mcp-config\n  --resume <id>\n  --json-schema <f>\n  --add-dir <d>\n",
            PathBuf::from("/usr/bin/claude"),
        ),
        Provider::AgyCli => (
            "1.5.21\n",
            "Usage of agy:\n  -p, --print\n  --output-format\n  --model\n  --effort\n  --mode\n  --dangerously-skip-permissions\n  --add-dir\n  --json-schema\n  --conversation\n",
            PathBuf::from("/usr/bin/agy"),
        ),
        Provider::GrokCli => (
            "grok 1.0.92\n",
            "Usage: grok [OPTIONS]\n  -p, --single [PROMPT]\n  --output-format <FMT>\n  -m, --model <M>\n  --reasoning-effort <E>\n  --cwd <D>\n  --permission-mode <M>\n  --always-approve\n  --no-plan\n  --no-auto-update\n  --max-turns <N>\n  -r, --resume <ID>\n  --json-schema <S>\n",
            PathBuf::from("/usr/bin/grok"),
        ),
        Provider::OpencodeLocal | Provider::OpenaiCompatible => (
            "1.14.39\n",
            "opencode run [message..]\n  -m, --model\n  --agent\n  --dir\n  --format\n  --variant\n  -s, --session\n  --dangerously-skip-permissions\n",
            PathBuf::from("/usr/bin/opencode"),
        ),
        Provider::OpencodeSsh => (
            "OpenSSH_9.6p1 Ubuntu-3ubuntu13, OpenSSL 3.0.13\n",
            "",
            PathBuf::from("/usr/bin/ssh"),
        ),
        Provider::Fake => (
            "admiralty-fake-agent 0.1.0\n",
            "Usage: admiralty-fake-agent --model <M> --effort <E> --permission <P> --brief <B> --resume <ID> --output-schema <S> --mcp-config <C>\n",
            PathBuf::from(env!("CARGO_BIN_EXE_admiralty-fake-agent")),
        ),
    }
}

fn model_for(provider: Provider, program: PathBuf) -> ModelSpec {
    let endpoint = match provider {
        Provider::OpenaiCompatible => Some("http://127.0.0.1:8000/v1".into()),
        Provider::OpencodeSsh => Some("ssh://runner-host".into()),
        _ => None,
    };
    let node_id = match provider {
        Provider::OpencodeSsh => Some("runner-host".into()),
        _ => None,
    };
    ModelSpec {
        id: format!("test-{provider:?}").to_ascii_lowercase(),
        label: "Conformance model".into(),
        provider,
        provider_model: "test-native-model-v1".into(),
        tier: 0,
        enabled: true,
        node_id,
        endpoint,
        credential_file_ref: None,
        max_concurrency: 2,
        capabilities: BTreeSet::from(["coding".into()]),
        task_max_attempts: 2,
        escalate_to: None,
        roles: BTreeSet::from(["worker".into()]),
        pool: Some("test-pool".into()),
        effort: Some("medium".into()),
        efforts: vec!["low".into(), "medium".into(), "high".into()],
        program: Some(program),
        fallback_profiles: Vec::new(),
    }
}

fn base_request(provider: Provider, program: PathBuf, tmp: &Path) -> AgentLaunchRequest {
    let lane_root = tmp.join("lane");
    let cwd = lane_root.clone();
    let spool_dir = tmp.join("spool");
    let gh_empty = tmp.join("gh-empty");
    AgentLaunchRequest {
        run_id: "conformance-run-1".into(),
        role: HarnessRole::Worker,
        model: model_for(provider, program),
        effort: "high".into(),
        lane_root,
        cwd,
        spool_dir,
        brief_rel_path: ".admiralty/brief.md".into(),
        permissions: PermissionProfile::WorkspaceWrite,
        allow_bypass: false,
        allow_unknown_dialect: true,
        session: SessionMode::Fresh,
        output_schema_path: None,
        max_turns: Some(10),
        max_budget_microusd: Some(500_000),
        mcp_config: None,
        extra_read_dirs: Vec::new(),
        project_env: BTreeMap::new(),
        auth_env_passthrough: Vec::new(),
        gh_empty_config_dir: gh_empty,
    }
}

fn sample_events_for(provider: &Provider) -> (String, String, String, String) {
    // Returns (happy_stream_with_cumulative_usage_and_utf8, quota_stream, auth_stream, crash_or_refused_stream)
    match provider {
        Provider::CodexCli => (
            concat!(
                "{\"type\":\"thread.started\",\"thread_id\":\"sess-codex-1\",\"model\":\"gpt-6-luna\"}\n",
                "{\"type\":\"item.completed\",\"item\":{\"type\":\"agent_message\",\"text\":\"Done ⚓ emoji\"}}\n",
                "{\"type\":\"unknown.future.event\",\"extra\":123}\n",
                "{\"type\":\"turn.completed\",\"cumulative\":true,\"usage\":{\"input_tokens\":100,\"cached_input_tokens\":20,\"output_tokens\":50,\"reasoning_output_tokens\":10}}\n",
                "{\"type\":\"turn.completed\",\"cumulative\":true,\"usage\":{\"input_tokens\":150,\"cached_input_tokens\":30,\"output_tokens\":80,\"reasoning_output_tokens\":15}}\n"
            )
            .into(),
            "{\"type\":\"turn.failed\",\"error\":{\"message\":\"429 rate limit exceeded\"}}\n".into(),
            "{\"type\":\"error\",\"message\":\"401 unauthorized invalid api key\"}\n".into(),
            "{\"type\":\"turn.failed\",\"error\":{\"message\":\"internal panic\"}}\n".into(),
        ),
        Provider::ClaudeCli => (
            concat!(
                "{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"sess-claude-1\",\"model\":\"claude-fable-5-2\"}\n",
                "{\"type\":\"assistant\",\"message\":{\"model\":\"claude-fable-5-2\",\"content\":[{\"type\":\"text\",\"text\":\"Done ⚓ emoji\"}]}}\n",
                "{\"type\":\"mystery_event\",\"foo\":\"bar\"}\n",
                "{\"type\":\"result\",\"is_error\":false,\"result\":\"ok\",\"usage\":{\"input_tokens\":100,\"cache_read_input_tokens\":20,\"output_tokens\":50}}\n",
                "{\"type\":\"result\",\"is_error\":false,\"result\":\"ok\",\"usage\":{\"input_tokens\":150,\"cache_read_input_tokens\":30,\"output_tokens\":80}}\n"
            )
            .into(),
            "{\"type\":\"system\",\"subtype\":\"api_retry\",\"status\":429,\"error\":\"rate limit\",\"retry_delay_ms\":5000}\n{\"type\":\"result\",\"is_error\":true,\"result\":\"429 quota exceeded\"}\n".into(),
            "{\"type\":\"result\",\"is_error\":true,\"result\":\"401 invalid_api_key\"}\n".into(),
            "{\"type\":\"result\",\"is_error\":true,\"result\":\"unexpected crash\"}\n".into(),
        ),
        Provider::AgyCli => (
            concat!(
                "{\"type\":\"init\",\"conversation_id\":\"sess-agy-1\",\"model\":\"gemini-4-neon\"}\n",
                "{\"type\":\"step_update\",\"text\":\"Working ⚓\",\"usage\":{\"input_tokens\":100,\"cache_read_tokens\":20,\"output_tokens\":50,\"thinking_tokens\":10}}\n",
                "{\"type\":\"unknown_agy_kind\",\"x\":1}\n",
                "{\"type\":\"result\",\"ok\":true,\"response\":\"done\",\"usage\":{\"input_tokens\":150,\"cache_read_tokens\":30,\"output_tokens\":80,\"thinking_tokens\":15}}\n"
            )
            .into(),
            "{\"type\":\"error\",\"message\":\"quota exceeded 429\"}\n".into(),
            "{\"type\":\"error\",\"message\":\"not logged in 401 unauthorized\"}\n".into(),
            // AGY soft-denied permission returns exit 0 with status="denied"
            "{\"type\":\"result\",\"ok\":true,\"status\":\"denied\",\"permission_denied\":true,\"result\":\"soft-denied\"}\n".into(),
        ),
        Provider::GrokCli => (
            concat!(
                "{\"type\":\"session_start\",\"session_id\":\"sess-grok-1\",\"model\":\"grok-build-0.1\"}\n",
                "{\"type\":\"text_delta\",\"text\":\"Done ⚓ emoji\"}\n",
                "{\"type\":\"unseen_grok_ev\",\"n\":7}\n",
                "{\"type\":\"usage\",\"cumulative\":true,\"input_tokens\":100,\"cached_input_tokens\":20,\"output_tokens\":50,\"reasoning_output_tokens\":10}\n",
                "{\"type\":\"result\",\"ok\":true,\"usage\":{\"input_tokens\":150,\"cached_input_tokens\":30,\"output_tokens\":80,\"reasoning_output_tokens\":15}}\n"
            )
            .into(),
            "{\"type\":\"rate_limit\",\"message\":\"too many requests 429\",\"retry_after_secs\":60}\n".into(),
            "{\"type\":\"error\",\"message\":\"401 unauthorized\"}\n".into(),
            "{\"type\":\"error\",\"message\":\"segfault\"}\n".into(),
        ),
        Provider::OpencodeLocal | Provider::OpencodeSsh | Provider::OpenaiCompatible => (
            concat!(
                "{\"type\":\"step_start\",\"sessionID\":\"sess-oc-1\",\"part\":{\"model\":\"local/coder\"}}\n",
                "{\"type\":\"text\",\"part\":{\"text\":\"Done ⚓ emoji\"}}\n",
                "{\"type\":\"novel_event\",\"k\":true}\n",
                "{\"type\":\"step_finish\",\"cumulative\":true,\"part\":{\"reason\":\"tool-calls\",\"tokens\":{\"input\":100,\"output\":50,\"reasoning\":10,\"cache\":{\"read\":20}}}}\n",
                "{\"type\":\"step_finish\",\"cumulative\":true,\"part\":{\"reason\":\"stop\",\"tokens\":{\"input\":150,\"output\":80,\"reasoning\":15,\"cache\":{\"read\":30}}}}\n"
            )
            .into(),
            "{\"type\":\"error\",\"error\":{\"message\":\"429 rate limit\"}}\n".into(),
            "{\"type\":\"error\",\"error\":{\"message\":\"401 invalid api key\"}}\n".into(),
            "{\"type\":\"error\",\"error\":{\"message\":\"crash\"}}\n".into(),
        ),
        Provider::Fake => (
            concat!(
                "{\"type\":\"session_started\",\"session_id\":\"sess-fake-1\",\"observed_model\":\"fake-v1\"}\n",
                "{\"type\":\"text\",\"text\":\"Done ⚓ emoji\"}\n",
                "{\"type\":\"weird_future_type\",\"v\":1}\n",
                "{\"type\":\"usage\",\"cumulative\":true,\"input_tokens\":100,\"cached_input_tokens\":20,\"output_tokens\":50,\"reasoning_output_tokens\":10}\n",
                "{\"type\":\"usage\",\"cumulative\":true,\"input_tokens\":150,\"cached_input_tokens\":30,\"output_tokens\":80,\"reasoning_output_tokens\":15}\n",
                "{\"type\":\"completed\",\"ok\":true,\"summary\":\"all set\"}\n"
            )
            .into(),
            "{\"type\":\"rate_limited\",\"detail\":\"quota exceeded\",\"retry_after_secs\":30}\n".into(),
            "{\"type\":\"error\",\"detail\":\"401 unauthorized\"}\n".into(),
            "{\"type\":\"error\",\"detail\":\"worker boom\"}\n".into(),
        ),
    }
}

#[test]
fn c1_through_c9_conformance_across_all_providers_and_fake() {
    let registry = AdapterRegistry::standard().with_fake();
    let all_providers = vec![
        Provider::CodexCli,
        Provider::ClaudeCli,
        Provider::AgyCli,
        Provider::GrokCli,
        Provider::OpencodeLocal,
        Provider::OpencodeSsh,
        Provider::OpenaiCompatible,
        Provider::Fake,
    ];
    let tmp = tempfile::tempdir().expect("tempdir");

    for provider in all_providers {
        let adapter: Arc<dyn ProviderAdapter> = registry
            .get(&provider)
            .unwrap_or_else(|| panic!("missing adapter for {provider:?}"));
        assert_eq!(adapter.provider(), provider);

        // C1: Probe parses captured version + help (Ready, UnknownDialect, Unavailable)
        let (ver_txt, help_txt, prog) = fixture_for(&provider);
        let ready_runner = FixtureProbeRunner {
            version: ok_out(ver_txt),
            help: ok_out(help_txt),
        };
        let probe = adapter.probe_with(&prog, Duration::from_secs(5), &ready_runner);
        assert_eq!(
            probe.status,
            ProbeStatus::Ready,
            "C1 ready for {provider:?}"
        );
        assert!(probe.observed_version.is_some());

        let unknown_runner = FixtureProbeRunner {
            version: ok_out("brand-new-future-cli 99.0.0\n"),
            help: ok_out(help_txt),
        };
        let unknown_probe = adapter.probe_with(&prog, Duration::from_secs(5), &unknown_runner);
        assert_eq!(
            unknown_probe.status,
            ProbeStatus::UnknownDialect,
            "C1 unknown dialect for {provider:?}"
        );

        let broken_runner = FixtureProbeRunner {
            version: ProbeCommandOutput {
                exit_code: Some(127),
                stdout: String::new(),
                stderr: "not found".into(),
            },
            help: ok_out(""),
        };
        let unavailable = adapter.probe_with(&prog, Duration::from_secs(5), &broken_runner);
        assert_eq!(
            unavailable.status,
            ProbeStatus::Unavailable,
            "C1 unavailable for {provider:?}"
        );

        // C2: Argv carries explicit model & effort, no shell, prompt-by-file, no forbidden flags
        let req = base_request(provider.clone(), prog.clone(), tmp.path());
        let plan = adapter
            .build_launch(&req, &probe)
            .unwrap_or_else(|e| panic!("C2 launch for {provider:?}: {e}"));
        let prog_name = plan
            .spec
            .program
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        assert!(!matches!(prog_name, "sh" | "bash" | "zsh"));
        let joined_args = plan.spec.args.join(" ");
        assert!(
            joined_args.contains("test-native-model-v1"),
            "C2 model missing in argv for {provider:?}: {joined_args}"
        );
        assert!(
            joined_args.contains("high"),
            "C2 effort missing in argv for {provider:?}: {joined_args}"
        );
        if provider == Provider::CodexCli {
            assert!(!plan.spec.args.contains(&"--full-auto".to_owned()));
            let stdin_text =
                String::from_utf8(plan.initial_stdin.clone().expect("codex stdin")).expect("utf8");
            assert!(stdin_text.contains(".admiralty/brief.md"));
        } else {
            assert!(
                joined_args.contains(".admiralty/brief.md"),
                "C2 brief path missing for {provider:?}"
            );
        }
        if provider == Provider::ClaudeCli {
            assert!(!plan.spec.args.contains(&"--restricted".to_owned()));
            assert!(!plan.spec.args.contains(&"--tools".to_owned()));
        }
        if provider == Provider::AgyCli {
            assert!(!plan.spec.args.contains(&"--input-format".to_owned()));
            assert!(plan.environment.iter().any(|(k, v)| {
                k.to_str() == Some("AGY_CLI_DISABLE_AUTO_UPDATE") && v.to_str() == Some("true")
            }));
        }

        // Empty effort refused (I8/I9)
        let mut no_effort = req.clone();
        no_effort.effort = String::new();
        assert!(matches!(
            adapter.build_launch(&no_effort, &probe),
            Err(AdapterError::InvalidRequest(_))
        ));

        // C3, C4, C6: Split UTF-8, oversized >256 KiB line, unknown events -> Raw, cumulative usage dedup, session ID
        let (happy, quota_s, auth_s, crash_s) = sample_events_for(&provider);
        let mut parser = adapter.parser(&req);
        let mut saw_raw = false;
        let mut saw_text_emoji = false;
        // Feed byte-by-byte to stress split multi-byte UTF-8 and fragmented lines!
        for byte in happy.as_bytes() {
            for ev in parser.push(OutputStream::Stdout, &[*byte]) {
                if matches!(ev, HarnessAgentEventPayload::Raw { .. }) {
                    saw_raw = true;
                }
                if let HarnessAgentEventPayload::TextDelta { text } = ev
                    && text.contains('⚓')
                {
                    saw_text_emoji = true;
                }
            }
        }
        // Oversized line (> 256 KiB) must not panic or hang and emits Raw
        let huge = format!("{}\n", "Z".repeat(300 * 1024));
        let huge_evs = parser.push(OutputStream::Stdout, huge.as_bytes());
        assert!(
            huge_evs
                .iter()
                .any(|e| matches!(e, HarnessAgentEventPayload::Raw { .. })),
            "C3 oversized line should emit Raw for {provider:?}"
        );
        let summary = parser.finish();
        assert!(
            saw_raw,
            "C3 unknown event should yield Raw for {provider:?}"
        );
        assert!(
            saw_text_emoji,
            "C3 split UTF-8 emoji should survive for {provider:?}"
        );
        // C4: cumulative usage 100 -> 150 must sum to 150 (NOT 250!)
        assert_eq!(
            summary.usage.input_tokens.get(),
            150,
            "C4 cumulative input tokens double-counted for {provider:?}"
        );
        assert_eq!(
            summary.usage.output_tokens.get(),
            80,
            "C4 cumulative output tokens double-counted for {provider:?}"
        );
        // C6: session id captured
        assert!(
            summary.provider_session_id.is_some(),
            "C6 session id missing for {provider:?}"
        );

        // C5: Quota, auth, crash/soft-denied classification
        let mut qp = adapter.parser(&req);
        let _ = qp.push(OutputStream::Stdout, quota_s.as_bytes());
        let qsum = qp.finish();
        assert_eq!(
            adapter.classify_exit(
                &ExitInfo {
                    exit_code: Some(1),
                    timed_out: false,
                    killed: false
                },
                &qsum
            ),
            ExitClass::Quota,
            "C5 quota class for {provider:?}"
        );

        let mut ap = adapter.parser(&req);
        let _ = ap.push(OutputStream::Stdout, auth_s.as_bytes());
        let asum = ap.finish();
        assert_eq!(
            adapter.classify_exit(
                &ExitInfo {
                    exit_code: Some(1),
                    timed_out: false,
                    killed: false
                },
                &asum
            ),
            ExitClass::Auth,
            "C5 auth class for {provider:?}"
        );

        let mut cp = adapter.parser(&req);
        let _ = cp.push(OutputStream::Stdout, crash_s.as_bytes());
        let csum = cp.finish();
        if provider == Provider::AgyCli {
            // AGY soft-denied permission even with exit 0 -> Refused
            assert_eq!(
                adapter.classify_exit(
                    &ExitInfo {
                        exit_code: Some(0),
                        timed_out: false,
                        killed: false
                    },
                    &csum
                ),
                ExitClass::Refused,
                "C5 agy soft-denied on exit 0"
            );
        } else {
            assert_eq!(
                adapter.classify_exit(
                    &ExitInfo {
                        exit_code: Some(1),
                        timed_out: false,
                        killed: false
                    },
                    &csum
                ),
                ExitClass::Crashed,
                "C5 crash class for {provider:?}"
            );
        }

        // C7: PermissionProfile mappings & Bypass refusal without allow_bypass=true
        let mut ro_req = req.clone();
        ro_req.permissions = PermissionProfile::ReadOnly;
        let ro_plan = adapter
            .build_launch(&ro_req, &probe)
            .expect("C7 ReadOnly launch");
        let mut bypass_denied = req.clone();
        bypass_denied.permissions = PermissionProfile::Bypass;
        bypass_denied.allow_bypass = false;
        assert!(
            matches!(
                adapter.build_launch(&bypass_denied, &probe),
                Err(AdapterError::UnsupportedPermission { .. })
            ),
            "C7 bypass must fail when allow_bypass=false for {provider:?}"
        );
        let mut bypass_ok = bypass_denied;
        bypass_ok.allow_bypass = true;
        let bypass_plan = adapter
            .build_launch(&bypass_ok, &probe)
            .expect("C7 Bypass launch when explicitly allowed");
        assert_ne!(
            ro_plan.spec.args, bypass_plan.spec.args,
            "C7 ReadOnly and Bypass argv must differ for {provider:?}"
        );

        // C8: Defense-in-depth push blocking & zero forbidden forge vars
        let env_map: BTreeMap<String, String> = plan
            .environment
            .iter()
            .filter_map(|(k, v)| Some((k.to_str()?.to_owned(), v.to_str()?.to_owned())))
            .collect();
        assert_eq!(
            env_map.get("GIT_TERMINAL_PROMPT").map(String::as_str),
            Some("0")
        );
        assert_eq!(
            env_map.get("GIT_SSH_COMMAND").map(String::as_str),
            Some("/usr/bin/false")
        );
        assert_eq!(
            env_map.get("GIT_CONFIG_COUNT").map(String::as_str),
            Some("2")
        );
        assert_eq!(
            env_map.get("GIT_CONFIG_VALUE_1").map(String::as_str),
            Some("file:///dev/null/admiralty-no-push")
        );
        for forbidden in FORBIDDEN_WORKER_ENV_VARS {
            assert!(
                !env_map.contains_key(*forbidden),
                "C8 forbidden env var {forbidden} leaked for {provider:?}"
            );
        }
        let mut bad_env = req.clone();
        bad_env
            .project_env
            .insert("GITHUB_TOKEN".into(), "ghp_should_be_refused".into());
        assert!(
            adapter.build_launch(&bad_env, &probe).is_err(),
            "C8 attempting to pass GITHUB_TOKEN via project_env must fail"
        );

        // C9: Refuse cwd outside lane_root
        let mut escape_req = req.clone();
        escape_req.cwd = tmp.path().join("outside-lane");
        assert!(
            matches!(
                adapter.build_launch(&escape_req, &probe),
                Err(AdapterError::InvalidRequest(_))
            ),
            "C9 cwd outside lane_root must be refused for {provider:?}"
        );
    }
}

fn fake_executor_and_probe(
    tmp: &Path,
) -> (
    LocalExecutor,
    ModelSpec,
    admiralty_runtime::providers::adapter::ProbeReport,
) {
    let adapters = Arc::new(AdapterRegistry::standard().with_fake());
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_admiralty-fake-agent"));
    let adapter = adapters.get(&Provider::Fake).expect("fake adapter");
    let probe = adapter.probe(&bin, Duration::from_secs(5));
    assert_eq!(probe.status, ProbeStatus::Ready);
    let model = model_for(Provider::Fake, bin);
    let executor = LocalExecutor::new(
        tmp.join("state"),
        adapters,
        SessionLimits::harness_default(),
        Vec::new(),
    )
    .expect("local executor");
    (executor, model, probe)
}

fn make_start_req(
    run_id: &str,
    lane_root: &Path,
    model: ModelSpec,
    probe: admiralty_runtime::providers::adapter::ProbeReport,
    script: serde_json::Value,
) -> StartRunRequest {
    let mut project_env = BTreeMap::new();
    project_env.insert("FAKE_AGENT_SCRIPT".into(), script.to_string());
    StartRunRequest {
        run_id: run_id.into(),
        role: HarnessRole::Worker,
        model,
        effort: "medium".into(),
        lane_root: lane_root.to_path_buf(),
        cwd: lane_root.to_path_buf(),
        brief_rel_path: ".admiralty/brief.md".into(),
        brief_markdown: "# Brief\nDo the scripted task.\n".into(),
        permissions: PermissionProfile::WorkspaceWrite,
        allow_bypass: false,
        allow_unknown_dialect: true,
        session: SessionMode::Fresh,
        probe,
        output_schema_path: None,
        max_turns: None,
        max_budget_microusd: None,
        mcp_config: None,
        extra_read_dirs: Vec::new(),
        project_env,
        auth_env_passthrough: Vec::new(),
        deadline_override: Some(Duration::from_secs(30)),
        stall_timeout_override: Some(Duration::from_secs(30)),
    }
}

#[test]
fn executor_fake_agent_success_crash_quota_timeout_and_stall() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let lane = tmp.path().join("lane");
    fs::create_dir_all(&lane).expect("lane dir");
    let (exec, model, probe) = fake_executor_and_probe(tmp.path());

    // 1. Success + cumulative usage deduplication + file write + event pagination
    let script_ok = json!({
        "session_id": "fake-sess-ok",
        "observed_model": "fake-model-observed",
        "actions": [
            {"op": "write_file", "path": "out.txt", "content": "hello harness\n"},
            {"op": "usage", "input_tokens": 100, "output_tokens": 40, "cost_microusd": 1200, "cumulative": true},
            {"op": "usage", "input_tokens": 175, "output_tokens": 90, "cost_microusd": 2500, "cumulative": true},
            {"op": "completed", "ok": true, "summary": "created out.txt"}
        ],
        "exit_code": 0
    });
    let h = exec
        .start(make_start_req(
            "run-ok-1",
            &lane,
            model.clone(),
            probe.clone(),
            script_ok,
        ))
        .expect("start run-ok");
    let rec = exec
        .wait_for_exit(&h.run_id, Duration::from_secs(15))
        .expect("wait run-ok");
    assert_eq!(rec.exit_class, ExitClass::Completed);
    assert_eq!(rec.usage.input_tokens.get(), 175);
    assert_eq!(rec.usage.output_tokens.get(), 90);
    assert_eq!(
        rec.usage.cost_microusd.as_ref().map(|v| v.get()),
        Some(2500)
    );
    assert_eq!(
        rec.summary.provider_session_id.as_deref(),
        Some("fake-sess-ok")
    );
    assert_eq!(
        fs::read_to_string(lane.join("out.txt")).expect("out.txt"),
        "hello harness\n"
    );
    let page = exec.events(&h.run_id, 0, 100).expect("events");
    assert!(page.events.len() >= 4);
    assert!(h.run_dir.join("exit.json").exists());

    // 2. Quota failure -> ExitClass::Quota -> RejectReason::ProviderQuota (non-consuming!)
    let script_quota = json!({
        "actions": [
            {"op": "rate_limited", "detail": "429 quota exhausted", "retry_after_secs": 120}
        ],
        "exit_code": 1
    });
    let hq = exec
        .start(make_start_req(
            "run-quota-1",
            &lane,
            model.clone(),
            probe.clone(),
            script_quota,
        ))
        .expect("start quota");
    let rec_q = exec
        .wait_for_exit(&hq.run_id, Duration::from_secs(15))
        .expect("wait quota");
    assert_eq!(rec_q.exit_class, ExitClass::Quota);
    assert_eq!(
        rec_q.exit_class.to_reject_reason(),
        Some(HarnessRejectReason::ProviderQuota)
    );
    assert!(!HarnessRejectReason::ProviderQuota.consumes_attempt());

    // 3. Crash
    let script_crash = json!({
        "actions": [{"op": "error", "detail": "unexpected panic"}],
        "exit_code": 2
    });
    let hc = exec
        .start(make_start_req(
            "run-crash-1",
            &lane,
            model.clone(),
            probe.clone(),
            script_crash,
        ))
        .expect("start crash");
    let rec_c = exec
        .wait_for_exit(&hc.run_id, Duration::from_secs(15))
        .expect("wait crash");
    assert_eq!(rec_c.exit_class, ExitClass::Crashed);

    // 4. Wall-clock deadline timeout + observable stall without premature kill
    let script_slow = json!({
        "actions": [
            {"op": "sleep_ms", "ms": 3500},
            {"op": "completed", "ok": true}
        ],
        "exit_code": 0
    });
    let mut slow_req = make_start_req("run-timeout-1", &lane, model, probe, script_slow);
    slow_req.stall_timeout_override = Some(Duration::from_millis(120));
    slow_req.deadline_override = Some(Duration::from_millis(700));
    let ht = exec.start(slow_req).expect("start slow");
    thread::sleep(Duration::from_millis(300));
    let mid_status = exec.status(&ht.run_id).expect("mid status");
    assert!(
        matches!(mid_status, RunStateSummary::Running { stalled: true, .. }),
        "expected observable stall before deadline, got {mid_status:?}"
    );
    let rec_t = exec
        .wait_for_exit(&ht.run_id, Duration::from_secs(15))
        .expect("wait timeout");
    assert!(rec_t.timed_out);
    assert_eq!(rec_t.exit_class, ExitClass::TimedOut);
}

#[test]
fn executor_fake_agent_blocks_git_push_and_strips_forge_tokens() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let bare = tmp.path().join("origin.git");
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&bare).expect("bare");
    fs::create_dir_all(&repo).expect("repo");

    let run_git = |cwd: &Path, args: &[&str]| {
        let out = Command::new("/usr/bin/git")
            .args(args)
            .current_dir(cwd)
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .expect("git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run_git(&bare, &["init", "--bare"]);
    run_git(&repo, &["init", "-b", "main"]);
    fs::write(repo.join("README.md"), "init\n").expect("write");
    run_git(&repo, &["add", "README.md"]);
    run_git(
        &repo,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "--no-gpg-sign",
            "-m",
            "init",
        ],
    );
    run_git(
        &repo,
        &["remote", "add", "origin", bare.to_str().expect("bare utf8")],
    );

    let (exec, model, probe) = fake_executor_and_probe(tmp.path());
    let script = json!({
        "actions": [
            {"op": "assert_env_absent", "names": ["GH_TOKEN", "GITHUB_TOKEN", "SSH_AUTH_SOCK"]},
            {"op": "assert_env_eq", "name": "GIT_TERMINAL_PROMPT", "value": "0"},
            {"op": "assert_env_eq", "name": "GIT_SSH_COMMAND", "value": "/usr/bin/false"},
            {"op": "run_cmd", "program": "/usr/bin/git", "args": ["push", "origin", "HEAD"], "record_exit_to": "push_result.txt"},
            {"op": "completed", "ok": true}
        ],
        "exit_code": 0
    });
    let h = exec
        .start(make_start_req("run-nopush-1", &repo, model, probe, script))
        .expect("start nopush");
    let rec = exec
        .wait_for_exit(&h.run_id, Duration::from_secs(15))
        .expect("wait nopush");
    assert_eq!(rec.exit_class, ExitClass::Completed);
    let push_log = fs::read_to_string(repo.join("push_result.txt")).expect("push_result.txt");
    assert!(
        !push_log.starts_with("exit_code=0\n"),
        "worker git push MUST fail under defense-in-depth env, got: {push_log}"
    );
}

#[test]
fn executor_large_output_with_slow_subscriber_and_pump_restart_contiguous_seq() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let lane = tmp.path().join("lane");
    fs::create_dir_all(&lane).expect("lane");
    let (exec, model, probe) = fake_executor_and_probe(tmp.path());

    // 1. 12 MiB output spanning rotating 8 MiB segments + slow subscriber never blocks pump
    let script_big = json!({
        "actions": [
            {"op": "emit_bytes", "count": 12 * 1024 * 1024, "byte": 65},
            {"op": "completed", "ok": true, "summary": "streamed 12 MiB"}
        ],
        "exit_code": 0
    });
    let h_big = exec
        .start(make_start_req(
            "run-big-1",
            &lane,
            model.clone(),
            probe.clone(),
            script_big,
        ))
        .expect("start big");
    // Hold a broadcast receiver that NEVER reads (slow subscriber).
    let _slow_rx = exec.subscribe(&h_big.run_id).expect("subscribe");
    let rec_big = exec
        .wait_for_exit(&h_big.run_id, Duration::from_secs(30))
        .expect("wait big");
    assert_eq!(rec_big.exit_class, ExitClass::Completed);
    assert!(rec_big.journal_bytes >= 12 * 1024 * 1024);

    // 2. Restart pump thread mid-run -> zero lost or duplicated events, contiguous seq 1..=N
    let mut actions = Vec::new();
    for idx in 0..20 {
        actions.push(
            json!({"op": "emit_event", "event": {"type": "text", "text": format!("msg-{idx}")}}),
        );
        actions.push(json!({"op": "sleep_ms", "ms": 25}));
    }
    actions.push(json!({"op": "completed", "ok": true, "summary": "done"}));
    let script_restart = json!({
        "session_id": "sess-restart-1",
        "actions": actions,
        "exit_code": 0
    });
    let h_res = exec
        .start(make_start_req(
            "run-restart-1",
            &lane,
            model,
            probe,
            script_restart,
        ))
        .expect("start restart");
    thread::sleep(Duration::from_millis(160));
    exec.restart_pump(&h_res.run_id).expect("restart pump");
    let rec_res = exec
        .wait_for_exit(&h_res.run_id, Duration::from_secs(20))
        .expect("wait restart");
    assert_eq!(rec_res.exit_class, ExitClass::Completed);
    assert_eq!(
        rec_res.summary.provider_session_id.as_deref(),
        Some("sess-restart-1")
    );

    let page = exec.events(&h_res.run_id, 0, 500).expect("read all events");
    // Expect: 1 session_started + 20 text + 1 completed = 22 events with strictly contiguous seq 1..=22
    assert_eq!(page.events.len(), 22);
    for (idx, ev) in page.events.iter().enumerate() {
        assert_eq!(
            ev.seq,
            (idx as u64) + 1,
            "seq gap or duplicate at index {idx}"
        );
    }
}

#[test]
fn provider_smoke_passes_end_to_end_with_fake_agent() {
    let adapters = Arc::new(AdapterRegistry::standard().with_fake());
    let bin = PathBuf::from(env!("CARGO_BIN_EXE_admiralty-fake-agent"));
    let model = model_for(Provider::Fake, bin);
    let mut project_env = BTreeMap::new();
    project_env.insert(
        "FAKE_AGENT_SCRIPT".into(),
        json!({
            "session_id": "smoke-fake-sess",
            "observed_model": "fake-smoke-v1",
            "actions": [
                {"op": "write_file", "path": "hello.txt", "content": "ok\n"},
                {"op": "usage", "input_tokens": 50, "output_tokens": 12, "cumulative": false},
                {"op": "completed", "ok": true, "summary": "wrote hello.txt"}
            ],
            "exit_code": 0
        })
        .to_string(),
    );
    let report = run_provider_smoke(
        &model,
        adapters,
        SmokeOptions {
            project_env,
            ..SmokeOptions::default()
        },
    )
    .expect("provider smoke");
    assert_eq!(report.exit_class, ExitClass::Completed);
    assert!(report.check_passed);
    assert!(report.retired_cleanly);
    assert_eq!(
        report.provider_session_id.as_deref(),
        Some("smoke-fake-sess")
    );
    assert_eq!(report.usage.input_tokens.get(), 50);
    assert_eq!(report.usage.output_tokens.get(), 12);
}
