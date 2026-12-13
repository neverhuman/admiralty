//! Authenticated `/v2/harness/*` REST + SSE control routes and scoped per-run
//! MCP worker tool routes (`/v2/agents/inbox/{handoff-submit,question-ask,note-add,dependency-handoff}`).
//!
//! Mounted **only** when `--harness-config <path>` is configured on `admiraltyd`.
//! When absent, `/v2/harness/*` returns `404 Not Found` for all HTTP methods without
//! revealing configuration state or altering legacy `/v1/*` / `/v2/fleet` behavior.

use admiralty_core::{
    ProjectId, RootId, TaskId,
    harness::{
        CommandOrigin, HARNESS_SCHEMA_VERSION, HarnessAgentEvent, HarnessApprovalMode,
        HarnessCommandReceiptResponse, HarnessCreateOrderFromTextRequest,
        HarnessCreateOrderRequest, HarnessDeliverMode, HarnessHandoffStatus, HarnessLaneState,
        HarnessOrderBudget, HarnessOrderCommandRequest, HarnessOrderEvent, HarnessOrderRecord,
        HarnessOrderSpec, HarnessOrderState, HarnessOrderTarget, HarnessOrdersListResponse,
        HarnessOutcomeSpec, HarnessPlanResponse, HarnessProjectsResponse,
        HarnessRegisterProjectRequest, HarnessRunEventsResponse, HarnessSseEventPayload,
        HarnessTaskRetryRequest, HarnessWorkerHandoff,
    },
    hub_feed::{attention_item_digest, order_digest},
    interfaces::DecimalU64,
};
use admiralty_harness::{Admiral, AdmiralError, Executor, WorkerTokenScope};
use admiralty_store::{
    StoreError,
    harness::{HarnessCommand, HarnessCommandEnvelope, HarnessQuery, HarnessQueryResult},
};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path as RoutePath, Query, Request, State},
    http::{HeaderMap, StatusCode, header},
    middleware::{self, Next},
    response::{
        IntoResponse, Response, Sse,
        sse::{Event, KeepAlive},
    },
    routing::{any, get, post},
};
use serde::{Deserialize, Serialize};
use std::{collections::VecDeque, convert::Infallible, sync::Arc, time::Duration};
use tokio::sync::{Semaphore, watch};

pub const MAX_HARNESS_BODY_BYTES: usize = 256 * 1024;
pub const MAX_WORKER_TOOL_BODY_BYTES: usize = 16 * 1024;
const MAX_HARNESS_STREAMS: usize = 16;

#[derive(Clone)]
pub struct HarnessRouteState {
    pub admiral: Arc<Admiral>,
    pub token: String,
    pub reads: Arc<Semaphore>,
    pub streams: Arc<Semaphore>,
    pub shutdown: watch::Receiver<bool>,
}

impl HarnessRouteState {
    pub fn new(admiral: Arc<Admiral>, token: String, shutdown: watch::Receiver<bool>) -> Self {
        Self {
            admiral,
            token,
            reads: Arc::new(Semaphore::new(16)),
            streams: Arc::new(Semaphore::new(MAX_HARNESS_STREAMS)),
            shutdown,
        }
    }
}

/// Builds the `/v2/harness` router. When `state` is `None`, returns a closed
/// router answering `404 Not Found` for every method and sub-path.
pub fn router(state: Option<HarnessRouteState>) -> Router {
    let Some(state) = state else {
        let disabled = || async {
            no_store_json(
                StatusCode::NOT_FOUND,
                serde_json::json!({"error": "harness_not_configured"}),
            )
        };
        return Router::new()
            .route("/", any(disabled))
            .route("/{*path}", any(disabled))
            .fallback(disabled);
    };

    Router::new()
        .route("/summary", get(summary))
        .route("/projects", get(list_projects).post(register_project))
        .route("/projects/{id}/worktrees", get(project_worktrees))
        .route("/orders", get(list_orders).post(create_order))
        .route("/orders/from-text", post(create_order_from_text))
        .route("/portfolio/what-if", post(portfolio_what_if))
        .route("/commands/{command_id}", get(command_lookup))
        .route("/orders/{id}", get(order_detail))
        .route("/orders/{id}/plans/{rev}", get(order_plan))
        .route("/orders/{id}/plan", post(plan_order))
        .route("/orders/{id}/approve", post(approve_order))
        .route("/orders/{id}/reject", post(reject_order))
        .route("/orders/{id}/pause", post(pause_order))
        .route("/orders/{id}/resume", post(resume_order))
        .route("/orders/{id}/cancel", post(cancel_order))
        .route("/orders/{id}/note", post(note_order))
        .route("/orders/{id}/land", post(land_order))
        .route("/tasks/{task_id}/retry", post(retry_task))
        .route("/agents", get(agents_overview))
        .route("/runs/{run_id}/events", get(run_events))
        .route("/events", get(harness_events_sse))
        .layer(DefaultBodyLimit::max(MAX_HARNESS_BODY_BYTES))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            harness_access_gate,
        ))
        .fallback(|| async {
            no_store_json(
                StatusCode::NOT_FOUND,
                serde_json::json!({"error": "harness_route_not_found"}),
            )
        })
        .with_state(state)
}

/// Builds scoped per-run MCP worker tool routes mounted at `/v2/agents/inbox`.
///
/// Paths are disjoint from existing coordination inbox routes (`pending`, `context`,
/// `application-ack`, `send`, `ack-pending`) and authenticate strictly against the
/// short-lived in-memory [`admiralty_harness::WorkerTokenRegistry`].
pub fn worker_tools_router(admiral: Arc<Admiral>) -> Router {
    let state = WorkerToolsState {
        admiral,
        capacity: Arc::new(Semaphore::new(16)),
    };
    Router::new()
        .route(
            "/v2/agents/inbox/handoff-submit",
            post(worker_handoff_submit),
        )
        .route("/v2/agents/inbox/question-ask", post(worker_question_ask))
        .route("/v2/agents/inbox/note-add", post(worker_note_add))
        .route(
            "/v2/agents/inbox/dependency-handoff",
            get(worker_dependency_handoff_get),
        )
        .layer(DefaultBodyLimit::max(MAX_WORKER_TOOL_BODY_BYTES))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            worker_token_gate,
        ))
        .with_state(state)
}

fn no_store_json(status: StatusCode, body: serde_json::Value) -> Response {
    let mut response = (status, Json(body)).into_response();
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    response
}

fn ok_no_store<T: Serialize>(value: T) -> Response {
    let mut response = (StatusCode::OK, Json(value)).into_response();
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    response
}

fn api_error(status: StatusCode, message: impl ToString) -> Response {
    no_store_json(status, serde_json::json!({"error": message.to_string()}))
}

fn map_store_error(err: StoreError) -> Response {
    match err {
        StoreError::Invalid(msg) => {
            if msg.contains("reused with different payload")
                || msg.contains("stale ")
                || msg.contains("harness invariant constraint violated")
            {
                api_error(StatusCode::CONFLICT, msg)
            } else if msg.contains("unknown harness order") || msg.contains("not found") {
                api_error(StatusCode::NOT_FOUND, msg)
            } else if msg.contains("illegal harness state transition") {
                api_error(StatusCode::CONFLICT, msg)
            } else {
                api_error(StatusCode::UNPROCESSABLE_ENTITY, msg)
            }
        }
        StoreError::SourceCollision { .. } => {
            api_error(StatusCode::CONFLICT, "command identity collision")
        }
        StoreError::Closed => api_error(StatusCode::SERVICE_UNAVAILABLE, "store unavailable"),
        other => api_error(StatusCode::INTERNAL_SERVER_ERROR, other.to_string()),
    }
}

