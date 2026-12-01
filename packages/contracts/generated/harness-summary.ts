/**
 * Generated from schemas/harness-summary.schema.json by json-schema-to-typescript@16.0.0.
 * Source SHA-256: e9d407415af8cd83542ec75fa0758a6b58699c61f512dc290ff6b8d99a6ebcc3
 * Do not edit. Rust domain validation still applies at runtime.
 */

/**
 * This interface was referenced by `HarnessSummary`'s JSON-Schema
 * via the `definition` "HarnessAdapterProbeStatus".
 */
export type HarnessAdapterProbeStatus = 'ready' | 'unknown_dialect' | 'unavailable';

export interface HarnessSummary {
  active_attempts: number;
  active_lanes: number;
  active_orders: number;
  adapters: HarnessAdapterSummary[];
  execution_profile: string;
  runtime_enabled: boolean;
  schema_version: number;
}
/**
 * This interface was referenced by `HarnessSummary`'s JSON-Schema
 * via the `definition` "HarnessAdapterSummary".
 */
export interface HarnessAdapterSummary {
  detail?: string | null;
  observed_version?: string | null;
  profile_id: string;
  provider: string;
  status: HarnessAdapterProbeStatus;
}
