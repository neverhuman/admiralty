import { useState } from 'react';
import {
  computeOutcomeCoverage,
  type HarnessOrderDetailResponse,
  type OrderControlAction,
} from './api';
import type { PendingCommand } from './store';
import { PlanDagTab } from './PlanDagTab';
import { TasksTab } from './TasksTab';
import { IntegrationTab } from './IntegrationTab';
import { CostTab } from './CostTab';
import { TimelineTab } from './TimelineTab';

type DetailTab = 'plan' | 'tasks' | 'integration' | 'cost' | 'timeline';

export function OrderDetailView({
  detail,
  pendingCommands,
  onAction,
  onRetryTask,
  onInspectRun,
  onBack,
}: {
  detail: HarnessOrderDetailResponse | null;
  pendingCommands: PendingCommand[];
  onAction: (
    orderId: string,
    action: OrderControlAction,
    extra?: { expected_revision?: string; plan_revision?: number; note?: string; reason?: string },
  ) => Promise<void>;
  onRetryTask: (taskId: string, orderId: string) => Promise<void>;
  onInspectRun: (runId: string) => void;
  onBack: () => void;
}) {
  const [tab, setTab] = useState<DetailTab>('plan');

  if (!detail) {
    return (
      <section className="harness-panel" aria-label="Work order detail">
        <div className="harness-panel-head">
          <h2>Work order not loaded</h2>
          <button type="button" className="secondary-button" onClick={onBack}>
            Back to orders
          </button>
        </div>
        <div className="empty-state">Select a work order from the orders list to inspect it.</div>
      </section>
    );
  }

  const order = detail.order;
  const coverage = computeOutcomeCoverage(detail);
  const orderPending = pendingCommands.filter((c) => c.targetId === order.order_id);
  const terminal = ['delivered', 'cancelled', 'failed'].includes(order.state);

  const tabs: Array<{ id: DetailTab; label: string }> = [
    { id: 'plan', label: `Plan DAG (${detail.plan?.tasks.length ?? 0})` },
    { id: 'tasks', label: `Tasks (${detail.attempts.length})` },
    { id: 'integration', label: `Integration (${detail.merge_queue.length})` },
    { id: 'cost', label: 'Cost' },
    { id: 'timeline', label: `Timeline (${detail.decisions.length + detail.verdicts.length})` },
  ];

  return (
    <div className="harness-view">
      <section className="harness-panel" aria-label="Order overview header">
        <div className="harness-panel-head">
          <div>
            <button type="button" className="harness-link-button" onClick={onBack}>
              ← All work orders
            </button>
            <h2 style={{ marginTop: 6 }}>{order.spec.title}</h2>
            <small>
              ID: <code>{order.order_id}</code> · Revision {order.revision} · Epoch{' '}
              {order.captain_epoch} · {coverage.verified}/{coverage.total} required outcomes
              verified
            </small>
          </div>
          <div className="harness-actions">
            <span
              className={`harness-badge ${
                order.state === 'delivered'
                  ? 'ok'
                  : order.state === 'blocked' || order.state === 'failed'
                    ? 'err'
                    : order.state === 'plan_review' || order.state === 'paused'
                      ? 'warn'
                      : 'info'
              }`}
            >
              Observed: {order.state}
            </span>
            {order.state === 'draft' && (
              <button
                type="button"
                className="primary-button"
                onClick={() =>
                  void onAction(order.order_id, 'plan', { expected_revision: order.revision })
                }
              >
                Start planning
              </button>
            )}
            {order.state === 'plan_review' && (
              <>
                <button
                  type="button"
                  className="primary-button"
                  onClick={() =>
                    void onAction(order.order_id, 'approve', {
                      expected_revision: order.revision,
                      plan_revision: detail.plan?.plan_revision ?? 1,
                    })
                  }
                >
                  Approve plan
                </button>
                <button
                  type="button"
                  className="secondary-button"
                  onClick={() =>
                    void onAction(order.order_id, 'reject', { expected_revision: order.revision })
                  }
                >
                  Reject plan
                </button>
              </>
            )}
            {!terminal && order.state !== 'paused' && order.state !== 'blocked' && (
              <button
                type="button"
                className="secondary-button"
                onClick={() =>
                  void onAction(order.order_id, 'pause', { expected_revision: order.revision })
                }
              >
                Pause
              </button>
            )}
            {(order.state === 'paused' || order.state === 'blocked') && (
              <button
                type="button"
                className="primary-button"
                onClick={() =>
                  void onAction(order.order_id, 'resume', { expected_revision: order.revision })
                }
              >
                Resume
              </button>
            )}
            {!terminal && (
              <button
                type="button"
                className="harness-danger-button"
                onClick={() =>
                  void onAction(order.order_id, 'cancel', { expected_revision: order.revision })
                }
              >
                Cancel order
              </button>
            )}
          </div>
        </div>

        {order.blocked_reason && (
          <div className="error-banner" role="status">
            <span>Blocked</span>
            <span>{order.blocked_reason}</span>
          </div>
        )}

        {orderPending.length > 0 && (
          <div className="harness-command-strip" role="status" aria-live="polite">
            {orderPending.slice(0, 3).map((cmd) => (
              <span key={cmd.commandId}>
                <strong>Requested: {cmd.action}</strong> ({cmd.status}) ·{' '}
                <span>Observed: {cmd.observedState ?? order.state}</span>
                {cmd.duplicate ? ' · idempotent replay' : ''}
                {cmd.error ? ` · ${cmd.error}` : ''}
              </span>
            ))}
          </div>
        )}
      </section>

      <div className="harness-tabs" role="tablist" aria-label="Order detail sections">
        {tabs.map((item) => (
          <button
            key={item.id}
            type="button"
            role="tab"
            aria-selected={tab === item.id}
            className="harness-tab"
            onClick={() => setTab(item.id)}
          >
            {item.label}
          </button>
        ))}
      </div>

      {tab === 'plan' && (
        <PlanDagTab
          detail={detail}
          onApprove={() =>
            void onAction(order.order_id, 'approve', {
              expected_revision: order.revision,
              plan_revision: detail.plan?.plan_revision ?? 1,
            })
          }
          onReject={() =>
            void onAction(order.order_id, 'reject', { expected_revision: order.revision })
          }
        />
      )}
      {tab === 'tasks' && (
        <TasksTab
          detail={detail}
          onInspectRun={onInspectRun}
          onRetryTask={(taskId) => void onRetryTask(taskId, order.order_id)}
        />
      )}
      {tab === 'integration' && (
        <IntegrationTab
          detail={detail}
          onRequestLand={() =>
            void onAction(order.order_id, 'land', { reason: 'Operator requested landing from UI' })
          }
        />
      )}
      {tab === 'cost' && <CostTab detail={detail} />}
      {tab === 'timeline' && (
        <TimelineTab
          detail={detail}
          onAddNote={async (note) => {
            await onAction(order.order_id, 'note', { note });
          }}
        />
      )}
    </div>
  );
}
