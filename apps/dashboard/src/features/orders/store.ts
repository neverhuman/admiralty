/**
 * Normalized harness client store with single shared `/v2/harness/events` SSE
 * subscription, `<recovery_generation>:<seq>` resnapshot support, scoped entity
 * invalidation, truthful requested-vs-observed command tracking, and a 256 KiB
 * bounded run-transcript buffer.
 */

import { useCallback, useEffect, useRef, useState } from 'react';
import { ApiError } from '../../api';
import { createSseParser, retryDelayMs, type ConnectionState } from '../../events';
import {
  createHarnessOrder,
  fetchHarnessAgents,
  fetchHarnessOrderDetail,
  fetchHarnessOrders,
  fetchHarnessProjects,
  fetchHarnessSummary,
  fetchProjectWorktrees,
  newCommandId,
  retryHarnessTask,
  sendOrderAction,
  type HarnessAgentEvent,
  type HarnessAgentsResponse,
  type HarnessCommandReceiptResponse,
  type HarnessOrderDetailResponse,
  type HarnessOrderRecord,
  type HarnessOrderSpec,
  type HarnessProjectEntry,
  type HarnessSseEventPayload,
  type HarnessSummaryResponse,
  type HarnessWorktreesResponse,
  type OrderControlAction,
} from './api';

export const MAX_TRANSCRIPT_BYTES = 256 * 1024;

export interface PendingCommand {
  commandId: string;
  action: string;
  targetId: string;
  requestedAt: string;
  status: 'requested' | 'acknowledged' | 'failed';
  observedState: string | null;
  duplicate: boolean;
  error?: string;
}

export interface BoundedTranscriptState {
  events: HarnessAgentEvent[];
  retainedBytes: number;
  evictedCount: number;
}

const textEncoder = new TextEncoder();

export function estimateEventBytes(event: HarnessAgentEvent): number {
  return textEncoder.encode(JSON.stringify(event)).length;
}

/**
 * Pure bounded transcript accumulator enforcing the hard 256 KiB client memory cap.
 * Deduplicates by `seq` and evicts oldest entries first whenever adding new frames
 * would exceed `maxBytes`.
 */
export function appendBoundedTranscript(
  current: BoundedTranscriptState,
  incoming: readonly HarnessAgentEvent[],
  maxBytes: number = MAX_TRANSCRIPT_BYTES,
): BoundedTranscriptState {
  if (incoming.length === 0) return current;
  const seen = new Set(current.events.map((e) => e.seq));
  const nextEvents = [...current.events];
  let retainedBytes = current.retainedBytes;
  let evictedCount = current.evictedCount;

  for (const ev of incoming) {
    if (seen.has(ev.seq)) continue;
    seen.add(ev.seq);
    const size = estimateEventBytes(ev);
    nextEvents.push(ev);
    retainedBytes += size;
    while (retainedBytes > maxBytes && nextEvents.length > 1) {
      const removed = nextEvents.shift();
      if (removed) {
        retainedBytes = Math.max(0, retainedBytes - estimateEventBytes(removed));
        evictedCount += 1;
      }
    }
  }
  return { events: nextEvents, retainedBytes, evictedCount };
}

export interface ScopedInvalidationPlan {
  refreshSummary: boolean;
  refreshOrders: boolean;
  refreshOrderDetailId: string | null;
  refreshProjects: boolean;
  refreshAgents: boolean;
}

/**
 * Determines the minimal set of entities to refresh on a harness SSE delta so
 * unrelated pages and legacy fleet snapshots are never refetched.
 */
export function planScopedInvalidation(
  event: HarnessSseEventPayload,
  selectedOrderId: string | null,
): ScopedInvalidationPlan {
  const kind = event.kind;
  const orderId = event.order_id;
  const touchesOrders =
    kind.startsWith('order_') ||
    kind.startsWith('plan_') ||
    kind.startsWith('attempt_') ||
    kind.startsWith('verdict_') ||
    kind.startsWith('merge_') ||
    kind.startsWith('decision_') ||
    kind.startsWith('lane_');
  const touchesProjects = kind === 'project_registered' || kind.startsWith('lane_');
  const touchesAgents = kind.startsWith('attempt_') || kind === 'pool_backoff_updated';
  return {
    refreshSummary: true,
    refreshOrders: touchesOrders,
    refreshOrderDetailId:
      orderId && selectedOrderId && orderId === selectedOrderId ? orderId : null,
    refreshProjects: touchesProjects,
    refreshAgents: touchesAgents,
  };
}