fn map_admiral_error(err: AdmiralError) -> Response {
    match err {
        AdmiralError::Store(e) => map_store_error(e),
        AdmiralError::Invalid(msg) => api_error(StatusCode::BAD_REQUEST, msg),
        AdmiralError::Config(msg) => api_error(StatusCode::INTERNAL_SERVER_ERROR, msg),
        AdmiralError::Captain(e) => api_error(StatusCode::UNPROCESSABLE_ENTITY, e.to_string()),
    }
}

fn single_header<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    if headers.get_all(name).iter().count() != 1 {
        return None;
    }
    headers.get(name)?.to_str().ok()
}

fn loopback_origin_allowed(headers: &HeaderMap) -> bool {
    let Some(origin_val) = headers.get(header::ORIGIN) else {
        return true;
    };
    if headers.get_all(header::ORIGIN).iter().count() != 1 {
        return false;
    }
    let Ok(origin) = origin_val.to_str() else {
        return false;
    };
    let Some(authority) = origin.strip_prefix("http://") else {
        return false;
    };
    let is_loopback = authority.starts_with("127.0.0.1:")
        || authority.starts_with("localhost:")
        || authority.starts_with("[::1]:")
        || authority == "127.0.0.1"
        || authority == "localhost"
        || authority == "[::1]";
    if !is_loopback {
        return false;
    }
    if let Some(host) = single_header(headers, header::HOST.as_str()) {
        // Browser Origin authority should match loopback Host (or localhost <-> 127.0.0.1 on same port).
        if host == authority {
            return true;
        }
        let host_is_loopback = host.starts_with("127.0.0.1:")
            || host.starts_with("localhost:")
            || host.starts_with("[::1]:");
        return host_is_loopback;
    }
    true
}

async fn harness_access_gate(
    State(state): State<HarnessRouteState>,
    request: Request,
    next: Next,
) -> Response {
    if request
        .headers()
        .get_all(header::AUTHORIZATION)
        .iter()
        .count()
        != 1
    {
        return api_error(StatusCode::UNAUTHORIZED, "bearer authentication required");
    }
    let provided = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    if !provided
        .is_some_and(|p| crate::telemetry::constant_time_eq(p.as_bytes(), state.token.as_bytes()))
    {
        return api_error(StatusCode::UNAUTHORIZED, "bearer authentication required");
    }
    if !loopback_origin_allowed(request.headers()) {
        return api_error(StatusCode::FORBIDDEN, "non-loopback origin denied");
    }
    if request
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<usize>().ok())
        .is_some_and(|len| len > MAX_HARNESS_BODY_BYTES)
    {
        return api_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "harness request exceeds 256 KiB bound",
        );
    }
    next.run(request).await
}

async fn summary(State(state): State<HarnessRouteState>) -> Result<Response, Response> {
    let _permit = state
        .reads
        .acquire()
        .await
        .map_err(|_| api_error(StatusCode::SERVICE_UNAVAILABLE, "read capacity unavailable"))?;
    let admiral = Arc::clone(&state.admiral);
    let data = tokio::task::spawn_blocking(move || admiral.summary())
        .await
        .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "summary task failed"))?
        .map_err(map_admiral_error)?;
    Ok(ok_no_store(data))
}

async fn list_projects(State(state): State<HarnessRouteState>) -> Result<Response, Response> {
    let _permit = state
        .reads
        .acquire()
        .await
        .map_err(|_| api_error(StatusCode::SERVICE_UNAVAILABLE, "read capacity unavailable"))?;
    let admiral = Arc::clone(&state.admiral);
    let projects = tokio::task::spawn_blocking(move || admiral.projects_list())
        .await
        .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "projects task failed"))?
        .map_err(map_admiral_error)?;
    Ok(ok_no_store(HarnessProjectsResponse {
        schema_version: HARNESS_SCHEMA_VERSION,
        projects,
    }))
}

async fn register_project(
    State(state): State<HarnessRouteState>,
    Json(body): Json<HarnessRegisterProjectRequest>,
) -> Result<Response, Response> {
    let admiral = Arc::clone(&state.admiral);
    let receipt = tokio::task::spawn_blocking(move || {
        let now = admiral.clock().now_utc().to_rfc3339();
        let config_json = serde_json::json!({
            "max_active_lanes": body.max_active_lanes.unwrap_or(8),
        })
        .to_string();
        admiral.store().harness(HarnessCommandEnvelope {
            command_id: body.command_id,
            observed_utc: now,
            command: HarnessCommand::RegisterProject {
                project_id: body.project_id,
                repo_path: body.repo_path,
                base_ref: body.base_ref,
                config_json,
            },
        })
    })
    .await
    .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "register project failed"))?
    .map_err(map_store_error)?;
    Ok(ok_no_store(receipt_response(receipt, None)))
}

async fn project_worktrees(
    State(state): State<HarnessRouteState>,
    RoutePath(id): RoutePath<String>,
) -> Result<Response, Response> {
    let project_id =
        ProjectId::new(id).map_err(|_| api_error(StatusCode::BAD_REQUEST, "invalid project id"))?;
    let _permit = state
        .reads
        .acquire()
        .await
        .map_err(|_| api_error(StatusCode::SERVICE_UNAVAILABLE, "read capacity unavailable"))?;
    let admiral = Arc::clone(&state.admiral);
    let resp = tokio::task::spawn_blocking(move || admiral.project_worktrees(&project_id))
        .await
        .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "worktrees task failed"))?
        .map_err(map_admiral_error)?;
    Ok(ok_no_store(resp))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OrdersListQuery {
    state: Option<HarnessOrderState>,
    limit: Option<usize>,
}

async fn list_orders(
    State(state): State<HarnessRouteState>,
    Query(query): Query<OrdersListQuery>,
) -> Result<Response, Response> {
    let _permit = state
        .reads
        .acquire()
        .await
        .map_err(|_| api_error(StatusCode::SERVICE_UNAVAILABLE, "read capacity unavailable"))?;
    let admiral = Arc::clone(&state.admiral);
    let limit = query.limit.unwrap_or(100).clamp(1, 256);
    let resp = tokio::task::spawn_blocking(move || {
        let orders = admiral.query_orders(query.state, limit)?;
        let (recovery_generation, last_event_seq) = admiral.cursor_pair()?;
        Ok::<_, AdmiralError>(HarnessOrdersListResponse {
            schema_version: HARNESS_SCHEMA_VERSION,
            orders,
            recovery_generation,
            last_event_seq,
        })
    })
    .await
    .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "list orders failed"))?
    .map_err(map_admiral_error)?;
    Ok(ok_no_store(resp))
}

fn check_subject_digest(
    admiral: &Admiral,
    order: &HarnessOrderRecord,
    origin: Option<&CommandOrigin>,
) -> Result<(), StoreError> {
    let Some(expected) = origin
        .and_then(|o| o.subject_digest.as_deref())
        .filter(|s| !s.is_empty())
    else {
        return Ok(());
    };
    let current = order_digest(order);
    if current == expected {
        return Ok(());
    }
    if let Ok(summary) = admiral.summary()
        && summary.attention.iter().any(|item| {
            item.order_id.as_deref() == Some(order.order_id.as_str())
                && attention_item_digest(item) == expected
        })
    {
        return Ok(());
    }
    Err(StoreError::Invalid(format!(
        "stale subject_digest for order {}: expected {expected}, current {current}",
        order.order_id
    )))
}

