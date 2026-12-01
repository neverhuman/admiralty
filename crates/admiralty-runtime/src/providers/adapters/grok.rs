//! Probe-based Grok Build CLI adapter (`grok -p <bootstrap> --output-format streaming-json ...`).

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
pub struct GrokAdapter;

impl ProviderAdapter for GrokAdapter {
    fn provider(&self) -> Provider {
        Provider::GrokCli
    }

    fn default_program(&self) -> &'static str {
        "grok"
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
                    Provider::GrokCli,
                    program.to_path_buf(),
                    format!("failed to execute --version: {err}"),
                );
            }
        };
        if ver.exit_code != Some(0) {
            return ProbeReport::unavailable(
                Provider::GrokCli,
                program.to_path_buf(),
                format!("--version exited with {:?}", ver.exit_code),
            );
        }
        let observed_version = extract_first_nonempty_line(&ver.stdout, &ver.stderr);

        let help = match runner.run_probe(program, &["--help"], timeout) {
            Ok(out) => out,
            Err(err) => {
                return ProbeReport::unavailable(
                    Provider::GrokCli,
                    program.to_path_buf(),
                    format!("failed to execute --help: {err}"),
                );
            }
        };
        if help.exit_code != Some(0) {
            return ProbeReport::unavailable(
                Provider::GrokCli,
                program.to_path_buf(),
                format!("--help exited with {:?}", help.exit_code),
            );
        }
        let combined_help = format!("{}\n{}", help.stdout, help.stderr);

        let mut flags = BTreeSet::new();
        for (canonical, aliases) in [
            ("--single", &["--single", "-p"][..]),
            ("--output-format", &["--output-format"][..]),
            ("--model", &["--model", "-m"][..]),
            ("--effort", &["--effort"][..]),
            ("--reasoning-effort", &["--reasoning-effort"][..]),
            ("--cwd", &["--cwd"][..]),
            ("--permission-mode", &["--permission-mode"][..]),
            ("--always-approve", &["--always-approve"][..]),
            ("--no-plan", &["--no-plan"][..]),
            ("--no-auto-update", &["--no-auto-update"][..]),
            ("--max-turns", &["--max-turns"][..]),
            ("--resume", &["--resume", "-r"][..]),
            ("--json-schema", &["--json-schema"][..]),
        ] {
            if help_contains_any(&combined_help, aliases) {
                flags.insert(canonical.to_owned());
            }
        }

        let has_effort = flags.contains("--effort") || flags.contains("--reasoning-effort");
        let has_core = flags.contains("--single")
            && flags.contains("--output-format")
            && flags.contains("--model")
            && has_effort;
        if !has_core {
            return ProbeReport::unavailable(
                Provider::GrokCli,
                program.to_path_buf(),
                "grok --help missing required flags (-p/--single, --output-format, -m/--model, --effort/--reasoning-effort)",
            );
        }

        let mut supported_permissions = BTreeSet::new();
        if flags.contains("--permission-mode") {
            supported_permissions.insert(PermissionProfile::ReadOnly);
            supported_permissions.insert(PermissionProfile::WorkspaceWrite);
            supported_permissions.insert(PermissionProfile::Bypass);
        } else if flags.contains("--always-approve") {
            supported_permissions.insert(PermissionProfile::Bypass);
        }

        let known_dialect = observed_version
            .as_deref()
            .is_some_and(|v| v.to_ascii_lowercase().contains("grok") || v.starts_with("1."));
        let status = if known_dialect {
            ProbeStatus::Ready
        } else {
            ProbeStatus::UnknownDialect
        };

        let mut notes = Vec::new();
        if status == ProbeStatus::UnknownDialect {
            notes.push("unrecognized grok version string; probed flags look compatible".into());
        }

        ProbeReport {
            provider: Provider::GrokCli,
            program: program.to_path_buf(),
            status,
            observed_version,
            capabilities: ProbeCapabilities {
                stream_json: flags.contains("--output-format"),
                supports_resume: flags.contains("--resume"),
                supports_output_schema: flags.contains("--json-schema"),
                supports_budget_cap: false,
                supports_turn_cap: flags.contains("--max-turns"),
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
        validate_launch_request(req, probe, Provider::GrokCli)?;

        let prompt = bootstrap_prompt(&req.brief_rel_path);
        let effort_flag = if probe.has_flag("--reasoning-effort") {
            "--reasoning-effort"
        } else {
            "--effort"
        };

        let mut args = vec![
            "-p".to_owned(),
            prompt,
            "--output-format".to_owned(),
            "streaming-json".to_owned(),
            "-m".to_owned(),
            req.model.provider_model.clone(),
            effort_flag.to_owned(),
            req.effort.clone(),
        ];

        if probe.has_flag("--cwd") {
            args.push("--cwd".to_owned());
            args.push(req.cwd.to_string_lossy().into_owned());
        }
        if probe.has_flag("--no-auto-update") {
            args.push("--no-auto-update".to_owned());
        }

        match req.permissions {
            PermissionProfile::ReadOnly => {
                args.push("--permission-mode".to_owned());
                args.push("plan".to_owned());
            }
            PermissionProfile::WorkspaceWrite => {
                if probe.has_flag("--no-plan") {
                    args.push("--no-plan".to_owned());
                }
                args.push("--permission-mode".to_owned());
                args.push("acceptEdits".to_owned());
            }
            PermissionProfile::Bypass => {
                if probe.has_flag("--no-plan") {
                    args.push("--no-plan".to_owned());
                }
                if probe.has_flag("--always-approve") {
                    args.push("--always-approve".to_owned());
                } else {
                    args.push("--permission-mode".to_owned());
                    args.push("bypassPermissions".to_owned());
                }
            }
        }

        if let Some(max_turns) = req.max_turns
            && probe.has_flag("--max-turns")
        {
            args.push("--max-turns".to_owned());
            args.push(max_turns.to_string());
        }
        if let Some(schema) = &req.output_schema_path
            && probe.has_flag("--json-schema")
        {
            args.push("--json-schema".to_owned());
            args.push(schema.to_string_lossy().into_owned());
        }
        if let SessionMode::Resume(session_id) = &req.session {
            args.push("-r".to_owned());
            args.push(session_id.clone());
        }

        finalize_launch_plan(req, probe.program.clone(), args, &[], None, true)
    }

    fn parser(&self, _req: &AgentLaunchRequest) -> Box<dyn EventParser> {
        Box::new(GrokEventParser::default())
    }
}

