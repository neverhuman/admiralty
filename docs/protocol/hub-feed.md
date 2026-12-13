# Admiralty Hub State Feed (`/hub/v1`)

Admiralty publishes its observer and optional harness state on the canonical `isr.feed/v1` contract so Jarvis / ISR (and any authenticated loopback consumer) can maintain a unified live model without scraping legacy status blobs or opening per-viewer polls.

## Endpoints

Both endpoints are mounted whenever `admiraltyd` runs (including observer-only mode without `--harness-config`) behind the standard owner bearer authentication (`Authorization: Bearer <token>`).

- `GET /hub/v1/snapshot`: Returns a bounded `FeedSnapshot` (`schema: "isr.feed/v1"`, `source: "admiralty"`, `generation`, decimal `seq`, `observed_at`, `entities`, `leaves`) with `Cache-Control: no-store`.
- `GET /hub/v1/events?after=<generation>:<seq>` (also honors `Last-Event-ID`): Server-Sent Events stream with:
  - Dedicated admission cap of `4` concurrent streams (independent from dashboard `/v2/views/events`).
  - `event: delta` (`id: <generation>:<seq>`): minimal `FeedDelta` ops (`put` / `del`, at most `256` ops per frame) emitted only when projected leaf content changes (`observed_at`-only refreshes emit zero deltas).
  - `event: beat` (`id: <generation>:<seq>`): heartbeat emitted at least every `4` seconds (`<= 5 s`).
  - `event: resnapshot`: emitted if `<generation>` mismatches or `<seq>` has fallen behind the `4,096`-delta ring buffer.

## Leaf Namespaces

- Per-project (`entity: "project:<id>"`):
  - `work/progress`, `work/in_progress`, `work/blocked`, `work/agents`, `work/harness`, `work/orders/<order_id>`
  - `observed/pr`, `observed/git`, `observed/jankurai`
- Global (`entity: null`):
  - `fleet/hosts/<host_id>`, `fleet/usage`, `fleet/harness/host`, `fleet/pools/<pool_id>`
  - `attn/admiralty/<attention_id>` (with `actions[]` referencing `admiralty.*` owner tools and SHA-256 `digest`)
  - `admiralty/_meta`

Unknown values strictly set `unknown: true` and `value: null` (never `0` or fabricated defaults).