fn wrap_with_origin(
    command: HarnessCommand,
    order_id: &str,
    action: &str,
    origin: Option<CommandOrigin>,
) -> HarnessCommand {
    match origin {
        Some(origin) => HarnessCommand::CommitWithOrigin {
            action: action.to_owned(),
            order_id: order_id.to_owned(),
            origin,
            inner: Box::new(command),
        },
        None => command,
    }
}

async fn create_order(
    State(state): State<HarnessRouteState>,
    Json(body): Json<HarnessCreateOrderRequest>,
) -> Result<Response, Response> {
    let admiral = Arc::clone(&state.admiral);
    let receipt = tokio::task::spawn_blocking(move || {
        let now = admiral.clock().now_utc().to_rfc3339();
        let order_id = body.spec.order_id.clone();
        let command = wrap_with_origin(
            HarnessCommand::CreateOrder { spec: body.spec },
            &order_id,
            "create_order",
            body.origin,
        );
        let receipt = admiral.store().harness(HarnessCommandEnvelope {
            command_id: body.command_id,
            observed_utc: now,
            command,
        })?;
        Ok::<_, StoreError>(receipt)
    })
    .await
    .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "create order failed"))?
    .map_err(map_store_error)?;
    Ok(ok_no_store(receipt_response(receipt, Some("draft".into()))))
}

/// Convenience intake for Jarvis / voice / CLI callers: derives a valid
/// `HarnessOrderSpec` from natural-language text using server-side project defaults
/// and **always** enforces `HarnessApprovalMode::Review` (never auto-approving).
async fn create_order_from_text(
    State(state): State<HarnessRouteState>,
    Json(body): Json<HarnessCreateOrderFromTextRequest>,
) -> Result<Response, Response> {
    let title = body.title.trim().to_owned();
    let request_text = body.request_text.trim().to_owned();
    if title.is_empty() || request_text.is_empty() {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "title and request_text must be non-empty",
        ));
    }
    let admiral = Arc::clone(&state.admiral);
    let (receipt, order_id) = tokio::task::spawn_blocking(move || {
        let now = admiral.clock().now_utc().to_rfc3339();
        // Resolve project base_ref and deliver mode from configured or registered projects.
        let cfg_proj = admiral
            .config()
            .projects
            .iter()
            .find(|p| p.id == body.project_id);
        let registered = admiral
            .projects_list()
            .ok()
            .and_then(|list| list.into_iter().find(|p| p.project_id == body.project_id));
        if cfg_proj.is_none() && registered.is_none() {
            return Err(StoreError::Invalid(format!(
                "unknown project {}",
                body.project_id.as_str()
            )));
        }
        let base_ref = cfg_proj
            .map(|p| p.base_ref.clone())
            .or_else(|| registered.map(|p| p.base_ref))
            .unwrap_or_else(|| "main".into());
        let deliver = cfg_proj
            .map(|p| p.deliver)
            .unwrap_or(HarnessDeliverMode::PullRequest);
        let order_id = {
            let short_hash = admiralty_core::content_digest(&serde_json::json!({
                "command_id": body.command_id,
                "project_id": body.project_id.as_str(),
                "title": title,
            }))
            .unwrap_or_else(|_| "00000000".into());
            let hex = short_hash.strip_prefix("sha256:").unwrap_or(&short_hash);
            let suffix: String = hex.chars().take(10).collect();
            format!("wo-{suffix}")
        };
        let root_id = RootId::new(format!("root-{order_id}"))
            .map_err(|e| StoreError::Invalid(e.to_string()))?;
        let spec = HarnessOrderSpec {
            schema_version: HARNESS_SCHEMA_VERSION,
            order_id: order_id.clone(),
            root_id,
            title: title.clone(),
            request_text: request_text.clone(),
            targets: vec![HarnessOrderTarget {
                project_id: body.project_id,
                base_ref,
                deliver,
            }],
            outcomes: vec![HarnessOutcomeSpec {
                id: "O1".into(),
                text: title,
                source_quote: body.source_quote,
            }],
            budget: HarnessOrderBudget {
                max_cost_microusd: DecimalU64::new(25_000_000),
                max_input_tokens: DecimalU64::new(5_000_000),
                max_output_tokens: DecimalU64::new(1_000_000),
                max_wall_secs: 3_600,
                max_total_attempts: 16,
            },
            // Always require human plan review for text/voice intake (never Auto).
            approval: HarnessApprovalMode::Review,
            requested_planner_profile: None,
            requested_worker_profile: None,
        };
        let command = wrap_with_origin(
            HarnessCommand::CreateOrder { spec },
            &order_id,
            "create_order_from_text",
            body.origin,
        );
        let receipt = admiral.store().harness(HarnessCommandEnvelope {
            command_id: body.command_id,
            observed_utc: now,
            command,
        })?;
        Ok::<_, StoreError>((receipt, order_id))
    })
    .await
    .map_err(|_| {
        api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "create order from text failed",
        )
    })?
    .map_err(map_store_error)?;
    let mut resp = serde_json::to_value(receipt_response(receipt, Some("draft".into())))
        .unwrap_or_else(|_| serde_json::json!({}));
    if let Some(obj) = resp.as_object_mut() {
        obj.insert("order_id".into(), serde_json::json!(order_id));
        obj.insert("approval".into(), serde_json::json!({"mode": "review"}));
    }
    Ok(ok_no_store(resp))
}

async fn portfolio_what_if(
    State(state): State<HarnessRouteState>,
    Json(body): Json<admiralty_harness::CapacityWhatIfInput>,
) -> Result<Response, Response> {
    let _permit = state
        .reads
        .acquire()
        .await
        .map_err(|_| api_error(StatusCode::SERVICE_UNAVAILABLE, "read capacity unavailable"))?;
    let admiral = Arc::clone(&state.admiral);
    let preview = tokio::task::spawn_blocking(move || admiral.portfolio_what_if(&body))
        .await
        .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "what-if task failed"))?
        .map_err(map_admiral_error)?;
    Ok(ok_no_store(preview))
}

/// Read-only command receipt lookup for receipt-only reconciliation after disconnect.
/// Returns `200 OK` with the exact durable `HarnessCommandReceiptResponse` (never mutates),
/// or `404 Not Found` if `command_id` has not been durably committed.
async fn command_lookup(
    State(state): State<HarnessRouteState>,
    RoutePath(command_id): RoutePath<String>,
) -> Result<Response, Response> {
    if command_id.is_empty() || command_id.len() > 256 || command_id.chars().any(char::is_control) {
        return Err(api_error(StatusCode::BAD_REQUEST, "invalid command_id"));
    }
    let _permit = state
        .reads
        .acquire()
        .await
        .map_err(|_| api_error(StatusCode::SERVICE_UNAVAILABLE, "read capacity unavailable"))?;
    let admiral = Arc::clone(&state.admiral);
    let found = tokio::task::spawn_blocking(move || {
        match admiral
            .store()
            .harness_query(HarnessQuery::GetCommandReceipt { command_id })?
        {
            HarnessQueryResult::CommandReceipt(Some(receipt)) => Ok(Some(receipt)),
            _ => Ok(None),
        }
    })
    .await
    .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "command lookup failed"))?
    .map_err(map_store_error)?;
    let Some(receipt) = found else {
        return Err(api_error(
            StatusCode::NOT_FOUND,
            "command receipt not found",
        ));
    };
    Ok(ok_no_store(receipt_response(receipt, None)))
}

