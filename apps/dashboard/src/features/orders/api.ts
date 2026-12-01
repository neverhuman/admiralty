/**
 * Typed HTTP client and schema-validated response parsers for `/v2/harness/*`.
 *
 * All generated validators from `@admiralty/contracts` live inside this lazy-loaded
 * feature chunk so the main dashboard entry bundle stays compact.
 */

import {
  validateHarnessAgentEvent,
  validateHarnessAttemptRecord,
  validateHarnessAttemptVerdict,
  validateHarnessLaneRecord,
  validateHarnessOrderRecord,
  validateHarnessPlanProposal,
  validateHarnessSummary,
  type HarnessAdapterSummary,
  type HarnessAgentEvent,
  type HarnessAttemptRecord,
  type HarnessAttemptVerdict,
  type HarnessLaneRecord,
  type HarnessOrderRecord,
  type HarnessOrderSpec,
  type HarnessPlanProposal,
  type HarnessSummary,
} from '../../../../../packages/contracts/index';
import { ApiError } from '../../api';

export type {
  HarnessAdapterSummary,
  HarnessAgentEvent,
  HarnessAttemptRecord,
  HarnessAttemptVerdict,
  HarnessLaneRecord,
  HarnessOrderRecord,
  HarnessOrderSpec,
  HarnessPlanProposal,
  HarnessSummary,
};

export interface HarnessHostCapacity {
  max_workers: number;
  active_workers: number;
  load_avg_1m_x100: number;
  cpu_count: number;
  max_load_percent: number;
  mem_available_bytes: string;
  min_free_memory_bytes: string;
  disk_free_bytes: string;
  min_free_disk_bytes: string;
  healthy: boolean;
  degraded_reasons: string[];
}

export interface HarnessPoolStatus {
  pool_id: string;
  max_concurrent: number;
  active: number;
  exhausted_until_utc: string | null;
  backoff_secs: number;
  failure_count: number;
  last_reason: string | null;
  updated_utc: string | null;
}

export interface HarnessPathOverlap {
  project_id: string;
  order_a: string;
  task_a: string;
  order_b: string;
  task_b: string;
  overlapping_paths: string[];
  policy: string;
}

export type HarnessAttentionKind =
  | 'plan_review'
  | 'blocking_question'
  | 'task_escalation'
  | 'delivery_approval'
  | 'overlap_warning'
  | 'pool_outage'
  | 'host_guard';

export interface HarnessAttentionItem {
  attention_id: string;
  kind: HarnessAttentionKind;
  order_id: string | null;
  task_id: string | null;
  project_id: string | null;
  title: string;
  detail: string;
  created_utc: string;
  actions: string[];
}

export interface HarnessSummaryResponse {
  schema_version: number;
  summary: HarnessSummary;
  recovery_generation: string;
  last_event_seq: string;
  host: HarnessHostCapacity;
  pools: HarnessPoolStatus[];
  attention_count: number;
  overlaps: HarnessPathOverlap[];
  attention: HarnessAttentionItem[];
  admiral_model_turns: number;
}

export interface HarnessProjectEntry {
  project_id: string;
  repo_path: string;
  base_ref: string;
  max_active_lanes: number;
  active_lanes: number;
  permissions: string;
  approval: string;
  deliver: string;
  auto_merge: boolean;
  on_overlap: string;
  updated_utc: string;
}

export interface HarnessProjectsResponse {
  schema_version: number;
  projects: HarnessProjectEntry[];
}

export interface HarnessWorktreesResponse {
  schema_version: number;
  project_id: string;
  lanes: HarnessLaneRecord[];
  disk_free_bytes: string | null;
  quarantined_count: number;
  overlaps: HarnessPathOverlap[];
}

export interface HarnessOrdersListResponse {
  schema_version: number;
  orders: HarnessOrderRecord[];
  recovery_generation: string;
  last_event_seq: string;
}

export interface HarnessMergeQueueItem {
  entry_id: string;
  order_id: string;
  project_id: string;
  task_id: string;
  attempt_id: string;
  candidate_commit: string;
  state: string;
  position: number;
  created_utc: string;
  updated_utc: string;
}

export interface HarnessDecisionEntry {
  decision_id: string;
  order_id: string;
  task_id: string | null;
  kind: string;
  payload: unknown;
  decided_utc: string;
}

