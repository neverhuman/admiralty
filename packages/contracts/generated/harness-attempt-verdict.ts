/**
 * Generated from schemas/harness-attempt-verdict.schema.json by json-schema-to-typescript@16.0.0.
 * Source SHA-256: e55a6278cff681e339b6bca99e7665b7e4757131560811c0c2cebb5839d3746d
 * Do not edit. Rust domain validation still applies at runtime.
 */

/**
 * This interface was referenced by `HarnessAttemptVerdict`'s JSON-Schema
 * via the `definition` "AttemptId".
 */
export type AttemptId = string;
/**
 * This interface was referenced by `HarnessAttemptVerdict`'s JSON-Schema
 * via the `definition` "DecimalU64".
 */
export type DecimalU64 = string;
/**
 * This interface was referenced by `HarnessAttemptVerdict`'s JSON-Schema
 * via the `definition` "HarnessRejectReason".
 */
export type HarnessRejectReason =
  | 'check_failed'
  | 'no_changes'
  | 'scope_violation'
  | 'merge_conflict'
  | 'timeout'
  | 'too_large'
  | 'contract_wrong'
  | 'blocked_question'
  | 'provider_quota'
  | 'provider_auth'
  | 'provider_crash'
  | 'infra';
/**
 * This interface was referenced by `HarnessAttemptVerdict`'s JSON-Schema
 * via the `definition` "TaskId".
 */
export type TaskId = string;

export interface HarnessAttemptVerdict {
  accepted: boolean;
  attempt_id: AttemptId;
  candidate_commit: string;
  changed_paths: string[];
  checks: HarnessCheckResult[];
  decided_utc: string;
  order_id: string;
  out_of_scope_paths: string[];
  reject_reason?: HarnessRejectReason | null;
  schema_version: number;
  summary: string;
  task_id: TaskId;
  tree_mutated_by_check: boolean;
  verdict_id: string;
}
/**
 * This interface was referenced by `HarnessAttemptVerdict`'s JSON-Schema
 * via the `definition` "HarnessCheckResult".
 */
export interface HarnessCheckResult {
  check_id: string;
  duration_ms: DecimalU64;
  exit_code?: number | null;
  output_digest: string;
  output_tail: string;
  passed: boolean;
  timed_out: boolean;
}