async fn order_detail(
    State(state): State<HarnessRouteState>,
    RoutePath(id): RoutePath<String>,
) -> Result<Response, Response> {
    let _permit = state
        .reads
        .acquire()
        .await
        .map_err(|_| api_error(StatusCode::SERVICE_UNAVAILABLE, "read capacity unavailable"))?;
    let admiral = Arc::clone(&state.admiral);
    let detail = tokio::task::spawn_blocking(move || admiral.order_detail(&id))
        .await
        .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "order detail failed"))?
        .map_err(map_admiral_error)?;
    let Some(detail) = detail else {
        return Err(api_error(StatusCode::NOT_FOUND, "order not found"));
    };
    Ok(ok_no_store(detail))
}

async fn order_plan(
    State(state): State<HarnessRouteState>,
    RoutePath((id, rev)): RoutePath<(String, u32)>,
) -> Result<Response, Response> {
    let _permit = state
        .reads
        .acquire()
        .await
        .map_err(|_| api_error(StatusCode::SERVICE_UNAVAILABLE, "read capacity unavailable"))?;
    let admiral = Arc::clone(&state.admiral);
    let plan = tokio::task::spawn_blocking(move || {
        match admiral.store().harness_query(HarnessQuery::GetPlan {
            order_id: id.clone(),
            plan_revision: rev,
        })? {
            HarnessQueryResult::Plan(Some((proposal, approved))) => Ok(Some(HarnessPlanResponse {
                schema_version: HARNESS_SCHEMA_VERSION,
                order_id: id,
                plan_revision: rev,
                approved,
                proposal,
            })),
            _ => Ok(None),
        }
    })
    .await
    .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "plan read failed"))?
    .map_err(map_store_error)?;
    let Some(plan) = plan else {
        return Err(api_error(StatusCode::NOT_FOUND, "plan revision not found"));
    };
    Ok(ok_no_store(plan))
}

async fn transition_order_endpoint(
    state: HarnessRouteState,
    order_id: String,
    body: HarnessOrderCommandRequest,
    event: HarnessOrderEvent,
    kick_driver: bool,
) -> Result<Response, Response> {
    let admiral = Arc::clone(&state.admiral);
    let oid = order_id.clone();
    let cancelling = matches!(event, HarnessOrderEvent::Cancel);
    let (receipt, observed_state) = tokio::task::spawn_blocking(move || {
        let Some(order) = admiral
            .query_order(&oid)
            .map_err(|e| StoreError::Invalid(e.to_string()))?
        else {
            return Err(StoreError::Invalid(format!("unknown harness order {oid}")));
        };
        check_subject_digest(&admiral, &order, body.origin.as_ref())?;
        let expected_rev = body.expected_revision.unwrap_or(order.revision);
        let now = admiral.clock().now_utc().to_rfc3339();
        let command = wrap_with_origin(
            HarnessCommand::TransitionOrder {
                order_id: oid.clone(),
                expected_revision: expected_rev,
                expected_captain_epoch: order.captain_epoch,
                event,
            },
            &oid,
            "transition_order",
            body.origin,
        );
        let receipt = admiral.store().harness(HarnessCommandEnvelope {
            command_id: body.command_id,
            observed_utc: now,
            command,
        })?;
        if !receipt.duplicate && cancelling {
            stop_cancelled_runs(&admiral, &oid);
        }
        let updated_state = admiral
            .query_order(&oid)
            .ok()
            .flatten()
            .map(|o| o.state.as_str().to_owned());
        Ok((receipt, updated_state))
    })
    .await
    .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "order transition failed"))?
    .map_err(map_store_error)?;
    if kick_driver && !receipt.duplicate {
        state.admiral.spawn_order_driver(order_id);
    }
    Ok(ok_no_store(receipt_response(receipt, observed_state)))
}

async fn plan_order(
    State(state): State<HarnessRouteState>,
    RoutePath(id): RoutePath<String>,
    Json(body): Json<HarnessOrderCommandRequest>,
) -> Result<Response, Response> {
    transition_order_endpoint(state, id, body, HarnessOrderEvent::StartPlanning, true).await
}

async fn approve_order(
    State(state): State<HarnessRouteState>,
    RoutePath(id): RoutePath<String>,
    Json(body): Json<HarnessOrderCommandRequest>,
) -> Result<Response, Response> {
    let admiral = Arc::clone(&state.admiral);
    let oid = id.clone();
    let (receipt, observed_state) = tokio::task::spawn_blocking(move || {
        let Some(order) = admiral
            .query_order(&oid)
            .map_err(|e| StoreError::Invalid(e.to_string()))?
        else {
            return Err(StoreError::Invalid(format!("unknown harness order {oid}")));
        };
        check_subject_digest(&admiral, &order, body.origin.as_ref())?;
        let default_rev = if order.active_plan_revision > 0 {
            order.active_plan_revision
        } else {
            1
        };
        let plan_revision = body.plan_revision.unwrap_or(default_rev);
        let expected_rev = body.expected_revision.unwrap_or(order.revision);
        let captain = admiral
            .build_captain_runner()
            .map_err(|e| StoreError::Invalid(e.to_string()))?;
        let now = admiral.clock().now_utc().to_rfc3339();
        let command = wrap_with_origin(
            HarnessCommand::ApprovePlan {
                order_id: oid.clone(),
                plan_revision,
                expected_revision: expected_rev,
                expected_captain_epoch: order.captain_epoch,
            },
            &oid,
            "approve_plan",
            body.origin,
        );
        let receipt = admiral.store().harness(HarnessCommandEnvelope {
            command_id: body.command_id,
            observed_utc: now,
            command,
        })?;
        // Submit the plan's tasks only after `ApprovePlan` (+ atomic provenance)
        // passes CAS (`expected_revision` / `captain_epoch`), state, and idempotency checks.
        if !receipt.duplicate && order.state == HarnessOrderState::PlanReview {
            captain
                .submit_plan_tasks(&oid, plan_revision)
                .map_err(|e| StoreError::Invalid(e.to_string()))?;
        }
        let updated_state = admiral
            .query_order(&oid)
            .ok()
            .flatten()
            .map(|o| o.state.as_str().to_owned());
        Ok((receipt, updated_state))
    })
    .await
    .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "approve order failed"))?
    .map_err(map_store_error)?;
    if !receipt.duplicate {
        state.admiral.spawn_order_driver(id);
    }
    Ok(ok_no_store(receipt_response(receipt, observed_state)))
}

async fn reject_order(
    State(state): State<HarnessRouteState>,
    RoutePath(id): RoutePath<String>,
    Json(body): Json<HarnessOrderCommandRequest>,
) -> Result<Response, Response> {
    transition_order_endpoint(state, id, body, HarnessOrderEvent::RejectPlan, false).await
}

async fn pause_order(
    State(state): State<HarnessRouteState>,
    RoutePath(id): RoutePath<String>,
    Json(body): Json<HarnessOrderCommandRequest>,
) -> Result<Response, Response> {
    transition_order_endpoint(state, id, body, HarnessOrderEvent::Pause, false).await
}

