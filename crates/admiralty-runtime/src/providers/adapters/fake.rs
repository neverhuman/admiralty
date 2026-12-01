//! Deterministic offline adapter for `Provider::Fake` (`admiralty-fake-agent`).
//!
//! Only registered when callers explicitly invoke [`crate::providers::adapter::AdapterRegistry::with_fake`].

use crate::{
    models::Provider,
    providers::adapter::{
        AdapterError, AgentLaunchRequest, EventParser, LaunchPlan, LineFramer, ParserSummary,
        PermissionProfile, ProbeCapabilities, ProbeReport, ProbeRunner, ProbeStatus,
        ProviderAdapter, SessionMode, UsageTracker, extract_first_nonempty_line,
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
pub struct FakeAdapter;

impl ProviderAdapter for FakeAdapter {
    fn provider(&self) -> Provider {
        Provider::Fake
    }

    fn default_program(&self) -> &'static str {
        "admiralty-fake-agent"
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
                    Provider::Fake,
                    program.to_path_buf(),
                    format!("failed to execute fake --version: {err}"),
                );
            }
        };
        if ver.exit_code != Some(0) {
            return ProbeReport::unavailable(
                Provider::Fake,
                program.to_path_buf(),
                format!("fake --version exited with {:?}", ver.exit_code),
            );
        }
        let observed_version = extract_first_nonempty_line(&ver.stdout, &ver.stderr);

        let help = match runner.run_probe(program, &["--help"], timeout) {
            Ok(out) => out,
            Err(err) => {
                return ProbeReport::unavailable(
                    Provider::Fake,
                    program.to_path_buf(),
                    format!("failed to execute fake --help: {err}"),
                );
            }
        };
        if help.exit_code != Some(0) {
            return ProbeReport::unavailable(
                Provider::Fake,
                program.to_path_buf(),
                format!("fake --help exited with {:?}", help.exit_code),
            );
        }
        let combined_help = format!("{}\n{}", help.stdout, help.stderr);
        let mut flags = BTreeSet::new();
        for flag in [
            "--model",
            "--effort",
            "--permission",
            "--brief",
            "--resume",
            "--output-schema",
            "--mcp-config",
        ] {
            if help_contains_any(&combined_help, &[flag]) {
                flags.insert(flag.to_owned());
            }
        }
        if !flags.contains("--model") || !flags.contains("--effort") || !flags.contains("--brief") {
            return ProbeReport::unavailable(
                Provider::Fake,
                program.to_path_buf(),
                "fake-agent --help missing required flags (--model, --effort, --brief)",
            );
        }

        let mut supported_permissions = BTreeSet::new();
        supported_permissions.insert(PermissionProfile::ReadOnly);
        supported_permissions.insert(PermissionProfile::WorkspaceWrite);
        supported_permissions.insert(PermissionProfile::Bypass);

        let known = observed_version
            .as_deref()
            .is_some_and(|v| v.contains("admiralty-fake-agent"));
        ProbeReport {
            provider: Provider::Fake,
            program: program.to_path_buf(),
            status: if known {
                ProbeStatus::Ready
            } else {
                ProbeStatus::UnknownDialect
            },
            observed_version,
            capabilities: ProbeCapabilities {
                stream_json: true,
                supports_resume: flags.contains("--resume"),
                supports_output_schema: flags.contains("--output-schema"),
                supports_budget_cap: true,
                supports_turn_cap: true,
                supports_mcp_config: flags.contains("--mcp-config"),
                supported_permissions,
                detected_flags: flags,
            },
            notes: vec!["offline deterministic fake agent".into()],
        }
    }

    fn build_launch(
        &self,
        req: &AgentLaunchRequest,
        probe: &ProbeReport,
    ) -> Result<LaunchPlan, AdapterError> {
        validate_launch_request(req, probe, Provider::Fake)?;

        let perm = match req.permissions {
            PermissionProfile::ReadOnly => "read_only",
            PermissionProfile::WorkspaceWrite => "workspace_write",
            PermissionProfile::Bypass => "bypass",
        };
        let mut args = vec![
            "--model".to_owned(),
            req.model.provider_model.clone(),
            "--effort".to_owned(),
            req.effort.clone(),
            "--permission".to_owned(),
            perm.to_owned(),
            "--brief".to_owned(),
            req.brief_rel_path.clone(),
        ];
        if let SessionMode::Resume(sid) = &req.session {
            args.push("--resume".to_owned());
            args.push(sid.clone());
        }
        if let Some(schema) = &req.output_schema_path
            && probe.has_flag("--output-schema")
        {
            args.push("--output-schema".to_owned());
            args.push(schema.to_string_lossy().into_owned());
        }
        if let Some(mcp) = &req.mcp_config
            && probe.has_flag("--mcp-config")
        {
            args.push("--mcp-config".to_owned());
            args.push(mcp.to_string_lossy().into_owned());
        }

        finalize_launch_plan(req, probe.program.clone(), args, &[], None, true)
    }

    fn parser(&self, _req: &AgentLaunchRequest) -> Box<dyn EventParser> {
        Box::new(FakeEventParser::default())
    }
}

