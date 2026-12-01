import { describe, expect, it } from 'vitest';
import { renderToStaticMarkup } from 'react-dom/server';
import {
  computeOutcomeCoverage,
  formatBytesGiB,
  formatMicroUsd,
  parseOrderDetailResponse,
  parseOrdersListResponse,
  parseRunEventsResponse,
  parseSummaryResponse,
  type HarnessAgentEvent,
  type HarnessAgentsResponse,
  type HarnessOrderDetailResponse,
  type HarnessOrderRecord,
  type HarnessProjectEntry,
  type HarnessSummaryResponse,
  type HarnessWorktreesResponse,
} from './api';
import {
  appendBoundedTranscript,
  MAX_TRANSCRIPT_BYTES,
  planScopedInvalidation,
  type PendingCommand,
} from './store';
import { OrdersView } from './OrdersView';
import { OrderDetailView } from './OrderDetailView';
import { AgentsView } from '../agents/AgentsView';
import { WorktreesView } from '../worktrees/WorktreesView';
import { AttentionView } from '../attention/AttentionView';

function sampleOrder(overrides: Partial<HarnessOrderRecord> = {}): HarnessOrderRecord {
  return {
    schema_version: 1,
    order_id: 'wo-demo-1',
    revision: '2',
    captain_epoch: '1',
    state: 'running',
    previous_state: null,
    active_plan_revision: 1,
    spec: {
      schema_version: 1,
      order_id: 'wo-demo-1',
      root_id: 'root-wo-demo-1',
      title: 'Implement command center',
      request_text: 'Build work-order views and verify with axe-core.',
      targets: [
        {
          project_id: 'admiralty',
          base_ref: 'main',
          deliver: 'branch_only',
        },
      ],
      outcomes: [
        { id: 'O1', text: 'Render Orders DAG', source_quote: 'Build work-order views' },
        { id: 'O2', text: 'Pass axe-core audit', source_quote: 'verify with axe-core' },
      ],
      budget: {
        max_cost_microusd: '5000000',
        max_input_tokens: '500000',
        max_output_tokens: '150000',
        max_wall_secs: 3600,
        max_total_attempts: 12,
      },
      approval: { mode: 'review' },
      requested_planner_profile: 'planner-1',
      requested_worker_profile: 'worker-t0',
    },
    blocked_reason: null,
    created_utc: '2026-12-01T12:00:00Z',
    updated_utc: '2026-12-01T12:05:00Z',
    ...overrides,
  };
}

function sampleSummary(): HarnessSummaryResponse {
  return {
    schema_version: 1,
    summary: {
      schema_version: 1,
      execution_profile: 'trusted_local',
      runtime_enabled: true,
      active_orders: 1,
      active_attempts: 1,
      active_lanes: 2,
      adapters: [
        {
          profile_id: 'fake-worker',
          provider: 'fake',
          status: 'ready',
          observed_version: 'admiralty-fake-agent 0.1.0',
          detail: null,
        },
      ],
    },
    recovery_generation: 'gen-42',
    last_event_seq: '15',
    host: {
      max_workers: 4,
      active_workers: 1,
      load_avg_1m_x100: 215,
      cpu_count: 16,
      max_load_percent: 85,
      mem_available_bytes: '42949672960',
      min_free_memory_bytes: '21474836480',
      disk_free_bytes: '107374182400',
      min_free_disk_bytes: '53687091200',
      healthy: true,
      degraded_reasons: [],
    },
    pools: [
      {
        pool_id: 'pool-a',
        max_concurrent: 4,
        active: 1,
        exhausted_until_utc: null,
        backoff_secs: 0,
        failure_count: 0,
        last_reason: null,
        updated_utc: '2026-12-01T12:05:00Z',
      },
    ],
    attention_count: 1,
    overlaps: [],
    attention: [
      {
        attention_id: 'plan-review:wo-demo-1:2',
        kind: 'plan_review',
        order_id: 'wo-demo-1',
        task_id: null,
        project_id: 'admiralty',
        title: 'Plan awaiting approval: Implement command center',
        detail: 'Review 2 planned tasks before launching workers.',
        created_utc: '2026-12-01T12:05:00Z',
        actions: ['approve', 'reject'],
      },
    ],
    admiral_model_turns: 0,
  };
}