async fn resume_order(
    State(state): State<HarnessRouteState>,
    RoutePath(id): RoutePath<String>,
    Json(body): Json<HarnessOrderCommandRequest>,
) -> Result<Response, Response> {
    let current = state
        .admiral
        .query_order(&id)
        .map_err(map_admiral_error)?
        .ok_or_else(|| api_error(StatusCode::NOT_FOUND, "order not found"))?;
    let event = if current.state == HarnessOrderState::Blocked {
        HarnessOrderEvent::Unblock
    } else {
        HarnessOrderEvent::Resume
    };
    transition_order_endpoint(state, id, body, event, true).await
}

fn stop_cancelled_runs(admiral: &Admiral, id: &str) {
    // Also request graceful stop of any active runs belonging to this order.
    let active_attempts = match admiral.store().harness_query(HarnessQuery::ListAttempts {
        order_id: id.to_owned(),
        task_id: None,
    }) {
        Ok(HarnessQueryResult::Attempts(list)) => list,
        _ => Vec::new(),
    };
    for att in active_attempts {
        if att.state.is_active() {
            let run_id = att.attempt_id.as_str().to_owned();
            admiral.worker_tokens().revoke_run(&run_id);
            let _ = admiral.executor().stop(&run_id, Duration::from_secs(2));
        }
    }
}

async fn cancel_order(
    State(state): State<HarnessRouteState>,
    RoutePath(id): RoutePath<String>,
    Json(body): Json<HarnessOrderCommandRequest>,
) -> Result<Response, Response> {
    let admiral_for_lanes = Arc::clone(&state.admiral);
    let oid_for_lanes = id.clone();
    let res = transition_order_endpoint(state, id, body, HarnessOrderEvent::Cancel, false).await?;
    // Retire active lanes owned by the cancelled order so writer locks are released cleanly.
    let _ = tokio::task::spawn_blocking(move || {
        let now = admiral_for_lanes.clock().now_utc().to_rfc3339();
        if let Ok(HarnessQueryResult::Lanes(lanes)) =
            admiral_for_lanes
                .store()
                .harness_query(HarnessQuery::ListLanes {
                    order_id: Some(oid_for_lanes.clone()),
                })
        {
            for lane in lanes {
                if lane.state.holds_writer_lock() {
                    let _ = admiral_for_lanes.store().harness(HarnessCommandEnvelope {
                        command_id: format!("cancel-retire:{oid_for_lanes}:{}", lane.lane_id),
                        observed_utc: now.clone(),
                        command: HarnessCommand::UpdateLaneState {
                            lane_id: lane.lane_id,
                            state: HarnessLaneState::Retired,
                            head_commit: lane.head_commit,
                        },
                    });
                }
            }
        }
    })
    .await;
    Ok(res)
}

async fn note_order(
    State(state): State<HarnessRouteState>,
    RoutePath(id): RoutePath<String>,
    Json(body): Json<HarnessOrderCommandRequest>,
) -> Result<Response, Response> {
    let text = body
        .note
        .or(body.reason)
        .filter(|s| !s.trim().is_empty() && s.len() <= 4096)
        .ok_or_else(|| {
            api_error(
                StatusCode::BAD_REQUEST,
                "note text required (<= 4096 bytes)",
            )
        })?;
    let admiral = Arc::clone(&state.admiral);
    let receipt = tokio::task::spawn_blocking(move || {
        let Some(order) = admiral
            .query_order(&id)
            .map_err(|e| StoreError::Invalid(e.to_string()))?
        else {
            return Err(StoreError::Invalid(format!("unknown harness order {id}")));
        };
        check_subject_digest(&admiral, &order, body.origin.as_ref())?;
        if let Some(expected_rev) = body.expected_revision
            && order.revision != expected_rev
            && !matches!(
                admiral
                    .store()
                    .harness_query(HarnessQuery::GetCommandReceipt {
                        command_id: body.command_id.clone(),
                    })?,
                HarnessQueryResult::CommandReceipt(Some(_))
            )
        {
            return Err(StoreError::Invalid(format!(
                "stale order CAS for {id}: expected rev={}, current rev={}",
                expected_rev.get(),
                order.revision.get()
            )));
        }
        let now = admiral.clock().now_utc().to_rfc3339();
        let payload_json = serde_json::json!({
            "author": "operator",
            "note": text,
            "origin": body.origin,
        })
        .to_string();
        let decision_id = format!("note-{}", body.command_id);
        admiral.store().harness(HarnessCommandEnvelope {
            command_id: body.command_id,
            observed_utc: now,
            command: HarnessCommand::RecordDecision {
                decision_id,
                order_id: id,
                task_id: None,
                decision_kind: "operator_note".into(),
                payload_json,
            },
        })
    })
    .await
    .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "note record failed"))?
    .map_err(map_store_error)?;
    Ok(ok_no_store(receipt_response(receipt, None)))
}

async fn land_order(
    State(state): State<HarnessRouteState>,
    RoutePath(id): RoutePath<String>,
    Json(body): Json<HarnessOrderCommandRequest>,
) -> Result<Response, Response> {
    let admiral = Arc::clone(&state.admiral);
    let oid = id.clone();
    let (receipt, observed_state) = tokio::task::spawn_blocking(move || {
        let Some(order) = admiral
            .query_order(&oid)
            .map_err(|e| StoreError::Invalid(e.to_string()))?
        else {
            return Err(StoreError::Invalid(format!("unknown harness order {oid}")));
        };
        check_subject_digest(&admiral, &order, body.origin.as_ref())?;
        let now = admiral.clock().now_utc().to_rfc3339();
        let receipt = admiral.store().harness(HarnessCommandEnvelope {
            command_id: body.command_id,
            observed_utc: now,
            command: HarnessCommand::RequestLanding {
                order_id: oid.clone(),
                expected_revision: body.expected_revision.unwrap_or(order.revision),
                reason: body.reason,
                origin: body.origin,
            },
        })?;
        Ok((receipt, Some(order.state.as_str().to_owned())))
    })
    .await
    .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "land request failed"))?
    .map_err(map_store_error)?;
    if !receipt.duplicate {
        state.admiral.spawn_order_driver(id);
    }
    Ok(ok_no_store(receipt_response(receipt, observed_state)))
}

async fn retry_task(
    State(state): State<HarnessRouteState>,
    RoutePath(task_id_raw): RoutePath<String>,
    Json(body): Json<HarnessTaskRetryRequest>,
) -> Result<Response, Response> {
    let task_id = TaskId::new(task_id_raw)
        .map_err(|_| api_error(StatusCode::BAD_REQUEST, "invalid task_id"))?;
    let admiral = Arc::clone(&state.admiral);
    let order_id = body.order_id.clone();
    let receipt = tokio::task::spawn_blocking(move || {
        let Some(order) = admiral
            .query_order(&body.order_id)
            .map_err(|e| StoreError::Invalid(e.to_string()))?
        else {
            return Err(StoreError::Invalid(format!(
                "unknown harness order {}",
                body.order_id
            )));
        };
        check_subject_digest(&admiral, &order, body.origin.as_ref())?;
        let now = admiral.clock().now_utc().to_rfc3339();
        let decision_id = format!("retry-{}", body.command_id);
        let payload_json = serde_json::json!({
            "requested_by": "operator",
            "task_id": task_id.as_str(),
            "reason": body.reason.unwrap_or_else(|| "operator requested retry".into()),
            "origin": body.origin,
        })
        .to_string();
        admiral.store().harness(HarnessCommandEnvelope {
            command_id: body.command_id,
            observed_utc: now,
            command: HarnessCommand::RecordDecision {
                decision_id,
                order_id: body.order_id,
                task_id: Some(task_id),
                decision_kind: "task_retry_requested".into(),
                payload_json,
            },
        })
    })
    .await
    .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "retry task failed"))?
    .map_err(map_store_error)?;
    if !receipt.duplicate {
        state.admiral.spawn_order_driver(order_id);
    }
    Ok(ok_no_store(receipt_response(receipt, None)))
}

