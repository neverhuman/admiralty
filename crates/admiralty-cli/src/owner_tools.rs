//! Owner-tier authenticated MCP (`2026-07-28` with `2025-11-25` compatibility) and CLI JSON facade.
//!
//! Strictly isolated from worker `agent-tools`:
//! - Authenticates with the owner server bearer token (`--token-file` or `ADMIRALTY_OWNER_TOKEN`),
//!   never with a scoped per-run worker token.
//! - Talks only to owner endpoints (`/hub/v1/*`, `/v2/harness/*`) over loopback.
//! - Exposes a closed, explicitly annotated tool catalog with `admiralty.*` names matching
//!   `isr.feed/v1` action references. No shell, SQL, or arbitrary HTTP passthrough.

use clap::{Args, Subcommand};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs::File,
    io::{self, BufRead, Read, Write},
    net::{SocketAddr, TcpStream},
    path::PathBuf,
    time::{Duration, Instant},
};

pub const MAX_OWNER_REQUEST_BYTES: usize = 64 * 1024;
const MAX_OWNER_REPLY_BYTES: usize = 2 * 1024 * 1024;
const OWNER_DEADLINE: Duration = Duration::from_secs(10);
pub const MCP_PROTOCOL_LATEST: &str = "2026-07-28";
pub const MCP_PROTOCOL_COMPAT: &str = "2025-11-25";

#[derive(Args)]
pub struct OwnerToolsArgs {
    /// Explicit loopback address of the local `admiraltyd` owner API.
    #[arg(long)]
    server: Option<SocketAddr>,
    /// Owner-only bearer token file (`0600`).
    #[arg(long)]
    token_file: Option<PathBuf>,
    #[command(subcommand)]
    command: OwnerToolsCommand,
}

#[derive(Subcommand)]
enum OwnerToolsCommand {
    /// Print the closed owner tool catalog (with JSON Schemas and MCP annotations).
    List,
    /// Execute one JSON `OwnerToolCall` from a bounded file.
    Call {
        #[arg(long)]
        file: PathBuf,
    },
    /// Serve MCP `2026-07-28` (with `2025-11-25` compatibility) JSON-RPC on stdin/stdout.
    Mcp,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OwnerToolCall {
    pub name: String,
    #[serde(default = "empty_object")]
    pub arguments: Value,
}

fn empty_object() -> Value {
    json!({})
}

struct ToolSpec {
    name: &'static str,
    description: &'static str,
    read_only: bool,
    destructive: bool,
    idempotent: bool,
    required: &'static [&'static str],
    optional: &'static [&'static str],
}

