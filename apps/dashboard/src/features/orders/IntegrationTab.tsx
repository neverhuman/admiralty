import type { HarnessOrderDetailResponse } from './api';

export function IntegrationTab({
  detail,
  onRequestLand,
}: {
  detail: HarnessOrderDetailResponse;
  onRequestLand: () => void;
}) {
  return (
    <div className="harness-view">
      <section className="harness-panel" aria-label="Integration merge train">
        <div className="harness-panel-head">
          <h3>Serialized merge queue ({detail.merge_queue.length})</h3>
          {!['delivered', 'cancelled', 'failed'].includes(detail.order.state) && (
            <button type="button" className="primary-button" onClick={onRequestLand}>
              Request landing
            </button>
          )}
        </div>
        {detail.merge_queue.length === 0 ? (
          <div className="empty-state">No candidates enqueued in the merge train yet.</div>
        ) : (
          <div className="harness-table-scroll">
            <table className="harness-table">
              <thead>
                <tr>
                  <th scope="col">Pos</th>
                  <th scope="col">Project</th>
                  <th scope="col">Task</th>
                  <th scope="col">Candidate SHA</th>
                  <th scope="col">State</th>
                </tr>
              </thead>
              <tbody>
                {detail.merge_queue.map((entry) => (
                  <tr key={entry.entry_id}>
                    <td>{entry.position}</td>
                    <td>{entry.project_id}</td>
                    <td>{entry.task_id}</td>
                    <td>
                      <code>{entry.candidate_commit.slice(0, 12)}</code>
                    </td>
                    <td>
                      <span className="harness-badge info">{entry.state}</span>
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        )}
      </section>

      <section className="harness-panel" aria-label="Order worktree lanes">
        <div className="harness-panel-head">
          <h3>Order lanes ({detail.lanes.length})</h3>
        </div>
        {detail.lanes.length === 0 ? (
          <div className="empty-state">No git worktree lanes registered for this order.</div>
        ) : (
          <div className="harness-table-scroll">
            <table className="harness-table">
              <thead>
                <tr>
                  <th scope="col">Lane</th>
                  <th scope="col">Kind</th>
                  <th scope="col">Branch</th>
                  <th scope="col">State</th>
                  <th scope="col">Head commit</th>
                </tr>
              </thead>
              <tbody>
                {detail.lanes.map((lane) => (
                  <tr key={lane.lane_id}>
                    <td>{lane.lane_id}</td>
                    <td>{lane.kind}</td>
                    <td>
                      <code>{lane.branch}</code>
                    </td>
                    <td>
                      <span
                        className={`harness-badge ${
                          lane.state === 'quarantined'
                            ? 'err'
                            : lane.state === 'merged'
                              ? 'ok'
                              : 'info'
                        }`}
                      >
                        {lane.state}
                      </span>
                    </td>
                    <td>
                      <code>{(lane.head_commit ?? lane.base_commit).slice(0, 12)}</code>
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        )}
      </section>

      {detail.overlaps.length > 0 && (
        <section className="harness-panel" aria-label="Cross-Captain path overlaps">
          <div className="harness-panel-head">
            <h3>Cross-Captain path overlaps ({detail.overlaps.length})</h3>
          </div>
          <div className="harness-card-grid">
            {detail.overlaps.map((ov, i) => (
              <article className="harness-subcard" key={`${ov.order_a}-${ov.order_b}-${i}`}>
                <span className="harness-badge warn">Policy: {ov.policy}</span>
                <strong>
                  {ov.project_id}: {ov.order_a} ↔ {ov.order_b}
                </strong>
                <small>Paths: {ov.overlapping_paths.join(', ')}</small>
              </article>
            ))}
          </div>
        </section>
      )}
    </div>
  );
}
