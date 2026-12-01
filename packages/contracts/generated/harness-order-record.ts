/**
 * Generated from schemas/harness-order-record.schema.json by json-schema-to-typescript@16.0.0.
 * Source SHA-256: f6fec0d7f048d1db76855a926b19a564ff0dd5b5111bb8ff5328c120fa0ec137
 * Do not edit. Rust domain validation still applies at runtime.
 */

/**
 * This interface was referenced by `HarnessOrderRecord`'s JSON-Schema
 * via the `definition` "DecimalU64".
 */
export type DecimalU64 = string;
/**
 * This interface was referenced by `HarnessOrderRecord`'s JSON-Schema
 * via the `definition` "HarnessOrderState".
 */
export type HarnessOrderState =
  | 'draft'
  | 'planning'
  | 'plan_review'
  | 'running'
  | 'integrating'
  | 'delivering'
  | 'delivered'
  | 'blocked'
  | 'paused'
  | 'cancelled'
  | 'failed';
/**
 * This interface was referenced by `HarnessOrderRecord`'s JSON-Schema
 * via the `definition` "HarnessApprovalMode".
 */
export type HarnessApprovalMode =
  | {
      mode: 'auto';
    }
  | {
      mode: 'review';
    }
  | {
      max_cost_microusd: DecimalU64;
      max_tasks: number;
      mode: 'review_if';
      touches_protected: boolean;
    };
/**
 * This interface was referenced by `HarnessOrderRecord`'s JSON-Schema
 * via the `definition` "RootId".
 */
export type RootId = string;
/**
 * This interface was referenced by `HarnessOrderRecord`'s JSON-Schema
 * via the `definition` "HarnessDeliverMode".
 */
export type HarnessDeliverMode = 'pull_request' | 'branch_only' | 'local_fast_forward';
/**
 * This interface was referenced by `HarnessOrderRecord`'s JSON-Schema
 * via the `definition` "ProjectId".
 */
export type ProjectId = string;

export interface HarnessOrderRecord {
  active_plan_revision: number;
  blocked_reason?: string | null;
  captain_epoch: DecimalU64;
  created_utc: string;
  order_id: string;
  previous_state?: HarnessOrderState | null;
  revision: DecimalU64;
  schema_version: number;
  spec: HarnessOrderSpec;
  state: HarnessOrderState;
  updated_utc: string;
}
/**
 * This interface was referenced by `HarnessOrderRecord`'s JSON-Schema
 * via the `definition` "HarnessOrderSpec".
 */
export interface HarnessOrderSpec {
  approval: HarnessApprovalMode;
  budget: HarnessOrderBudget;
  order_id: string;
  outcomes: HarnessOutcomeSpec[];
  request_text: string;
  requested_planner_profile?: string | null;
  requested_worker_profile?: string | null;
  root_id: RootId;
  schema_version: number;
  targets: HarnessOrderTarget[];
  title: string;
}
/**
 * This interface was referenced by `HarnessOrderRecord`'s JSON-Schema
 * via the `definition` "HarnessOrderBudget".
 */
export interface HarnessOrderBudget {
  max_cost_microusd: DecimalU64;
  max_input_tokens: DecimalU64;
  max_output_tokens: DecimalU64;
  max_total_attempts: number;
  max_wall_secs: number;
}
/**
 * This interface was referenced by `HarnessOrderRecord`'s JSON-Schema
 * via the `definition` "HarnessOutcomeSpec".
 */
export interface HarnessOutcomeSpec {
  id: string;
  source_quote?: string | null;
  text: string;
}
/**
 * This interface was referenced by `HarnessOrderRecord`'s JSON-Schema
 * via the `definition` "HarnessOrderTarget".
 */
export interface HarnessOrderTarget {
  base_ref: string;
  deliver: HarnessDeliverMode;
  project_id: ProjectId;
}