const OWNER_TOOLS: &[ToolSpec] = &[
    ToolSpec {
        name: "admiralty.hub_snapshot",
        description: "Fetch the current Admiralty isr.feed/v1 Hub snapshot (entities and leaves).",
        read_only: true,
        destructive: false,
        idempotent: true,
        required: &[],
        optional: &[],
    },
    ToolSpec {
        name: "admiralty.fleet_summary",
        description: "Read the current Admiralty harness fleet summary, host health, pools, and attention queue.",
        read_only: true,
        destructive: false,
        idempotent: true,
        required: &[],
        optional: &[],
    },
    ToolSpec {
        name: "admiralty.projects_list",
        description: "List enrolled harness projects and active lane counts.",
        read_only: true,
        destructive: false,
        idempotent: true,
        required: &[],
        optional: &[],
    },
    ToolSpec {
        name: "admiralty.orders_list",
        description: "List harness work orders, optionally filtered by state.",
        read_only: true,
        destructive: false,
        idempotent: true,
        required: &[],
        optional: &["state", "limit"],
    },
    ToolSpec {
        name: "admiralty.order_detail",
        description: "Inspect a single work order, its active plan, lanes, attempts, and verdicts.",
        read_only: true,
        destructive: false,
        idempotent: true,
        required: &["order_id"],
        optional: &[],
    },
    ToolSpec {
        name: "admiralty.order_plan_get",
        description: "Read a specific plan revision proposed for a work order.",
        read_only: true,
        destructive: false,
        idempotent: true,
        required: &["order_id", "plan_revision"],
        optional: &[],
    },
    ToolSpec {
        name: "admiralty.portfolio_what_if",
        description: "Preview non-preemptive capacity allocation and collapsed root-cause blockers without mutating fleet state.",
        read_only: true,
        destructive: false,
        idempotent: true,
        required: &[],
        optional: &["target_order_id", "boost_priority", "override_max_workers"],
    },
    ToolSpec {
        name: "admiralty.command_lookup",
        description: "Read-only lookup of a previously committed command receipt by command_id for disconnect reconciliation.",
        read_only: true,
        destructive: false,
        idempotent: true,
        required: &["command_id"],
        optional: &[],
    },
    ToolSpec {
        name: "admiralty.order_create_from_text",
        description: "Draft a new work order from natural-language intent using server defaults; always requires human plan review.",
        read_only: false,
        destructive: false,
        idempotent: true,
        required: &["command_id", "project_id", "title", "request_text"],
        optional: &["source_quote", "origin"],
    },
    ToolSpec {
        name: "admiralty.order_plan_start",
        description: "Transition a draft order into planning.",
        read_only: false,
        destructive: false,
        idempotent: true,
        required: &["command_id", "order_id", "expected_revision"],
        optional: &["origin"],
    },
    ToolSpec {
        name: "admiralty.order_approve",
        description: "Approve a proposed plan revision with strict revision and optional subject_digest CAS.",
        read_only: false,
        destructive: true,
        idempotent: true,
        required: &["command_id", "order_id", "expected_revision"],
        optional: &["plan_revision", "origin"],
    },
    ToolSpec {
        name: "admiralty.order_reject",
        description: "Reject a proposed plan revision with strict revision CAS.",
        read_only: false,
        destructive: true,
        idempotent: true,
        required: &["command_id", "order_id", "expected_revision"],
        optional: &["reason", "origin"],
    },
    ToolSpec {
        name: "admiralty.order_pause",
        description: "Pause a running work order without discarding worktrees.",
        read_only: false,
        destructive: false,
        idempotent: true,
        required: &["command_id", "order_id", "expected_revision"],
        optional: &["reason", "origin"],
    },
    ToolSpec {
        name: "admiralty.order_resume",
        description: "Resume a paused or blocked work order.",
        read_only: false,
        destructive: false,
        idempotent: true,
        required: &["command_id", "order_id", "expected_revision"],
        optional: &["reason", "origin"],
    },
    ToolSpec {
        name: "admiralty.order_cancel",
        description: "Cancel a work order, stopping active workers and retiring held writer lanes.",
        read_only: false,
        destructive: true,
        idempotent: true,
        required: &["command_id", "order_id", "expected_revision"],
        optional: &["reason", "origin"],
    },
    ToolSpec {
        name: "admiralty.order_note",
        description: "Attach an operator steering note to an order.",
        read_only: false,
        destructive: false,
        idempotent: true,
        required: &["command_id", "order_id", "note"],
        optional: &["origin"],
    },
    ToolSpec {
        name: "admiralty.order_land",
        description: "Request final landing/delivery for an order.",
        read_only: false,
        destructive: true,
        idempotent: true,
        required: &["command_id", "order_id", "expected_revision"],
        optional: &["reason", "origin"],
    },
    ToolSpec {
        name: "admiralty.task_retry",
        description: "Request retry of a specific task within an order.",
        read_only: false,
        destructive: true,
        idempotent: true,
        required: &["command_id", "order_id", "task_id"],
        optional: &["reason", "origin"],
    },
];

pub fn owner_tool_catalog() -> Value {
    let origin_schema = json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["channel"],
        "properties": {
            "channel": { "type": "string", "minLength": 1, "maxLength": 64 },
            "reference": { "type": "string", "maxLength": 256 },
            "sha256": { "type": "string", "maxLength": 128 },
            "subject_digest": { "type": "string", "maxLength": 128 }
        }
    });
    let tools: Vec<Value> = OWNER_TOOLS
        .iter()
        .map(|spec| {
            let mut props = serde_json::Map::new();
            for &key in spec.required.iter().chain(spec.optional.iter()) {
                let schema = match key {
                    "plan_revision" | "limit" | "override_max_workers" => {
                        json!({"type": "integer", "minimum": 1, "maximum": 256})
                    }
                    "boost_priority" => json!({"type": "integer", "minimum": 0, "maximum": 100}),
                    "origin" => origin_schema.clone(),
                    "deliver" => json!({"type": "string", "enum": ["pull_request", "branch_only", "local_fast_forward"]}),
                    _ => json!({"type": "string", "minLength": 1, "maxLength": 8192}),
                };
                props.insert(key.to_owned(), schema);
            }
            json!({
                "name": spec.name,
                "description": spec.description,
                "inputSchema": {
                    "type": "object",
                    "properties": props,
                    "required": spec.required,
                    "additionalProperties": false,
                },
                "annotations": {
                    "readOnlyHint": spec.read_only,
                    "destructiveHint": spec.destructive,
                    "idempotentHint": spec.idempotent,
                    "openWorldHint": false,
                }
            })
        })
        .collect();
    json!({ "tools": tools })
}

