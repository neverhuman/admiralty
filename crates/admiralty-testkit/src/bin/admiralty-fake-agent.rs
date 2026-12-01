//! Pure-Rust deterministic fake coding agent binary for offline harness CI.
//!
//! Reads a JSON script from `FAKE_AGENT_SCRIPT` (either inline JSON or a file
//! path). Supports both single scripts and arrays of per-invocation scripts
//! indexed by `FAKE_AGENT_COUNTER_FILE`.

use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    env, fs,
    io::{self, Write},
    path::{Path, PathBuf},
    process::{Command, ExitCode, Stdio},
    thread,
    time::Duration,
};

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Action {
    WriteFile {
        path: String,
        content: String,
    },
    AppendFile {
        path: String,
        content: String,
    },
    DeleteFile {
        path: String,
    },
    RunCmd {
        program: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        record_exit_to: Option<String>,
    },
    EmitEvent {
        event: Value,
    },
    EmitRaw {
        #[serde(default = "default_stdout")]
        stream: String,
        text: String,
    },
    EmitBytes {
        count: usize,
        #[serde(default = "default_fill_byte")]
        byte: u8,
    },
    SleepMs {
        ms: u64,
    },
    AssertEnvAbsent {
        names: Vec<String>,
    },
    AssertEnvEq {
        name: String,
        value: String,
    },
    Usage {
        #[serde(default)]
        input_tokens: u64,
        #[serde(default)]
        cached_input_tokens: u64,
        #[serde(default)]
        output_tokens: u64,
        #[serde(default)]
        reasoning_output_tokens: u64,
        #[serde(default)]
        cost_microusd: Option<u64>,
        #[serde(default)]
        cumulative: bool,
    },
    RateLimited {
        detail: String,
        #[serde(default)]
        retry_after_secs: Option<u32>,
    },
    PermissionDenied {
        detail: String,
    },
    Error {
        detail: String,
    },
    Completed {
        #[serde(default = "default_true")]
        ok: bool,
        #[serde(default)]
        summary: Option<String>,
    },
}

fn default_stdout() -> String {
    "stdout".into()
}
fn default_fill_byte() -> u8 {
    b'x'
}
fn default_true() -> bool {
    true
}

#[derive(Debug, Default, Deserialize)]
struct Script {
    #[serde(default)]
    match_env: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    observed_model: Option<String>,
    #[serde(default)]
    suppress_auto_session_started: bool,
    #[serde(default)]
    actions: Vec<Action>,
    #[serde(default)]
    exit_code: i32,
}

fn emit_json(value: &Value) {
    if let Ok(line) = serde_json::to_string(value) {
        let mut stdout = io::stdout().lock();
        let _ = writeln!(stdout, "{line}");
        let _ = stdout.flush();
    }
}

fn load_script() -> Result<Script, String> {
    let raw_spec = match env::var("FAKE_AGENT_SCRIPT") {
        Ok(v) if !v.trim().is_empty() => v,
        _ => return Ok(Script::default()),
    };
    let content =
        if raw_spec.trim_start().starts_with('{') || raw_spec.trim_start().starts_with('[') {
            raw_spec
        } else {
            fs::read_to_string(&raw_spec)
                .map_err(|err| format!("failed to read FAKE_AGENT_SCRIPT file {raw_spec}: {err}"))?
        };

    if content.trim_start().starts_with('[') {
        let mut scripts: Vec<Script> = serde_json::from_str(&content)
            .map_err(|err| format!("invalid FAKE_AGENT_SCRIPT array JSON: {err}"))?;
        if scripts.is_empty() {
            return Ok(Script::default());
        }
        let has_matchers = scripts.iter().any(|s| !s.match_env.is_empty());
        if has_matchers {
            if let Some(pos) = scripts.iter().position(|s| {
                !s.match_env.is_empty()
                    && s.match_env
                        .iter()
                        .all(|(k, expected)| env::var(k).ok().as_deref() == Some(expected.as_str()))
            }) {
                return Ok(scripts.swap_remove(pos));
            }
            if let Some(pos) = scripts.iter().position(|s| s.match_env.is_empty()) {
                return Ok(scripts.swap_remove(pos));
            }
        }
        let idx = next_invocation_index();
        let chosen = idx.min(scripts.len() - 1);
        Ok(scripts.swap_remove(chosen))
    } else {
        serde_json::from_str(&content)
            .map_err(|err| format!("invalid FAKE_AGENT_SCRIPT JSON: {err}"))
    }
}

fn next_invocation_index() -> usize {
    let Ok(counter_path) = env::var("FAKE_AGENT_COUNTER_FILE") else {
        return 0;
    };
    let path = PathBuf::from(counter_path);
    let current = fs::read_to_string(&path)
        .ok()
        .and_then(|s| s.trim().parse::<usize>().ok())
        .unwrap_or(0);
    let _ = fs::write(&path, format!("{}\n", current + 1));
    current
}

