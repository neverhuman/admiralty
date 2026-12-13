//! Probe-based Claude Code CLI adapter (`claude -p --output-format stream-json --verbose ...`).

use crate::{
    models::Provider,
    providers::adapter::{
        AdapterError, AgentLaunchRequest, EventParser, LaunchPlan, LineFramer, ParserSummary,
        PermissionProfile, ProbeCapabilities, ProbeReport, ProbeRunner, ProbeStatus,
        ProviderAdapter, SessionMode, UsageTracker, bootstrap_prompt, extract_first_nonempty_line,
        finalize_launch_plan, help_contains_any, raw_event, text_indicates_auth,
        text_indicates_permission_denied, text_indicates_quota, truncate_chars, usd_to_microusd,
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

#[derive(Clone, Copy, Debug, Default)]
pub struct ClaudeAdapter;

impl ProviderAdapter for ClaudeAdapter {
    fn provider(&self) -> Provider {
        Provider::ClaudeCli
    }

    fn default_program(&self) -> &'static str {
        "claude"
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
                    Provider::ClaudeCli,
                    program.to_path_buf(),
                    format!("failed to execute --version: {err}"),
                );
            }
        };
        if ver.exit_code != Some(0) {
            return ProbeReport::unavailable(
                Provider::ClaudeCli,
                program.to_path_buf(),
                format!("--version exited with {:?}", ver.exit_code),
            );
        }
        let observed_version = extract_first_nonempty_line(&ver.stdout, &ver.stderr);

        let help = match runner.run_probe(program, &["--help"], timeout) {
            Ok(out) => out,
            Err(err) => {
                return ProbeReport::unavailable(
                    Provider::ClaudeCli,
                    program.to_path_buf(),
                    format!("failed to execute --help: {err}"),
                );
            }
        };
        if help.exit_code != Some(0) {
            return ProbeReport::unavailable(
                Provider::ClaudeCli,
                program.to_path_buf(),
                format!("--help exited with {:?}", help.exit_code),
            );
        }
        let combined_help = format!("{}\n{}", help.stdout, help.stderr);

        let mut flags = BTreeSet::new();
        for (canonical, aliases) in [
            ("--print", &["--print", "-p"][..]),
            ("--output-format", &["--output-format"][..]),
            ("--verbose", &["--verbose"][..]),
            ("--permission-mode", &["--permission-mode"][..]),
            ("--permission-prompts", &["--permission-prompts"][..]),
            ("--model", &["--model"][..]),
            ("--effort", &["--effort"][..]),
            ("--max-budget-usd", &["--max-budget-usd"][..]),
            ("--max-turns", &["--max-turns"][..]),
            ("--mcp-config", &["--mcp-config"][..]),
            ("--strict-mcp-config", &["--strict-mcp-config"][..]),
            ("--resume", &["--resume", "-r"][..]),
            ("--json-schema", &["--json-schema"][..]),
            ("--add-dir", &["--add-dir"][..]),
        ] {
            if help_contains_any(&combined_help, aliases) {
                flags.insert(canonical.to_owned());
            }
        }

        let has_core = flags.contains("--print")
            && flags.contains("--output-format")
            && flags.contains("--model")
            && flags.contains("--permission-mode");
        if !has_core {
            return ProbeReport::unavailable(
                Provider::ClaudeCli,
                program.to_path_buf(),
                "claude --help missing required flags (-p/--print, --output-format, --model, --permission-mode)",
            );
        }

        let mut supported_permissions = BTreeSet::new();
        supported_permissions.insert(PermissionProfile::ReadOnly);
        supported_permissions.insert(PermissionProfile::WorkspaceWrite);
        supported_permissions.insert(PermissionProfile::Bypass);

        let known_dialect = observed_version
            .as_deref()
            .is_some_and(|v| v.to_ascii_lowercase().contains("claude") || v.starts_with("2."));
        let status = if known_dialect {
            ProbeStatus::Ready
        } else {
            ProbeStatus::UnknownDialect
        };

        let mut notes = Vec::new();
        if status == ProbeStatus::UnknownDialect {
            notes.push("unrecognized claude version string; probed flags look compatible".into());
        }

        ProbeReport {
            provider: Provider::ClaudeCli,
            program: program.to_path_buf(),
            status,
            observed_version,
            capabilities: ProbeCapabilities {
                stream_json: flags.contains("--output-format"),
                supports_resume: flags.contains("--resume"),
                supports_output_schema: flags.contains("--json-schema"),
                supports_budget_cap: flags.contains("--max-budget-usd"),
                supports_turn_cap: flags.contains("--max-turns"),
                supports_mcp_config: flags.contains("--mcp-config"),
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
        validate_launch_request(req, probe, Provider::ClaudeCli)?;

        // Never pass `--tools ""` or `--restricted` for worker/planner runs.
        let mut args = vec![
            "-p".to_owned(),
            "--output-format".to_owned(),
            "stream-json".to_owned(),
        ];
        if probe.has_flag("--verbose") {
            args.push("--verbose".to_owned());
        }
        args.push("--permission-mode".to_owned());
        args.push(
            match req.permissions {
                PermissionProfile::ReadOnly => "plan",
                PermissionProfile::WorkspaceWrite => "acceptEdits",
                PermissionProfile::Bypass => "bypassPermissions",
            }
            .to_owned(),
        );
        if probe.has_flag("--permission-prompts") {
            args.push("--permission-prompts".to_owned());
            args.push("none".to_owned());
        }
        args.push("--model".to_owned());
        args.push(req.model.provider_model.clone());
        if probe.has_flag("--effort") {
            args.push("--effort".to_owned());
            args.push(req.effort.clone());
        } else {
            return Err(AdapterError::MissingFlag("--effort".into()));
        }

        if let Some(budget_microusd) = req.max_budget_microusd {
            if !probe.has_flag("--max-budget-usd") || budget_microusd == 0 {
                return Err(AdapterError::MissingFlag("--max-budget-usd".into()));
            }
            args.push("--max-budget-usd".to_owned());
            args.push(format!(
                "{}.{:06}",
                budget_microusd / 1_000_000,
                budget_microusd % 1_000_000
            ));
        }
        if let Some(max_turns) = req.max_turns
            && probe.has_flag("--max-turns")
        {
            args.push("--max-turns".to_owned());
            args.push(max_turns.to_string());
        }
        if let Some(mcp) = &req.mcp_config
            && probe.has_flag("--mcp-config")
        {
            args.push("--mcp-config".to_owned());
            args.push(mcp.to_string_lossy().into_owned());
            if probe.has_flag("--strict-mcp-config") {
                args.push("--strict-mcp-config".to_owned());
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
            args.push("--resume".to_owned());
            args.push(session_id.clone());
        }

        args.push(bootstrap_prompt(&req.brief_rel_path));

        finalize_launch_plan(req, probe.program.clone(), args, &[], None, true)
    }

    fn parser(&self, _req: &AgentLaunchRequest) -> Box<dyn EventParser> {
        Box::new(ClaudeEventParser::default())
    }
}

#[derive(Default)]
struct ClaudeEventParser {
    framer: LineFramer,
    usage: UsageTracker,
    summary: ParserSummary,
}

impl ClaudeEventParser {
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
            "system" => {
                let subtype = value.get("subtype").and_then(Value::as_str).unwrap_or("");
                match subtype {
                    "init" => {
                        let sid = value
                            .get("session_id")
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
                    "api_retry" => {
                        let retry_after_secs = value
                            .get("retry_delay_ms")
                            .and_then(Value::as_u64)
                            .map(|ms| ms.div_ceil(1000))
                            .and_then(|s| u32::try_from(s).ok());
                        let detail = value
                            .get("error")
                            .and_then(Value::as_str)
                            .unwrap_or("claude api_retry")
                            .to_owned();
                        if text_indicates_quota(&detail)
                            || value.get("status").and_then(Value::as_u64) == Some(429)
                        {
                            self.summary.saw_quota_or_rate_limit = true;
                        }
                        out.push(HarnessAgentEventPayload::RateLimited {
                            retry_after_secs,
                            detail: truncate_chars(&detail, 1024),
                        });
                    }
                    _ => {
                        self.summary.raw_events += 1;
                        out.push(raw_event(stream, text));
                    }
                }
            }
            "assistant" => {
                if let Some(msg) = value.get("message") {
                    if let Some(model) = msg.get("model").and_then(Value::as_str) {
                        self.summary.observed_model = Some(model.to_owned());
                    }
                    if let Some(items) = msg.get("content").and_then(Value::as_array) {
                        for item in items {
                            match item.get("type").and_then(Value::as_str).unwrap_or("") {
                                "text" => {
                                    if let Some(t) = item.get("text").and_then(Value::as_str) {
                                        self.summary.final_text = Some(truncate_chars(t, 4096));
                                        out.push(HarnessAgentEventPayload::TextDelta {
                                            text: truncate_chars(t, 4096),
                                        });
                                    }
                                }
                                "thinking" => {
                                    if let Some(t) = item.get("thinking").and_then(Value::as_str) {
                                        out.push(HarnessAgentEventPayload::ReasoningDelta {
                                            summary: truncate_chars(t, 2048),
                                        });
                                    }
                                }
                                "tool_use" => {
                                    let name = item
                                        .get("name")
                                        .and_then(Value::as_str)
                                        .unwrap_or("tool")
                                        .to_owned();
                                    let call_id =
                                        item.get("id").and_then(Value::as_str).map(str::to_owned);
                                    out.push(HarnessAgentEventPayload::ToolStarted {
                                        tool_name: truncate_chars(&name, 256),
                                        call_id,
                                    });
                                }
                                _ => {}
                            }
                        }
                    }
                }
                if out.is_empty() {
                    self.summary.raw_events += 1;
                    out.push(raw_event(stream, text));
                }
            }
            "user" => {
                if let Some(items) = value
                    .get("message")
                    .and_then(|m| m.get("content"))
                    .and_then(Value::as_array)
                {
                    for item in items {
                        if item.get("type").and_then(Value::as_str) == Some("tool_result") {
                            let call_id = item
                                .get("tool_use_id")
                                .and_then(Value::as_str)
                                .map(str::to_owned);
                            let is_error = item
                                .get("is_error")
                                .and_then(Value::as_bool)
                                .unwrap_or(false);
                            out.push(HarnessAgentEventPayload::ToolFinished {
                                tool_name: "tool_result".into(),
                                call_id,
                                ok: !is_error,
                            });
                        }
                    }
                }
                if out.is_empty() {
                    self.summary.raw_events += 1;
                    out.push(raw_event(stream, text));
                }
            }
            "result" => {
                if let Some(sid) = value.get("session_id").and_then(Value::as_str)
                    && !sid.is_empty()
                {
                    self.summary.provider_session_id = Some(sid.to_owned());
                }
                let cost_microusd = value
                    .get("total_cost_usd")
                    .and_then(Value::as_f64)
                    .and_then(usd_to_microusd);
                if value.get("usage").is_some() || cost_microusd.is_some() {
                    let u = value.get("usage");
                    let cost_known = cost_microusd.is_some();
                    let sample = HarnessUsageTotals {
                        input_tokens: DecimalU64::new(
                            u.and_then(|obj| obj.get("input_tokens"))
                                .and_then(Value::as_u64)
                                .unwrap_or(0),
                        ),
                        cached_input_tokens: DecimalU64::new(
                            u.and_then(|obj| {
                                obj.get("cache_read_input_tokens")
                                    .or_else(|| obj.get("cached_input_tokens"))
                            })
                            .and_then(Value::as_u64)
                            .unwrap_or(0),
                        ),
                        output_tokens: DecimalU64::new(
                            u.and_then(|obj| obj.get("output_tokens"))
                                .and_then(Value::as_u64)
                                .unwrap_or(0),
                        ),
                        reasoning_output_tokens: DecimalU64::new(
                            u.and_then(|obj| obj.get("reasoning_output_tokens"))
                                .and_then(Value::as_u64)
                                .unwrap_or(0),
                        ),
                        cost_microusd,
                        cost_known,
                    };
                    // Claude `result` usage is cumulative for the run.
                    let delta = self.usage.record(&sample, true);
                    self.summary.usage = self.usage.totals();
                    out.push(HarnessAgentEventPayload::UsageObserved {
                        usage: delta,
                        cumulative: true,
                    });
                }

                let is_error = value
                    .get("is_error")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let result_text = value
                    .get("result")
                    .and_then(Value::as_str)
                    .map(|s| truncate_chars(s, 4096));
                if let Some(t) = &result_text {
                    self.summary.final_text = Some(t.clone());
                }
                if is_error {
                    let detail = result_text.unwrap_or_else(|| "claude result error".into());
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

impl EventParser for ClaudeEventParser {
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
    use std::{collections::BTreeMap, path::PathBuf};

    fn test_probe(with_budget_flag: bool) -> ProbeReport {
        let mut flags = BTreeSet::from([
            "-p".to_owned(),
            "--output-format".to_owned(),
            "--permission-mode".to_owned(),
            "--model".to_owned(),
            "--effort".to_owned(),
        ]);
        if with_budget_flag {
            flags.insert("--max-budget-usd".to_owned());
        }
        ProbeReport {
            provider: Provider::ClaudeCli,
            program: PathBuf::from("/usr/bin/claude"),
            status: ProbeStatus::Ready,
            observed_version: Some("2.1.316 (Claude Code)".into()),
            capabilities: ProbeCapabilities {
                stream_json: true,
                supports_resume: true,
                supports_output_schema: true,
                supports_budget_cap: with_budget_flag,
                supports_turn_cap: true,
                supports_mcp_config: true,
                supported_permissions: BTreeSet::from([
                    PermissionProfile::ReadOnly,
                    PermissionProfile::WorkspaceWrite,
                ]),
                detected_flags: flags,
            },
            notes: Vec::new(),
        }
    }

    fn test_req(max_budget_microusd: Option<u64>) -> AgentLaunchRequest {
        AgentLaunchRequest {
            run_id: "claude-budget-test".into(),
            role: admiralty_core::harness::HarnessRole::Worker,
            model: ModelSpec {
                id: "claude-1".into(),
                label: "Claude".into(),
                provider: Provider::ClaudeCli,
                provider_model: "claude-sonnet-4-6".into(),
                tier: 1,
                enabled: true,
                node_id: None,
                endpoint: None,
                credential_file_ref: None,
                max_concurrency: 1,
                capabilities: BTreeSet::from(["coding".into()]),
                task_max_attempts: 1,
                escalate_to: None,
                roles: BTreeSet::from(["worker".into()]),
                pool: None,
                effort: Some("medium".into()),
                efforts: vec!["medium".into()],
                program: Some(PathBuf::from("/usr/bin/claude")),
                fallback_profiles: Vec::new(),
            },
            effort: "medium".into(),
            lane_root: PathBuf::from("/tmp/lane"),
            cwd: PathBuf::from("/tmp/lane"),
            spool_dir: PathBuf::from("/tmp/spool"),
            brief_rel_path: ".admiralty/brief.md".into(),
            permissions: PermissionProfile::WorkspaceWrite,
            allow_bypass: false,
            allow_unknown_dialect: false,
            session: SessionMode::Fresh,
            output_schema_path: None,
            max_turns: None,
            max_budget_microusd,
            mcp_config: None,
            extra_read_dirs: Vec::new(),
            project_env: BTreeMap::new(),
            auth_env_passthrough: Vec::new(),
            gh_empty_config_dir: PathBuf::from("/tmp/gh"),
        }
    }

    #[test]
    fn claude_budget_formats_exact_six_decimals_and_fails_closed() {
        let adapter = ClaudeAdapter;
        let probe = test_probe(true);

        let plan = adapter
            .build_launch(&test_req(Some(249_999)), &probe)
            .expect("exact sub-dollar ceiling");
        let idx = plan
            .spec
            .args
            .iter()
            .position(|a| a == "--max-budget-usd")
            .expect("budget flag");
        assert_eq!(plan.spec.args[idx + 1], "0.249999");

        let plan2 = adapter
            .build_launch(&test_req(Some(1_000_005)), &probe)
            .expect("exact dollar+micro ceiling");
        let idx2 = plan2
            .spec
            .args
            .iter()
            .position(|a| a == "--max-budget-usd")
            .expect("budget flag");
        assert_eq!(plan2.spec.args[idx2 + 1], "1.000005");

        assert!(matches!(
            adapter.build_launch(&test_req(Some(0)), &probe),
            Err(AdapterError::MissingFlag(flag)) if flag == "--max-budget-usd"
        ));
        assert!(matches!(
            adapter.build_launch(&test_req(Some(1_000)), &test_probe(false)),
            Err(AdapterError::MissingFlag(flag)) if flag == "--max-budget-usd"
        ));
    }

    #[test]
    fn claude_parser_captures_error_cost_without_usage_and_leaves_missing_cost_unknown() {
        let mut with_cost = Box::new(ClaudeEventParser::default());
        with_cost.push(
            OutputStream::Stdout,
            b"{\"type\":\"result\",\"is_error\":true,\"result\":\"budget hit\",\"total_cost_usd\":0.123456}\n",
        );
        let summary = with_cost.finish();
        assert!(summary.usage.cost_known);
        assert_eq!(
            summary.usage.cost_microusd.as_ref().map(DecimalU64::get),
            Some(123_456)
        );

        let mut without_cost = Box::new(ClaudeEventParser::default());
        without_cost.push(
            OutputStream::Stdout,
            b"{\"type\":\"result\",\"is_error\":true,\"result\":\"crash\",\"usage\":{\"input_tokens\":50,\"output_tokens\":10}}\n",
        );
        let summary2 = without_cost.finish();
        assert!(!summary2.usage.cost_known);
        assert_eq!(summary2.usage.cost_microusd, None);
    }
}
