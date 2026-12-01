import { useMemo, useState } from 'react';
import type { HarnessOrderDetailResponse } from './api';

interface DagNode {
  key: string;
  title: string;
  kind: string;
  layer: number;
  x: number;
  y: number;
  status: string;
  dependsOn: string[];
  ownedPaths: string[];
}

function layoutPlanDag(detail: HarnessOrderDetailResponse): {
  nodes: DagNode[];
  edges: Array<{ from: DagNode; to: DagNode }>;
  width: number;
  height: number;
} {
  const tasks = detail.plan?.tasks ?? [];
  const verdictByTask = new Map<string, boolean>();
  for (const v of detail.verdicts) {
    if (v.accepted) verdictByTask.set(v.task_id, true);
    else if (!verdictByTask.has(v.task_id)) verdictByTask.set(v.task_id, false);
  }
  const activeTaskIds = new Set(
    detail.attempts
      .filter((a) => ['queued', 'preparing', 'running', 'exited', 'verifying'].includes(a.state))
      .map((a) => a.task_id),
  );

  const byKey = new Map(tasks.map((t) => [t.key, t]));
  const layerMemo = new Map<string, number>();

  function getLayer(key: string, stack = new Set<string>()): number {
    const cached = layerMemo.get(key);
    if (cached !== undefined) return cached;
    if (stack.has(key)) return 0;
    stack.add(key);
    const task = byKey.get(key);
    const deps = task?.depends_on ?? [];
    const layer =
      deps.length === 0 ? 0 : 1 + Math.max(...deps.map((dep) => getLayer(dep, new Set(stack))));
    layerMemo.set(key, layer);
    return layer;
  }

  const byLayer = new Map<number, typeof tasks>();
  for (const task of tasks) {
    const layer = getLayer(task.key);
    const bucket = byLayer.get(layer) ?? [];
    bucket.push(task);
    byLayer.set(layer, bucket);
  }

  const colWidth = 210;
  const rowHeight = 84;
  const nodes: DagNode[] = [];
  const nodeByKey = new Map<string, DagNode>();
  let maxRow = 1;
  const maxLayer = Math.max(0, ...byLayer.keys());

  for (let layer = 0; layer <= maxLayer; layer += 1) {
    const bucket = byLayer.get(layer) ?? [];
    maxRow = Math.max(maxRow, bucket.length);
    bucket.forEach((task, idx) => {
      const derivedId = `${detail.order.order_id}-${task.key}`;
      let status = 'pending';
      if (verdictByTask.get(derivedId) === true || verdictByTask.get(task.key) === true) {
        status = 'accepted';
      } else if (activeTaskIds.has(derivedId) || activeTaskIds.has(task.key)) {
        status = 'running';
      } else if (verdictByTask.get(derivedId) === false || verdictByTask.get(task.key) === false) {
        status = 'rejected';
      }
      const node: DagNode = {
        key: task.key,
        title: task.title,
        kind: task.kind,
        layer,
        x: 24 + layer * colWidth,
        y: 24 + idx * rowHeight,
        status,
        dependsOn: task.depends_on,
        ownedPaths: task.owned_paths,
      };
      nodes.push(node);
      nodeByKey.set(task.key, node);
    });
  }

  const edges: Array<{ from: DagNode; to: DagNode }> = [];
  for (const node of nodes) {
    for (const dep of node.dependsOn) {
      const from = nodeByKey.get(dep);
      if (from) edges.push({ from, to: node });
    }
  }

  return {
    nodes,
    edges,
    width: Math.max(520, (maxLayer + 1) * colWidth + 40),
    height: Math.max(140, maxRow * rowHeight + 40),
  };
}