fn find_spec(name: &str) -> Option<&'static ToolSpec> {
    OWNER_TOOLS.iter().find(|s| s.name == name)
}

fn invalid(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg.into())
}

fn validate_call(call: &OwnerToolCall) -> io::Result<&'static ToolSpec> {
    admiralty_core::limits::bounded_json_size(call, MAX_OWNER_REQUEST_BYTES)
        .map_err(|_| invalid("owner tool request exceeds 64 KiB bound"))?;
    let spec = find_spec(&call.name)
        .ok_or_else(|| invalid(format!("unknown owner tool '{}'", call.name)))?;
    let args = call
        .arguments
        .as_object()
        .ok_or_else(|| invalid("tool arguments must be a JSON object"))?;
    for &req in spec.required {
        if !args.contains_key(req) {
            return Err(invalid(format!("missing required argument '{req}'")));
        }
    }
    if spec.required.contains(&"expected_revision") {
        serde_json::from_value::<admiralty_core::interfaces::DecimalU64>(
            args["expected_revision"].clone(),
        )
        .map_err(|_| invalid("expected_revision must be a canonical decimal u64 string"))?;
    }
    for key in args.keys() {
        if !spec.required.contains(&key.as_str()) && !spec.optional.contains(&key.as_str()) {
            return Err(invalid(format!("unknown tool argument '{key}'")));
        }
    }
    Ok(spec)
}

pub struct OwnerClient {
    server: SocketAddr,
    token: String,
}

impl OwnerClient {
    pub fn new(server: SocketAddr, token: String) -> io::Result<Self> {
        if !server.ip().is_loopback()
            || !(32..=4096).contains(&token.len())
            || !token.bytes().all(|b| b.is_ascii_graphic())
        {
            return Err(invalid(
                "loopback address and valid owner bearer credential (>= 32 chars) required",
            ));
        }
        Ok(Self { server, token })
    }

    pub fn call(&self, call: &OwnerToolCall) -> io::Result<Value> {
        let _ = validate_call(call)?;
        let args = call
            .arguments
            .as_object()
            .ok_or_else(|| invalid("arguments must be an object"))?;

        let str_arg = |k: &str| -> io::Result<&str> {
            args.get(k)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty() && !s.contains(['/', '?', '#', '\0']))
                .ok_or_else(|| invalid(format!("invalid path argument '{k}'")))
        };