#[derive(Default)]
struct FakeEventParser {
    framer: LineFramer,
    usage: UsageTracker,
    summary: ParserSummary,
}

impl FakeEventParser {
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
            "session_started" => {
                let sid = value
                    .get("session_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let model = value
                    .get("observed_model")
                    .or_else(|| value.get("model"))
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
            "text" => {
                if let Some(t) = value.get("text").and_then(Value::as_str) {
                    self.summary.final_text = Some(truncate_chars(t, 4096));
                    out.push(HarnessAgentEventPayload::TextDelta {
                        text: truncate_chars(t, 4096),
                    });
                }
            }
            "reasoning" => {
                if let Some(t) = value.get("summary").and_then(Value::as_str) {
                    out.push(HarnessAgentEventPayload::ReasoningDelta {
                        summary: truncate_chars(t, 2048),
                    });
                }
            }
            "tool_started" => {
                out.push(HarnessAgentEventPayload::ToolStarted {
                    tool_name: value
                        .get("tool_name")
                        .and_then(Value::as_str)
                        .unwrap_or("tool")
                        .to_owned(),
                    call_id: value
                        .get("call_id")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                });
            }
            "tool_finished" => {
                out.push(HarnessAgentEventPayload::ToolFinished {
                    tool_name: value
                        .get("tool_name")
                        .and_then(Value::as_str)
                        .unwrap_or("tool")
                        .to_owned(),
                    call_id: value
                        .get("call_id")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    ok: value.get("ok").and_then(Value::as_bool).unwrap_or(true),
                });
            }
            "usage" => {
                let cumulative = value
                    .get("cumulative")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let cost_microusd = value
                    .get("cost_microusd")
                    .and_then(Value::as_u64)
                    .map(DecimalU64::new);
                let cost_known = cost_microusd.is_some();
                let sample = HarnessUsageTotals {
                    input_tokens: DecimalU64::new(
                        value
                            .get("input_tokens")
                            .and_then(Value::as_u64)
                            .unwrap_or(0),
                    ),
                    cached_input_tokens: DecimalU64::new(
                        value
                            .get("cached_input_tokens")
                            .and_then(Value::as_u64)
                            .unwrap_or(0),
                    ),
                    output_tokens: DecimalU64::new(
                        value
                            .get("output_tokens")
                            .and_then(Value::as_u64)
                            .unwrap_or(0),
                    ),
                    reasoning_output_tokens: DecimalU64::new(
                        value
                            .get("reasoning_output_tokens")
                            .and_then(Value::as_u64)
                            .unwrap_or(0),
                    ),
                    cost_microusd,
                    cost_known,
                };
                let delta = self.usage.record(&sample, cumulative);
                self.summary.usage = self.usage.totals();
                out.push(HarnessAgentEventPayload::UsageObserved {
                    usage: delta,
                    cumulative,
                });
            }
            "rate_limited" => {
                let detail = value
                    .get("detail")
                    .and_then(Value::as_str)
                    .unwrap_or("rate limited")
                    .to_owned();
                self.summary.saw_quota_or_rate_limit = true;
                out.push(HarnessAgentEventPayload::RateLimited {
                    retry_after_secs: value
                        .get("retry_after_secs")
                        .and_then(Value::as_u64)
                        .and_then(|v| u32::try_from(v).ok()),
                    detail: truncate_chars(&detail, 1024),
                });
            }
            "permission_denied" => {
                let detail = value
                    .get("detail")
                    .and_then(Value::as_str)
                    .unwrap_or("permission denied")
                    .to_owned();
                self.summary.saw_permission_denied = true;
                out.push(HarnessAgentEventPayload::ApprovalRequested {
                    description: truncate_chars(&detail, 1024),
                });
            }
            "error" => {
                let detail = value
                    .get("detail")
                    .and_then(Value::as_str)
                    .unwrap_or("fake error")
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
            "completed" => {
                let ok = value.get("ok").and_then(Value::as_bool).unwrap_or(true);
                let summary = value
                    .get("summary")
                    .and_then(Value::as_str)
                    .map(|s| truncate_chars(s, 4096));
                if ok {
                    self.summary.saw_completed_ok = true;
                } else {
                    self.summary.saw_completed_fail = true;
                }
                if let Some(s) = &summary {
                    self.summary.final_text = Some(s.clone());
                }
                out.push(HarnessAgentEventPayload::Completed { ok, summary });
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

impl EventParser for FakeEventParser {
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
