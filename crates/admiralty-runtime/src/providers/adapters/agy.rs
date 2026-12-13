//! Probe-based Antigravity (`agy`) CLI adapter (`agy -p <bootstrap> --output-format stream-json ...`).
//!
//! Handles AGY-specific quirks:
//! - Sets `AGY_CLI_DISABLE_AUTO_UPDATE=true` so versions do not drift mid-run.
//! - Avoids `--input-format stream-json`.
//! - Deduplicates cumulative token snapshots across `step_update` and `result`.
//! - Inspects the result payload for soft-denied permissions even when exit code is 0.

use crate::{
    models::Provider,
    providers::adapter::{
        AdapterError, AgentLaunchRequest, EventParser, LaunchPlan, LineFramer, ParserSummary,
        PermissionProfile, ProbeCapabilities, ProbeReport, ProbeRunner, ProbeStatus,
        ProviderAdapter, SessionMode, UsageTracker, bootstrap_prompt, extract_first_nonempty_line,
        finalize_launch_plan, help_contains_any, raw_event, text_indicates_auth,
        text_indicates_permission_denied, text_indicates_quota, truncate_chars,
        validate_launch_request,
    },
    session::OutputStream,
};
use admiralty_core::{
    harness::{HarnessAgentEventPayload, HarnessRejectReason, HarnessUsageTotals},
    interfaces::DecimalU64,
};
use serde_json::Value;
use std::{collections::BTreeSet, path::Path, time::Duration};

/// Session-only (`--settings`, never persisted) allowlist for read-only agy runs.
const AGY_READ_ONLY_SETTINGS: &str = r#"{"permissions":{"allow":["command(ls)","command(find)","command(cat)","command(head)","command(tail)","command(wc)","command(grep)","command(rg)","command(tree)","command(stat)","command(file)","command(pwd)","command(which)","command(git status)","command(git log)","command(git show)","command(git diff)","command(git ls-files)","command(git grep)","command(git rev-parse)","command(admiralty --help)","command(admiralty contracts)","command(admiralty order --help)","command(admiralty check)","command(echo)","command(jq)","command(sed -n)","command(python3 -m json.tool)","command(mkdir -p .admiralty/out)"]}}"#;

#[derive(Clone, Copy, Debug, Default)]
pub struct AgyAdapter;

impl ProviderAdapter for AgyAdapter {
    fn provider(&self) -> Provider {
        Provider::AgyCli
    }

