import { computeOutcomeCoverage, type HarnessOrderDetailResponse } from './api';

export function TasksTab({
  detail,
  onInspectRun,
  onRetryTask,
}: {
  detail: HarnessOrderDetailResponse;
  onInspectRun: (runId: string) => void;
  onRetryTask: (taskId: string) => void;
}) {
  const coverage = computeOutcomeCoverage(detail);
  const verdictsByAttempt = new Map(detail.verdicts.map((v) => [v.attempt_id, v]));

  return (
    <div className="harness-view">
      <section className="harness-panel" aria-label="Outcome coverage">
        <div className="harness-panel-head">
          <h3>
            Required outcomes ({coverage.verified}/{coverage.total} required outcomes verified)
          </h3>
        </div>
        <div className="harness-card-grid">
          {coverage.outcomes.map((o) => (
            <article className="harness-subcard" key={o.id}>
              <div>
                <span className={`harness-badge ${o.verified ? 'ok' : 'info'}`}>
                  {o.id} · {o.verified ? 'verified' : 'in progress'}
                </span>
              </div>
              <strong>{o.text}</strong>
              <small>Tasks: {o.taskKeys.join(', ') || 'unplanned'}</small>
            </article>
          ))}
        </div>
      </section>

      <section className="harness-panel" aria-label="Attempts and verification verdicts">
        <div className="harness-panel-head">
          <h3>Attempts &amp; verification matrix (failed attempts preserved)</h3>
        </div>
        {detail.attempts.length === 0 ? (
          <div className="empty-state">No task attempts recorded yet.</div>
        ) : (
          <div className="harness-table-scroll">
            <table className="harness-table">
              <thead>
                <tr>
                  <th scope="col">Task / Attempt</th>
                  <th scope="col">State</th>
                  <th scope="col">Model (req → obs)</th>
                  <th scope="col">Checks &amp; Verdict</th>
                  <th scope="col">Actions</th>
                </tr>
              </thead>
              <tbody>
                {detail.attempts.map((att) => {
                  const verdict = verdictsByAttempt.get(att.attempt_id);
                  const badgeTone =
                    att.state === 'accepted'
                      ? 'ok'
                      : att.state === 'rejected' || att.state === 'outcome_unknown'
                        ? 'err'
                        : 'info';
                  return (
                    <tr key={att.attempt_id}>
                      <td>
                        <strong>{att.task_id}</strong>
                        <small>
                          #{att.attempt_number} · {att.attempt_id}
                          {!att.counted_attempt ? ' (non-consuming)' : ''}
                        </small>
                      </td>
                      <td>
                        <span className={`harness-badge ${badgeTone}`}>{att.state}</span>
                        {att.reject_reason && <small>Reason: {att.reject_reason}</small>}
                      </td>
                      <td>
                        <strong>{att.requested_model}</strong>
                        <small>
                          Observed: {att.observed_model ?? 'unknown'} ({att.profile_id})
                        </small>
                      </td>
                      <td>
                        {verdict ? (
                          <div>
                            <span className={`harness-badge ${verdict.accepted ? 'ok' : 'err'}`}>
                              {verdict.accepted ? 'accepted' : 'rejected'}
                            </span>
                            <div>{verdict.summary}</div>
                            {verdict.out_of_scope_paths.length > 0 && (
                              <small>
                                Out of scope: {verdict.out_of_scope_paths.join(', ')}
                              </small>
                            )}
                            {verdict.checks.map((chk) => (
                              <div key={chk.check_id}>
                                <small>
                                  {chk.check_id}: {chk.passed ? 'PASS' : 'FAIL'} (exit{' '}
                                  {chk.exit_code ?? 'none'}, {chk.duration_ms}ms)
                                </small>
                                {!chk.passed && chk.output_tail && (
                                  <pre className="harness-code-tail">{chk.output_tail}</pre>
                                )}
                              </div>
                            ))}
                          </div>
                        ) : (
                          <span className="muted">Pending verdict</span>
                        )}
                      </td>
                      <td>
                        <div className="harness-actions">
                          <button
                            type="button"
                            className="secondary-button"
                            onClick={() => onInspectRun(att.attempt_id)}
                          >
                            Transcript
                          </button>
                          {att.state === 'rejected' && (
                            <button
                              type="button"
                              className="secondary-button"
                              onClick={() => onRetryTask(att.task_id)}
                            >
                              Retry task
                            </button>
                          )}
                        </div>
                      </td>
                    </tr>
                  );
                })}
              </tbody>
            </table>
          </div>
        )}
      </section>
    </div>
  );
}
