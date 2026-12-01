//! Bounded read-only Captain exception decision jobs (`SplitTask`, `ReviseTask`,
//! `AnswerQuestion`, `FailTask`, `AmendPlan`), capped at 3 per task.

use crate::{
    briefs::render_captain_decision_brief,
    executor::{ExecError, Executor, LocalExecutor, StartRunRequest},
};
use admiralty_core::harness::{
    HarnessAttemptVerdict, HarnessPlannedTask, HarnessRole, HarnessWorkerHandoff,
};
use admiralty_runtime::{
    models::ModelSpec,
    providers::adapter::{PermissionProfile, ProbeReport, SessionMode},
};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fs, path::Path, time::Duration};
use thiserror::Error;

pub const DECISION_OUTPUT_REL_PATH: &str = ".admiralty/out/decision.json";
pub const MAX_DECISIONS_PER_TASK: u32 = 3;

#[derive(Debug, Error)]
pub enum DecisionError {
    #[error("decision cap ({cap}) exceeded for task `{task_key}`")]
    CapExceeded { task_key: String, cap: u32 },
    #[error("executor error during captain decision: {0}")]
    Exec(#[from] ExecError),
    #[error("invalid captain decision payload: {0}")]
    Invalid(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum CaptainDecision {
    SplitTask {
        rationale: String,
        subtasks: Vec<HarnessPlannedTask>,
    },
    ReviseTask {
        rationale: String,
        updated_objective: String,
        extra_note: String,
    },
    AnswerQuestion {
        rationale: String,
        answer: String,
    },
    AmendPlan {
        rationale: String,
        add_tasks: Vec<HarnessPlannedTask>,
        cancel_keys: Vec<String>,
    },
    FailTask {
        rationale: String,
    },
}

#[derive(Clone, Debug)]
pub struct DecisionJobConfig {
    pub model: ModelSpec,
    pub effort: String,
    pub probe: ProbeReport,
    pub project_env: BTreeMap<String, String>,
    pub deadline: Duration,
}

/// Runs one read-only Captain decision session in `lane_path` and reads `.admiralty/out/decision.json`.
#[allow(clippy::too_many_arguments)]
pub fn run_captain_decision_job(
    executor: &LocalExecutor,
    lane_path: &Path,
    order_id: &str,
    task_key: &str,
    objective: &str,
    attempts_used: u32,
    decision_ordinal: u32,
    last_verdict: Option<&HarnessAttemptVerdict>,
    handoff: Option<&HarnessWorkerHandoff>,
    config: &DecisionJobConfig,
) -> Result<CaptainDecision, DecisionError> {
    if decision_ordinal > MAX_DECISIONS_PER_TASK {
        return Err(DecisionError::CapExceeded {
            task_key: task_key.to_owned(),
            cap: MAX_DECISIONS_PER_TASK,
        });
    }

    let decision_file = lane_path.join(DECISION_OUTPUT_REL_PATH);
    let _ = fs::remove_file(&decision_file);

    let brief =
        render_captain_decision_brief(task_key, objective, attempts_used, last_verdict, handoff);
    let run_id = format!("capdec-{order_id}-{task_key}-d{decision_ordinal}");
    let _handle = executor.start(StartRunRequest {
        run_id: run_id.clone(),
        role: HarnessRole::Captain,
        model: config.model.clone(),
        effort: config.effort.clone(),
        lane_root: lane_path.to_path_buf(),
        cwd: lane_path.to_path_buf(),
        brief_rel_path: ".admiralty/brief.md".into(),
        brief_markdown: brief.markdown,
        permissions: PermissionProfile::ReadOnly,
        allow_bypass: false,
        allow_unknown_dialect: true,
        session: SessionMode::Fresh,
        probe: config.probe.clone(),
        output_schema_path: None,
        max_turns: Some(8),
        max_budget_microusd: None,
        mcp_config: None,
        extra_read_dirs: Vec::new(),
        project_env: config.project_env.clone(),
        auth_env_passthrough: Vec::new(),
        deadline_override: Some(config.deadline),
        stall_timeout_override: Some(Duration::from_secs(120)),
    })?;

    let _exit = executor.wait_for_exit(&run_id, config.deadline + Duration::from_secs(5))?;

    let raw = fs::read_to_string(&decision_file).map_err(|err| {
        DecisionError::Invalid(format!(
            "captain decision did not write `{DECISION_OUTPUT_REL_PATH}`: {err}"
        ))
    })?;
    let decision: CaptainDecision = serde_json::from_str(&raw)
        .map_err(|err| DecisionError::Invalid(format!("invalid decision.json: {err}")))?;
    Ok(decision)
}