        let (method, path, body): (&str, String, Option<Value>) = match call.name.as_str() {
            "admiralty.hub_snapshot" => ("GET", "/hub/v1/snapshot".into(), None),
            "admiralty.fleet_summary" => ("GET", "/v2/harness/summary".into(), None),
            "admiralty.projects_list" => ("GET", "/v2/harness/projects".into(), None),
            "admiralty.orders_list" => {
                let mut qs = Vec::new();
                if let Some(st) = args.get("state").and_then(Value::as_str) {
                    qs.push(format!("state={}", percent_encode(st.as_bytes())));
                }
                if let Some(lim) = args.get("limit").and_then(Value::as_u64) {
                    qs.push(format!("limit={lim}"));
                }
                let q = if qs.is_empty() {
                    String::new()
                } else {
                    format!("?{}", qs.join("&"))
                };
                ("GET", format!("/v2/harness/orders{q}"), None)
            }
            "admiralty.order_detail" => (
                "GET",
                format!("/v2/harness/orders/{}", str_arg("order_id")?),
                None,
            ),
            "admiralty.order_plan_get" => {
                let oid = str_arg("order_id")?;
                let rev = args
                    .get("plan_revision")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| invalid("plan_revision must be positive integer"))?;
                ("GET", format!("/v2/harness/orders/{oid}/plans/{rev}"), None)
            }
            "admiralty.portfolio_what_if" => (
                "POST",
                "/v2/harness/portfolio/what-if".into(),
                Some(json!({
                    "target_order_id": args.get("target_order_id").cloned().unwrap_or(Value::Null),
                    "extra_order": Value::Null,
                    "boost_priority": args.get("boost_priority").cloned().unwrap_or(Value::Null),
                    "override_max_workers": args.get("override_max_workers").cloned().unwrap_or(Value::Null),
                })),
            ),
            "admiralty.command_lookup" => (
                "GET",
                format!(
                    "/v2/harness/commands/{}",
                    percent_encode(str_arg("command_id")?.as_bytes())
                ),
                None,
            ),
            "admiralty.order_create_from_text" => (
                "POST",
                "/v2/harness/orders/from-text".into(),
                Some(Value::Object(args.clone())),
            ),
            "admiralty.order_plan_start" => {
                let oid = str_arg("order_id")?;
                (
                    "POST",
                    format!("/v2/harness/orders/{oid}/plan"),
                    Some(order_cmd_body(args)),
                )
            }
            "admiralty.order_approve" => {
                let oid = str_arg("order_id")?;
                (
                    "POST",
                    format!("/v2/harness/orders/{oid}/approve"),
                    Some(order_cmd_body(args)),
                )
            }
            "admiralty.order_reject" => {
                let oid = str_arg("order_id")?;
                (
                    "POST",
                    format!("/v2/harness/orders/{oid}/reject"),
                    Some(order_cmd_body(args)),
                )
            }
            "admiralty.order_pause" => {
                let oid = str_arg("order_id")?;
                (
                    "POST",
                    format!("/v2/harness/orders/{oid}/pause"),
                    Some(order_cmd_body(args)),
                )
            }
            "admiralty.order_resume" => {
                let oid = str_arg("order_id")?;
                (
                    "POST",
                    format!("/v2/harness/orders/{oid}/resume"),
                    Some(order_cmd_body(args)),
                )
            }
            "admiralty.order_cancel" => {
                let oid = str_arg("order_id")?;
                (
                    "POST",
                    format!("/v2/harness/orders/{oid}/cancel"),
                    Some(order_cmd_body(args)),
                )
            }
            "admiralty.order_note" => {
                let oid = str_arg("order_id")?;
                (
                    "POST",
                    format!("/v2/harness/orders/{oid}/note"),
                    Some(order_cmd_body(args)),
                )
            }
            "admiralty.order_land" => {
                let oid = str_arg("order_id")?;
                (
                    "POST",
                    format!("/v2/harness/orders/{oid}/land"),
                    Some(order_cmd_body(args)),
                )
            }
            "admiralty.task_retry" => {
                let tid = str_arg("task_id")?;
                let mut payload = serde_json::Map::new();
                for k in ["command_id", "order_id", "reason", "origin"] {
                    if let Some(v) = args.get(k) {
                        payload.insert(k.into(), v.clone());
                    }
                }
                (
                    "POST",
                    format!("/v2/harness/tasks/{tid}/retry"),
                    Some(Value::Object(payload)),
                )
            }
            _ => return Err(invalid("unknown owner tool")),
        };

        self.http_json(method, &path, body.as_ref())
    }

    fn http_json(&self, method: &str, path: &str, body: Option<&Value>) -> io::Result<Value> {
        let body_bytes = match body {
            Some(v) => serde_json::to_vec(v)?,
            None => Vec::new(),
        };
        let deadline = Instant::now() + OWNER_DEADLINE;
        let mut stream = TcpStream::connect_timeout(&self.server, OWNER_DEADLINE)?;
        let header = format!(
            "{method} {path} HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            self.server,
            self.token,
            body_bytes.len()
        );
        let mut req = header.into_bytes();
        req.extend_from_slice(&body_bytes);
        let mut pending = req.as_slice();
        while !pending.is_empty() {
            stream.set_write_timeout(Some(remaining(deadline)?))?;
            let n = stream.write(pending)?;
            if n == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            pending = &pending[n..];
        }
        let mut reply = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            stream.set_read_timeout(Some(remaining(deadline)?))?;
            let n = stream.read(&mut buf)?;
            if n == 0 {
                break;
            }
            if reply.len() + n > MAX_OWNER_REPLY_BYTES {
                return Err(invalid("owner API reply exceeds 2 MiB bound"));
            }
            reply.extend_from_slice(&buf[..n]);
        }
        decode_http_reply(&reply)
    }
}

fn order_cmd_body(args: &serde_json::Map<String, Value>) -> Value {
    let mut payload = serde_json::Map::new();
    for k in [
        "command_id",
        "expected_revision",
        "plan_revision",
        "reason",
        "note",
        "origin",
    ] {
        if let Some(v) = args.get(k) {
            payload.insert(k.into(), v.clone());
        }
    }
    Value::Object(payload)
}

