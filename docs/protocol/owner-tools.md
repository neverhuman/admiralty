# Admiralty Owner Tools (`admiralty owner-tools`)

`admiralty owner-tools` provides an authenticated owner-tier control facade over CLI JSON and MCP stdio (`2026-07-28` with `2025-11-25` fallback), strictly isolated from worker `admiralty agent-tools`.

## Isolation Guarantees

- Requires the owner server bearer token (`--token-file <0600-path>` or `ADMIRALTY_OWNER_TOKEN`), never a scoped worker run token.
- Connects exclusively to loopback `admiraltyd` (`/hub/v1/*` and `/v2/harness/*`).
- Exposes a closed, explicitly annotated tool catalog (`admiralty.*` names matching `isr.feed/v1` action references). No shell, SQL, or arbitrary HTTP passthrough exists.
- Text/voice intake (`admiralty.order_create_from_text` -> `POST /v2/harness/orders/from-text`) always sets `approval.mode = "review"`, never auto-approving plans.
- Mutating order commands support `command_id` idempotency, `expected_revision` CAS, and optional `origin.subject_digest` CAS ("approve only what you heard", returning HTTP `409 Conflict` on drift).

## Commands

```bash
admiralty owner-tools list
admiralty owner-tools --server 127.0.0.1:18891 --token-file /path/to/token call --file request.json
admiralty owner-tools --server 127.0.0.1:18891 --token-file /path/to/token mcp
```