export interface HarnessOrderDetailResponse {
  schema_version: number;
  order: HarnessOrderRecord;
  plan: HarnessPlanProposal | null;
  plan_approved: boolean;
  lanes: HarnessLaneRecord[];
  attempts: HarnessAttemptRecord[];
  verdicts: HarnessAttemptVerdict[];
  merge_queue: HarnessMergeQueueItem[];
  decisions: HarnessDecisionEntry[];
  overlaps: HarnessPathOverlap[];
  recovery_generation: string;
  last_event_seq: string;
}

export interface HarnessActiveRunInfo {
  run_id: string;
  order_id: string;
  task_id: string;
  attempt_id: string;
  profile_id: string;
  requested_model: string;
  observed_model: string | null;
  state: string;
  stalled: boolean;
  started_utc: string;
}

export interface HarnessAgentsResponse {
  schema_version: number;
  adapters: HarnessAdapterSummary[];
  pools: HarnessPoolStatus[];
  active_runs: HarnessActiveRunInfo[];
  recent_attempts: HarnessAttemptRecord[];
}

export interface HarnessRunEventsResponse {
  schema_version: number;
  run_id: string;
  events: HarnessAgentEvent[];
  next_seq: string;
  has_more: boolean;
}

export interface HarnessCommandReceiptResponse {
  schema_version: number;
  command_id: string;
  request_digest: string;
  duplicate: boolean;
  event_seq: string;
  observed_state: string | null;
  detail: unknown;
}

export interface HarnessSseEventPayload {
  seq: string;
  recovery_generation: string;
  order_id: string | null;
  kind: string;
  payload: unknown;
  observed_utc: string;
}

export type OrderControlAction =
  | 'plan'
  | 'approve'
  | 'reject'
  | 'pause'
  | 'resume'
  | 'cancel'
  | 'note'
  | 'land';

export function newCommandId(prefix: string): string {
  const random =
    typeof crypto !== 'undefined' && typeof crypto.randomUUID === 'function'
      ? crypto.randomUUID()
      : `${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 10)}`;
  return `${prefix}-${random}`.slice(0, 120);
}

function authHeaders(token?: string, json = false): Record<string, string> {
  const headers: Record<string, string> = { Accept: 'application/json' };
  if (json) headers['Content-Type'] = 'application/json';
  if (token) headers.Authorization = `Bearer ${token}`;
  return headers;
}

async function requestJson<T>(
  path: string,
  options: {
    method?: 'GET' | 'POST';
    token?: string;
    body?: unknown;
    signal?: AbortSignal;
    fetcher?: typeof fetch;
  } = {},
): Promise<T> {
  const fetcher = options.fetcher ?? fetch;
  const method = options.method ?? 'GET';
  const response = await fetcher(path, {
    method,
    headers: authHeaders(options.token, method === 'POST'),
    body: method === 'POST' ? JSON.stringify(options.body ?? {}) : undefined,
    signal: options.signal,
    cache: 'no-store',
  });
  if (!response.ok) {
    let detail = `Harness request failed (${response.status})`;
    try {
      const payload = (await response.json()) as { error?: unknown };
      if (typeof payload?.error === 'string' && payload.error.trim()) {
        detail = `${payload.error} (${response.status})`;
      }
    } catch {
      // keep default detail
    }
    throw new ApiError(detail, response.status);
  }
  return (await response.json()) as T;
}

function assertObject(value: unknown, label: string): Record<string, unknown> {
  if (!value || typeof value !== 'object' || Array.isArray(value)) {
    throw new Error(`Invalid ${label} response payload`);
  }
  return value as Record<string, unknown>;
}

export function parseSummaryResponse(raw: unknown): HarnessSummaryResponse {
  const obj = assertObject(raw, 'harness summary');
  if (obj.schema_version !== 1 || !validateHarnessSummary(obj.summary)) {
    throw new Error('Harness summary failed generated contract validation');
  }
  if (typeof obj.recovery_generation !== 'string' || typeof obj.last_event_seq !== 'string') {
    throw new Error('Harness summary missing cursor fields');
  }
  return obj as unknown as HarnessSummaryResponse;
}

export function parseOrdersListResponse(raw: unknown): HarnessOrdersListResponse {
  const obj = assertObject(raw, 'harness orders');
  if (obj.schema_version !== 1 || !Array.isArray(obj.orders)) {
    throw new Error('Harness orders payload invalid');
  }
  for (const item of obj.orders) {
    if (!validateHarnessOrderRecord(item)) {
      throw new Error('Harness order record failed generated contract validation');
    }
  }
  return obj as unknown as HarnessOrdersListResponse;
}

