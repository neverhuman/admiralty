import { useState } from 'react';
import {
  formatBytesGiB,
  type HarnessOrderRecord,
  type HarnessOrderSpec,
  type HarnessProjectEntry,
  type HarnessSummaryResponse,
} from './api';
import type { PendingCommand } from './store';
import { OrderSubmitForm } from './OrderSubmitForm';

export function OrdersView({
  summary,
  orders,
  projects,
  pendingCommands,
  onSelectOrder,
  onSubmitOrder,
}: {
  summary: HarnessSummaryResponse;
  orders: HarnessOrderRecord[];
  projects: HarnessProjectEntry[];
  pendingCommands: PendingCommand[];
  onSelectOrder: (orderId: string) => void;
  onSubmitOrder: (spec: HarnessOrderSpec) => Promise<void>;
}) {
  const [showForm, setShowForm] = useState(false);
  const [stateFilter, setStateFilter] = useState('all');

  const filtered =
    stateFilter === 'all' ? orders : orders.filter((o) => o.state === stateFilter);

  const loadFormatted = `${Math.floor(summary.host.load_avg_1m_x100 / 100)}.${String(
    summary.host.load_avg_1m_x100 % 100,
  ).padStart(2, '0')}`;

  return (
    <div className="harness-view">
      <div className="harness-banner" role="region" aria-label="Execution profile banner">
        <div>
          <strong>Autonomous Harness Active ({summary.summary.execution_profile})</strong> — Local
          Admiral supervisor coordinating isolated Git worktrees. Legacy `/v1/*` and `/v2/fleet`
          qualification remains unchanged.
        </div>
        <div className="harness-banner-meta">
          <span>Admiral turns: {summary.admiral_model_turns}</span>
          <span>
            Host: {summary.host.healthy ? 'healthy' : 'guard active'} (load {loadFormatted}/
            {summary.host.cpu_count} CPUs)
          </span>
          <span>Mem free: {formatBytesGiB(summary.host.mem_available_bytes)}</span>
          <span>Disk free: {formatBytesGiB(summary.host.disk_free_bytes)}</span>
        </div>
      </div>

      <section className="metric-grid" aria-label="Harness summary metrics">
        <article className="metric-card">
          <div className="metric-top">
            <span>Active orders</span>
          </div>
          <strong>{summary.summary.active_orders}</strong>
          <small>{orders.length} total recorded</small>
        </article>
        <article className="metric-card">
          <div className="metric-top">
            <span>Active attempts</span>
          </div>
          <strong>{summary.summary.active_attempts}</strong>
          <small>
            Host cap: {summary.host.active_workers}/{summary.host.max_workers} workers
          </small>
        </article>
        <article className="metric-card">
          <div className="metric-top">
            <span>Active lanes</span>
          </div>
          <strong>{summary.summary.active_lanes}</strong>
          <small>{projects.length} registered repositories</small>
        </article>
        <article className="metric-card">
          <div className="metric-top">
            <span>Attention queue</span>
          </div>
          <strong>{summary.attention_count}</strong>
          <small>{summary.overlaps.length} path overlaps detected</small>
        </article>
      </section>

      {pendingCommands.length > 0 && (
        <div className="harness-command-strip" role="status" aria-live="polite">
          <span>Latest control command:</span>
          <strong>
            Requested {pendingCommands[0].action} on {pendingCommands[0].targetId}
          </strong>
          <span>({pendingCommands[0].status})</span>
          {pendingCommands[0].observedState && (
            <span>· Observed: {pendingCommands[0].observedState}</span>
          )}
        </div>
      )}

      {showForm && (
        <OrderSubmitForm
          projects={projects}
          onSubmit={async (spec) => {
            await onSubmitOrder(spec);
            setShowForm(false);
          }}
          onCancel={() => setShowForm(false)}
        />
      )}

      <section className="harness-panel" aria-label="Work orders table">
        <div className="harness-panel-head">
          <h2>Work orders ({filtered.length})</h2>
          <div className="harness-actions">
            <label htmlFor="orders-state-filter" className="muted">
              State filter
            </label>
            <select
              id="orders-state-filter"
              value={stateFilter}
              onChange={(e) => setStateFilter(e.target.value)}
            >
              <option value="all">All states</option>
              <option value="draft">Draft</option>
              <option value="planning">Planning</option>
              <option value="plan_review">Plan review</option>
              <option value="running">Running</option>
              <option value="integrating">Integrating</option>
              <option value="delivering">Delivering</option>
              <option value="delivered">Delivered</option>
              <option value="paused">Paused</option>
              <option value="blocked">Blocked</option>
              <option value="cancelled">Cancelled</option>
              <option value="failed">Failed</option>
            </select>
            <button
              type="button"
              className="primary-button"
              onClick={() => setShowForm((open) => !open)}
            >
              {showForm ? 'Hide new order form' : 'New work order'}
            </button>
          </div>
        </div>

        {filtered.length === 0 ? (
          <div className="empty-state">
            No work orders match the current filter. Create a work order to begin planning.
          </div>
        ) : (
          <>
            <div className="harness-table-scroll responsive-desktop">
              <table className="harness-table">
                <thead>
                  <tr>
                    <th scope="col">Order</th>
                    <th scope="col">State</th>
                    <th scope="col">Targets</th>
                    <th scope="col">Outcomes</th>
                    <th scope="col">Revision</th>
                    <th scope="col">Updated (UTC)</th>
                  </tr>
                </thead>
                <tbody>
                  {filtered.map((order) => (
                    <tr key={order.order_id}>
                      <td>
                        <button
                          type="button"
                          className="harness-link-button"
                          onClick={() => onSelectOrder(order.order_id)}
                        >
                          {order.spec.title}
                        </button>
                        <small>{order.order_id}</small>
                      </td>
                      <td>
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
                          {order.state}
                        </span>
                      </td>
                      <td>
                        {order.spec.targets.map((t) => `${t.project_id}@${t.base_ref}`).join(', ')}
                      </td>
                      <td>
                        {order.spec.outcomes.length}{' '}
                        {order.spec.outcomes.length === 1 ? 'outcome' : 'outcomes'}
                      </td>
                      <td>rev {order.revision}</td>
                      <td>
                        <code>{order.updated_utc}</code>
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
            <div className="harness-mobile-cards">
              {filtered.map((order) => (
                <article className="harness-subcard" key={`card-${order.order_id}`}>
                  <div className="harness-panel-head" style={{ marginBottom: 4 }}>
                    <button
                      type="button"
                      className="harness-link-button"
                      onClick={() => onSelectOrder(order.order_id)}
                    >
                      {order.spec.title}
                    </button>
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
                      {order.state}
                    </span>
                  </div>
                  <small>
                    ID: {order.order_id} · rev {order.revision} · {order.spec.outcomes.length}{' '}
                    {order.spec.outcomes.length === 1 ? 'outcome' : 'outcomes'}
                  </small>
                  <small>
                    Targets:{' '}
                    {order.spec.targets.map((t) => `${t.project_id}@${t.base_ref}`).join(', ')}
                  </small>
                  <small>Updated: {order.updated_utc}</small>
                </article>
              ))}
            </div>
          </>
        )}
      </section>
    </div>
  );
}