function sampleDetail(): HarnessOrderDetailResponse {
  const order = sampleOrder();
  return {
    schema_version: 1,
    order,
    plan: {
      schema_version: 1,
      order_id: 'wo-demo-1',
      plan_revision: 1,
      base_commits: { admiralty: '0000000000000000000000000000000000000000' },
      outcomes: order.spec.outcomes,
      tasks: [
        {
          key: 't1',
          kind: 'feature',
          project_id: 'admiralty',
          title: 'Build DAG view',
          objective: 'Implement SVG DAG and table',
          non_goals: ['No backend changes'],
          owned_paths: ['apps/dashboard/src/features/orders/PlanDagTab.tsx'],
          forbidden_paths: [],
          read_first: ['apps/dashboard/src/router.ts'],
          depends_on: [],
          cross_project_after: [],
          covers: ['O1'],
          criteria: [{ id: 'CR1', text: 'Renders tasks', check_ids: ['C1'] }],
          checks: [
            {
              id: 'C1',
              program: 'pnpm',
              args: ['test'],
              cwd: '.',
              timeout_secs: 60,
              on_base: 'fail',
            },
          ],
          difficulty: 'medium',
          size: { files: 2, changed_lines: 120 },
          required_capabilities: ['coding'],
          review: 'none',
        },
        {
          key: 't2',
          kind: 'test',
          project_id: 'admiralty',
          title: 'Add axe E2E',
          objective: 'Verify WCAG 2.1 AA',
          non_goals: [],
          owned_paths: ['apps/dashboard/e2e/orders.e2e.ts'],
          forbidden_paths: [],
          read_first: [],
          depends_on: ['t1'],
          cross_project_after: [],
          covers: ['O2'],
          criteria: [{ id: 'CR2', text: 'Zero axe violations', check_ids: ['C2'] }],
          checks: [
            {
              id: 'C2',
              program: 'pnpm',
              args: ['test'],
              cwd: '.',
              timeout_secs: 60,
              on_base: 'fail',
            },
          ],
          difficulty: 'simple',
          size: { files: 1, changed_lines: 80 },
          required_capabilities: ['coding'],
          review: 'none',
        },
      ],
      final_checks: [],
      assumptions: ['Offline deterministic tests only'],
      questions: [],
    },
    plan_approved: true,
    lanes: [
      {
        schema_version: 1,
        lane_id: 'lane-t1-a1',
        order_id: 'wo-demo-1',
        project_id: 'admiralty',
        task_id: 'wo-demo-1-t1',
        attempt_number: 1,
        kind: 'task',
        state: 'merged',
        branch: 'adm/wo-wo-demo-1/t/t1/a1',
        worktree_path: '/tmp/repo/.agent/worktrees/wo-wo-demo-1/t-t1-a1',
        base_commit: 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa',
        head_commit: 'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb',
        created_utc: '2026-12-01T12:01:00Z',
        updated_utc: '2026-12-01T12:04:00Z',
      },
    ],
    attempts: [
      {
        schema_version: 1,
        attempt_id: 'att-t1-1',
        order_id: 'wo-demo-1',
        task_id: 'wo-demo-1-t1',
        attempt_number: 1,
        counted_attempt: true,
        state: 'rejected',
        reject_reason: 'check_failed',
        lane_id: 'lane-t1-a1',
        profile_id: 'worker-t0',
        requested_model: 'gpt-5-mini',
        observed_model: 'gpt-5-mini-2026',
        requested_effort: 'low',
        provider_session_id: 'sess-1',
        candidate_commit: 'cccccccccccccccccccccccccccccccccccccccc',
        usage: {
          input_tokens: '1200',
          cached_input_tokens: '200',
          output_tokens: '400',
          reasoning_output_tokens: '50',
          cost_microusd: null,
          cost_known: false,
        },
        started_utc: '2026-12-01T12:01:00Z',
        finished_utc: '2026-12-01T12:02:00Z',
      },
      {
        schema_version: 1,
        attempt_id: 'att-t1-2',
        order_id: 'wo-demo-1',
        task_id: 'wo-demo-1-t1',
        attempt_number: 2,
        counted_attempt: true,
        state: 'accepted',
        reject_reason: null,
        lane_id: 'lane-t1-a1',
        profile_id: 'worker-t1',
        requested_model: 'gpt-5',
        observed_model: 'gpt-5-2026',
        requested_effort: 'medium',
        provider_session_id: 'sess-2',
        candidate_commit: 'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb',
        usage: {
          input_tokens: '1800',
          cached_input_tokens: '400',
          output_tokens: '600',
          reasoning_output_tokens: '100',
          cost_microusd: '45000',
          cost_known: true,
        },
        started_utc: '2026-12-01T12:02:30Z',
        finished_utc: '2026-12-01T12:04:00Z',
      },
    ],
    verdicts: [
      {
        schema_version: 1,
        verdict_id: 'v-1',
        order_id: 'wo-demo-1',
        task_id: 'wo-demo-1-t1',
        attempt_id: 'att-t1-1',
        candidate_commit: 'cccccccccccccccccccccccccccccccccccccccc',
        accepted: false,
        reject_reason: 'check_failed',
        checks: [
          {
            check_id: 'C1',
            exit_code: 1,
            passed: false,
            timed_out: false,
            duration_ms: '320',
            output_digest: 'sha256:deadbeef',
            output_tail: 'FAIL test_dag',
          },
        ],
        changed_paths: ['apps/dashboard/src/features/orders/PlanDagTab.tsx'],
        out_of_scope_paths: [],
        tree_mutated_by_check: false,
        summary: 'Check C1 failed',
        decided_utc: '2026-12-01T12:02:05Z',
      },
      {
        schema_version: 1,
        verdict_id: 'v-2',
        order_id: 'wo-demo-1',
        task_id: 'wo-demo-1-t1',
        attempt_id: 'att-t1-2',
        candidate_commit: 'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb',
        accepted: true,
        reject_reason: null,
        checks: [
          {
            check_id: 'C1',
            exit_code: 0,
            passed: true,
            timed_out: false,
            duration_ms: '290',
            output_digest: 'sha256:cafebabe',
            output_tail: 'PASS test_dag',
          },
        ],
        changed_paths: ['apps/dashboard/src/features/orders/PlanDagTab.tsx'],
        out_of_scope_paths: [],
        tree_mutated_by_check: false,
        summary: 'All checks passed',
        decided_utc: '2026-12-01T12:04:05Z',
      },
    ],
    merge_queue: [
      {
        entry_id: 'mq-1',
        order_id: 'wo-demo-1',
        project_id: 'admiralty',
        task_id: 'wo-demo-1-t1',
        attempt_id: 'att-t1-2',
        candidate_commit: 'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb',
        state: 'merged',
        position: 1,
        created_utc: '2026-12-01T12:04:00Z',
        updated_utc: '2026-12-01T12:04:10Z',
      },
    ],
    decisions: [
      {
        decision_id: 'dec-1',
        order_id: 'wo-demo-1',
        task_id: null,
        kind: 'operator_note',
        payload: { author: 'operator', note: 'Keep contrast >= 4.5:1' },
        decided_utc: '2026-12-01T12:03:00Z',
      },
    ],
    overlaps: [],
    recovery_generation: 'gen-42',
    last_event_seq: '15',
  };
}