async fn agents_overview(State(state): State<HarnessRouteState>) -> Result<Response, Response> {
    let _permit = state
        .reads
        .acquire()
        .await
        .map_err(|_| api_error(StatusCode::SERVICE_UNAVAILABLE, "read capacity unavailable"))?;
    let admiral = Arc::clone(&state.admiral);
    let data = tokio::task::spawn_blocking(move || admiral.agents_overview())
        .await
        .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "agents query failed"))?
        .map_err(map_admiral_error)?;
    Ok(ok_no_store(data))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RunEventsQuery {
    from: Option<u64>,
    limit: Option<usize>,
    stream: Option<bool>,
}

fn stored_to_agent_event(
    run_id: &str,
    stored: admiralty_harness::StoredEvent,
) -> HarnessAgentEvent {
    HarnessAgentEvent {
        schema_version: HARNESS_SCHEMA_VERSION,
        seq: DecimalU64::new(stored.seq),
        run_id: run_id.to_owned(),
        observed_utc: stored.observed_utc,
        payload: stored.payload,
    }
}

async fn run_events(
    State(state): State<HarnessRouteState>,
    headers: HeaderMap,
    RoutePath(run_id): RoutePath<String>,
    Query(query): Query<RunEventsQuery>,
) -> Result<Response, Response> {
    if run_id.is_empty()
        || run_id.len() > 128
        || !run_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
    {
        return Err(api_error(StatusCode::BAD_REQUEST, "invalid run_id"));
    }
    let after_seq = query.from.unwrap_or(0);
    let limit = query.limit.unwrap_or(200).clamp(1, 2000);
    let wants_sse = query.stream.unwrap_or(false)
        || headers
            .get(header::ACCEPT)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.contains("text/event-stream"));

    if !wants_sse {
        let executor = Arc::clone(state.admiral.executor());
        let rid = run_id.clone();
        let page = tokio::task::spawn_blocking(move || executor.events(&rid, after_seq, limit))
            .await
            .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "run events failed"))?
            .map_err(|e| api_error(StatusCode::NOT_FOUND, e.to_string()))?;
        let events = page
            .events
            .into_iter()
            .map(|s| stored_to_agent_event(&run_id, s))
            .collect();
        return Ok(ok_no_store(HarnessRunEventsResponse {
            schema_version: HARNESS_SCHEMA_VERSION,
            run_id,
            events,
            next_seq: DecimalU64::new(page.next_seq),
            has_more: page.has_more,
        }));
    }

    let stream_permit = state.streams.clone().try_acquire_owned().map_err(|_| {
        api_error(
            StatusCode::TOO_MANY_REQUESTS,
            "harness event stream limit reached",
        )
    })?;
    let executor = Arc::clone(state.admiral.executor());
    let rid = run_id.clone();
    let initial = tokio::task::spawn_blocking(move || executor.events(&rid, after_seq, limit))
        .await
        .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "run events failed"))?
        .map_err(|e| api_error(StatusCode::NOT_FOUND, e.to_string()))?;
    let live_rx = state.admiral.executor().subscribe(&run_id).ok();
    let initial_queue: VecDeque<_> = initial.events.into_iter().collect();
    let shutdown = state.shutdown.clone();

    let stream = futures_util::stream::unfold(
        (
            run_id,
            initial_queue,
            live_rx,
            after_seq,
            stream_permit,
            shutdown,
        ),
        |(run_id, mut pending, mut rx, mut last_seq, permit, mut shutdown)| async move {
            if *shutdown.borrow() {
                return None;
            }
            if let Some(stored) = pending.pop_front() {
                last_seq = stored.seq.max(last_seq);
                let agent_event = stored_to_agent_event(&run_id, stored);
                let event = Event::default()
                    .event("agent_event")
                    .id(last_seq.to_string())
                    .json_data(&agent_event)
                    .unwrap_or_else(|_| Event::default().event("error").data("encode failed"));
                return Some((
                    Ok::<_, Infallible>(event),
                    (run_id, pending, rx, last_seq, permit, shutdown),
                ));
            }
            let receiver = rx.as_mut()?;
            loop {
                tokio::select! {
                    biased;
                    _ = shutdown.changed() => return None,
                    msg = receiver.recv() => {
                        match msg {
                            Ok(stored) => {
                                if stored.seq <= last_seq {
                                    continue;
                                }
                                last_seq = stored.seq;
                                let agent_event = stored_to_agent_event(&run_id, stored);
                                let event = Event::default()
                                    .event("agent_event")
                                    .id(last_seq.to_string())
                                    .json_data(&agent_event)
                                    .unwrap_or_else(|_| Event::default().event("error").data("encode failed"));
                                return Some((
                                    Ok::<_, Infallible>(event),
                                    (run_id, pending, rx, last_seq, permit, shutdown),
                                ));
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                                let event = Event::default()
                                    .event("resnapshot")
                                    .data("run event stream lagged; refetch /events");
                                return Some((
                                    Ok::<_, Infallible>(event),
                                    (run_id, pending, None, last_seq, permit, shutdown),
                                ));
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
                        }
                    }
                }
            }
        },
    );

    Ok(Sse::new(stream)
        .keep_alive(
            KeepAlive::new()
                .interval(Duration::from_secs(15))
                .text("admiralty-harness"),
        )
        .into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HarnessEventsQuery {
    cursor: Option<String>,
}

fn parse_sse_cursor(raw: &str) -> Result<(String, u64), ()> {
    let (gen_part, seq_part) = raw.rsplit_once(':').ok_or(())?;
    if gen_part.is_empty() || gen_part.len() > 128 {
        return Err(());
    }
    let seq = seq_part.parse::<u64>().map_err(|_| ())?;
    Ok((gen_part.to_owned(), seq))
}

async fn harness_events_sse(
    State(state): State<HarnessRouteState>,
    headers: HeaderMap,
    Query(query): Query<HarnessEventsQuery>,
) -> Result<Response, Response> {
    let raw_cursor = query.cursor.or_else(|| {
        headers
            .get("last-event-id")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
    });
    let parsed_cursor = match raw_cursor.as_deref() {
        Some(raw) if !raw.trim().is_empty() => {
            Some(parse_sse_cursor(raw.trim()).map_err(|_| {
                api_error(
                    StatusCode::BAD_REQUEST,
                    "cursor must use <recovery_generation>:<seq> format",
                )
            })?)
        }
        _ => None,
    };

    let stream_permit = state.streams.clone().try_acquire_owned().map_err(|_| {
        api_error(
            StatusCode::TOO_MANY_REQUESTS,
            "harness event stream limit reached",
        )
    })?;
    let changes = state.admiral.store().subscribe_changes();
    let admiral = Arc::clone(&state.admiral);
    let (current_gen, latest_seq) = tokio::task::spawn_blocking(move || admiral.cursor_pair())
        .await
        .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "cursor query failed"))?
        .map_err(map_admiral_error)?;

    let (needs_resnapshot, start_after) = match parsed_cursor {
        Some((client_gen, client_seq)) => {
            if client_gen != current_gen || client_seq > latest_seq.get() {
                (true, latest_seq.get())
            } else {
                (false, client_seq)
            }
        }
        None => (false, 0),
    };

    if needs_resnapshot {
        let payload = serde_json::json!({
            "recovery_generation": current_gen,
            "last_event_seq": latest_seq,
            "reason": "cursor_generation_or_sequence_mismatch",
        });
        let once = futures_util::stream::once(async move {
            let _permit = stream_permit;
            let event = Event::default()
                .event("resnapshot")
                .id(format!("{current_gen}:{}", latest_seq.get()))
                .json_data(&payload)
                .unwrap_or_else(|_| Event::default().event("resnapshot").data("{}"));
            Ok::<_, Infallible>(event)
        });
        return Ok(Sse::new(once)
            .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
            .into_response());
    }

    let shutdown = state.shutdown.clone();
    let stream = futures_util::stream::unfold(
        (
            state,
            current_gen,
            start_after,
            VecDeque::new(),
            stream_permit,
            changes,
            shutdown,
        ),
        |(state, generation, mut after, mut pending, permit, mut changes, mut shutdown)| async move {
            if *shutdown.borrow() {
                return None;
            }
            loop {
                if *shutdown.borrow() {
                    return None;
                }
                if let Some(row) = pending.pop_front() {
                    let row: admiralty_store::harness::HarnessEventRow = row;
                    after = row.seq.get();
                    let payload = HarnessSseEventPayload {
                        seq: row.seq,
                        recovery_generation: generation.clone(),
                        order_id: row.order_id,
                        kind: row.kind,
                        payload: serde_json::from_str(&row.payload_json)
                            .unwrap_or(serde_json::Value::String(row.payload_json)),
                        observed_utc: row.observed_utc,
                    };
                    let event = Event::default()
                        .event("harness")
                        .id(format!("{generation}:{after}"))
                        .json_data(&payload)
                        .unwrap_or_else(|_| Event::default().event("error").data("encode failed"));
                    return Some((
                        Ok::<_, Infallible>(event),
                        (state, generation, after, pending, permit, changes, shutdown),
                    ));
                }

                let store = state.admiral.store().clone();
                let batch = tokio::task::spawn_blocking(move || {
                    store.harness_query(HarnessQuery::ListEventsAfter {
                        after_seq: after,
                        limit: 128,
                    })
                })
                .await;

                match batch {
                    Ok(Ok(HarnessQueryResult::Events(rows))) if !rows.is_empty() => {
                        pending.extend(rows);
                        continue;
                    }
                    Ok(Ok(_)) => {}
                    _ => return None,
                }

                tokio::select! {
                    biased;
                    _ = shutdown.changed() => return None,
                    changed = changes.changed() => {
                        if changed.is_err() {
                            return None;
                        }
                    }
                }
            }
        },
    );

    Ok(Sse::new(stream)
        .keep_alive(
            KeepAlive::new()
                .interval(Duration::from_secs(15))
                .text("admiralty-harness"),
        )
        .into_response())
}