export function parseOrderDetailResponse(raw: unknown): HarnessOrderDetailResponse {
  const obj = assertObject(raw, 'harness order detail');
  if (obj.schema_version !== 1 || !validateHarnessOrderRecord(obj.order)) {
    throw new Error('Harness order detail failed order validation');
  }
  if (obj.plan !== null && obj.plan !== undefined && !validateHarnessPlanProposal(obj.plan)) {
    throw new Error('Harness order detail failed plan proposal validation');
  }
  if (!Array.isArray(obj.lanes) || !obj.lanes.every(validateHarnessLaneRecord)) {
    throw new Error('Harness order detail failed lane record validation');
  }
  if (!Array.isArray(obj.attempts) || !obj.attempts.every(validateHarnessAttemptRecord)) {
    throw new Error('Harness order detail failed attempt record validation');
  }
  if (!Array.isArray(obj.verdicts) || !obj.verdicts.every(validateHarnessAttemptVerdict)) {
    throw new Error('Harness order detail failed verdict validation');
  }
  return obj as unknown as HarnessOrderDetailResponse;
}

export function parseRunEventsResponse(raw: unknown): HarnessRunEventsResponse {
  const obj = assertObject(raw, 'run events');
  if (obj.schema_version !== 1 || !Array.isArray(obj.events)) {
    throw new Error('Run events payload invalid');
  }
  for (const ev of obj.events) {
    if (!validateHarnessAgentEvent(ev)) {
      throw new Error('Agent event failed generated contract validation');
    }
  }
  return obj as unknown as HarnessRunEventsResponse;
}

export async function fetchHarnessSummary(
  token?: string,
  signal?: AbortSignal,
  fetcher?: typeof fetch,
): Promise<HarnessSummaryResponse> {
  const raw = await requestJson<unknown>('/v2/harness/summary', { token, signal, fetcher });
  return parseSummaryResponse(raw);
}

export async function fetchHarnessProjects(
  token?: string,
  signal?: AbortSignal,
  fetcher?: typeof fetch,
): Promise<HarnessProjectsResponse> {
  return requestJson<HarnessProjectsResponse>('/v2/harness/projects', { token, signal, fetcher });
}

export async function fetchProjectWorktrees(
  projectId: string,
  token?: string,
  signal?: AbortSignal,
  fetcher?: typeof fetch,
): Promise<HarnessWorktreesResponse> {
  const raw = await requestJson<unknown>(
    `/v2/harness/projects/${encodeURIComponent(projectId)}/worktrees`,
    { token, signal, fetcher },
  );
  const obj = assertObject(raw, 'project worktrees');
  if (!Array.isArray(obj.lanes) || !obj.lanes.every(validateHarnessLaneRecord)) {
    throw new Error('Project worktrees failed lane contract validation');
  }
  return obj as unknown as HarnessWorktreesResponse;
}

export async function fetchHarnessOrders(
  token?: string,
  state?: string,
  signal?: AbortSignal,
  fetcher?: typeof fetch,
): Promise<HarnessOrdersListResponse> {
  const params = new URLSearchParams();
  if (state) params.set('state', state);
  const query = params.size ? `?${params}` : '';
  const raw = await requestJson<unknown>(`/v2/harness/orders${query}`, { token, signal, fetcher });
  return parseOrdersListResponse(raw);
}

export async function fetchHarnessOrderDetail(
  orderId: string,
  token?: string,
  signal?: AbortSignal,
  fetcher?: typeof fetch,
): Promise<HarnessOrderDetailResponse> {
  const raw = await requestJson<unknown>(`/v2/harness/orders/${encodeURIComponent(orderId)}`, {
    token,
    signal,
    fetcher,
  });
  return parseOrderDetailResponse(raw);
}

export async function fetchHarnessAgents(
  token?: string,
  signal?: AbortSignal,
  fetcher?: typeof fetch,
): Promise<HarnessAgentsResponse> {
  const raw = await requestJson<unknown>('/v2/harness/agents', { token, signal, fetcher });
  const obj = assertObject(raw, 'harness agents');
  if (
    !Array.isArray(obj.recent_attempts) ||
    !obj.recent_attempts.every(validateHarnessAttemptRecord)
  ) {
    throw new Error('Agents overview failed attempt validation');
  }
  return obj as unknown as HarnessAgentsResponse;
}

export async function fetchRunEvents(
  runId: string,
  fromSeq = 0,
  token?: string,
  signal?: AbortSignal,
  fetcher?: typeof fetch,
): Promise<HarnessRunEventsResponse> {
  const raw = await requestJson<unknown>(
    `/v2/harness/runs/${encodeURIComponent(runId)}/events?from=${fromSeq}&limit=200`,
    { token, signal, fetcher },
  );
  return parseRunEventsResponse(raw);
}

