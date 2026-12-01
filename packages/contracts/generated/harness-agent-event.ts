/**
 * Generated from schemas/harness-agent-event.schema.json by json-schema-to-typescript@16.0.0.
 * Source SHA-256: 34373cd3b83bf100609e3112ac6cc97adbf0ef3440f457728d084ace48111ea2
 * Do not edit. Rust domain validation still applies at runtime.
 */

/**
 * This interface was referenced by `HarnessAgentEvent`'s JSON-Schema
 * via the `definition` "HarnessAgentEventPayload".
 */
export type HarnessAgentEventPayload =
  | {
      kind: 'session_started';
      observed_model?: string | null;
      provider_session_id: string;
    }
  | {
      kind: 'text_delta';
      text: string;
    }
  | {
      kind: 'reasoning_delta';
      summary: string;
    }
  | {
      call_id?: string | null;
      kind: 'tool_started';
      tool_name: string;
    }
  | {
      call_id?: string | null;
      kind: 'tool_finished';
      ok: boolean;
      tool_name: string;
    }
  | {
      description: string;
      kind: 'approval_requested';
    }
  | {
      detail: string;
      kind: 'rate_limited';
      retry_after_secs?: number | null;
    }
  | {
      cumulative: boolean;
      kind: 'usage_observed';
      usage: HarnessUsageTotals;
    }
  | {
      kind: 'checkpoint';
      label: string;
    }
  | {
      kind: 'completed';
      ok: boolean;
      summary?: string | null;
    }
  | {
      detail: string;
      kind: 'failed';
      reason: HarnessRejectReason;
    }
  | {
      detail: string;
      kind: 'cancelled';
    }
  | {
      kind: 'raw';
      line: string;
      stream: string;
    };
/**
 * This interface was referenced by `HarnessAgentEvent`'s JSON-Schema
 * via the `definition` "DecimalU64".
 */
export type DecimalU64 = string;
/**
 * This interface was referenced by `HarnessAgentEvent`'s JSON-Schema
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

export interface HarnessAgentEvent {
  observed_utc: string;
  payload: HarnessAgentEventPayload;
  run_id: string;
  schema_version: number;
  seq: DecimalU64;
}
/**
 * This interface was referenced by `HarnessAgentEvent`'s JSON-Schema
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