describe('harness command center contracts, store, and views', () => {
  it('validates generated contract payloads and rejects malformed summaries', () => {
    const summary = parseSummaryResponse(sampleSummary());
    expect(summary.summary.execution_profile).toBe('trusted_local');
    expect(() => parseSummaryResponse({ schema_version: 1, summary: { broken: true } })).toThrow();

    const list = parseOrdersListResponse({
      schema_version: 1,
      orders: [sampleOrder()],
      recovery_generation: 'gen-42',
      last_event_seq: '15',
    });
    expect(list.orders).toHaveLength(1);

    const detail = parseOrderDetailResponse(sampleDetail());
    expect(detail.verdicts).toHaveLength(2);

    const events = parseRunEventsResponse({
      schema_version: 1,
      run_id: 'att-t1-2',
      events: [
        {
          schema_version: 1,
          seq: '1',
          run_id: 'att-t1-2',
          observed_utc: '2026-12-01T12:02:31Z',
          payload: { kind: 'text_delta', text: 'Running tests' },
        },
      ],
      next_seq: '1',
      has_more: false,
    });
    expect(events.events).toHaveLength(1);
  });

  it('bounds client transcript memory strictly at 256 KiB and counts evictions', () => {
    const chunkText = 'x'.repeat(20_000);
    const batch: HarnessAgentEvent[] = Array.from({ length: 20 }, (_, i) => ({
      schema_version: 1,
      seq: String(i + 1),
      run_id: 'run-big',
      observed_utc: '2026-12-01T12:00:00Z',
      payload: { kind: 'text_delta', text: chunkText },
    }));
    const state = appendBoundedTranscript(
      { events: [], retainedBytes: 0, evictedCount: 0 },
      batch,
      MAX_TRANSCRIPT_BYTES,
    );
    expect(state.retainedBytes).toBeLessThanOrEqual(MAX_TRANSCRIPT_BYTES);
    expect(state.evictedCount).toBeGreaterThan(0);
    expect(state.events[state.events.length - 1]?.seq).toBe('20');

    // Deduplication preserves exact count on replay.
    const replayed = appendBoundedTranscript(state, [batch[batch.length - 1]], MAX_TRANSCRIPT_BYTES);
    expect(replayed.events.length).toBe(state.events.length);
  });

  it('computes scoped SSE invalidations without refetching unrelated orders', () => {
    const planSame = planScopedInvalidation(
      {
        seq: '16',
        recovery_generation: 'gen-42',
        order_id: 'wo-demo-1',
        kind: 'attempt_updated',
        payload: {},
        observed_utc: '2026-12-01T12:06:00Z',
      },
      'wo-demo-1',
    );
    expect(planSame.refreshOrders).toBe(true);
    expect(planSame.refreshOrderDetailId).toBe('wo-demo-1');
    expect(planSame.refreshAgents).toBe(true);

    const planOther = planScopedInvalidation(
      {
        seq: '17',
        recovery_generation: 'gen-42',
        order_id: 'wo-other',
        kind: 'pool_backoff_updated',
        payload: {},
        observed_utc: '2026-12-01T12:06:00Z',
      },
      'wo-demo-1',
    );
    expect(planOther.refreshOrderDetailId).toBeNull();
    expect(planOther.refreshAgents).toBe(true);
  });

  it('computes outcome coverage and truthful unknown costs accurately', () => {
    const coverage = computeOutcomeCoverage(sampleDetail());
    expect(coverage.verified).toBe(1);
    expect(coverage.total).toBe(2);
    expect(formatMicroUsd(null, false)).toBe('Unknown');
    expect(formatMicroUsd('45000', true)).toBe('$0.04');
    expect(formatBytesGiB('42949672960')).toBe('40.0 GiB');
  });

  it('renders Orders, OrderDetail (truthful requested vs observed), Agents, Worktrees, and Attention views', () => {
    const summary = sampleSummary();
    const detail = sampleDetail();
    const projects: HarnessProjectEntry[] = [
      {
        project_id: 'admiralty',
        repo_path: '/tmp/admiralty',
        base_ref: 'main',
        max_active_lanes: 8,
        active_lanes: 1,
        permissions: 'workspace_write',
        approval: 'review',
        deliver: 'branch_only',
        auto_merge: false,
        on_overlap: 'warn',
        updated_utc: '2026-12-01T12:00:00Z',
      },
    ];
    const pending: PendingCommand[] = [
      {
        commandId: 'cancel-1',
        action: 'cancel',
        targetId: 'wo-demo-1',
        requestedAt: '2026-12-01T12:06:00Z',
        status: 'requested',
        observedState: null,
        duplicate: false,
      },
    ];

    const ordersHtml = renderToStaticMarkup(
      <OrdersView
        summary={summary}
        orders={[detail.order]}
        projects={projects}
        pendingCommands={pending}
        onSelectOrder={() => undefined}
        onSubmitOrder={async () => undefined}
      />,
    );
    expect(ordersHtml).toContain('trusted_local');
    expect(ordersHtml).toContain('Admiral turns: 0');
    expect(ordersHtml).toContain('Implement command center');

    // Cancel request MUST show Requested: cancel separately from Observed: running!
    const detailHtml = renderToStaticMarkup(
      <OrderDetailView
        detail={detail}
        pendingCommands={pending}
        onAction={async () => undefined}
        onRetryTask={async () => undefined}
        onInspectRun={() => undefined}
        onBack={() => undefined}
      />,
    );
    expect(detailHtml).toContain('1/2 required outcomes verified');
    expect(detailHtml).toContain('Requested: cancel');
    expect(detailHtml).toContain('Observed: running');
    expect(detailHtml).toContain('Keyboard-accessible task dependency table');

    const agentsData: HarnessAgentsResponse = {
      schema_version: 1,
      adapters: summary.summary.adapters,
      pools: summary.pools,
      active_runs: [],
      recent_attempts: detail.attempts,
    };
    const agentsHtml = renderToStaticMarkup(<AgentsView agents={agentsData} />);
    expect(agentsHtml).toContain('fake-worker');
    expect(agentsHtml).toContain('ready');
    expect(agentsHtml).toContain('gpt-5-mini-2026');

    const wtMap: Record<string, HarnessWorktreesResponse> = {
      admiralty: {
        schema_version: 1,
        project_id: 'admiralty',
        lanes: detail.lanes,
        disk_free_bytes: '107374182400',
        quarantined_count: 0,
        overlaps: [],
      },
    };
    const wtHtml = renderToStaticMarkup(
      <WorktreesView
        projects={projects}
        worktreesByProject={wtMap}
        overlaps={[]}
        onSelectOrder={() => undefined}
      />,
    );
    expect(wtHtml).toContain('adm/wo-wo-demo-1/t/t1/a1');

    const attentionHtml = renderToStaticMarkup(
      <AttentionView
        items={summary.attention}
        onOrderAction={async () => undefined}
        onSelectOrder={() => undefined}
      />,
    );
    expect(attentionHtml).toContain('Plan awaiting approval');
    expect(attentionHtml).toContain('Approve plan');
  });
});