    fn default_program(&self) -> &'static str {
        "agy"
    }

    fn probe_with(
        &self,
        program: &Path,
        timeout: Duration,
        runner: &dyn ProbeRunner,
    ) -> ProbeReport {
        let ver = match runner.run_probe(program, &["--version"], timeout) {
            Ok(out) => out,
            Err(err) => {
                return ProbeReport::unavailable(
                    Provider::AgyCli,
                    program.to_path_buf(),
                    format!("failed to execute --version: {err}"),
                );
            }
        };
        if ver.exit_code != Some(0) {
            return ProbeReport::unavailable(
                Provider::AgyCli,
                program.to_path_buf(),
                format!("--version exited with {:?}", ver.exit_code),
            );
        }
        let observed_version = extract_first_nonempty_line(&ver.stdout, &ver.stderr);

        let help = match runner.run_probe(program, &["--help"], timeout) {
            Ok(out) => out,
            Err(err) => {
                return ProbeReport::unavailable(
                    Provider::AgyCli,
                    program.to_path_buf(),
                    format!("failed to execute --help: {err}"),
                );
            }
        };
        if help.exit_code != Some(0) {
            return ProbeReport::unavailable(
                Provider::AgyCli,
                program.to_path_buf(),
                format!("--help exited with {:?}", help.exit_code),
            );
        }
        let combined_help = format!("{}\n{}", help.stdout, help.stderr);

        let mut flags = BTreeSet::new();
        for (canonical, aliases) in [
            ("--print", &["--print", "-p"][..]),
            ("--output-format", &["--output-format"][..]),
            ("--model", &["--model"][..]),
            ("--effort", &["--effort"][..]),
            ("--mode", &["--mode"][..]),
            (
                "--dangerously-skip-permissions",
                &["--dangerously-skip-permissions"][..],
            ),
            ("--add-dir", &["--add-dir"][..]),
            ("--json-schema", &["--json-schema"][..]),
            ("--conversation", &["--conversation", "--resume", "-r"][..]),
            ("--print-timeout", &["--print-timeout"][..]),
            ("--settings", &["--settings"][..]),
        ] {
            if help_contains_any(&combined_help, aliases) {
                flags.insert(canonical.to_owned());
            }
        }

        let has_core = flags.contains("--print")
            && flags.contains("--output-format")
            && flags.contains("--model")
            && flags.contains("--effort");
        if !has_core {
            return ProbeReport::unavailable(
                Provider::AgyCli,
                program.to_path_buf(),
                "agy --help missing required flags (-p/--print, --output-format, --model, --effort)",
            );
        }

        let mut supported_permissions = BTreeSet::new();
        supported_permissions.insert(PermissionProfile::ReadOnly);
        if flags.contains("--mode") {
            supported_permissions.insert(PermissionProfile::WorkspaceWrite);
        }
        if flags.contains("--dangerously-skip-permissions") {
            supported_permissions.insert(PermissionProfile::Bypass);
        }

        let known_dialect = observed_version
            .as_deref()
            .is_some_and(|v| v.starts_with("1.") || v.to_ascii_lowercase().contains("agy"));
        let status = if known_dialect {
            ProbeStatus::Ready
        } else {
            ProbeStatus::UnknownDialect
        };

        let mut notes = Vec::new();
        if status == ProbeStatus::UnknownDialect {
            notes.push("unrecognized agy version string; probed flags look compatible".into());
        }

        ProbeReport {
            provider: Provider::AgyCli,
            program: program.to_path_buf(),
            status,
            observed_version,
            capabilities: ProbeCapabilities {
                stream_json: flags.contains("--output-format"),
                supports_resume: flags.contains("--conversation"),
                supports_output_schema: flags.contains("--json-schema"),
                supports_budget_cap: false,
                supports_turn_cap: false,
                supports_mcp_config: false,
                supported_permissions,
                detected_flags: flags,
            },
            notes,
        }
    }

    fn build_launch(
        &self,
        req: &AgentLaunchRequest,
        probe: &ProbeReport,
    ) -> Result<LaunchPlan, AdapterError> {
        validate_launch_request(req, probe, Provider::AgyCli)?;

        let prompt = bootstrap_prompt(&req.brief_rel_path);
        let mut args = vec![
            "-p".to_owned(),
            prompt,
            "--output-format".to_owned(),
            "stream-json".to_owned(),
            "--model".to_owned(),
            req.model.provider_model.clone(),
            "--effort".to_owned(),
            req.effort.clone(),
        ];

        match req.permissions {
            PermissionProfile::ReadOnly => {
                // `agy --mode plan` never writes files headlessly (it drafts its own
                // implementation_plan.md and asks for approval), so a read-only planner
                // could never produce `.admiralty/out/plan.json`. Switch to `accept-edits`
                // ONLY when the probed binary also supports `--settings` so the session-only
                // inspection allowlist is enforced; otherwise stay fail-closed in `plan`.
                if probe.has_flag("--mode") {
                    args.push("--mode".to_owned());
                    if probe.has_flag("--settings") {
                        args.push("accept-edits".to_owned());
                        args.push("--settings".to_owned());
                        args.push(AGY_READ_ONLY_SETTINGS.to_owned());
                    } else {
                        args.push("plan".to_owned());
                    }
                }
            }
            PermissionProfile::WorkspaceWrite => {
                args.push("--mode".to_owned());
                args.push("accept-edits".to_owned());
            }
            PermissionProfile::Bypass => {
                args.push("--dangerously-skip-permissions".to_owned());
            }
        }

        if probe.has_flag("--add-dir") {
            for dir in &req.extra_read_dirs {
                args.push("--add-dir".to_owned());
                args.push(dir.to_string_lossy().into_owned());
            }
        }
        if let Some(schema) = &req.output_schema_path
            && probe.has_flag("--json-schema")
        {
            args.push("--json-schema".to_owned());
            args.push(schema.to_string_lossy().into_owned());
        }
        if let SessionMode::Resume(session_id) = &req.session {
            args.push("--conversation".to_owned());
            args.push(session_id.clone());
        }

        finalize_launch_plan(
            req,
            probe.program.clone(),
            args,
            &[("AGY_CLI_DISABLE_AUTO_UPDATE", "true")],
            None,
            true,
        )
    }

    fn parser(&self, _req: &AgentLaunchRequest) -> Box<dyn EventParser> {
        Box::new(AgyEventParser::default())
    }
}

