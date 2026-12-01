# Migrating from Legacy Screen Captains to Native Captains

This runbook describes safe, incremental, project-by-project cutover from GNU Screen captains (`admiralty fleet` / `admiralty audit`) to the opt-in native Admiralty Harness (`trusted_local`).

Historical logs (`docs/plans/admiralty-v2/EXECUTION.md` and `receipts/`) remain untouched during migration.

## Phase A — Pre-Cutover Readiness

1. **Preserve single writer per checkout**: Confirm the target repository has no uncommitted operator work and no stray worktrees (`git status`, `git worktree list`).
2. **Create `0600` harness config**: Copy `configs/examples/harness.toml` to a private location (`chmod 0600`) with only the first pilot project configured.
3. **Configure safe initial policies**:
   - Set `approval = "review"` so every plan requires explicit operator approval before execution.
   - Set `deliver = "branch_only"` for the first shadow order (upgrade to `"pull_request"` after verifying branch commits and trailers).
   - Set `auto_merge = false` and `on_overlap = "serialize"`.
   - Protect sensitive files in `protected_paths` (`.github`, lockfiles, generated contracts, schemas).
4. **Run diagnostics**:
   ```bash
   admiralty harness doctor --harness-config ~/.config/admiralty/harness.toml
   admiralty provider probe --models ~/.config/admiralty/models.json
   ```

## Phase B — Shadow & Dual-View Validation

1. Keep the legacy observer (`admiralty-observe`) and `--legacy-status-file` active on `admiraltyd` while adding `--harness-config ~/.config/admiralty/harness.toml`.
2. Open the dashboard:
   - Existing `#/legacy` Fleet View continues showing read-only Screen observations unchanged.
   - Once authenticated, the sidebar shows the **Native Harness** bridge card (`Source: native harness (trusted_local)`) linking to `#/orders`.
3. Pause the legacy Screen captain for the pilot project only (never run both a Screen captain and a native Captain against the same branch simultaneously).
4. Submit a small, well-scoped pilot order with `deliver = "branch_only"`:
   - Inspect the generated plan in `#/order` (DAG, `owned_paths`, baseline preflight diagnostics, per-task checks).
   - Approve the plan, observe isolated worktrees in `#/worktrees` and live transcripts in `#/agents`.
   - Verify the sealed commits on `adm/wo-<order>/int` contain `Agent-Task` / `Agent-Model` / `Agent-Session` trailers and pass all checks cleanly.

## Phase C — Project-by-Project Cutover

1. Switch the pilot project's `deliver` mode from `"branch_only"` to `"pull_request"` (keeping `auto_merge = false` until PR review quality is proven across multiple orders).
2. Retire the pilot project's GNU Screen session and remove it from your external `ADMIRALTY_FLEET_CONFIG` / `ADMIRALTY_AUDIT_CONFIG` JSON override file so legacy kickers never respawn it.
3. Repeat one repository at a time, watching host capacity (`max_workers`, `max_load_percent`, free memory/disk) and provider pool backoffs in `#/agents` and `#/attention`.

## Phase D — Rollback Procedure

If a pilot project needs to return to its legacy Screen captain:

1. **Stop active native work**:
   ```bash
   admiralty order cancel --harness-config ~/.config/admiralty/harness.toml <order-id>
   ```
   Wait for the 30-second graceful worker drain (or confirm `0` active attempts in `admiralty order status`).
2. **Verify worktree hygiene**:
   ```bash
   admiralty project worktrees --harness-config ~/.config/admiralty/harness.toml
   git -C <repo-path> worktree list
   ```
   Confirm no active worker lanes remain before starting another writer.
3. **Remove project from `harness.toml`** (or restart `admiraltyd` without `--harness-config` to disable `/v2/harness/*` completely and return `404` on all harness routes).
4. Re-enable the project in your external `ADMIRALTY_FLEET_CONFIG` override and resume the legacy Screen captain. Existing SQLite audit history and `adm/wo-*` branches remain preserved for inspection.
