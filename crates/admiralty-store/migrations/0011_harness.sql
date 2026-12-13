-- Additive harness persistence tables (I1/I2 uniqueness, CAS, idempotency, SSE log).
-- Initialized inside Writer::open's single Immediate startup transaction.

INSERT OR IGNORE INTO metadata(key, value) VALUES('harness_schema_version', '1');

CREATE TABLE IF NOT EXISTS harness_commands (
    command_id TEXT PRIMARY KEY,
    request_digest TEXT NOT NULL,
    response_json TEXT NOT NULL,
    recorded_utc TEXT NOT NULL
) STRICT;

CREATE TABLE IF NOT EXISTS harness_projects (
    project_id TEXT PRIMARY KEY,
    repo_path TEXT NOT NULL,
    base_ref TEXT NOT NULL,
    config_json TEXT NOT NULL,
    updated_utc TEXT NOT NULL
) STRICT;

CREATE TABLE IF NOT EXISTS harness_orders (
    order_id TEXT PRIMARY KEY,
    root_id TEXT NOT NULL,
    revision INTEGER NOT NULL,
    captain_epoch INTEGER NOT NULL,
    state TEXT NOT NULL,
    previous_state TEXT,
    active_plan_revision INTEGER NOT NULL,
    record_json TEXT NOT NULL,
    created_utc TEXT NOT NULL,
    updated_utc TEXT NOT NULL
) STRICT;

CREATE INDEX IF NOT EXISTS idx_harness_orders_state
    ON harness_orders(state, updated_utc);

CREATE TABLE IF NOT EXISTS harness_order_targets (
    order_id TEXT NOT NULL,
    project_id TEXT NOT NULL,
    base_ref TEXT NOT NULL,
    deliver_mode TEXT NOT NULL,
    PRIMARY KEY(order_id, project_id),
    FOREIGN KEY(order_id) REFERENCES harness_orders(order_id) ON DELETE RESTRICT
) STRICT;

CREATE TABLE IF NOT EXISTS harness_plans (
    order_id TEXT NOT NULL,
    plan_revision INTEGER NOT NULL,
    proposal_digest TEXT NOT NULL,
    proposal_json TEXT NOT NULL,
    approved INTEGER NOT NULL,
    recorded_utc TEXT NOT NULL,
    PRIMARY KEY(order_id, plan_revision),
    FOREIGN KEY(order_id) REFERENCES harness_orders(order_id) ON DELETE RESTRICT
) STRICT;

CREATE TABLE IF NOT EXISTS harness_plan_tasks (
    order_id TEXT NOT NULL,
    plan_revision INTEGER NOT NULL,
    task_key TEXT NOT NULL,
    task_id TEXT NOT NULL,
    project_id TEXT NOT NULL,
    contract_digest TEXT NOT NULL,
    contract_json TEXT NOT NULL,
    task_json TEXT NOT NULL,
    PRIMARY KEY(order_id, plan_revision, task_key),
    FOREIGN KEY(order_id, plan_revision) REFERENCES harness_plans(order_id, plan_revision) ON DELETE RESTRICT
) STRICT;

CREATE INDEX IF NOT EXISTS idx_harness_plan_tasks_task_id
    ON harness_plan_tasks(task_id);

CREATE TABLE IF NOT EXISTS harness_lanes (
    lane_id TEXT PRIMARY KEY,
    order_id TEXT NOT NULL,
    project_id TEXT NOT NULL,
    task_id TEXT,
    attempt_number INTEGER NOT NULL,
    kind TEXT NOT NULL,
    state TEXT NOT NULL,
    branch TEXT NOT NULL,
    worktree_path TEXT NOT NULL,
    base_commit TEXT NOT NULL,
    head_commit TEXT,
    record_json TEXT NOT NULL,
    created_utc TEXT NOT NULL,
    updated_utc TEXT NOT NULL,
    FOREIGN KEY(order_id) REFERENCES harness_orders(order_id) ON DELETE RESTRICT
) STRICT;

-- Invariant I1: at most one active writer per worktree path and per (project, branch).
CREATE UNIQUE INDEX IF NOT EXISTS idx_harness_lanes_active_path
    ON harness_lanes(worktree_path)
    WHERE state IN ('creating', 'active', 'sealed');

CREATE UNIQUE INDEX IF NOT EXISTS idx_harness_lanes_active_branch
    ON harness_lanes(project_id, branch)
    WHERE state IN ('creating', 'active', 'sealed');

