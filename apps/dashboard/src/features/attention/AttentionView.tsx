import type { HarnessAttentionItem, OrderControlAction } from '../orders/api';

export function AttentionView({
  items,
  onOrderAction,
  onSelectOrder,
}: {
  items: HarnessAttentionItem[];
  onOrderAction: (orderId: string, action: OrderControlAction) => Promise<void>;
  onSelectOrder: (orderId: string) => void;
}) {
  return (
    <div className="harness-view">
      <section className="harness-panel" aria-label="Attention queue">
        <div className="harness-panel-head">
          <h2>Operator attention queue ({items.length})</h2>
        </div>

        {items.length === 0 ? (
          <div className="empty-state">
            No pending approvals, blocking worker questions, or host/pool alerts.
          </div>
        ) : (
          <div className="harness-card-grid">
            {items.map((item) => {
              const tone =
                item.kind === 'blocking_question' ||
                item.kind === 'task_escalation' ||
                item.kind === 'host_guard'
                  ? 'err'
                  : 'warn';
              return (
                <article className="harness-subcard" key={item.attention_id}>
                  <div className="harness-panel-head" style={{ marginBottom: 4 }}>
                    <span className={`harness-badge ${tone}`}>{item.kind}</span>
                    <small>{item.created_utc}</small>
                  </div>
                  <strong>{item.title}</strong>
                  <span>{item.detail}</span>
                  <div className="harness-actions" style={{ marginTop: 6 }}>
                    {item.order_id && (
                      <button
                        type="button"
                        className="secondary-button"
                        onClick={() => onSelectOrder(item.order_id!)}
                      >
                        Inspect order
                      </button>
                    )}
                    {item.order_id && item.actions.includes('approve') && (
                      <button
                        type="button"
                        className="primary-button"
                        onClick={() => void onOrderAction(item.order_id!, 'approve')}
                      >
                        Approve plan
                      </button>
                    )}
                    {item.order_id && item.actions.includes('reject') && (
                      <button
                        type="button"
                        className="secondary-button"
                        onClick={() => void onOrderAction(item.order_id!, 'reject')}
                      >
                        Reject
                      </button>
                    )}
                    {item.order_id && item.actions.includes('resume') && (
                      <button
                        type="button"
                        className="primary-button"
                        onClick={() => void onOrderAction(item.order_id!, 'resume')}
                      >
                        Resume
                      </button>
                    )}
                    {item.order_id && item.actions.includes('pause') && (
                      <button
                        type="button"
                        className="secondary-button"
                        onClick={() => void onOrderAction(item.order_id!, 'pause')}
                      >
                        Pause
                      </button>
                    )}
                  </div>
                </article>
              );
            })}
          </div>
        )}
      </section>
    </div>
  );
}
