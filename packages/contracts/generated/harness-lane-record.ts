/**
 * Generated from schemas/harness-lane-record.schema.json by json-schema-to-typescript@16.0.0.
 * Source SHA-256: f98a2a1fea2ca40c8e8ac04ab1d98c094a56cffd9622e79f7a3f0c7af4aed4e4
 * Do not edit. Rust domain validation still applies at runtime.
 */

/**
 * This interface was referenced by `HarnessLaneRecord`'s JSON-Schema
 * via the `definition` "HarnessLaneKind".
 */
export type HarnessLaneKind = 'plan' | 'integration' | 'task' | 'verify';
/**
 * This interface was referenced by `HarnessLaneRecord`'s JSON-Schema
 * via the `definition` "ProjectId".
 */
export type ProjectId = string;
/**
 * This interface was referenced by `HarnessLaneRecord`'s JSON-Schema
 * via the `definition` "HarnessLaneState".
 */
export type HarnessLaneState =
  'creating' | 'active' | 'sealed' | 'merged' | 'abandoned' | 'retired' | 'quarantined';
/**
 * This interface was referenced by `HarnessLaneRecord`'s JSON-Schema
 * via the `definition` "TaskId".
 */
export type TaskId = string;

export interface HarnessLaneRecord {
  attempt_number: number;
  base_commit: string;
  branch: string;
  created_utc: string;
  head_commit?: string | null;
  kind: HarnessLaneKind;
  lane_id: string;
  order_id: string;
  project_id: ProjectId;
  schema_version: number;
  state: HarnessLaneState;
  task_id?: TaskId | null;
  updated_utc: string;
  worktree_path: string;
}
