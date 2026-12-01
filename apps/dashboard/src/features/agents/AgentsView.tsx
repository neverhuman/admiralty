import { useState } from 'react';
import type { HarnessAgentsResponse } from '../orders/api';
import { RunTranscriptDrawer } from './RunTranscriptDrawer';

export function AgentsView({
  agents,
  token,
}: {
  agents: HarnessAgentsResponse | null;
  token?: string;
}) {
  const [selectedRunId, setSelectedRunId] = useState<string | null>(null);

  if (!agents) {
    return <div className="loading-card">Loading probed provider adapters and runs…</div>;
  }

  return (
    <div className="harness-view">
      <section className="harness-panel" aria-label="Probed provider adapters">
        <div className="harness-panel-head">
          <h2>Probed provider adapters ({agents.adapters.length})</h2>
        </div>
        <div className="harness-card-grid">
          {agents.adapters.map((adapter) => {
            const tone =
              adapter.status === 'ready'
                ? 'ok'
                : adapter.status === 'unknown_dialect'
                  ? 'warn'
                  : 'err';
            return (
              <article className="harness-subcard" key={adapter.profile_id}>
                <div className="harness-panel-head" style={{ marginBottom: 4 }}>
                  <strong>{adapter.profile_id}</strong>
                  <span className={`harness-badge ${tone}`}>{adapter.status}</span>
                </div>
                <small>Provider: {adapter.provider}</small>
                <small>Version: {adapter.observed_version ?? 'unknown'}</small>
                {adapter.detail && <small>{adapter.detail}</small>}
              </article>
            );
          })}
        </div>
      </section>

      <section className="harness-panel" aria-label="Provider pools">
        <div className="harness-panel-head">
          <h2>Provider pools &amp; backoff ({agents.pools.length})</h2>
        </div>
        {agents.pools.length === 0 ? (
          <div className="empty-state">No named provider pools configured.</div>
        ) : (
          <div className="harness-table-scroll">
            <table className="harness-table">
              <thead>
                <tr>
                  <th scope="col">Pool</th>
                  <th scope="col">Concurrency</th>
                  <th scope="col">Status</th>
                  <th scope="col">Failures</th>
                  <th scope="col">Last reason</th>
                </tr>
              </thead>
              <tbody>
                {agents.pools.map((pool) => (
                  <tr key={pool.pool_id}>
                    <td>
                      <strong>{pool.pool_id}</strong>
                    </td>
                    <td>
                      {pool.active} / {pool.max_concurrent}
                    </td>
                    <td>
                      <span className={`harness-badge ${pool.exhausted_until_utc ? 'warn' : 'ok'}`}>
                        {pool.exhausted_until_utc ? `backoff until ${pool.exhausted_until_utc}` : 'available'}
                      </span>
                    </td>
                    <td>{pool.failure_count}</td>
                    <td>{pool.last_reason ?? '—'}</td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        )}
      </section>

      <section className="harness-panel" aria-label="Active and recent agent runs">
        <div className="harness-panel-head">
          <h2>
            Active runs ({agents.active_runs.length}) &amp; recent attempts (
            {agents.recent_attempts.length})
          </h2>
        </div>
        {agents.recent_attempts.length === 0 ? (
          <div className="empty-state">No agent attempts recorded yet.</div>
        ) : (
          <div className="harness-table-scroll">
            <table className="harness-table">
              <thead>
                <tr>
                  <th scope="col">Attempt / Run</th>
                  <th scope="col">Order / Task</th>
                  <th scope="col">Requested → Observed model</th>
                  <th scope="col">State</th>
                  <th scope="col">Transcript</th>
                </tr>
              </thead>
              <tbody>
                {agents.recent_attempts.map((att) => (
                  <tr key={att.attempt_id}>
                    <td>
                      <strong>{att.attempt_id}</strong>
                      <small>{att.profile_id}</small>
                    </td>
                    <td>
                      <strong>{att.order_id}</strong>
                      <small>{att.task_id}</small>
                    </td>
                    <td>
                      <strong>{att.requested_model}</strong>
                      <small>Observed: {att.observed_model ?? 'unknown'}</small>
                    </td>
                    <td>
                      <span
                        className={`harness-badge ${
                          att.state === 'accepted'
                            ? 'ok'
                            : att.state === 'rejected'
                              ? 'err'
                              : 'info'
                        }`}
                      >
                        {att.state}
                      </span>
                    </td>
                    <td>
                      <button
                        type="button"
                        className="secondary-button"
                        onClick={() => setSelectedRunId(att.attempt_id)}
                      >
                        Inspect transcript
                      </button>
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        )}
      </section>

      {selectedRunId && (
        <RunTranscriptDrawer
          runId={selectedRunId}
          token={token}
          onClose={() => setSelectedRunId(null)}
        />
      )}
    </div>
  );
}
