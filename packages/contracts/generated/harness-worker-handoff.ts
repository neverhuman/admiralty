/**
 * Generated from schemas/harness-worker-handoff.schema.json by json-schema-to-typescript@16.0.0.
 * Source SHA-256: 70f61f70e22c9786525ad48f66169972b5bf41c5c917371f81275410332615c5
 * Do not edit. Rust domain validation still applies at runtime.
 */

/**
 * This interface was referenced by `HarnessWorkerHandoff`'s JSON-Schema
 * via the `definition` "HarnessHandoffStatus".
 */
export type HarnessHandoffStatus = 'done' | 'contract_wrong' | 'too_large' | 'blocked';
/**
 * This interface was referenced by `HarnessWorkerHandoff`'s JSON-Schema
 * via the `definition` "TaskId".
 */
export type TaskId = string;

export interface HarnessWorkerHandoff {
  assumptions: string[];
  blocking_question?: string | null;
  changed_files: string[];
  notes: string[];
  schema_version: number;
  status: HarnessHandoffStatus;
  summary: string;
  task_id: TaskId;
}
