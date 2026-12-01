/**
 * Generated from schemas/harness-attempt-record.schema.json by json-schema-to-typescript@16.0.0.
 * Source SHA-256: 18670694e19fcb3fcba19e59121bba5a2107496bb323762b443fe0c6766944f9
 * Do not edit. Rust domain validation still applies at runtime.
 */

/**
 * This interface was referenced by `HarnessAttemptRecord`'s JSON-Schema
 * via the `definition` "AttemptId".
 */
export type AttemptId = string;
/**
 * This interface was referenced by `HarnessAttemptRecord`'s JSON-Schema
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
 * This interface was referenced by `HarnessAttemptRecord`'s JSON-Schema
 * via the `definition` "HarnessAttemptState".
 */
export type HarnessAttemptState =
  | 'queued'
  | 'preparing'
  | 'running'
  | 'exited'
  | 'verifying'
  | 'accepted'
  | 'rejected'
  | 'abandoned'
  | 'stopped'
  | 'outcome_unknown';
/**
 * This interface was referenced by `HarnessAttemptRecord`'s JSON-Schema
 * via the `definition` "TaskId".
 */
export type TaskId = string;
/**
 * This interface was referenced by `HarnessAttemptRecord`'s JSON-Schema
 * via the `definition` "DecimalU64".
 */
export type DecimalU64 = string;

export interface HarnessAttemptRecord {
  attempt_id: AttemptId;
  attempt_number: number;
  candidate_commit?: string | null;
  counted_attempt: boolean;
  finished_utc?: string | null;
  lane_id?: string | null;
  observed_model?: string | null;
  order_id: string;
  profile_id: string;
  provider_session_id?: string | null;
  reject_reason?: HarnessRejectReason | null;
  requested_effort?: string | null;
  requested_model: string;
  schema_version: number;
  started_utc: string;
  state: HarnessAttemptState;
  task_id: TaskId;
  usage: HarnessUsageTotals;
}
/**
 * This interface was referenced by `HarnessAttemptRecord`'s JSON-Schema
 * via the `definition` "HarnessUsageTotals".
 */
export interface HarnessUsageTotals {
  cached_input_tokens: DecimalU64;
  cost_known: boolean;
  cost_microusd?: DecimalU64 | null;
  input_tokens: DecimalU64;
  output_tokens: DecimalU64;
  reasoning_output_tokens: DecimalU64;
}