export async function createHarnessOrder(
  spec: HarnessOrderSpec,
  commandId: string,
  token?: string,
  fetcher?: typeof fetch,
): Promise<HarnessCommandReceiptResponse> {
  return requestJson<HarnessCommandReceiptResponse>('/v2/harness/orders', {
    method: 'POST',
    token,
    body: { command_id: commandId, spec },
    fetcher,
  });
}

export async function sendOrderAction(
  orderId: string,
  action: OrderControlAction,
  payload: {
    command_id: string;
    expected_revision?: string;
    plan_revision?: number;
    reason?: string;
    note?: string;
  },
  token?: string,
  fetcher?: typeof fetch,
): Promise<HarnessCommandReceiptResponse> {
  return requestJson<HarnessCommandReceiptResponse>(
    `/v2/harness/orders/${encodeURIComponent(orderId)}/${action}`,
    {
      method: 'POST',
      token,
      body: payload,
      fetcher,
    },
  );
}

export async function retryHarnessTask(
  taskId: string,
  orderId: string,
  commandId: string,
  reason?: string,
  token?: string,
  fetcher?: typeof fetch,
): Promise<HarnessCommandReceiptResponse> {
  return requestJson<HarnessCommandReceiptResponse>(
    `/v2/harness/tasks/${encodeURIComponent(taskId)}/retry`,
    {
      method: 'POST',
      token,
      body: { command_id: commandId, order_id: orderId, reason },
      fetcher,
    },
  );
}

export function formatMicroUsd(microUsd: string | null | undefined, costKnown: boolean): string {
  if (!costKnown || microUsd === null || microUsd === undefined) return 'Unknown';
  try {
    const val = BigInt(microUsd);
    const dollars = val / 1_000_000n;
    const cents = (val % 1_000_000n) / 10_000n;
    const subCents = (val % 10_000n) / 100n;
    if (dollars === 0n && cents === 0n && subCents > 0n) {
      return `$0.00${subCents.toString().padStart(2, '0')}`;
    }
    return `$${dollars.toString()}.${cents.toString().padStart(2, '0')}`;
  } catch {
    return 'Unknown';
  }
}

export function formatBytesGiB(bytesDecimal: string | null | undefined): string {
  if (!bytesDecimal) return 'Unknown';
  try {
    const n = Number(BigInt(bytesDecimal));
    if (!Number.isFinite(n)) return 'Unknown';
    return `${(n / (1024 * 1024 * 1024)).toFixed(1)} GiB`;
  } catch {
    return 'Unknown';
  }
}

export function computeOutcomeCoverage(detail: HarnessOrderDetailResponse): {
  total: number;
  verified: number;
  outcomes: Array<{ id: string; text: string; verified: boolean; taskKeys: string[] }>;
} {
  const acceptedTaskIds = new Set(
    detail.verdicts.filter((v) => v.accepted).map((v) => v.task_id),
  );
  const tasksByOutcome = new Map<string, string[]>();
  const verifiedTaskByOutcome = new Map<string, number>();

  for (const task of detail.plan?.tasks ?? []) {
    const derivedId = `${detail.order.order_id}-${task.key}`;
    const isAccepted =
      acceptedTaskIds.has(derivedId) ||
      acceptedTaskIds.has(task.key) ||
      detail.verdicts.some(
        (v) => v.accepted && (v.task_id === derivedId || v.task_id.endsWith(`-${task.key}`)),
      );
    for (const outcomeId of task.covers) {
      const list = tasksByOutcome.get(outcomeId) ?? [];
      list.push(task.key);
      tasksByOutcome.set(outcomeId, list);
      if (isAccepted) {
        verifiedTaskByOutcome.set(outcomeId, (verifiedTaskByOutcome.get(outcomeId) ?? 0) + 1);
      }
    }
  }

  const outcomes = detail.order.spec.outcomes.map((o) => {
    const taskKeys = tasksByOutcome.get(o.id) ?? [];
    const verifiedCount = verifiedTaskByOutcome.get(o.id) ?? 0;
    const verified =
      detail.order.state === 'delivered' ||
      (taskKeys.length > 0 && verifiedCount >= taskKeys.length);
    return { id: o.id, text: o.text, verified, taskKeys };
  });

  return {
    total: outcomes.length,
    verified: outcomes.filter((o) => o.verified).length,
    outcomes,
  };
}