fn receipt_response(
    receipt: admiralty_store::harness::HarnessReceipt,
    observed_state: Option<String>,
) -> HarnessCommandReceiptResponse {
    let detail = serde_json::from_str(&receipt.detail_json)
        .unwrap_or(serde_json::Value::String(receipt.detail_json));
    HarnessCommandReceiptResponse {
        schema_version: HARNESS_SCHEMA_VERSION,
        command_id: receipt.command_id,
        request_digest: receipt.request_digest,
        duplicate: receipt.duplicate,
        event_seq: receipt.event_seq,
        observed_state,
        detail,
    }
}

// ---------------------------------------------------------------------------
// Scoped per-run MCP worker tool handlers
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct WorkerToolsState {
    admiral: Arc<Admiral>,
    capacity: Arc<Semaphore>,
}

fn extract_bearer(headers: &HeaderMap) -> Option<&str> {
    if headers.get_all(header::AUTHORIZATION).iter().count() != 1 {
        return None;
    }
    headers
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
        .filter(|s| !s.is_empty())
}

async fn worker_token_gate(
    State(state): State<WorkerToolsState>,
    mut request: Request,
    next: Next,
) -> Response {
    let Some(token) = extract_bearer(request.headers()) else {
        return api_error(StatusCode::UNAUTHORIZED, "scoped worker token required");
    };
    let now = state.admiral.clock().now_utc();
    let Some(scope) = state.admiral.worker_tokens().authenticate(token, now) else {
        return api_error(
            StatusCode::UNAUTHORIZED,
            "worker token invalid, expired, or revoked",
        );
    };
    if request
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<usize>().ok())
        .is_some_and(|len| len > MAX_WORKER_TOOL_BODY_BYTES)
    {
        return api_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "worker tool request exceeds 16 KiB bound",
        );
    }
    request.extensions_mut().insert(scope);
    next.run(request).await
}

