/**
 * Generated from schemas/hub-feed-delta.schema.json by json-schema-to-typescript@16.0.0.
 * Source SHA-256: 99f090d497fe13a82e76c921c003ba81a99076e6e95976659c7dff64c2f87578
 * Do not edit. Rust domain validation still applies at runtime.
 */

/**
 * This interface was referenced by `FeedDelta`'s JSON-Schema
 * via the `definition` "FeedOp".
 */
export type FeedOp =
  | {
      leaf: FeedLeaf;
      op: 'put';
      [k: string]: unknown;
    }
  | {
      entity?: string | null;
      op: 'del';
      path: string;
      [k: string]: unknown;
    };
/**
 * This interface was referenced by `FeedDelta`'s JSON-Schema
 * via the `definition` "FeedEffect".
 */
export type FeedEffect =
  'read' | 'write_reversible' | 'write_irreversible' | 'external_comms' | 'spend';
/**
 * This interface was referenced by `FeedDelta`'s JSON-Schema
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
 * This interface was referenced by `FeedDelta`'s JSON-Schema
 * via the `definition` "FeedLevel".
 */
export type FeedLevel = 'info' | 'warn' | 'page';

export interface FeedDelta {
  observed_at: string;
  ops: FeedOp[];
  seq: string;
  [k: string]: unknown;
}
/**
 * This interface was referenced by `FeedDelta`'s JSON-Schema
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
 * This interface was referenced by `FeedDelta`'s JSON-Schema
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
