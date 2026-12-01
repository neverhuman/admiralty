//! Probe-based Codex CLI adapter (`codex exec --json ...`).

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

#[derive(Clone, Copy, Debug, Default)]
pub struct CodexAdapter;

impl ProviderAdapter for CodexAdapter {
    fn provider(&self) -> Provider {
        Provider::CodexCli
    }

    fn default_program(&self) -> &'static str {
        "codex"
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
                    Provider::CodexCli,
                    program.to_path_buf(),
                    format!("failed to execute --version: {err}"),
                );
            }
        };
        if ver.exit_code != Some(0) {
            return ProbeReport::unavailable(
                Provider::CodexCli,
                program.to_path_buf(),
                format!("--version exited with {:?}", ver.exit_code),
            );
        }
        let observed_version = extract_first_nonempty_line(&ver.stdout, &ver.stderr);

        let help = match runner.run_probe(program, &["exec", "--help"], timeout) {
            Ok(out) => out,
            Err(err) => {
                return ProbeReport::unavailable(
                    Provider::CodexCli,
                    program.to_path_buf(),
                    format!("failed to execute exec --help: {err}"),
                );
            }
        };
        if help.exit_code != Some(0) {
            return ProbeReport::unavailable(
                Provider::CodexCli,
                program.to_path_buf(),
                format!("exec --help exited with {:?}", help.exit_code),
            );
        }
        let combined_help = format!("{}\n{}", help.stdout, help.stderr);

        let mut flags = BTreeSet::new();
        for (canonical, aliases) in [
            ("--json", &["--json"][..]),
            ("--model", &["--model", "-m"][..]),
            ("--config", &["--config", "-c"][..]),
            ("--sandbox", &["--sandbox", "-s"][..]),
            ("--cd", &["--cd", "-C"][..]),
            ("--ephemeral", &["--ephemeral"][..]),
            ("--color", &["--color"][..]),
            ("--output-schema", &["--output-schema"][..]),
            ("--add-dir", &["--add-dir"][..]),
            (
                "--dangerously-bypass-approvals-and-sandbox",
                &["--dangerously-bypass-approvals-and-sandbox"][..],
            ),
            ("resume", &["resume"][..]),
        ] {
            if help_contains_any(&combined_help, aliases) {
                flags.insert(canonical.to_owned());
            }
        }

        let has_core = flags.contains("--json")
            && flags.contains("--model")
            && flags.contains("--config")
            && flags.contains("--cd");
        if !has_core {
            return ProbeReport::unavailable(
                Provider::CodexCli,
                program.to_path_buf(),
                "codex exec --help missing required flags (--json, --model, --config, --cd)",
            );
        }

        let mut supported_permissions = BTreeSet::new();
        if flags.contains("--sandbox") {
            supported_permissions.insert(PermissionProfile::ReadOnly);
            supported_permissions.insert(PermissionProfile::WorkspaceWrite);
            supported_permissions.insert(PermissionProfile::Bypass);
        } else if flags.contains("--dangerously-bypass-approvals-and-sandbox") {
            supported_permissions.insert(PermissionProfile::Bypass);
        }

        let known_dialect = observed_version
            .as_deref()
            .is_some_and(|v| v.to_ascii_lowercase().contains("codex"));
        let status = if known_dialect {
            ProbeStatus::Ready
        } else {
            ProbeStatus::UnknownDialect
        };

        let mut notes = Vec::new();
        if status == ProbeStatus::UnknownDialect {
            notes.push("unrecognized codex version string; probed flags look compatible".into());
        }

        ProbeReport {
            provider: Provider::CodexCli,
            program: program.to_path_buf(),
            status,
            observed_version,
            capabilities: ProbeCapabilities {
                stream_json: flags.contains("--json"),
                supports_resume: flags.contains("resume"),
                supports_output_schema: flags.contains("--output-schema"),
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
        validate_launch_request(req, probe, Provider::CodexCli)?;

        let mut args = vec!["exec".to_owned()];
        if let SessionMode::Resume(session_id) = &req.session {
            args.push("resume".to_owned());
            args.push(session_id.clone());
        }
        args.push("--json".to_owned());
        if probe.has_flag("--color") {
            args.push("--color".to_owned());
            args.push("never".to_owned());
        }
        if probe.has_flag("--ephemeral") {
            args.push("--ephemeral".to_owned());
        }
        args.push("-m".to_owned());
        args.push(req.model.provider_model.clone());
        args.push("-c".to_owned());
        args.push(format!("model_reasoning_effort=\"{}\"", req.effort));

        match req.permissions {
            PermissionProfile::ReadOnly => {
                args.push("--sandbox".to_owned());
                args.push("read-only".to_owned());
            }
            PermissionProfile::WorkspaceWrite => {
                args.push("--sandbox".to_owned());
                args.push("workspace-write".to_owned());
            }
            PermissionProfile::Bypass => {
                if probe.has_flag("--dangerously-bypass-approvals-and-sandbox") {
                    args.push("--dangerously-bypass-approvals-and-sandbox".to_owned());
                } else {
                    args.push("--sandbox".to_owned());
                    args.push("danger-full-access".to_owned());
                }
            }
        }

        args.push("-C".to_owned());
        args.push(req.cwd.to_string_lossy().into_owned());

        if probe.has_flag("--add-dir") {
            for dir in &req.extra_read_dirs {
                args.push("--add-dir".to_owned());
                args.push(dir.to_string_lossy().into_owned());
            }
        }
        if let Some(schema) = &req.output_schema_path
            && probe.has_flag("--output-schema")
        {
            args.push("--output-schema".to_owned());
            args.push(schema.to_string_lossy().into_owned());
        }
        // Prompt passed via stdin (`-`) — never `--full-auto`.
        args.push("-".to_owned());

        let prompt = bootstrap_prompt(&req.brief_rel_path);
        finalize_launch_plan(
            req,
            probe.program.clone(),
            args,
            &[],
            Some(prompt.into_bytes()),
            true,
        )
    }

    fn parser(&self, _req: &AgentLaunchRequest) -> Box<dyn EventParser> {
        Box::new(CodexEventParser::default())
    }
}

