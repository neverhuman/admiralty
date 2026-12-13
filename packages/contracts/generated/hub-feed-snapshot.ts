/**
 * Generated from schemas/hub-feed-snapshot.schema.json by json-schema-to-typescript@16.0.0.
 * Source SHA-256: f97a361b269124ebeba74da5dffafcd125f3fd01c93421c66f16b21cb1a6cd44
 * Do not edit. Rust domain validation still applies at runtime.
 */

/**
 * This interface was referenced by `FeedSnapshot`'s JSON-Schema
 * via the `definition` "FeedEffect".
 */
export type FeedEffect =
  'read' | 'write_reversible' | 'write_irreversible' | 'external_comms' | 'spend';
/**
 * This interface was referenced by `FeedSnapshot`'s JSON-Schema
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
 * This interface was referenced by `FeedSnapshot`'s JSON-Schema
 * via the `definition` "FeedLevel".
 */
export type FeedLevel = 'info' | 'warn' | 'page';

export interface FeedSnapshot {
  entities: FeedEntity[];
  generation: string;
  leaves: FeedLeaf[];
  observed_at: string;
  schema: string;
  seq: string;
  source: string;
  [k: string]: unknown;
}
/**
 * This interface was referenced by `FeedSnapshot`'s JSON-Schema
 * via the `definition` "FeedEntity".
 */
export interface FeedEntity {
  aliases?: string[];
  id: string;
  name: string;
  refs?: {
    [k: string]: string;
  };
  say?: string | null;
  type: string;
  [k: string]: unknown;
}
/**
 * This interface was referenced by `FeedSnapshot`'s JSON-Schema
 * via the `definition` "FeedLeaf".
 */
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
 * This interface was referenced by `FeedSnapshot`'s JSON-Schema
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