fn remaining(deadline: Instant) -> io::Result<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
        .ok_or_else(|| io::ErrorKind::TimedOut.into())
}

fn percent_encode(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-._~".contains(b) {
                char::from(*b).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

fn decode_http_reply(reply: &[u8]) -> io::Result<Value> {
    let split = reply
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .filter(|n| *n <= 16 * 1024)
        .ok_or_else(|| invalid("invalid HTTP response headers"))?;
    let head =
        std::str::from_utf8(&reply[..split]).map_err(|_| invalid("invalid UTF-8 headers"))?;
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| invalid("missing HTTP status code"))?;
    let body = &reply[split + 4..];
    if !(200..300).contains(&status) {
        let detail = match serde_json::from_slice::<Value>(body) {
            Ok(value) => value.to_string(),
            Err(_) => String::from_utf8_lossy(body).trim().to_owned(),
        };
        return Err(io::Error::other(format!(
            "admiralty owner API returned HTTP {status}: {detail}"
        )));
    }
    serde_json::from_slice(body)
        .map_err(|err| invalid(format!("invalid JSON owner API reply: {err}")))
}

#[derive(Default)]
pub struct OwnerMcpSession {
    initialized: bool,
    ready: bool,
}

impl OwnerMcpSession {
    pub fn handle(
        &mut self,
        request: Value,
        call: impl FnOnce(&OwnerToolCall) -> io::Result<Value>,
    ) -> Option<Value> {
        let id = request.get("id").cloned().unwrap_or(Value::Null);
        let err = |code: i64, message: &str| json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } });
        if admiralty_core::limits::bounded_json_size(&request, MAX_OWNER_REQUEST_BYTES).is_err()
            || request.get("jsonrpc").and_then(Value::as_str) != Some("2.0")
            || !request.is_object()
        {
            return Some(err(-32600, "Invalid bounded JSON-RPC request"));
        }
        let method = request.get("method").and_then(Value::as_str).unwrap_or("");
        match method {
            "initialize" => {
                let requested = request
                    .get("params")
                    .and_then(|p| p.get("protocolVersion"))
                    .and_then(Value::as_str)
                    .unwrap_or(MCP_PROTOCOL_LATEST);
                let negotiated = if requested == MCP_PROTOCOL_COMPAT {
                    MCP_PROTOCOL_COMPAT
                } else {
                    MCP_PROTOCOL_LATEST
                };
                self.initialized = true;
                Some(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "protocolVersion": negotiated,
                        "capabilities": { "tools": { "listChanged": false } },
                        "serverInfo": {
                            "name": "admiralty-owner-tools",
                            "version": env!("CARGO_PKG_VERSION"),
                        }
                    }
                }))
            }
            "notifications/initialized" => {
                if self.initialized {
                    self.ready = true;
                }
                None
            }
            "ping" => Some(json!({ "jsonrpc": "2.0", "id": id, "result": {} })),
            "tools/list" => {
                if !self.initialized {
                    return Some(err(-32002, "Session not initialized"));
                }
                Some(json!({ "jsonrpc": "2.0", "id": id, "result": owner_tool_catalog() }))
            }
            "tools/call" => {
                if !self.initialized {
                    return Some(err(-32002, "Session not initialized"));
                }
                let params = request.get("params").cloned().unwrap_or(Value::Null);
                let name = params
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let arguments = match params.get("arguments") {
                    Some(value) => value.clone(),
                    None => Value::Object(serde_json::Map::new()),
                };
                let tc = OwnerToolCall { name, arguments };
                match call(&tc) {
                    Ok(payload) => match serde_json::to_string(&payload) {
                        Ok(text) => Some(json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "content": [{ "type": "text", "text": text }],
                                "structuredContent": payload,
                                "isError": false
                            }
                        })),
                        Err(e) => Some(err(
                            -32603,
                            &format!("Failed to serialize tool payload: {e}"),
                        )),
                    },
                    Err(e) => Some(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "content": [{ "type": "text", "text": e.to_string() }],
                            "isError": true
                        }
                    })),
                }
            }
            _ => {
                if request.get("id").is_none() {
                    None
                } else {
                    Some(err(-32601, "Method not found"))
                }
            }
        }
    }
}