#[derive(Default)]
struct CodexEventParser {
    framer: LineFramer,
    usage: UsageTracker,
    summary: ParserSummary,
}

impl CodexEventParser {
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
            "thread.started" => {
                let sid = value
                    .get("thread_id")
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
            "turn.started" => {
                out.push(HarnessAgentEventPayload::Checkpoint {
                    label: "turn.started".into(),
                });
            }
            "turn.completed" => {
                if let Some(u) = value.get("usage") {
                    let sample = HarnessUsageTotals {
                        input_tokens: DecimalU64::new(
                            u.get("input_tokens").and_then(Value::as_u64).unwrap_or(0),
                        ),
                        cached_input_tokens: DecimalU64::new(
                            u.get("cached_input_tokens")
                                .and_then(Value::as_u64)
                                .unwrap_or(0),
                        ),
                        output_tokens: DecimalU64::new(
                            u.get("output_tokens").and_then(Value::as_u64).unwrap_or(0),
                        ),
                        reasoning_output_tokens: DecimalU64::new(
                            u.get("reasoning_output_tokens")
                                .and_then(Value::as_u64)
                                .unwrap_or(0),
                        ),
                        cost_microusd: None,
                        cost_known: false,
                    };
                    let cumulative = value
                        .get("cumulative")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let recorded = self.usage.record(&sample, cumulative);
                    self.summary.usage = self.usage.totals();
                    out.push(HarnessAgentEventPayload::UsageObserved {
                        usage: recorded,
                        cumulative,
                    });
                }
                self.summary.saw_completed_ok = true;
                out.push(HarnessAgentEventPayload::Completed {
                    ok: true,
                    summary: None,
                });
            }
            "turn.failed" | "error" => {
                let detail = value
                    .get("error")
                    .and_then(|e| {
                        e.get("message")
                            .and_then(Value::as_str)
                            .or_else(|| e.as_str())
                    })
                    .or_else(|| value.get("message").and_then(Value::as_str))
                    .unwrap_or("codex error")
                    .to_owned();
                let reason = self.classify_error_detail(&detail);
                self.summary.saw_completed_fail = true;
                self.summary.last_error = Some(truncate_chars(&detail, 1024));
                if reason == HarnessRejectReason::ProviderQuota {
                    out.push(HarnessAgentEventPayload::RateLimited {
                        retry_after_secs: value
                            .get("retry_after_secs")
                            .and_then(Value::as_u64)
                            .and_then(|v| u32::try_from(v).ok()),
                        detail: truncate_chars(&detail, 1024),
                    });
                }
                out.push(HarnessAgentEventPayload::Failed {
                    reason,
                    detail: truncate_chars(&detail, 1024),
                });
            }
            "item.started" => {
                if let Some(item) = value.get("item") {
                    let item_type = item.get("type").and_then(Value::as_str).unwrap_or("tool");
                    let call_id = item.get("id").and_then(Value::as_str).map(str::to_owned);
                    let name = item
                        .get("name")
                        .or_else(|| item.get("command"))
                        .and_then(Value::as_str)
                        .unwrap_or(item_type)
                        .to_owned();
                    out.push(HarnessAgentEventPayload::ToolStarted {
                        tool_name: truncate_chars(&name, 256),
                        call_id,
                    });
                } else {
                    self.summary.raw_events += 1;
                    out.push(raw_event(stream, text));
                }
            }
            "item.completed" => {
                if let Some(item) = value.get("item") {
                    let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");
                    match item_type {
                        "agent_message" => {
                            let msg = item
                                .get("text")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned();
                            if !msg.is_empty() {
                                self.summary.final_text = Some(truncate_chars(&msg, 4096));
                                out.push(HarnessAgentEventPayload::TextDelta {
                                    text: truncate_chars(&msg, 4096),
                                });
                            }
                        }
                        "reasoning" => {
                            let msg = item
                                .get("text")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned();
                            if !msg.is_empty() {
                                out.push(HarnessAgentEventPayload::ReasoningDelta {
                                    summary: truncate_chars(&msg, 2048),
                                });
                            }
                        }
                        _ => {
                            let call_id = item.get("id").and_then(Value::as_str).map(str::to_owned);
                            let name = item
                                .get("name")
                                .or_else(|| item.get("command"))
                                .and_then(Value::as_str)
                                .unwrap_or(item_type)
                                .to_owned();
                            let ok = item
                                .get("exit_code")
                                .and_then(Value::as_i64)
                                .map(|code| code == 0)
                                .unwrap_or(true);
                            out.push(HarnessAgentEventPayload::ToolFinished {
                                tool_name: truncate_chars(&name, 256),
                                call_id,
                                ok,
                            });
                        }
                    }
                } else {
                    self.summary.raw_events += 1;
                    out.push(raw_event(stream, text));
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

    fn classify_error_detail(&mut self, detail: &str) -> HarnessRejectReason {
        self.inspect_error_text(detail);
        if text_indicates_quota(detail) {
            HarnessRejectReason::ProviderQuota
        } else if text_indicates_auth(detail) {
            HarnessRejectReason::ProviderAuth
        } else {
            HarnessRejectReason::ProviderCrash
        }
    }
}

impl EventParser for CodexEventParser {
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