export type HarnessAvailability = 'loading' | 'enabled' | 'disabled' | 'unauthorized' | 'error';

export interface HarnessStoreSnapshot {
  availability: HarnessAvailability;
  connection: ConnectionState;
  error: string;
  resnapshotCount: number;
  summary: HarnessSummaryResponse | null;
  orders: HarnessOrderRecord[];
  orderDetails: Record<string, HarnessOrderDetailResponse>;
  projects: HarnessProjectEntry[];
  worktreesByProject: Record<string, HarnessWorktreesResponse>;
  agents: HarnessAgentsResponse | null;
  pendingCommands: PendingCommand[];
}

export function useHarnessStore(options: {
  token?: string;
  selectedOrderId: string | null;
  activeSection: 'orders' | 'order' | 'agents' | 'worktrees' | 'attention';
}) {
  const { token, selectedOrderId, activeSection } = options;
  const [availability, setAvailability] = useState<HarnessAvailability>('loading');
  const [connection, setConnection] = useState<ConnectionState>('connecting');
  const [error, setError] = useState('');
  const [resnapshotCount, setResnapshotCount] = useState(0);
  const [summary, setSummary] = useState<HarnessSummaryResponse | null>(null);
  const [orders, setOrders] = useState<HarnessOrderRecord[]>([]);
  const [orderDetails, setOrderDetails] = useState<Record<string, HarnessOrderDetailResponse>>({});
  const [projects, setProjects] = useState<HarnessProjectEntry[]>([]);
  const [worktreesByProject, setWorktreesByProject] = useState<
    Record<string, HarnessWorktreesResponse>
  >({});
  const [agents, setAgents] = useState<HarnessAgentsResponse | null>(null);
  const [pendingCommands, setPendingCommands] = useState<PendingCommand[]>([]);

  const selectedOrderRef = useRef<string | null>(selectedOrderId);
  selectedOrderRef.current = selectedOrderId;
  const cursorRef = useRef<{ generation: string; seq: string } | null>(null);

  const loadOrderDetail = useCallback(
    async (orderId: string, signal?: AbortSignal) => {
      const detail = await fetchHarnessOrderDetail(orderId, token, signal);
      setOrderDetails((prev) => ({ ...prev, [orderId]: detail }));
      return detail;
    },
    [token],
  );

  const loadWorktrees = useCallback(
    async (projectList: HarnessProjectEntry[], signal?: AbortSignal) => {
      const entries = await Promise.all(
        projectList.map(async (p) => {
          try {
            const wt = await fetchProjectWorktrees(p.project_id, token, signal);
            return [p.project_id, wt] as const;
          } catch {
            return null;
          }
        }),
      );
      const next: Record<string, HarnessWorktreesResponse> = {};
      for (const pair of entries) {
        if (pair) next[pair[0]] = pair[1];
      }
      setWorktreesByProject(next);
    },
    [token],
  );

  const refreshAll = useCallback(
    async (signal?: AbortSignal) => {
      try {
        const sum = await fetchHarnessSummary(token, signal);
        setSummary(sum);
        setAvailability('enabled');
        setError('');
        cursorRef.current = {
          generation: sum.recovery_generation,
          seq: sum.last_event_seq,
        };
        const [ordersRes, projectsRes, agentsRes] = await Promise.all([
          fetchHarnessOrders(token, undefined, signal),
          fetchHarnessProjects(token, signal),
          fetchHarnessAgents(token, signal),
        ]);
        setOrders(ordersRes.orders);
        setProjects(projectsRes.projects);
        setAgents(agentsRes);
        if (selectedOrderRef.current) {
          await loadOrderDetail(selectedOrderRef.current, signal).catch(() => undefined);
        }
        if (projectsRes.projects.length > 0) {
          await loadWorktrees(projectsRes.projects, signal);
        }
      } catch (err) {
        if (signal?.aborted) return;
        if (err instanceof ApiError) {
          if (err.status === 404) {
            setAvailability('disabled');
            setError('');
            return;
          }
          if (err.status === 401 || err.status === 403) {
            setAvailability('unauthorized');
            setError(err.message);
            return;
          }
        }
        setAvailability('error');
        setError(err instanceof Error ? err.message : 'Failed to load harness state');
      }
    },
    [token, loadOrderDetail, loadWorktrees],
  );

  // Load focused order detail immediately when user selects a different order.
  useEffect(() => {
    if (availability !== 'enabled' || !selectedOrderId) return;
    const ac = new AbortController();
    void loadOrderDetail(selectedOrderId, ac.signal).catch(() => undefined);
    return () => ac.abort();
  }, [availability, selectedOrderId, loadOrderDetail]);

  // Refresh worktrees or agents when switching directly to those tabs.
  useEffect(() => {
    if (availability !== 'enabled') return;
    const ac = new AbortController();
    if (activeSection === 'worktrees' && projects.length > 0) {
      void loadWorktrees(projects, ac.signal);
    } else if (activeSection === 'agents') {
      void fetchHarnessAgents(token, ac.signal)
        .then(setAgents)
        .catch(() => undefined);
    }
    return () => ac.abort();
  }, [availability, activeSection, projects, token, loadWorktrees]);

  // Single shared SSE subscription over `/v2/harness/events`.
  useEffect(() => {
    const lifetime = new AbortController();
    let streamController: AbortController | null = null;
    let reconnectTimer: ReturnType<typeof setTimeout> | undefined;

    async function applyDelta(event: HarnessSseEventPayload) {
      cursorRef.current = {
        generation: event.recovery_generation,
        seq: event.seq,
      };
      const plan = planScopedInvalidation(event, selectedOrderRef.current);
      const tasks: Promise<unknown>[] = [];
      if (plan.refreshSummary) {
        tasks.push(
          fetchHarnessSummary(token, lifetime.signal)
            .then(setSummary)
            .catch(() => undefined),
        );
      }
      if (plan.refreshOrders) {
        tasks.push(
          fetchHarnessOrders(token, undefined, lifetime.signal)
            .then((r) => setOrders(r.orders))
            .catch(() => undefined),
        );
      }
      if (plan.refreshOrderDetailId) {
        tasks.push(
          loadOrderDetail(plan.refreshOrderDetailId, lifetime.signal).catch(() => undefined),
        );
      }
      if (plan.refreshProjects) {
        tasks.push(
          fetchHarnessProjects(token, lifetime.signal)
            .then(async (r) => {
              setProjects(r.projects);
              await loadWorktrees(r.projects, lifetime.signal);
            })
            .catch(() => undefined),
        );
      }
      if (plan.refreshAgents) {
        tasks.push(
          fetchHarnessAgents(token, lifetime.signal)
            .then(setAgents)
            .catch(() => undefined),
        );
      }
      await Promise.all(tasks);
    }

    async function runLoop() {
      let failures = 0;
      await refreshAll(lifetime.signal);
      while (!lifetime.signal.aborted) {
        if (!cursorRef.current) {
          await new Promise<void>((resolve) => {
            reconnectTimer = setTimeout(resolve, retryDelayMs(failures));
          });
          if (lifetime.signal.aborted) return;
          failures += 1;
          await refreshAll(lifetime.signal);
          continue;
        }
        try {
          setConnection(failures ? 'reconnecting' : 'connecting');
          streamController = new AbortController();
          const abortStream = () => streamController?.abort();
          lifetime.signal.addEventListener('abort', abortStream, { once: true });
          const cursor = `${cursorRef.current.generation}:${cursorRef.current.seq}`;
          const response = await fetch(
            `/v2/harness/events?cursor=${encodeURIComponent(cursor)}`,
            {
              headers: {
                Accept: 'text/event-stream',
                ...(token ? { Authorization: `Bearer ${token}` } : {}),
              },
              signal: streamController.signal,
              cache: 'no-store',
            },
          );
          lifetime.signal.removeEventListener('abort', abortStream);
          if (lifetime.signal.aborted) return;
          if (response.status === 404) {
            setAvailability('disabled');
            setConnection('paused');
            return;
          }
          if (response.status === 401 || response.status === 403) {
            setAvailability('unauthorized');
            setConnection('paused');
            return;
          }
          if (!response.ok || !response.body) {
            throw new ApiError(`Harness SSE failed (${response.status})`, response.status);
          }
          setConnection('connected');
          failures = 0;
          let needsResnapshot = false;
          const parser = createSseParser((frame) => {
            if (frame.event === 'resnapshot') {
              needsResnapshot = true;
              setResnapshotCount((c) => c + 1);
              streamController?.abort();
              return;
            }
            if (frame.event === 'harness') {
              try {
                const payload = JSON.parse(frame.data) as HarnessSseEventPayload;
                void applyDelta(payload);
              } catch {
                // ignore malformed delta
              }
            }
          });
          const reader = response.body.getReader();
          const decoder = new TextDecoder();
          for (;;) {
            const { value, done } = await reader.read();
            if (done) break;
            parser.push(decoder.decode(value, { stream: true }));
          }
          if (needsResnapshot && !lifetime.signal.aborted) {
            cursorRef.current = null;
            await refreshAll(lifetime.signal);
          }
        } catch {
          if (lifetime.signal.aborted) return;
          failures += 1;
          setConnection('reconnecting');
          await new Promise<void>((resolve) => {
            reconnectTimer = setTimeout(resolve, retryDelayMs(failures));
          });
        }
      }
    }

    void runLoop();
    return () => {
      lifetime.abort();
      streamController?.abort();
      if (reconnectTimer) clearTimeout(reconnectTimer);
    };
  }, [token, refreshAll, loadOrderDetail, loadWorktrees]);

  const recordCommand = useCallback(
    async <T extends HarnessCommandReceiptResponse>(
      action: string,
      targetId: string,
      commandId: string,
      execute: () => Promise<T>,
    ): Promise<T | null> => {
      const pending: PendingCommand = {
        commandId,
        action,
        targetId,
        requestedAt: new Date().toISOString(),
        status: 'requested',
        observedState: null,
        duplicate: false,
      };
      setPendingCommands((prev) => [pending, ...prev].slice(0, 20));
      try {
        const receipt = await execute();
        setPendingCommands((prev) =>
          prev.map((item) =>
            item.commandId === commandId
              ? {
                  ...item,
                  status: 'acknowledged',
                  observedState: receipt.observed_state,
                  duplicate: receipt.duplicate,
                }
              : item,
          ),
        );
        await refreshAll();
        return receipt;
      } catch (err) {
        const message = err instanceof Error ? err.message : 'Command failed';
        setPendingCommands((prev) =>
          prev.map((item) =>
            item.commandId === commandId ? { ...item, status: 'failed', error: message } : item,
          ),
        );
        return null;
      }
    },
    [refreshAll],
  );

  const submitOrder = useCallback(
    async (spec: HarnessOrderSpec) => {
      const commandId = newCommandId(`create-${spec.order_id}`);
      return recordCommand('create', spec.order_id, commandId, () =>
        createHarnessOrder(spec, commandId, token),
      );
    },
    [recordCommand, token],
  );

  const dispatchOrderAction = useCallback(
    async (
      orderId: string,
      action: OrderControlAction,
      extra?: {
        expected_revision?: string;
        plan_revision?: number;
        reason?: string;
        note?: string;
      },
    ) => {
      const commandId = newCommandId(`${action}-${orderId}`);
      return recordCommand(action, orderId, commandId, () =>
        sendOrderAction(
          orderId,
          action,
          { command_id: commandId, ...extra },
          token,
        ),
      );
    },
    [recordCommand, token],
  );

  const dispatchTaskRetry = useCallback(
    async (taskId: string, orderId: string, reason?: string) => {
      const commandId = newCommandId(`retry-${taskId}`);
      return recordCommand('retry', taskId, commandId, () =>
        retryHarnessTask(taskId, orderId, commandId, reason, token),
      );
    },
    [recordCommand, token],
  );

  return {
    availability,
    connection,
    error,
    resnapshotCount,
    summary,
    orders,
    orderDetails,
    projects,
    worktreesByProject,
    agents,
    pendingCommands,
    refreshAll,
    submitOrder,
    dispatchOrderAction,
    dispatchTaskRetry,
  };
}