fn write_rel_file(path: &str, content: &str, append: bool) -> io::Result<()> {
    let dst = Path::new(path);
    if let Some(parent) = dst.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    if append {
        let mut f = fs::OpenOptions::new().create(true).append(true).open(dst)?;
        f.write_all(content.as_bytes())?;
        f.sync_data()
    } else {
        fs::write(dst, content.as_bytes())
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("admiralty-fake-agent 0.1.0");
        return ExitCode::SUCCESS;
    }
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!(
            "admiralty-fake-agent 0.1.0\n\
             Usage: admiralty-fake-agent --model <MODEL> --effort <EFFORT> --permission <PERM> --brief <PATH> [--resume <ID>] [--output-schema <PATH>] [--mcp-config <PATH>]"
        );
        return ExitCode::SUCCESS;
    }

    let mut arg_model = None;
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--model" && i + 1 < args.len() {
            arg_model = Some(args[i + 1].clone());
            i += 2;
        } else {
            i += 1;
        }
    }

    let script = match load_script() {
        Ok(s) => s,
        Err(err) => {
            eprintln!("{err}");
            return ExitCode::from(2);
        }
    };

    if !script.suppress_auto_session_started {
        let sid = script
            .session_id
            .clone()
            .unwrap_or_else(|| "fake-session-1".into());
        let observed = script
            .observed_model
            .clone()
            .or(arg_model)
            .unwrap_or_else(|| "fake-model".into());
        emit_json(&json!({
            "type": "session_started",
            "session_id": sid,
            "observed_model": observed,
        }));
    }

    for action in script.actions {
        match action {
            Action::WriteFile { path, content } => {
                emit_json(&json!({
                    "type": "tool_started",
                    "tool_name": "write_file",
                    "call_id": path,
                }));
                let ok = write_rel_file(&path, &content, false).is_ok();
                emit_json(&json!({
                    "type": "tool_finished",
                    "tool_name": "write_file",
                    "call_id": path,
                    "ok": ok,
                }));
                if !ok {
                    return ExitCode::from(3);
                }
            }
            Action::AppendFile { path, content } => {
                let ok = write_rel_file(&path, &content, true).is_ok();
                if !ok {
                    return ExitCode::from(3);
                }
            }
            Action::DeleteFile { path } => {
                let _ = fs::remove_file(path);
            }
            Action::RunCmd {
                program,
                args,
                record_exit_to,
            } => {
                emit_json(&json!({
                    "type": "tool_started",
                    "tool_name": program,
                }));
                let output = Command::new(&program)
                    .args(&args)
                    .stdin(Stdio::null())
                    .output();
                let (ok, code, stderr_txt) = match output {
                    Ok(o) => (
                        o.status.success(),
                        o.status.code().unwrap_or(-1),
                        String::from_utf8_lossy(&o.stderr).into_owned(),
                    ),
                    Err(err) => (false, -1, err.to_string()),
                };
                if let Some(record_path) = record_exit_to {
                    let _ = write_rel_file(
                        &record_path,
                        &format!("exit_code={code}\nstderr={stderr_txt}\n"),
                        false,
                    );
                }
                emit_json(&json!({
                    "type": "tool_finished",
                    "tool_name": program,
                    "ok": ok,
                }));
            }
            Action::EmitEvent { event } => emit_json(&event),
            Action::EmitRaw { stream, text } => {
                if stream == "stderr" {
                    let mut stderr = io::stderr().lock();
                    let _ = write!(stderr, "{text}");
                    let _ = stderr.flush();
                } else {
                    let mut stdout = io::stdout().lock();
                    let _ = write!(stdout, "{text}");
                    let _ = stdout.flush();
                }
            }
            Action::EmitBytes { count, byte } => {
                let mut stdout = io::stdout().lock();
                let chunk_len = 32 * 1024;
                let mut line = vec![byte; chunk_len];
                if let Some(last) = line.last_mut() {
                    *last = b'\n';
                }
                let mut remaining = count;
                while remaining > 0 {
                    let take = remaining.min(line.len());
                    if take == line.len() {
                        let _ = stdout.write_all(&line);
                    } else {
                        let _ = stdout.write_all(&line[..take.saturating_sub(1)]);
                        let _ = stdout.write_all(b"\n");
                    }
                    remaining -= take;
                }
                let _ = stdout.flush();
            }
            Action::SleepMs { ms } => {
                thread::sleep(Duration::from_millis(ms));
            }
            Action::AssertEnvAbsent { names } => {
                for name in names {
                    if env::var_os(&name).is_some() {
                        eprintln!("forbidden env var present: {name}");
                        return ExitCode::from(99);
                    }
                }
            }
            Action::AssertEnvEq { name, value } => {
                let actual = env::var(&name).unwrap_or_default();
                if actual != value {
                    eprintln!("env mismatch for {name}: expected `{value}`, got `{actual}`");
                    return ExitCode::from(98);
                }
            }
            Action::Usage {
                input_tokens,
                cached_input_tokens,
                output_tokens,
                reasoning_output_tokens,
                cost_microusd,
                cumulative,
            } => {
                emit_json(&json!({
                    "type": "usage",
                    "input_tokens": input_tokens,
                    "cached_input_tokens": cached_input_tokens,
                    "output_tokens": output_tokens,
                    "reasoning_output_tokens": reasoning_output_tokens,
                    "cost_microusd": cost_microusd,
                    "cumulative": cumulative,
                }));
            }
            Action::RateLimited {
                detail,
                retry_after_secs,
            } => {
                emit_json(&json!({
                    "type": "rate_limited",
                    "detail": detail,
                    "retry_after_secs": retry_after_secs,
                }));
            }
            Action::PermissionDenied { detail } => {
                emit_json(&json!({
                    "type": "permission_denied",
                    "detail": detail,
                }));
            }
            Action::Error { detail } => {
                emit_json(&json!({
                    "type": "error",
                    "detail": detail,
                }));
            }
            Action::Completed { ok, summary } => {
                emit_json(&json!({
                    "type": "completed",
                    "ok": ok,
                    "summary": summary,
                }));
            }
        }
    }

    let code = u8::try_from(script.exit_code).unwrap_or(1);
    ExitCode::from(code)
}