#[derive(Default)]
struct GrokEventParser {
    framer: LineFramer,
    usage: UsageTracker,
    summary: ParserSummary,
}

impl GrokEventParser {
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
            "init" | "session_start" | "session.started" => {
                let sid = value
                    .get("session_id")
                    .or_else(|| value.get("id"))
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
            "text_delta" | "assistant" | "message" => {
                if let Some(t) = value
                    .get("text")
                    .or_else(|| value.get("delta"))
                    .or_else(|| value.get("content"))
                    .and_then(Value::as_str)
                {
                    self.summary.final_text = Some(truncate_chars(t, 4096));
                    out.push(HarnessAgentEventPayload::TextDelta {
                        text: truncate_chars(t, 4096),
                    });
                } else {
                    self.summary.raw_events += 1;
                    out.push(raw_event(stream, text));
                }
            }
            "reasoning" | "thinking" => {
                if let Some(t) = value
                    .get("text")
                    .or_else(|| value.get("thinking"))
                    .and_then(Value::as_str)
                {
                    out.push(HarnessAgentEventPayload::ReasoningDelta {
                        summary: truncate_chars(t, 2048),
                    });
                }
            }
            "tool_use" | "tool_call" => {
                let name = value
                    .get("name")
                    .or_else(|| value.get("tool"))
                    .and_then(Value::as_str)
                    .unwrap_or("tool")
                    .to_owned();
                let call_id = value
                    .get("id")
                    .or_else(|| value.get("call_id"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                out.push(HarnessAgentEventPayload::ToolStarted {
                    tool_name: truncate_chars(&name, 256),
                    call_id,
                });
            }
            "tool_result" => {
                let name = value
                    .get("name")
                    .or_else(|| value.get("tool"))
                    .and_then(Value::as_str)
                    .unwrap_or("tool")
                    .to_owned();
                let call_id = value
                    .get("id")
                    .or_else(|| value.get("call_id"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let ok = value.get("ok").and_then(Value::as_bool).unwrap_or_else(|| {
                    !value
                        .get("is_error")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                });
                out.push(HarnessAgentEventPayload::ToolFinished {
                    tool_name: truncate_chars(&name, 256),
                    call_id,
                    ok,
                });
            }
            "usage" => {
                let cumulative = value
                    .get("cumulative")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                let u = value.get("usage").unwrap_or(&value);
                let sample = extract_grok_usage(u);
                let delta = self.usage.record(&sample, cumulative);
                self.summary.usage = self.usage.totals();
                out.push(HarnessAgentEventPayload::UsageObserved {
                    usage: delta,
                    cumulative,
                });
            }
            "rate_limit" | "rate_limited" => {
                let detail = value
                    .get("message")
                    .or_else(|| value.get("detail"))
                    .and_then(Value::as_str)
                    .unwrap_or("grok rate limited")
                    .to_owned();
                let retry_after_secs = value
                    .get("retry_after_secs")
                    .and_then(Value::as_u64)
                    .and_then(|v| u32::try_from(v).ok());
                self.summary.saw_quota_or_rate_limit = true;
                out.push(HarnessAgentEventPayload::RateLimited {
                    retry_after_secs,
                    detail: truncate_chars(&detail, 1024),
                });
            }
            "result" | "done" => {
                if let Some(u) = value.get("usage") {
                    let sample = extract_grok_usage(u);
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
                    .unwrap_or(false)
                    || value.get("ok").and_then(Value::as_bool) == Some(false);
                let detail = value
                    .get("result")
                    .or_else(|| value.get("error"))
                    .and_then(Value::as_str)
                    .map(|s| truncate_chars(s, 4096));
                if let Some(t) = &detail {
                    self.summary.final_text = Some(t.clone());
                }
                if is_error {
                    let msg = detail.unwrap_or_else(|| "grok result error".into());
                    self.inspect_error_text(&msg);
                    self.summary.saw_completed_fail = true;
                    self.summary.last_error = Some(truncate_chars(&msg, 1024));
                    let reason = if text_indicates_quota(&msg) {
                        HarnessRejectReason::ProviderQuota
                    } else if text_indicates_auth(&msg) {
                        HarnessRejectReason::ProviderAuth
                    } else {
                        HarnessRejectReason::ProviderCrash
                    };
                    out.push(HarnessAgentEventPayload::Failed {
                        reason,
                        detail: truncate_chars(&msg, 1024),
                    });
                } else {
                    self.summary.saw_completed_ok = true;
                    out.push(HarnessAgentEventPayload::Completed {
                        ok: true,
                        summary: detail,
                    });
                }
            }
            "error" => {
                let msg = value
                    .get("message")
                    .or_else(|| value.get("error"))
                    .and_then(Value::as_str)
                    .unwrap_or("grok error")
                    .to_owned();
                self.inspect_error_text(&msg);
                self.summary.saw_completed_fail = true;
                self.summary.last_error = Some(truncate_chars(&msg, 1024));
                let reason = if text_indicates_quota(&msg) {
                    HarnessRejectReason::ProviderQuota
                } else if text_indicates_auth(&msg) {
                    HarnessRejectReason::ProviderAuth
                } else {
                    HarnessRejectReason::ProviderCrash
                };
                out.push(HarnessAgentEventPayload::Failed {
                    reason,
                    detail: truncate_chars(&msg, 1024),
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

fn extract_grok_usage(u: &Value) -> HarnessUsageTotals {
    let cost_microusd = u
        .get("cost_usd")
        .or_else(|| u.get("total_cost_usd"))
        .and_then(Value::as_f64)
        .and_then(usd_to_microusd);
    let cost_known = cost_microusd.is_some();
    HarnessUsageTotals {
        input_tokens: DecimalU64::new(
            u.get("input_tokens")
                .or_else(|| u.get("prompt_tokens"))
                .and_then(Value::as_u64)
                .unwrap_or(0),
        ),
        cached_input_tokens: DecimalU64::new(
            u.get("cached_input_tokens")
                .or_else(|| u.get("cache_read_tokens"))
                .and_then(Value::as_u64)
                .unwrap_or(0),
        ),
        output_tokens: DecimalU64::new(
            u.get("output_tokens")
                .or_else(|| u.get("completion_tokens"))
                .and_then(Value::as_u64)
                .unwrap_or(0),
        ),
        reasoning_output_tokens: DecimalU64::new(
            u.get("reasoning_output_tokens")
                .or_else(|| u.get("reasoning_tokens"))
                .and_then(Value::as_u64)
                .unwrap_or(0),
        ),
        cost_microusd,
        cost_known,
    }
}

impl EventParser for GrokEventParser {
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