CREATE INDEX IF NOT EXISTS idx_harness_lanes_order
    ON harness_lanes(order_id, state);

CREATE TABLE IF NOT EXISTS harness_attempts (
    attempt_id TEXT PRIMARY KEY,
    order_id TEXT NOT NULL,
    task_id TEXT NOT NULL,
    attempt_number INTEGER NOT NULL,
    counted_attempt INTEGER NOT NULL,
    state TEXT NOT NULL,
    reject_reason TEXT,
    lane_id TEXT,
    profile_id TEXT NOT NULL,
    record_json TEXT NOT NULL,
    started_utc TEXT NOT NULL,
    finished_utc TEXT,
    FOREIGN KEY(order_id) REFERENCES harness_orders(order_id) ON DELETE RESTRICT
) STRICT;

-- Invariant I2: at most one active attempt per task.
CREATE UNIQUE INDEX IF NOT EXISTS idx_harness_attempts_active_task
    ON harness_attempts(task_id)
    WHERE state IN ('queued', 'preparing', 'running', 'exited', 'verifying');

CREATE INDEX IF NOT EXISTS idx_harness_attempts_order
    ON harness_attempts(order_id, task_id, attempt_number);

CREATE TABLE IF NOT EXISTS harness_verdicts (
    verdict_id TEXT PRIMARY KEY,
    order_id TEXT NOT NULL,
    task_id TEXT NOT NULL,
    attempt_id TEXT NOT NULL UNIQUE,
    candidate_commit TEXT NOT NULL,
    accepted INTEGER NOT NULL,
    verdict_json TEXT NOT NULL,
    decided_utc TEXT NOT NULL,
    FOREIGN KEY(order_id) REFERENCES harness_orders(order_id) ON DELETE RESTRICT,
    FOREIGN KEY(attempt_id) REFERENCES harness_attempts(attempt_id) ON DELETE RESTRICT
) STRICT;

CREATE INDEX IF NOT EXISTS idx_harness_verdicts_task
    ON harness_verdicts(task_id, decided_utc);

CREATE TABLE IF NOT EXISTS harness_merge_queue (
    entry_id TEXT PRIMARY KEY,
    order_id TEXT NOT NULL,
    project_id TEXT NOT NULL,
    task_id TEXT NOT NULL,
    attempt_id TEXT NOT NULL,
    candidate_commit TEXT NOT NULL,
    state TEXT NOT NULL,
    position INTEGER NOT NULL,
    created_utc TEXT NOT NULL,
    updated_utc TEXT NOT NULL,
    FOREIGN KEY(order_id) REFERENCES harness_orders(order_id) ON DELETE RESTRICT
) STRICT;

CREATE INDEX IF NOT EXISTS idx_harness_merge_queue_order
    ON harness_merge_queue(order_id, project_id, position);

CREATE TABLE IF NOT EXISTS harness_pools (
    pool_id TEXT PRIMARY KEY,
    exhausted_until_utc TEXT,
    backoff_secs INTEGER NOT NULL,
    failure_count INTEGER NOT NULL,
    last_reason TEXT,
    updated_utc TEXT NOT NULL
) STRICT;

CREATE TABLE IF NOT EXISTS harness_decisions (
    decision_id TEXT PRIMARY KEY,
    order_id TEXT NOT NULL,
    task_id TEXT,
    kind TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    decided_utc TEXT NOT NULL,
    FOREIGN KEY(order_id) REFERENCES harness_orders(order_id) ON DELETE RESTRICT
) STRICT;

CREATE TABLE IF NOT EXISTS harness_events (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    order_id TEXT,
    kind TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    observed_utc TEXT NOT NULL
) STRICT;

CREATE INDEX IF NOT EXISTS idx_harness_events_order
    ON harness_events(order_id, seq);

CREATE TABLE IF NOT EXISTS harness_role_spend (
    run_id TEXT PRIMARY KEY,
    order_id TEXT NOT NULL,
    role TEXT NOT NULL,
    profile_id TEXT NOT NULL,
    state TEXT NOT NULL,
    record_json TEXT NOT NULL,
    started_utc TEXT NOT NULL,
    settled_utc TEXT,
    FOREIGN KEY(order_id) REFERENCES harness_orders(order_id) ON DELETE RESTRICT
) STRICT;

CREATE INDEX IF NOT EXISTS idx_harness_role_spend_order
    ON harness_role_spend(order_id, state);