export function PlanDagTab({
  detail,
  onApprove,
  onReject,
}: {
  detail: HarnessOrderDetailResponse;
  onApprove: () => void;
  onReject: () => void;
}) {
  const [selectedKey, setSelectedKey] = useState<string | null>(
    detail.plan?.tasks[0]?.key ?? null,
  );
  const dag = useMemo(() => layoutPlanDag(detail), [detail]);

  if (!detail.plan) {
    return (
      <section className="harness-panel" aria-label="Plan DAG">
        <div className="empty-state">
          No plan proposal recorded yet. Trigger planning to generate a validated task DAG.
        </div>
      </section>
    );
  }

  const selectedTask = detail.plan.tasks.find((t) => t.key === selectedKey) ?? null;

  return (
    <section className="harness-panel" aria-label="Plan DAG">
      <div className="harness-panel-head">
        <div>
          <h3>
            Plan revision {detail.plan.plan_revision}{' '}
            <span className={`harness-badge ${detail.plan_approved ? 'ok' : 'warn'}`}>
              {detail.plan_approved ? 'Approved' : 'Pending approval'}
            </span>
          </h3>
        </div>
        {detail.order.state === 'plan_review' && (
          <div className="harness-actions">
            <button type="button" className="primary-button" onClick={onApprove}>
              Approve plan
            </button>
            <button type="button" className="secondary-button" onClick={onReject}>
              Reject plan
            </button>
          </div>
        )}
      </div>

      <div className="harness-dag-canvas" role="region" aria-label="Task dependency graph">
        <svg
          className="harness-dag-svg"
          viewBox={`0 0 ${dag.width} ${dag.height}`}
          role="img"
          aria-label={`Plan DAG with ${dag.nodes.length} planned tasks`}
        >
          {dag.edges.map((edge) => {
            const x1 = edge.from.x + 172;
            const y1 = edge.from.y + 28;
            const x2 = edge.to.x;
            const y2 = edge.to.y + 28;
            const mid = (x1 + x2) / 2;
            return (
              <path
                key={`${edge.from.key}-${edge.to.key}`}
                className="harness-dag-edge"
                d={`M ${x1} ${y1} C ${mid} ${y1}, ${mid} ${y2}, ${x2} ${y2}`}
              />
            );
          })}
          {dag.nodes.map((node) => (
            <g
              key={node.key}
              className={`harness-dag-node ${selectedKey === node.key ? 'selected' : ''}`}
              transform={`translate(${node.x}, ${node.y})`}
              tabIndex={0}
              role="button"
              aria-label={`Select task ${node.key}: ${node.title} (${node.status})`}
              onClick={() => setSelectedKey(node.key)}
              onKeyDown={(e) => {
                if (e.key === 'Enter' || e.key === ' ') {
                  e.preventDefault();
                  setSelectedKey(node.key);
                }
              }}
            >
              <rect width={172} height={56} rx={6} />
              <text x={10} y={22}>
                {node.key} ({node.status})
              </text>
              <text x={10} y={41}>
                {node.title.length > 22 ? `${node.title.slice(0, 21)}…` : node.title}
              </text>
            </g>
          ))}
        </svg>
      </div>

      {selectedTask && (
        <div className="harness-subcard" style={{ marginBottom: 14 }}>
          <strong>
            Selected task: {selectedTask.key} — {selectedTask.title}
          </strong>
          <span>Objective: {selectedTask.objective}</span>
          <span>Owned paths: {selectedTask.owned_paths.join(', ') || 'none'}</span>
          <span>
            Checks: {selectedTask.checks.map((c) => `${c.id} (${c.program})`).join(', ') || 'none'}
          </span>
        </div>
      )}

      <h4>Keyboard-accessible task dependency table</h4>
      <div className="harness-table-scroll">
        <table className="harness-table">
          <thead>
            <tr>
              <th scope="col">Key</th>
              <th scope="col">Title</th>
              <th scope="col">Kind</th>
              <th scope="col">Depends on</th>
              <th scope="col">Covers</th>
              <th scope="col">Owned paths</th>
              <th scope="col">Checks</th>
            </tr>
          </thead>
          <tbody>
            {detail.plan.tasks.map((task) => (
              <tr key={task.key}>
                <td>
                  <button
                    type="button"
                    className="harness-link-button"
                    onClick={() => setSelectedKey(task.key)}
                  >
                    {task.key}
                  </button>
                </td>
                <td>{task.title}</td>
                <td>{task.kind}</td>
                <td>{task.depends_on.join(', ') || '—'}</td>
                <td>{task.covers.join(', ') || '—'}</td>
                <td>{task.owned_paths.join(', ')}</td>
                <td>{task.checks.length}</td>
              </tr>
            ))}
          </tbody>
        </table>
      </div>
    </section>
  );
}