#[allow(clippy::result_large_err)]
fn scope_from_ext(ext: &axum::http::Extensions) -> Result<WorkerTokenScope, Response> {
    ext.get::<WorkerTokenScope>()
        .cloned()
        .ok_or_else(|| api_error(StatusCode::UNAUTHORIZED, "missing worker token scope"))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HandoffSubmitInput {
    request_id: String,
    status: HarnessHandoffStatus,
    summary: String,
    #[serde(default)]
    changed_files: Vec<String>,
    #[serde(default)]
    assumptions: Vec<String>,
    #[serde(default)]
    blocking_question: Option<String>,
    #[serde(default)]
    notes: Vec<String>,
}

async fn worker_handoff_submit(
    State(state): State<WorkerToolsState>,
    ext: axum::http::Extensions,
    Json(body): Json<HandoffSubmitInput>,
) -> Result<Response, Response> {
    let _permit = state.capacity.clone().try_acquire_owned().map_err(|_| {
        api_error(
            StatusCode::TOO_MANY_REQUESTS,
            "worker tool capacity reached",
        )
    })?;
    let scope = scope_from_ext(&ext)?;
    let handoff = HarnessWorkerHandoff {
        schema_version: HARNESS_SCHEMA_VERSION,
        task_id: scope.task_id.clone(),
        status: body.status,
        summary: body.summary,
        changed_files: body.changed_files,
        assumptions: body.assumptions,
        blocking_question: body.blocking_question,
        notes: body.notes,
    };
    let admiral = Arc::clone(&state.admiral);
    let receipt = tokio::task::spawn_blocking(move || {
        let now = admiral.clock().now_utc().to_rfc3339();
        let command_id = format!("mcp:{}:handoff:{}", scope.run_id, body.request_id);
        let decision_id = format!("handoff-{}-{}", scope.run_id, body.request_id);
        let payload_json = serde_json::to_string(&handoff)?;
        admiral.store().harness(HarnessCommandEnvelope {
            command_id,
            observed_utc: now,
            command: HarnessCommand::RecordDecision {
                decision_id,
                order_id: scope.order_id,
                task_id: Some(scope.task_id),
                decision_kind: "worker_handoff".into(),
                payload_json,
            },
        })
    })
    .await
    .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "handoff submit failed"))?
    .map_err(map_store_error)?;
    Ok(ok_no_store(serde_json::json!({
        "ok": true,
        "duplicate": receipt.duplicate,
        "event_seq": receipt.event_seq,
        "command_id": receipt.command_id,
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct QuestionAskInput {
    request_id: String,
    question: String,
    blocking: bool,
    #[serde(default)]
    default_assumption: Option<String>,
    #[serde(default)]
    context: Option<String>,
}

async fn worker_question_ask(
    State(state): State<WorkerToolsState>,
    ext: axum::http::Extensions,
    Json(body): Json<QuestionAskInput>,
) -> Result<Response, Response> {
    let _permit = state.capacity.clone().try_acquire_owned().map_err(|_| {
        api_error(
            StatusCode::TOO_MANY_REQUESTS,
            "worker tool capacity reached",
        )
    })?;
    let scope = scope_from_ext(&ext)?;
    // Deterministic resolution chain: non-blocking questions with a default assumption
    // resolve immediately without pausing the worker or burning a model turn.
    let (answered, answer, answered_by, escalated_to) =
        if !body.blocking && body.default_assumption.is_some() {
            (
                true,
                body.default_assumption.clone(),
                Some("captain_default".to_owned()),
                None,
            )
        } else {
            (false, None, None, Some("attention".to_owned()))
        };
    let admiral = Arc::clone(&state.admiral);
    let record_payload = serde_json::json!({
        "run_id": scope.run_id,
        "question": body.question,
        "blocking": body.blocking,
        "default_assumption": body.default_assumption,
        "context": body.context,
        "answered": answered,
        "answer": answer,
        "answered_by": answered_by,
        "escalated_to": escalated_to,
    });
    let response_answer = answer.clone();
    let response_answered_by = answered_by.clone();
    let receipt = tokio::task::spawn_blocking(move || {
        let now = admiral.clock().now_utc().to_rfc3339();
        let command_id = format!("mcp:{}:question:{}", scope.run_id, body.request_id);
        let decision_id = format!("question-{}-{}", scope.run_id, body.request_id);
        admiral.store().harness(HarnessCommandEnvelope {
            command_id,
            observed_utc: now,
            command: HarnessCommand::RecordDecision {
                decision_id,
                order_id: scope.order_id,
                task_id: Some(scope.task_id),
                decision_kind: "worker_question".into(),
                payload_json: record_payload.to_string(),
            },
        })
    })
    .await
    .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "question ask failed"))?
    .map_err(map_store_error)?;
    Ok(ok_no_store(serde_json::json!({
        "ok": true,
        "duplicate": receipt.duplicate,
        "answered": answered,
        "answer": response_answer,
        "answered_by": response_answered_by,
        "escalated_to": escalated_to,
        "event_seq": receipt.event_seq,
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NoteAddInput {
    request_id: String,
    note: String,
    #[serde(default)]
    category: Option<String>,
}

async fn worker_note_add(
    State(state): State<WorkerToolsState>,
    ext: axum::http::Extensions,
    Json(body): Json<NoteAddInput>,
) -> Result<Response, Response> {
    let _permit = state.capacity.clone().try_acquire_owned().map_err(|_| {
        api_error(
            StatusCode::TOO_MANY_REQUESTS,
            "worker tool capacity reached",
        )
    })?;
    let scope = scope_from_ext(&ext)?;
    let admiral = Arc::clone(&state.admiral);
    let receipt = tokio::task::spawn_blocking(move || {
        let now = admiral.clock().now_utc().to_rfc3339();
        let command_id = format!("mcp:{}:note:{}", scope.run_id, body.request_id);
        let decision_id = format!("wnote-{}-{}", scope.run_id, body.request_id);
        let payload_json = serde_json::json!({
            "run_id": scope.run_id,
            "note": body.note,
            "category": body.category.unwrap_or_else(|| "general".into()),
        })
        .to_string();
        admiral.store().harness(HarnessCommandEnvelope {
            command_id,
            observed_utc: now,
            command: HarnessCommand::RecordDecision {
                decision_id,
                order_id: scope.order_id,
                task_id: Some(scope.task_id),
                decision_kind: "worker_note".into(),
                payload_json,
            },
        })
    })
    .await
    .map_err(|_| api_error(StatusCode::INTERNAL_SERVER_ERROR, "note add failed"))?
    .map_err(map_store_error)?;
    Ok(ok_no_store(serde_json::json!({
        "ok": true,
        "duplicate": receipt.duplicate,
        "event_seq": receipt.event_seq,
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DependencyHandoffQuery {
    dependency_task_id: String,
}

async fn worker_dependency_handoff_get(
    State(state): State<WorkerToolsState>,
    ext: axum::http::Extensions,
    Query(query): Query<DependencyHandoffQuery>,
) -> Result<Response, Response> {
    let _permit = state.capacity.clone().try_acquire_owned().map_err(|_| {
        api_error(
            StatusCode::TOO_MANY_REQUESTS,
            "worker tool capacity reached",
        )
    })?;
    let scope = scope_from_ext(&ext)?;
    let dep_task_id = TaskId::new(query.dependency_task_id)
        .map_err(|_| api_error(StatusCode::BAD_REQUEST, "invalid dependency_task_id"))?;
    if !scope.dependencies.contains(&dep_task_id) {
        return Err(api_error(
            StatusCode::FORBIDDEN,
            "requested task is not a declared dependency of this worker run",
        ));
    }
    let admiral = Arc::clone(&state.admiral);
    let dep_clone = dep_task_id.clone();
    let handoff = tokio::task::spawn_blocking(move || {
        let decisions = match admiral.store().harness_query(HarnessQuery::ListDecisions {
            order_id: Some(scope.order_id),
        })? {
            HarnessQueryResult::Decisions(rows) => rows,
            _ => Vec::new(),
        };
        let found = decisions
            .into_iter()
            .rev()
            .find(|d| d.kind == "worker_handoff" && d.task_id.as_ref() == Some(&dep_clone))
            .and_then(|d| serde_json::from_str::<HarnessWorkerHandoff>(&d.payload_json).ok());
        Ok::<_, StoreError>(found)
    })
    .await
    .map_err(|_| {
        api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "dependency lookup failed",
        )
    })?
    .map_err(map_store_error)?;

    Ok(ok_no_store(serde_json::json!({
        "found": handoff.is_some(),
        "dependency_task_id": dep_task_id.as_str(),
        "handoff": handoff,
    })))
}

#[cfg(test)]
mod tests {
    #[test]
    fn bounded_origin_decision_id_fits_store_limit_for_max_length_command_id() {
        let max_cmd = "a".repeat(128);
        let origin_dec = admiralty_store::harness::bounded_origin_decision_id(&max_cmd);
        assert!(
            origin_dec.len() <= 128,
            "origin decision_id must fit <= 128"
        );
        assert!(origin_dec.starts_with("origin-"));
        assert_eq!(
            admiralty_store::harness::bounded_origin_decision_id(&max_cmd),
            origin_dec
        );
        assert_ne!(
            admiralty_store::harness::bounded_origin_decision_id(&max_cmd),
            admiralty_store::harness::bounded_origin_decision_id(&"b".repeat(128))
        );
    }
}
