import {
  formatBytesGiB,
  type HarnessPathOverlap,
  type HarnessProjectEntry,
  type HarnessWorktreesResponse,
} from '../orders/api';

export function WorktreesView({
  projects,
  worktreesByProject,
  overlaps,
  onSelectOrder,
}: {
  projects: HarnessProjectEntry[];
  worktreesByProject: Record<string, HarnessWorktreesResponse>;
  overlaps: HarnessPathOverlap[];
  onSelectOrder: (orderId: string) => void;
}) {
  return (
    <div className="harness-view">
      {overlaps.length > 0 && (
        <section className="harness-panel" aria-label="Cross-Captain overlap alerts">
          <div className="harness-panel-head">
            <h2>Cross-Captain path overlaps ({overlaps.length})</h2>
          </div>
          <div className="harness-card-grid">
            {overlaps.map((ov, i) => (
              <article className="harness-subcard" key={`${ov.project_id}-${ov.order_a}-${i}`}>
                <span className="harness-badge warn">Policy: {ov.policy}</span>
                <strong>
                  {ov.project_id}: {ov.order_a} ↔ {ov.order_b}
                </strong>
                <small>Overlapping paths: {ov.overlapping_paths.join(', ')}</small>
              </article>
            ))}
          </div>
        </section>
      )}

      {projects.length === 0 ? (
        <section className="harness-panel">
          <div className="empty-state">No repositories registered in harness configuration.</div>
        </section>
      ) : (
        projects.map((project) => {
          const wt = worktreesByProject[project.project_id];
          const lanes = wt?.lanes ?? [];
          return (
            <section
              className="harness-panel"
              key={project.project_id}
              aria-label={`Repository ${project.project_id} worktrees`}
            >
              <div className="harness-panel-head">
                <div>
                  <h2>{project.project_id}</h2>
                  <small>
                    <code>{project.repo_path}</code> · base <code>{project.base_ref}</code> ·
                    overlap policy <code>{project.on_overlap}</code>
                  </small>
                </div>
                <div className="harness-actions">
                  <span className="harness-badge info">
                    Lanes: {project.active_lanes}/{project.max_active_lanes}
                  </span>
                  <span className="harness-badge info">
                    Disk free: {formatBytesGiB(wt?.disk_free_bytes)}
                  </span>
                  {(wt?.quarantined_count ?? 0) > 0 && (
                    <span className="harness-badge err">
                      Quarantined: {wt?.quarantined_count}
                    </span>
                  )}
                </div>
              </div>

              {lanes.length === 0 ? (
                <div className="empty-state">
                  No active linked worktrees in this repository (primary checkout untouched).
                </div>
              ) : (
                <div className="harness-table-scroll">
                  <table className="harness-table">
                    <thead>
                      <tr>
                        <th scope="col">Lane</th>
                        <th scope="col">Owner Order</th>
                        <th scope="col">Kind</th>
                        <th scope="col">Branch</th>
                        <th scope="col">State</th>
                      </tr>
                    </thead>
                    <tbody>
                      {lanes.map((lane) => (
                        <tr key={lane.lane_id}>
                          <td>
                            <strong>{lane.lane_id}</strong>
                            <small>{lane.worktree_path}</small>
                          </td>
                          <td>
                            <button
                              type="button"
                              className="harness-link-button"
                              onClick={() => onSelectOrder(lane.order_id)}
                            >
                              {lane.order_id}
                            </button>
                          </td>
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
                        </tr>
                      ))}
                    </tbody>
                  </table>
                </div>
              )}
            </section>
          );
        })
      )}
    </div>
  );
}
