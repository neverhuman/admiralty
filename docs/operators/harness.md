# Autonomous Engineering Harness Operator Manual

This manual covers configuring, operating, and troubleshooting the opt-in Admiralty Autonomous Engineering Harness (`execution_profile = "trusted_local"`).

## Security & Scope Boundary

- **Default off**: Without `--harness-config <path>`, `admiraltyd` does not mount `/v2/harness/*` (every HTTP method returns `404`), and no coding provider is invoked.
- **Legacy parity preserved**: `/v1/fleet`, `/v2/fleet`, and `/v1/models` retain their exact byte-compatible wire contracts and literal `native_execution_qualified: false` boundary.
- **Explicit `trusted_local` profile**: Enabling `--harness-config` opts into local worker execution inside isolated Git worktrees using configured CLI providers. It does not claim container/VM isolation (`isolated` OCI runner remains Phase 3 follow-up work).
- **Owner-only configuration**: `harness.toml` must have POSIX mode `0600` (owner read/write only) and must never contain embedded API keys, GitHub tokens, or private keys.

## 1. Configuration (`harness.toml`)

Start from [configs/examples/harness.toml](../../configs/examples/harness.toml), copy it to a private path outside the repository, and lock permissions:

```bash
install -d -m 0700 ~/.config/admiralty
cp configs/examples/harness.toml ~/.config/admiralty/harness.toml
chmod 0600 ~/.config/admiralty/harness.toml
```

Key sections:
- `execution_profile = "trusted_local"`, `state_dir`, and `models_file` (see [configs/examples/models.json](../../configs/examples/models.json)).
- `[host]`: `max_workers`, `max_load_percent`, `min_free_memory_bytes`, `min_free_disk_bytes`, and optional `launch_wrapper` (e.g. `systemd-run --user --scope --quiet -p TasksMax=4096 -p MemoryMax=8G --`).
- `[roles.{planner,captain,worker,reviewer}]`: model routing, reasoning effort, `start_tier`, `max_attempts_per_task`, `prefer_other_vendor`.
- `[[pools]]`: provider concurrency caps and `default_backoff_secs` for quota exhaustion backoff.
- `[[projects]]`: per-repo `base_ref`, `max_active_lanes`, `permissions` (`read_only` | `workspace_write` | `full_access`), `approval` (`review` | `auto`), `deliver` (`pull_request` | `branch_only` | `local_fast_forward`), `protected_paths`, `allowed_check_programs`, `on_overlap` (`warn` | `serialize` | `ask`), `integration_checks`, and `final_checks`.

## 2. Preflight Diagnostics & Provider Checks

Verify configuration permissions, Git worktree health, host guard telemetry, and provider CLIs before running orders:

```bash
admiralty harness doctor --harness-config ~/.config/admiralty/harness.toml
admiralty provider probe --registry ~/.config/admiralty/models.json
admiralty provider smoke --registry ~/.config/admiralty/models.json --model <model-id>
```

## 3. Running Work Orders via CLI

```bash
# Inspect registered projects and active worktrees
admiralty project list --harness-config ~/.config/admiralty/harness.toml
admiralty project worktrees --harness-config ~/.config/admiralty/harness.toml [--project-id <project-id>]

# Submit a HarnessOrderSpec JSON file, then plan, approve, inspect, or cancel it
admiralty order submit --harness-config ~/.config/admiralty/harness.toml --order-file order.json
admiralty order plan --harness-config ~/.config/admiralty/harness.toml --order-id <order-id>
admiralty order approve --harness-config ~/.config/admiralty/harness.toml --order-id <order-id> [--plan-revision <n>]
admiralty order status --harness-config ~/.config/admiralty/harness.toml --order-id <order-id>
admiralty order cancel --harness-config ~/.config/admiralty/harness.toml --order-id <order-id>

# Or run plan -> approve -> execute -> deliver in the foreground from a spec file.
# `order run` takes --order-file and submits the spec itself; add --auto-approve to skip plan review.
admiralty order run --harness-config ~/.config/admiralty/harness.toml --order-file order.json [--auto-approve]
```

Each task executes in an isolated worktree (`adm/wo-<order>/t-<task>-a<n>`), seals commits with `Agent-Task` / `Agent-Model` / `Agent-Session` trailers, verifies checks in a clean detached verify lane, and advances `adm/wo-<order>/int` through the serialized merge train.

## 4. Running `admiraltyd` with the Harness API & Dashboard

```bash
admiraltyd --listen 127.0.0.1:4242 \
  --database ~/.local/share/admiralty/admiralty.db \
  --token-file ~/.config/admiralty/api.token \
  --harness-config ~/.config/admiralty/harness.toml
```

Security controls on `/v2/harness/*`:
- Constant-time Bearer token authentication (`Authorization: Bearer <token>`).
- Loopback `Origin` enforcement on browser mutating requests.
- 256 KiB JSON request body cap.
- Idempotent `command_id` deduplication (returns `409 Conflict` if the same `command_id` is reused with a different payload).
- Live SSE stream at `GET /v2/harness/events` with `Last-Event-ID: <recovery_generation>:<seq>` and automatic `event: resnapshot` on generation mismatch or lag.
- Scoped per-run MCP worker tools (`handoff_submit`, `question_ask`, `note_add`, `dependency_handoff_get`) revoked immediately upon worker exit.

When `/v2/harness/summary` responds `200 OK`, the dashboard exposes the lazy-loaded **Command Center** routes (`#/orders`, `#/order`, `#/agents`, `#/worktrees`, `#/attention`) and an opt-in **Native Harness** summary card in the Legacy Fleet View sidebar.

For an offline UI preview with synthetic data:

```bash
admiralty demo --harness --snapshot-only
```

## 5. Offline Seeded Fault Benchmark & Opt-In Comparative Evaluation

- **CI offline suite**: `benchmarks/seeded/manifest.json` defines 8 deterministic seeded-fault scenarios (`F1`–`F8`) covering check failure rejection, scope violation blocking, tree-mutating check rejection, two-writer prevention (**I1**), crash recovery without burning coding attempts (**I8**), 30-minute idle zero-launch proof (**I11**), cross-Captain overlap serialization (**I10**), and pool backoff/recovery (**I9**). Run locally with:

```bash
cargo test --locked -p admiralty-testkit --test harness_seeded_benchmark
```

- **Opt-in comparative benchmark**: The 12-order `core` comparative specification (`single_agent` vs `admiralty_c1` / `c3` / `c8` with hidden final checks) is declared in `benchmarks/seeded/manifest.json` with `opt_in_only: true` and `ci_excluded: true`. It never runs in automated CI.

## 6. Externalizing Legacy Fleet & Audit Rosters

Legacy `admiralty fleet` and `admiralty audit` commands preserve their historical `Default` constants for backwards parity, and accept external JSON deployment overrides via `--config <path>` or environment variables (`ADMIRALTY_FLEET_CONFIG` and `ADMIRALTY_AUDIT_CONFIG`). See [configs/examples/fleet-deployment.json](../../configs/examples/fleet-deployment.json) for a deployment-neutral template.
