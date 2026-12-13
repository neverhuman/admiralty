/**
 * Generated from schemas/hub-feed-leaf.schema.json by json-schema-to-typescript@16.0.0.
 * Source SHA-256: 7a4d5f869ea4013509b0a634d23c225778d333695b0faff0fa30df040ff0161f
 * Do not edit. Rust domain validation still applies at runtime.
 */

/**
 * This interface was referenced by `FeedLeaf`'s JSON-Schema
 * via the `definition` "FeedEffect".
 */
export type FeedEffect =
  'read' | 'write_reversible' | 'write_irreversible' | 'external_comms' | 'spend';
/**
 * This interface was referenced by `FeedLeaf`'s JSON-Schema
 * via the `definition` "FeedKind".
 */
export type FeedKind =
  | 'state'
  | 'count'
  | 'progress'
  | 'percent'
  | 'duration_s'
  | 'money_usd'
  | 'timestamp'
  | 'ref'
  | 'text'
  | 'list'
  | 'bool';
/**
 * This interface was referenced by `FeedLeaf`'s JSON-Schema
 * via the `definition` "FeedLevel".
 */
export type FeedLevel = 'info' | 'warn' | 'page';

export interface FeedLeaf {
  about?: string[];
  actions?: FeedAction[];
  entity?: string | null;
  href?: string | null;
  kind: FeedKind;
  level: FeedLevel;
  observed_at: string;
  path: string;
  summary?: string | null;
  ttl_ms?: number | null;
  unknown: boolean;
  value: unknown;
  [k: string]: unknown;
}
/**
 * This interface was referenced by `FeedLeaf`'s JSON-Schema
 * via the `definition` "FeedAction".
 */
export interface FeedAction {
  args: {
    [k: string]: unknown;
  };
  digest: string;
  effect: FeedEffect;
  id: string;
  label: string;
  tool: string;
  [k: string]: unknown;
}
