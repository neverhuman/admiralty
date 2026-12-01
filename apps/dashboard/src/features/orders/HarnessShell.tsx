import { useState } from 'react';
import { navigate } from '../../router';
import { useHarnessStore } from './store';
import { OrdersView } from './OrdersView';
import { OrderDetailView } from './OrderDetailView';
import { AgentsView } from '../agents/AgentsView';
import { WorktreesView } from '../worktrees/WorktreesView';
import { AttentionView } from '../attention/AttentionView';
import { RunTranscriptDrawer } from '../agents/RunTranscriptDrawer';
import './harness.css';

export type HarnessSection = 'orders' | 'order' | 'agents' | 'worktrees' | 'attention';

export default function HarnessShell({
  section,
  orderId,
  token,
  onAccess,
}: {
  section: HarnessSection;
  orderId: string | null;
  token?: string;
  onAccess: () => void;
}) {
  const store = useHarnessStore({
    token,
    selectedOrderId: orderId,
    activeSection: section,
  });
  const [inspectRunId, setInspectRunId] = useState<string | null>(null);

  if (store.availability === 'loading') {
    return <div className="loading-card" role="status">Connecting to autonomous harness…</div>;
  }

  if (store.availability === 'disabled') {
    return (
      <section className="harness-panel" aria-label="Harness disabled">
        <div className="harness-panel-head">
          <h2>Autonomous harness is disabled</h2>
        </div>
        <p>
          Start <code>admiraltyd --harness-config &lt;0600-toml&gt;</code> to opt into the{' '}
          <code>trusted_local</code> execution profile and enable Work Orders, Agents, Worktrees,
          and Attention controls. Legacy read-only observation views remain unaffected.
        </p>
      </section>
    );
  }

  if (store.availability === 'unauthorized') {
    return (
      <section className="harness-panel" aria-label="Harness authentication required">
        <div className="harness-panel-head">
          <h2>Session token required</h2>
          <button type="button" className="primary-button" onClick={onAccess}>
            Open session access
          </button>
        </div>
        <p>
          Provide the private server bearer token in Session access to manage autonomous work
          orders. Tokens stay in page memory only.
        </p>
      </section>
    );
  }

  if (store.availability === 'error' || !store.summary) {
    return (
      <div className="error-banner" role="alert">
        <span>Harness unavailable</span>
        <span>{store.error || 'Could not reach /v2/harness/summary'}</span>
        <button type="button" className="text-button" onClick={() => void store.refreshAll()}>
          Retry
        </button>
      </div>
    );
  }

  const openOrder = (id: string) => navigate('order', { id });

  return (
    <>
      {section === 'orders' && (
        <OrdersView
          summary={store.summary}
          orders={store.orders}
          projects={store.projects}
          pendingCommands={store.pendingCommands}
          onSelectOrder={openOrder}
          onSubmitOrder={async (spec) => {
            await store.submitOrder(spec);
          }}
        />
      )}
      {section === 'order' && (
        <OrderDetailView
          detail={orderId ? (store.orderDetails[orderId] ?? null) : null}
          pendingCommands={store.pendingCommands}
          onAction={async (id, action, extra) => {
            await store.dispatchOrderAction(id, action, extra);
          }}
          onRetryTask={async (taskId, oid) => {
            await store.dispatchTaskRetry(taskId, oid);
          }}
          onInspectRun={(runId) => setInspectRunId(runId)}
          onBack={() => navigate('orders')}
        />
      )}
      {section === 'agents' && <AgentsView agents={store.agents} token={token} />}
      {section === 'worktrees' && (
        <WorktreesView
          projects={store.projects}
          worktreesByProject={store.worktreesByProject}
          overlaps={store.summary.overlaps}
          onSelectOrder={openOrder}
        />
      )}
      {section === 'attention' && (
        <AttentionView
          items={store.summary.attention}
          onOrderAction={async (id, action) => {
            await store.dispatchOrderAction(id, action);
          }}
          onSelectOrder={openOrder}
        />
      )}
      {inspectRunId && (
        <RunTranscriptDrawer
          runId={inspectRunId}
          token={token}
          onClose={() => setInspectRunId(null)}
        />
      )}
    </>
  );
}