pub fn serve_owner_stdio(
    client: &OwnerClient,
    mut reader: impl BufRead,
    mut writer: impl Write,
) -> io::Result<()> {
    let mut session = OwnerMcpSession::default();
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.len() > MAX_OWNER_REQUEST_BYTES {
            let resp = json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": { "code": -32600, "message": "Request exceeds 64 KiB bound" }
            });
            writeln!(writer, "{}", serde_json::to_string(&resp)?)?;
            writer.flush()?;
            continue;
        }
        let req: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(_) => {
                let resp = json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": { "code": -32700, "message": "Parse error" }
                });
                writeln!(writer, "{}", serde_json::to_string(&resp)?)?;
                writer.flush()?;
                continue;
            }
        };
        if let Some(reply) = session.handle(req, |call| client.call(call)) {
            writeln!(writer, "{}", serde_json::to_string(&reply)?)?;
            writer.flush()?;
        }
    }
    Ok(())
}

impl OwnerToolsArgs {
    pub fn run(self) -> crate::CliResult<()> {
        if matches!(self.command, OwnerToolsCommand::List) {
            return crate::print_json(owner_tool_catalog());
        }
        let server = self
            .server
            .ok_or("--server is required for owner operations")?;
        let token = match self.token_file {
            Some(path) => admiralty_server::startup::read_private_token(&path)?,
            None => std::env::var("ADMIRALTY_OWNER_TOKEN")
                .or_else(|_| std::env::var("ADMIRALTY_TOKEN"))
                .map_err(|_| "--token-file or ADMIRALTY_OWNER_TOKEN is required")?,
        };
        let client = OwnerClient::new(server, token)?;
        match self.command {
            OwnerToolsCommand::List => unreachable!(),
            OwnerToolsCommand::Call { file } => {
                let mut bytes = Vec::new();
                File::open(file)?
                    .take((MAX_OWNER_REQUEST_BYTES + 1) as u64)
                    .read_to_end(&mut bytes)?;
                if bytes.len() > MAX_OWNER_REQUEST_BYTES {
                    return Err("owner tool request exceeds 64 KiB limit".into());
                }
                let call: OwnerToolCall = serde_json::from_slice(&bytes)?;
                crate::print_json(client.call(&call)?)
            }
            OwnerToolsCommand::Mcp => {
                serve_owner_stdio(&client, io::stdin().lock(), io::stdout().lock())?;
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owner_mutations_require_a_canonical_revision_before_io() {
        for spec in OWNER_TOOLS
            .iter()
            .filter(|spec| spec.required.contains(&"expected_revision"))
        {
            let mut call = OwnerToolCall {
                name: spec.name.into(),
                arguments: json!({"command_id": "cmd", "order_id": "ord"}),
            };
            assert!(validate_call(&call).is_err());
            for bad in [
                Value::Null,
                json!(1),
                json!(""),
                json!("01"),
                json!("18446744073709551616"),
            ] {
                call.arguments["expected_revision"] = bad;
                assert!(validate_call(&call).is_err(), "{}", spec.name);
            }
            call.arguments["expected_revision"] = json!("1");
            assert!(validate_call(&call).is_ok(), "{}", spec.name);
        }
    }

    #[test]
    fn owner_catalog_is_disjoint_from_worker_tools_and_supports_latest_mcp() {
        let catalog = owner_tool_catalog();
        let tools = catalog["tools"].as_array().expect("tools array");
        assert!(tools.len() >= 15);
        for t in tools {
            let name = t["name"].as_str().expect("name");
            assert!(
                name.starts_with("admiralty."),
                "owner tool must be prefixed: {name}"
            );
            assert!(t["annotations"]["readOnlyHint"].is_boolean());
            assert!(t["annotations"]["destructiveHint"].is_boolean());
            assert!(!name.contains("handoff_submit"));
            assert!(!name.contains("inbox_pending"));
        }

        let mut session = OwnerMcpSession::default();
        let init = session
            .handle(
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2026-07-28"}}),
                |_| unreachable!(),
            )
            .expect("init reply");
        assert_eq!(init["result"]["protocolVersion"], "2026-07-28");

        let mut legacy = OwnerMcpSession::default();
        let init_fb = legacy
            .handle(
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-11-25"}}),
                |_| unreachable!(),
            )
            .expect("fallback init reply");
        assert_eq!(init_fb["result"]["protocolVersion"], "2025-11-25");

        let list = session
            .handle(
                json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
                |_| unreachable!(),
            )
            .expect("list reply");
        assert_eq!(
            list["result"]["tools"].as_array().expect("list").len(),
            tools.len()
        );
    }
}
