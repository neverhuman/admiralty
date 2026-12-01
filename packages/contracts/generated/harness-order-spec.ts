/**
 * Generated from schemas/harness-order-spec.schema.json by json-schema-to-typescript@16.0.0.
 * Source SHA-256: 3ec3d31055a138f5450669541aa125b042c56315bd44d79eacfe81e6e9c0155b
 * Do not edit. Rust domain validation still applies at runtime.
 */

/**
 * This interface was referenced by `HarnessOrderSpec`'s JSON-Schema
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
 * This interface was referenced by `HarnessOrderSpec`'s JSON-Schema
 * via the `definition` "DecimalU64".
 */
export type DecimalU64 = string;
/**
 * This interface was referenced by `HarnessOrderSpec`'s JSON-Schema
 * via the `definition` "RootId".
 */
export type RootId = string;
/**
 * This interface was referenced by `HarnessOrderSpec`'s JSON-Schema
 * via the `definition` "HarnessDeliverMode".
 */
export type HarnessDeliverMode = 'pull_request' | 'branch_only' | 'local_fast_forward';
/**
 * This interface was referenced by `HarnessOrderSpec`'s JSON-Schema
 * via the `definition` "ProjectId".
 */
export type ProjectId = string;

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
 * This interface was referenced by `HarnessOrderSpec`'s JSON-Schema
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
 * This interface was referenced by `HarnessOrderSpec`'s JSON-Schema
 * via the `definition` "HarnessOutcomeSpec".
 */
export interface HarnessOutcomeSpec {
  id: string;
  source_quote?: string | null;
  text: string;
}
/**
 * This interface was referenced by `HarnessOrderSpec`'s JSON-Schema
 * via the `definition` "HarnessOrderTarget".
 */
export interface HarnessOrderTarget {
  base_ref: string;
  deliver: HarnessDeliverMode;
  project_id: ProjectId;
}
