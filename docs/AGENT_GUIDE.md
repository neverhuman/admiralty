# Admiralty Agent Guide

Concise onboarding map for contributors and autonomous coding agents working in this repository.
For architecture and packet criteria, read [MASTER_PLAN.md](plans/admiralty-v2/MASTER_PLAN.md), [EXECUTION.md](plans/admiralty-v2/EXECUTION.md), and [release-status.md](operators/release-status.md).

## Stack & Language Rules

- **Rust 1.95 (Edition 2024)**: runtime, store, CLI, daemon, harness, automation (`cargo xtask`).
  - Workspace lints forbid `unsafe` (`unsafe_code = "forbid"`) and warn on `unwrap_used` (enforced via Clippy `-D warnings`).
- **TypeScript + Vite + React**: dashboard (`apps/dashboard`) and generated contracts (`packages/contracts`).
  - Pinned toolchain: **Node 24** and **pnpm 11.15.1**.
- **Zero Python / zero logic-bearing shell scripts**: enforced by `tests/integration/python_policy.rs`.
- **Single-writer SQLite**: `crates/admiralty-store` is the sole writer (WAL, `SYNCHRONOUS=FULL`, foreign keys ON). Other crates must never import `rusqlite::`, `sqlx::`, or `diesel::` to bypass `Store`.

## Workspace Map

| Crate / Path | Responsibility |
| --- | --- |
| `crates/admiralty-core` | Pure domain contracts, state machines, plan linter, deficit allocator, JSON Schema types (`harness/*`). |
| `crates/admiralty-store` | Authoritative SQLite store, migrations (`0001`–`0011`), idempotent command ledger, snapshots. |
| `crates/admiralty-runtime` | Provider CLI adapters (`codex`, `claude`, `agy`, `grok`, `opencode`, `fake`), Git worktrees, clean contract check runner, forge publisher, scoped MCP worker tools. |
| `crates/admiralty-harness` | Opt-in autonomous harness composition (`trusted_local`): baseline preflight, planner, verifier, serialized merge train, delivery, Captain runner, Admiral supervisor, PID recovery, seeded fault bench. |
| `crates/admiralty-server` | `admiraltyd` HTTP + SSE server; mounts `/v2/harness/*` ONLY with `--harness-config` (returns `404` otherwise). |
| `crates/admiralty-cli` | `admiralty` CLI (`order`, `project`, `provider`, `harness doctor`, `check run`, `demo`, `fleet`, `audit`). |
| `crates/admiralty-testkit` | Integration test harness & `admiralty-fake-agent` (explicit `[[test]]` entries in `Cargo.toml`; `autotests = false`). |
| `apps/dashboard` | React command center: legacy fleet views plus lazy-loaded Harness views (`#/orders`, `#/agents`, `#/worktrees`, `#/attention`). |
| `schemas/` & `packages/contracts/` | Source JSON Schemas and generated Rust/TS validators (37 roots). Never hand-edit `packages/contracts/generated/`. |

## Core Harness Invariants (I1–I11)

- **I1 (Single active writer per task)**: SQLite partial unique index prevents concurrent active attempts for `(order_id, task_id)`.
- **I2 (Isolated worktrees)**: Every worker attempt runs in its own Git worktree; the operator's main checkout is never touched.
- **I3 (Deterministic plan linting)**: Plan proposals pass DAG/path-disjointness/check-allowlist linting (`PL001`–`PL015`) before execution.
- **I4 (Independent clean verification)**: Candidates are verified in a clean detached verify worktree; failing checks or tree-mutating checks never advance the integration ref.
- **I5 (Strict path scope)**: Workers may only modify `owned_paths` and never `forbidden_paths` or `protected_paths`.
- **I6 (Explicit execution profile)**: Autonomous execution is opt-in via `--harness-config <0600-toml>` (`execution_profile = "trusted_local"`). Legacy `/v1/fleet`, `/v2/fleet`, and `/v1/models` keep literal `native_execution_qualified: false`.
- **I7 (Truthful observation)**: Requested models, costs, and commands are never presented as observed facts.
- **I8 (Crash-safe recovery)**: Startup PID `(pid, starttime)` reconciliation recovers dead attempts via `OutcomeUnknown -> Rejected(Infra)` without burning coding attempts or losing accepted commits.
- **I9 (Bounded pool backoff)**: Exhausted provider pools back off exponentially and recover cleanly by clock expiration.
- **I10 (Cross-Captain safety)**: Concurrent orders overlapping `owned_paths` obey `on_overlap = "warn" | "serialize" | "ask"`.
- **I11 (Zero idle model turns)**: Quiescent Captains and healthy Admirals launch `0` LLM turns.

## Generated Contracts Workflow

1. Edit Rust types in `crates/admiralty-core` or schema inputs in `schemas/`.
2. Run `pnpm contracts:generate`, then verify with `pnpm contracts:check` and `cargo run -p admiralty-cli --locked -- contracts check`.
3. Never patch `packages/contracts/generated/` by hand.

## Verification Gates Before Pushing

Run the full 16-stage local CI matrix and supply-chain security gate before opening or updating any PR:

```bash
cargo fmt --all
pnpm check
cargo xtask security
```

- See [local-ci.md](operators/local-ci.md) for Node 24 / pnpm 11.15.1 / Chrome prerequisites and warm target directory exports (`ADMIRALTY_TARGET_DIR`).
- Keep tests 100% offline and deterministic; never invoke paid provider APIs in CI.
- Never hardcode personal host or project identifiers in harness production sources or example configs (`harness_hygiene_policy` enforces this).
- Never weaken assertions, skip failing tests, or delete negative controls to make CI green.

## PR & Merge Hygiene

- One active PR at a time; avoid PR stacking.
- Require all local stages and all 5 hosted CI checks (`contracts`, `dashboard-e2e`, `jankurai-audit`, `rust-and-legacy`, `security`) green on the exact head commit.
- Merge with ordinary `gh pr merge <num> --rebase --match-head-commit <sha> --delete-branch`. No force pushes, squash merges, merge commits, or admin bypasses.
- Remove temporary worktrees and merged local branches after fast-forwarding `main`.

## Deeper References

- [Autonomous Harness Operator Manual](operators/harness.md)
- [Screen-to-Native Captain Migration Guide](operators/harness-migration.md)
- [Local CI Matrix Guide](operators/local-ci.md)
- [Release Scope & Remaining Gates](operators/release-status.md)
