import { useState, type FormEvent } from 'react';
import type {
  HarnessOrderSpec,
  HarnessProjectEntry,
} from './api';

export function OrderSubmitForm({
  projects,
  onSubmit,
  onCancel,
}: {
  projects: HarnessProjectEntry[];
  onSubmit: (spec: HarnessOrderSpec) => Promise<void>;
  onCancel?: () => void;
}) {
  const defaultProject = projects[0]?.project_id ?? 'admiralty';
  const defaultBase = projects[0]?.base_ref ?? 'main';

  const [orderId, setOrderId] = useState(
    () => `wo-${Date.now().toString(36)}`,
  );
  const [title, setTitle] = useState('');
  const [projectId, setProjectId] = useState(defaultProject);
  const [baseRef, setBaseRef] = useState(defaultBase);
  const [deliver, setDeliver] = useState<'branch_only' | 'pull_request' | 'local_fast_forward'>(
    'branch_only',
  );
  const [approvalMode, setApprovalMode] = useState<'review' | 'auto'>('review');
  const [requestText, setRequestText] = useState('');
  const [outcomeText, setOutcomeText] = useState('');
  const [submitting, setSubmitting] = useState(false);
  const [formError, setFormError] = useState('');

  async function handleSubmit(event: FormEvent) {
    event.preventDefault();
    setFormError('');
    const trimmedTitle = title.trim();
    const trimmedRequest = requestText.trim();
    const trimmedOutcome = outcomeText.trim() || trimmedTitle;
    const trimmedOrderId = orderId.trim();
    if (!trimmedOrderId || !trimmedTitle || !trimmedRequest || !projectId.trim()) {
      setFormError('Order ID, title, target project, and request prose are required.');
      return;
    }
    const spec: HarnessOrderSpec = {
      schema_version: 1,
      order_id: trimmedOrderId,
      root_id: `root-${trimmedOrderId}`,
      title: trimmedTitle,
      request_text: trimmedRequest,
      targets: [
        {
          project_id: projectId.trim(),
          base_ref: baseRef.trim() || 'main',
          deliver,
        },
      ],
      outcomes: [
        {
          id: 'O1',
          text: trimmedOutcome,
          source_quote: trimmedRequest.includes(trimmedOutcome) ? trimmedOutcome : null,
        },
      ],
      budget: {
        max_cost_microusd: '5000000',
        max_input_tokens: '500000',
        max_output_tokens: '150000',
        max_wall_secs: 3600,
        max_total_attempts: 12,
      },
      approval: { mode: approvalMode },
      requested_planner_profile: null,
      requested_worker_profile: null,
    };
    setSubmitting(true);
    try {
      await onSubmit(spec);
      setTitle('');
      setRequestText('');
      setOutcomeText('');
      setOrderId(`wo-${Date.now().toString(36)}`);
    } catch (err) {
      setFormError(err instanceof Error ? err.message : 'Failed to submit order');
    } finally {
      setSubmitting(false);
    }
  }

  return (
    <section className="harness-panel" aria-labelledby="submit-order-heading">
      <div className="harness-panel-head">
        <h2 id="submit-order-heading">Submit work order</h2>
        {onCancel && (
          <button type="button" className="secondary-button" onClick={onCancel}>
            Close form
          </button>
        )}
      </div>
      {formError && (
        <div className="error-banner" role="alert">
          <span>Validation error</span>
          <span>{formError}</span>
        </div>
      )}
      <form className="harness-form" onSubmit={(e) => void handleSubmit(e)}>
        <div className="harness-field">
          <label htmlFor="wo-order-id">Order ID</label>
          <input
            id="wo-order-id"
            value={orderId}
            onChange={(e) => setOrderId(e.target.value)}
            required
          />
        </div>
        <div className="harness-field">
          <label htmlFor="wo-title">Title</label>
          <input
            id="wo-title"
            value={title}
            onChange={(e) => setTitle(e.target.value)}
            placeholder="Add feature or fix bug"
            required
          />
        </div>
        <div className="harness-field">
          <label htmlFor="wo-project">Target repository</label>
          {projects.length > 0 ? (
            <select
              id="wo-project"
              value={projectId}
              onChange={(e) => {
                const next = e.target.value;
                setProjectId(next);
                const found = projects.find((p) => p.project_id === next);
                if (found) setBaseRef(found.base_ref);
              }}
            >
              {projects.map((p) => (
                <option key={p.project_id} value={p.project_id}>
                  {p.project_id} ({p.base_ref})
                </option>
              ))}
            </select>
          ) : (
            <input
              id="wo-project"
              value={projectId}
              onChange={(e) => setProjectId(e.target.value)}
              required
            />
          )}
        </div>
        <div className="harness-field">
          <label htmlFor="wo-base-ref">Base Git ref</label>
          <input
            id="wo-base-ref"
            value={baseRef}
            onChange={(e) => setBaseRef(e.target.value)}
            required
          />
        </div>
        <div className="harness-field">
          <label htmlFor="wo-deliver">Delivery mode</label>
          <select
            id="wo-deliver"
            value={deliver}
            onChange={(e) =>
              setDeliver(
                e.target.value as 'branch_only' | 'pull_request' | 'local_fast_forward',
              )
            }
          >
            <option value="branch_only">Branch only (no push)</option>
            <option value="pull_request">Pull request (rebase-only)</option>
            <option value="local_fast_forward">Local fast-forward</option>
          </select>
        </div>
        <div className="harness-field">
          <label htmlFor="wo-approval">Plan approval mode</label>
          <select
            id="wo-approval"
            value={approvalMode}
            onChange={(e) => setApprovalMode(e.target.value as 'review' | 'auto')}
          >
            <option value="review">Review plan before running</option>
            <option value="auto">Auto-approve lint-clean plan</option>
          </select>
        </div>
        <div className="harness-field harness-form-full">
          <label htmlFor="wo-request">Work-order request prose</label>
          <textarea
            id="wo-request"
            value={requestText}
            onChange={(e) => setRequestText(e.target.value)}
            placeholder="Describe desired outcomes, constraints, and acceptance checks..."
            required
          />
        </div>
        <div className="harness-field harness-form-full">
          <label htmlFor="wo-outcome">Primary required outcome (O1)</label>
          <input
            id="wo-outcome"
            value={outcomeText}
            onChange={(e) => setOutcomeText(e.target.value)}
            placeholder="Verifiable outcome statement (defaults to title)"
          />
        </div>
        <div className="harness-actions harness-form-full">
          <button type="submit" className="primary-button" disabled={submitting}>
            {submitting ? 'Submitting order…' : 'Create work order'}
          </button>
        </div>
      </form>
    </section>
  );
}
