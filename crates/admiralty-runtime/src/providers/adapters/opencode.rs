//! Probe-based OpenCode adapter handling `OpencodeLocal`, `OpencodeSsh`, and `OpenaiCompatible`.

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

#[derive(Clone, Debug)]
pub struct OpenCodeAdapter {
    provider: Provider,
}

impl OpenCodeAdapter {
    pub const fn local() -> Self {
        Self {
            provider: Provider::OpencodeLocal,
        }
    }

    pub const fn ssh() -> Self {
        Self {
            provider: Provider::OpencodeSsh,
        }
    }

    pub const fn openai_compatible() -> Self {
        Self {
            provider: Provider::OpenaiCompatible,
        }
    }
}

impl ProviderAdapter for OpenCodeAdapter {
    fn provider(&self) -> Provider {
        self.provider.clone()
    }

    fn default_program(&self) -> &'static str {
        match self.provider {
            Provider::OpencodeSsh => "ssh",
            _ => "opencode",
        }
    }

    fn probe_with(
        &self,
        program: &Path,
        timeout: Duration,
        runner: &dyn ProbeRunner,
    ) -> ProbeReport {
        if self.provider == Provider::OpencodeSsh {
            return probe_ssh(program, timeout, runner);
        }
        let ver = match runner.run_probe(program, &["--version"], timeout) {
            Ok(out) => out,
            Err(err) => {
                return ProbeReport::unavailable(
                    self.provider.clone(),
                    program.to_path_buf(),
                    format!("failed to execute --version: {err}"),
                );
            }
        };
        if ver.exit_code != Some(0) {
            return ProbeReport::unavailable(
                self.provider.clone(),
                program.to_path_buf(),
                format!("--version exited with {:?}", ver.exit_code),
            );
        }
        let observed_version = extract_first_nonempty_line(&ver.stdout, &ver.stderr);

        let help = match runner.run_probe(program, &["run", "--help"], timeout) {
            Ok(out) => out,
            Err(err) => {
                return ProbeReport::unavailable(
                    self.provider.clone(),
                    program.to_path_buf(),
                    format!("failed to execute run --help: {err}"),
                );
            }
        };
        if help.exit_code != Some(0) {
            return ProbeReport::unavailable(
                self.provider.clone(),
                program.to_path_buf(),
                format!("run --help exited with {:?}", help.exit_code),
            );
        }
        let combined_help = format!("{}\n{}", help.stdout, help.stderr);

        let mut flags = BTreeSet::new();
        for (canonical, aliases) in [
            ("--model", &["--model", "-m"][..]),
            ("--agent", &["--agent"][..]),
            ("--dir", &["--dir"][..]),
            ("--format", &["--format"][..]),
            ("--variant", &["--variant"][..]),
            ("--session", &["--session", "-s"][..]),
            (
                "--dangerously-skip-permissions",
                &["--dangerously-skip-permissions"][..],
            ),
        ] {
            if help_contains_any(&combined_help, aliases) {
                flags.insert(canonical.to_owned());
            }
        }

        let has_core = flags.contains("--model")
            && flags.contains("--dir")
            && flags.contains("--format")
            && flags.contains("--agent");
        if !has_core {
            return ProbeReport::unavailable(
                self.provider.clone(),
                program.to_path_buf(),
                "opencode run --help missing required flags (--model, --agent, --dir, --format)",
            );
        }

        let mut supported_permissions = BTreeSet::new();
        supported_permissions.insert(PermissionProfile::ReadOnly);
        supported_permissions.insert(PermissionProfile::WorkspaceWrite);
        if flags.contains("--dangerously-skip-permissions") {
            supported_permissions.insert(PermissionProfile::Bypass);
        }

        let known_dialect = observed_version
            .as_deref()
            .is_some_and(|v| v.starts_with("1.") || v.to_ascii_lowercase().contains("opencode"));
        let status = if known_dialect {
            ProbeStatus::Ready
        } else {
            ProbeStatus::UnknownDialect
        };

        let mut notes = Vec::new();
        if status == ProbeStatus::UnknownDialect {
            notes.push("unrecognized opencode version string; probed flags look compatible".into());
        }
        if self.provider == Provider::OpenaiCompatible {
            notes.push("OpenAI-compatible endpoints run through OpenCode local agent loop".into());
        }

        ProbeReport {
            provider: self.provider.clone(),
            program: program.to_path_buf(),
            status,
            observed_version,
            capabilities: ProbeCapabilities {
                stream_json: flags.contains("--format"),
                supports_resume: flags.contains("--session"),
                supports_output_schema: false,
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
        validate_launch_request(req, probe, self.provider.clone())?;

        let prompt = bootstrap_prompt(&req.brief_rel_path);
        let agent = match req.permissions {
            PermissionProfile::ReadOnly => "plan",
            PermissionProfile::WorkspaceWrite | PermissionProfile::Bypass => "build",
        };

        if self.provider == Provider::OpencodeSsh {
            let ssh_profile = req
                .model
                .endpoint
                .as_deref()
                .and_then(|ep| ep.strip_prefix("ssh://"))
                .or(req.model.node_id.as_deref())
                .ok_or_else(|| {
                    AdapterError::InvalidRequest(
                        "opencode_ssh requires node_id or ssh://profile endpoint".into(),
                    )
                })?;
            // Reject any characters that could be interpreted by a remote shell.
            if !ssh_profile
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
            {
                return Err(AdapterError::InvalidRequest(
                    "opencode_ssh profile contains invalid characters".into(),
                ));
            }
            let mut remote_argv = vec![
                "opencode".to_owned(),
                "run".to_owned(),
                "--model".to_owned(),
                req.model.provider_model.clone(),
                "--agent".to_owned(),
                agent.to_owned(),
                "--dir".to_owned(),
                req.cwd.to_string_lossy().into_owned(),
                "--format".to_owned(),
                "json".to_owned(),
                "--variant".to_owned(),
                req.effort.clone(),
            ];
            if req.permissions == PermissionProfile::Bypass {
                remote_argv.push("--dangerously-skip-permissions".to_owned());
            }
            if let SessionMode::Resume(sid) = &req.session {
                remote_argv.push("--session".to_owned());
                remote_argv.push(sid.clone());
            }
            remote_argv.push(prompt);
            let mut ssh_args = vec![
                "-T".to_owned(),
                "-o".to_owned(),
                "BatchMode=yes".to_owned(),
                ssh_profile.to_owned(),
                "--".to_owned(),
            ];
            ssh_args.extend(remote_argv);
            return finalize_launch_plan(req, probe.program.clone(), ssh_args, &[], None, true);
        }

        let mut args = vec![
            "run".to_owned(),
            "--model".to_owned(),
            req.model.provider_model.clone(),
            "--agent".to_owned(),
            agent.to_owned(),
            "--dir".to_owned(),
            req.cwd.to_string_lossy().into_owned(),
            "--format".to_owned(),
            "json".to_owned(),
        ];

        if probe.has_flag("--variant") {
            args.push("--variant".to_owned());
            args.push(req.effort.clone());
        } else {
            return Err(AdapterError::MissingFlag("--variant".into()));
        }

        if req.permissions == PermissionProfile::Bypass
            && probe.has_flag("--dangerously-skip-permissions")
        {
            args.push("--dangerously-skip-permissions".to_owned());
        }
        if let SessionMode::Resume(session_id) = &req.session {
            args.push("--session".to_owned());
            args.push(session_id.clone());
        }
        args.push(prompt);

        let mut extra_storage: Vec<(&str, String)> = Vec::new();
        if self.provider == Provider::OpenaiCompatible {
            let endpoint = req.model.endpoint.as_deref().ok_or_else(|| {
                AdapterError::InvalidRequest(
                    "openai_compatible model requires explicit HTTP(S) endpoint".into(),
                )
            })?;
            extra_storage.push(("OPENAI_BASE_URL", endpoint.to_owned()));
        }
        let extra_refs: Vec<(&str, &str)> = extra_storage
            .iter()
            .map(|(k, v)| (*k, v.as_str()))
            .collect();

        finalize_launch_plan(req, probe.program.clone(), args, &extra_refs, None, true)
    }

    fn parser(&self, _req: &AgentLaunchRequest) -> Box<dyn EventParser> {
        Box::new(OpenCodeEventParser::default())
    }
}

fn probe_ssh(program: &Path, timeout: Duration, runner: &dyn ProbeRunner) -> ProbeReport {
    let ver = match runner.run_probe(program, &["-V"], timeout) {
        Ok(out) => out,
        Err(err) => {
            return ProbeReport::unavailable(
                Provider::OpencodeSsh,
                program.to_path_buf(),
                format!("failed to execute ssh -V: {err}"),
            );
        }
    };
    let observed_version = extract_first_nonempty_line(&ver.stdout, &ver.stderr);
    if ver.exit_code != Some(0) || observed_version.is_none() {
        return ProbeReport::unavailable(
            Provider::OpencodeSsh,
            program.to_path_buf(),
            format!("ssh -V exited with {:?}", ver.exit_code),
        );
    }

    let known = observed_version
        .as_deref()
        .is_some_and(|v| v.to_ascii_lowercase().contains("openssh"));
    let mut supported_permissions = BTreeSet::new();
    supported_permissions.insert(PermissionProfile::ReadOnly);
    supported_permissions.insert(PermissionProfile::WorkspaceWrite);
    supported_permissions.insert(PermissionProfile::Bypass);

    let mut flags = BTreeSet::new();
    flags.insert("-T".to_owned());
    flags.insert("BatchMode".to_owned());

    ProbeReport {
        provider: Provider::OpencodeSsh,
        program: program.to_path_buf(),
        status: if known {
            ProbeStatus::Ready
        } else {
            ProbeStatus::UnknownDialect
        },
        observed_version,
        capabilities: ProbeCapabilities {
            stream_json: true,
            supports_resume: true,
            supports_output_schema: false,
            supports_budget_cap: false,
            supports_turn_cap: false,
            supports_mcp_config: false,
            supported_permissions,
            detected_flags: flags,
        },
        notes: vec![
            "SSH transport probed locally; remote opencode dialect is checked on run".into(),
        ],
    }
}

#[derive(Default)]
struct OpenCodeEventParser {
    framer: LineFramer,
    usage: UsageTracker,
    summary: ParserSummary,
}

impl OpenCodeEventParser {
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
        if let Some(sid) = value
            .get("sessionID")
            .or_else(|| value.get("session_id"))
            .and_then(Value::as_str)
            && !sid.is_empty()
            && self.summary.provider_session_id.is_none()
        {
            self.summary.provider_session_id = Some(sid.to_owned());
        }

        match kind {
            "step_start" | "session_start" => {
                let sid = self.summary.provider_session_id.clone().unwrap_or_default();
                let model = value
                    .get("part")
                    .and_then(|p| p.get("model"))
                    .or_else(|| value.get("model"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                if let Some(m) = &model {
                    self.summary.observed_model = Some(m.clone());
                }
                out.push(HarnessAgentEventPayload::SessionStarted {
                    provider_session_id: sid,
                    observed_model: model,
                });
            }
            "text" => {
                let txt = value
                    .get("part")
                    .and_then(|p| p.get("text"))
                    .or_else(|| value.get("text"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if !txt.is_empty() {
                    self.summary.final_text = Some(truncate_chars(txt, 4096));
                    out.push(HarnessAgentEventPayload::TextDelta {
                        text: truncate_chars(txt, 4096),
                    });
                }
            }
            "tool_use" => {
                let part = value.get("part").unwrap_or(&value);
                let name = part
                    .get("tool")
                    .or_else(|| part.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("tool")
                    .to_owned();
                let call_id = part
                    .get("callID")
                    .or_else(|| part.get("id"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let state = part
                    .get("state")
                    .and_then(|s| s.get("status"))
                    .and_then(Value::as_str);
                match state {
                    Some("completed") => out.push(HarnessAgentEventPayload::ToolFinished {
                        tool_name: truncate_chars(&name, 256),
                        call_id,
                        ok: true,
                    }),
                    Some("error") => out.push(HarnessAgentEventPayload::ToolFinished {
                        tool_name: truncate_chars(&name, 256),
                        call_id,
                        ok: false,
                    }),
                    _ => out.push(HarnessAgentEventPayload::ToolStarted {
                        tool_name: truncate_chars(&name, 256),
                        call_id,
                    }),
                }
            }
            "step_finish" => {
                let part = value.get("part").unwrap_or(&value);
                if let Some(tokens) = part.get("tokens") {
                    let cost_microusd = part
                        .get("cost")
                        .and_then(Value::as_f64)
                        .and_then(usd_to_microusd);
                    let cost_known = cost_microusd.is_some();
                    let sample = HarnessUsageTotals {
                        input_tokens: DecimalU64::new(
                            tokens.get("input").and_then(Value::as_u64).unwrap_or(0),
                        ),
                        cached_input_tokens: DecimalU64::new(
                            tokens
                                .get("cache")
                                .and_then(|c| c.get("read"))
                                .and_then(Value::as_u64)
                                .unwrap_or(0),
                        ),
                        output_tokens: DecimalU64::new(
                            tokens.get("output").and_then(Value::as_u64).unwrap_or(0),
                        ),
                        reasoning_output_tokens: DecimalU64::new(
                            tokens.get("reasoning").and_then(Value::as_u64).unwrap_or(0),
                        ),
                        cost_microusd,
                        cost_known,
                    };
                    let cumulative = value
                        .get("cumulative")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let delta = self.usage.record(&sample, cumulative);
                    self.summary.usage = self.usage.totals();
                    out.push(HarnessAgentEventPayload::UsageObserved {
                        usage: delta,
                        cumulative,
                    });
                }
                if part.get("reason").and_then(Value::as_str) == Some("stop") {
                    self.summary.saw_completed_ok = true;
                    out.push(HarnessAgentEventPayload::Completed {
                        ok: true,
                        summary: self.summary.final_text.clone(),
                    });
                }
            }
            "error" => {
                let msg = value
                    .get("error")
                    .and_then(|e| {
                        e.get("message")
                            .or_else(|| e.get("data").and_then(|d| d.get("message")))
                            .and_then(Value::as_str)
                            .or_else(|| e.as_str())
                    })
                    .or_else(|| value.get("message").and_then(Value::as_str))
                    .unwrap_or("opencode error")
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

impl EventParser for OpenCodeEventParser {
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
