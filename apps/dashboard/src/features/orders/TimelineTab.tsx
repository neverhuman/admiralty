import { useState, type FormEvent } from 'react';
import type { HarnessOrderDetailResponse } from './api';

export function TimelineTab({
  detail,
  onAddNote,
}: {
  detail: HarnessOrderDetailResponse;
  onAddNote: (note: string) => Promise<void>;
}) {
  const [noteDraft, setNoteDraft] = useState('');
  const [sending, setSending] = useState(false);

  const items = [
    {
      id: `created-${detail.order.order_id}`,
      ts: detail.order.created_utc,
      kind: 'order_created',
      summary: `Order "${detail.order.spec.title}" created`,
    },
    ...detail.attempts.map((a) => ({
      id: `att-${a.attempt_id}`,
      ts: a.started_utc,
      kind: `attempt_${a.state}`,
      summary: `Attempt #${a.attempt_number} on ${a.task_id} (${a.profile_id} → ${a.observed_model ?? a.requested_model})`,
    })),
    ...detail.verdicts.map((v) => ({
      id: `verdict-${v.verdict_id}`,
      ts: v.decided_utc,
      kind: v.accepted ? 'verdict_accepted' : 'verdict_rejected',
      summary: `${v.task_id}: ${v.summary}`,
    })),
    ...detail.decisions.map((d) => ({
      id: `dec-${d.decision_id}`,
      ts: d.decided_utc,
      kind: d.kind,
      summary:
        typeof d.payload === 'string' ? d.payload : JSON.stringify(d.payload),
    })),
  ].sort((a, b) => a.ts.localeCompare(b.ts));

  async function handleNoteSubmit(e: FormEvent) {
    e.preventDefault();
    const trimmed = noteDraft.trim();
    if (!trimmed) return;
    setSending(true);
    try {
      await onAddNote(trimmed);
      setNoteDraft('');
    } finally {
      setSending(false);
    }
  }

  return (
    <div className="harness-view">
      <section className="harness-panel" aria-label="Add operator note">
        <div className="harness-panel-head">
          <h3>Operator steering note</h3>
        </div>
        <form className="harness-form" onSubmit={(e) => void handleNoteSubmit(e)}>
          <div className="harness-field harness-form-full">
            <label htmlFor="order-note-input">Note for Captain / next worker brief</label>
            <input
              id="order-note-input"
              value={noteDraft}
              onChange={(e) => setNoteDraft(e.target.value)}
              placeholder="Add steering note or answer a blocking worker question..."
            />
          </div>
          <div className="harness-actions">
            <button type="submit" className="primary-button" disabled={sending || !noteDraft.trim()}>
              {sending ? 'Recording note…' : 'Record note'}
            </button>
          </div>
        </form>
      </section>

      <section className="harness-panel" aria-label="Order chronological timeline">
        <div className="harness-panel-head">
          <h3>Chronological timeline ({items.length} events)</h3>
        </div>
        <div className="harness-table-scroll">
          <table className="harness-table">
            <thead>
              <tr>
                <th scope="col">UTC Time</th>
                <th scope="col">Kind</th>
                <th scope="col">Detail</th>
              </tr>
            </thead>
            <tbody>
              {items.map((item) => (
                <tr key={item.id}>
                  <td>
                    <code>{item.ts}</code>
                  </td>
                  <td>
                    <span className="harness-badge info">{item.kind}</span>
                  </td>
                  <td>{item.summary}</td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      </section>
    </div>
  );
}