#[derive(Default)]
struct AgyEventParser {
    framer: LineFramer,
    usage: UsageTracker,
    summary: ParserSummary,
}

impl AgyEventParser {
    fn parse_line(
        &mut self,
        stream: OutputStream,
        text: &str,
        truncated: bool,
    ) -> Vec<HarnessAgentEventPayload> {
        if truncated || stream == OutputStream::Stderr {
            self.inspect_error_text(text);
            self.summary.raw_events += 1;
            self.summary.total_events += 1;
            return vec![raw_event(stream, text)];
        }
        let Ok(value) = serde_json::from_str::<Value>(text) else {
            self.inspect_error_text(text);
            self.summary.raw_events += 1;
            self.summary.total_events += 1;
            return vec![raw_event(stream, text)];
        };
        let Some(kind) = value.get("type").and_then(Value::as_str) else {
            self.summary.raw_events += 1;
            self.summary.total_events += 1;
            return vec![raw_event(stream, text)];
        };

        let mut out = Vec::new();
        match kind {
            "init" | "session_started" => {
                let sid = value
                    .get("conversation_id")
                    .or_else(|| value.get("session_id"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let model = value
                    .get("model")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                if !sid.is_empty() {
                    self.summary.provider_session_id = Some(sid.clone());
                }
                if let Some(m) = &model {
                    self.summary.observed_model = Some(m.clone());
                }
                out.push(HarnessAgentEventPayload::SessionStarted {
                    provider_session_id: sid,
                    observed_model: model,
                });
            }
            "step_update" => {
                if let Some(u) = value.get("usage") {
                    let sample = extract_agy_usage(u);
                    // AGY emits cumulative token snapshots on step_update; deduplicate monotonically.
                    let delta = self.usage.record(&sample, true);
                    self.summary.usage = self.usage.totals();
                    out.push(HarnessAgentEventPayload::UsageObserved {
                        usage: delta,
                        cumulative: true,
                    });
                }
                if let Some(t) = value.get("text").and_then(Value::as_str)
                    && !t.is_empty()
                {
                    self.summary.final_text = Some(truncate_chars(t, 4096));
                    out.push(HarnessAgentEventPayload::TextDelta {
                        text: truncate_chars(t, 4096),
                    });
                }
                if let Some(r) = value.get("thinking").and_then(Value::as_str)
                    && !r.is_empty()
                {
                    out.push(HarnessAgentEventPayload::ReasoningDelta {
                        summary: truncate_chars(r, 2048),
                    });
                }
                if let Some(tool) = value.get("tool_name").and_then(Value::as_str) {
                    let call_id = value
                        .get("call_id")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    if value.get("status").and_then(Value::as_str) == Some("denied") {
                        self.summary.saw_permission_denied = true;
                        out.push(HarnessAgentEventPayload::ApprovalRequested {
                            description: format!("agy tool soft-denied: {tool}"),
                        });
                    } else if let Some(ok) = value.get("ok").and_then(Value::as_bool) {
                        out.push(HarnessAgentEventPayload::ToolFinished {
                            tool_name: truncate_chars(tool, 256),
                            call_id,
                            ok,
                        });
                    } else {
                        out.push(HarnessAgentEventPayload::ToolStarted {
                            tool_name: truncate_chars(tool, 256),
                            call_id,
                        });
                    }
                }
                if out.is_empty() {
                    self.summary.raw_events += 1;
                    out.push(raw_event(stream, text));
                }
            }
            "permission_denied" => {
                let detail = value
                    .get("detail")
                    .or_else(|| value.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("agy permission denied")
                    .to_owned();
                self.summary.saw_permission_denied = true;
                self.summary.last_error = Some(truncate_chars(&detail, 1024));
                out.push(HarnessAgentEventPayload::ApprovalRequested {
                    description: truncate_chars(&detail, 1024),
                });
            }
            "result" => {
                if let Some(sid) = value
                    .get("conversation_id")
                    .or_else(|| value.get("session_id"))
                    .and_then(Value::as_str)
                    && !sid.is_empty()
                {
                    self.summary.provider_session_id = Some(sid.to_owned());
                }
                if let Some(u) = value.get("usage") {
                    let sample = extract_agy_usage(u);
                    let delta = self.usage.record(&sample, true);
                    self.summary.usage = self.usage.totals();
                    out.push(HarnessAgentEventPayload::UsageObserved {
                        usage: delta,
                        cumulative: true,
                    });
                }
                let denied = value
                    .get("permission_denied")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                    || value.get("status").and_then(Value::as_str) == Some("denied");
                let is_error = value
                    .get("is_error")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                    || value.get("ok").and_then(Value::as_bool) == Some(false);
                let result_text = value
                    .get("result")
                    .or_else(|| value.get("response"))
                    .or_else(|| value.get("error"))
                    .and_then(Value::as_str)
                    .map(|s| truncate_chars(s, 4096));
                if let Some(t) = &result_text {
                    self.summary.final_text = Some(t.clone());
                }
                if denied {
                    self.summary.saw_permission_denied = true;
                    let detail = result_text.unwrap_or_else(|| "agy soft-denied permission".into());
                    self.summary.last_error = Some(truncate_chars(&detail, 1024));
                    out.push(HarnessAgentEventPayload::Failed {
                        reason: HarnessRejectReason::Infra,
                        detail: truncate_chars(&detail, 1024),
                    });
                } else if is_error {
                    let detail = result_text.unwrap_or_else(|| "agy result error".into());
                    self.inspect_error_text(&detail);
                    self.summary.saw_completed_fail = true;
                    self.summary.last_error = Some(truncate_chars(&detail, 1024));
                    let reason = if text_indicates_quota(&detail) {
                        HarnessRejectReason::ProviderQuota
                    } else if text_indicates_auth(&detail) {
                        HarnessRejectReason::ProviderAuth
                    } else {
                        HarnessRejectReason::ProviderCrash
                    };
                    out.push(HarnessAgentEventPayload::Failed {
                        reason,
                        detail: truncate_chars(&detail, 1024),
                    });
                } else {
                    self.summary.saw_completed_ok = true;
                    out.push(HarnessAgentEventPayload::Completed {
                        ok: true,
                        summary: result_text,
                    });
                }
            }
            "error" => {
                let detail = value
                    .get("message")
                    .or_else(|| value.get("error"))
                    .and_then(Value::as_str)
                    .unwrap_or("agy error")
                    .to_owned();
                self.inspect_error_text(&detail);
                self.summary.saw_completed_fail = true;
                self.summary.last_error = Some(truncate_chars(&detail, 1024));
                let reason = if text_indicates_quota(&detail) {
                    HarnessRejectReason::ProviderQuota
                } else if text_indicates_auth(&detail) {
                    HarnessRejectReason::ProviderAuth
                } else {
                    HarnessRejectReason::ProviderCrash
                };
                out.push(HarnessAgentEventPayload::Failed {
                    reason,
                    detail: truncate_chars(&detail, 1024),
                });
            }
            _ => {
                self.summary.raw_events += 1;
                out.push(raw_event(stream, text));
            }
        }
        self.summary.total_events += out.len() as u64;
        out
    }

    fn inspect_error_text(&mut self, text: &str) {
        if text_indicates_quota(text) {
            self.summary.saw_quota_or_rate_limit = true;
        }
        if text_indicates_auth(text) {
            self.summary.saw_auth_error = true;
        }
        if text_indicates_permission_denied(text) {
            self.summary.saw_permission_denied = true;
        }
    }
}

fn extract_agy_usage(u: &Value) -> HarnessUsageTotals {
    HarnessUsageTotals {
        input_tokens: DecimalU64::new(u.get("input_tokens").and_then(Value::as_u64).unwrap_or(0)),
        cached_input_tokens: DecimalU64::new(
            u.get("cache_read_tokens")
                .or_else(|| u.get("cached_input_tokens"))
                .and_then(Value::as_u64)
                .unwrap_or(0),
        ),
        output_tokens: DecimalU64::new(u.get("output_tokens").and_then(Value::as_u64).unwrap_or(0)),
        reasoning_output_tokens: DecimalU64::new(
            u.get("thinking_tokens")
                .or_else(|| u.get("reasoning_output_tokens"))
                .and_then(Value::as_u64)
                .unwrap_or(0),
        ),
        cost_microusd: None,
        cost_known: false,
    }
}

impl EventParser for AgyEventParser {
    fn push(&mut self, stream: OutputStream, bytes: &[u8]) -> Vec<HarnessAgentEventPayload> {
        let lines = self.framer.push(stream, bytes);
        let mut events = Vec::new();
        for line in lines {
            events.extend(self.parse_line(line.stream, &line.text, line.truncated));
        }
        events
    }

    fn finish(mut self: Box<Self>) -> ParserSummary {
        for line in self.framer.flush() {
            let _ = self.parse_line(line.stream, &line.text, line.truncated);
        }
        self.summary.usage = self.usage.totals();
        self.summary
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::ModelSpec;
    use admiralty_core::harness::HarnessRole;
    use std::{collections::BTreeMap, path::PathBuf};

    fn test_request(tmp: &Path, permissions: PermissionProfile) -> AgentLaunchRequest {
        let lane_root = tmp.join("lane");
        let spool_dir = tmp.join("spool");
        let gh_dir = tmp.join("gh");
        std::fs::create_dir_all(&lane_root).expect("lane");
        std::fs::create_dir_all(&spool_dir).expect("spool");
        std::fs::create_dir_all(&gh_dir).expect("gh");
        AgentLaunchRequest {
            run_id: "plan-test-a1".into(),
            role: HarnessRole::Planner,
            model: ModelSpec {
                id: "agy-test".into(),
                label: "AGY Test".into(),
                provider: Provider::AgyCli,
                provider_model: "agy-model".into(),
                tier: 1,
                enabled: true,
                node_id: None,
                endpoint: None,
                credential_file_ref: None,
                max_concurrency: 1,
                capabilities: BTreeSet::new(),
                task_max_attempts: 2,
                escalate_to: None,
                roles: BTreeSet::new(),
                pool: None,
                effort: Some("high".into()),
                efforts: vec!["high".into()],
                program: None,
                fallback_profiles: Vec::new(),
            },
            effort: "high".into(),
            lane_root: lane_root.clone(),
            cwd: lane_root,
            spool_dir,
            brief_rel_path: ".admiralty/brief.md".into(),
            permissions,
            allow_bypass: false,
            allow_unknown_dialect: false,
            session: SessionMode::Fresh,
            output_schema_path: None,
            max_turns: None,
            max_budget_microusd: None,
            mcp_config: None,
            extra_read_dirs: Vec::new(),
            project_env: BTreeMap::new(),
            auth_env_passthrough: Vec::new(),
            gh_empty_config_dir: gh_dir,
        }
    }

    fn test_probe(program: PathBuf, has_settings: bool) -> ProbeReport {
        let mut flags: BTreeSet<String> =
            ["-p", "--output-format", "--model", "--effort", "--mode"]
                .into_iter()
                .map(str::to_owned)
                .collect();
        if has_settings {
            flags.insert("--settings".to_owned());
        }
        ProbeReport {
            provider: Provider::AgyCli,
            program,
            status: ProbeStatus::Ready,
            observed_version: Some("1.0.0".into()),
            capabilities: ProbeCapabilities {
                stream_json: true,
                supports_resume: false,
                supports_output_schema: false,
                supports_budget_cap: false,
                supports_turn_cap: false,
                supports_mcp_config: false,
                supported_permissions: [PermissionProfile::ReadOnly].into_iter().collect(),
                detected_flags: flags,
            },
            notes: Vec::new(),
        }
    }

    #[test]
    fn agy_read_only_uses_accept_edits_only_when_settings_supported() {
        let tmp = tempfile::tempdir().expect("tmp");
        let prog = tmp.path().join("agy");
        std::fs::write(&prog, "#!/bin/sh\n").expect("prog");
        let req = test_request(tmp.path(), PermissionProfile::ReadOnly);
        let probe = test_probe(prog, true);

        let plan = AgyAdapter
            .build_launch(&req, &probe)
            .expect("launch with settings");
        let args = &plan.spec.args;
        assert!(args.windows(2).any(|w| w == ["--mode", "accept-edits"]));
        assert!(
            args.windows(2)
                .any(|w| w == ["--settings", AGY_READ_ONLY_SETTINGS])
        );
    }

    #[test]
    fn agy_read_only_fails_closed_to_plan_without_settings_flag() {
        let tmp = tempfile::tempdir().expect("tmp");
        let prog = tmp.path().join("agy");
        std::fs::write(&prog, "#!/bin/sh\n").expect("prog");
        let req = test_request(tmp.path(), PermissionProfile::ReadOnly);
        let probe = test_probe(prog, false);

        let plan = AgyAdapter
            .build_launch(&req, &probe)
            .expect("launch without settings");
        let args = &plan.spec.args;
        assert!(args.windows(2).any(|w| w == ["--mode", "plan"]));
        assert!(
            !args.iter().any(|a| a == "accept-edits"),
            "ReadOnly must never escalate to accept-edits without --settings: {args:?}"
        );
        assert!(!args.iter().any(|a| a == "--settings"));
    }
}
