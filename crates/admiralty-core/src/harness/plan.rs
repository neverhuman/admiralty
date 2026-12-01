use crate::{
    AcceptanceCriterion, CheckSpec, ProjectId, RootId, TaskContract, TaskId,
    harness::{
        HARNESS_CONTRACT_MAX_ATTEMPTS, HARNESS_SCHEMA_VERSION, HarnessError, HarnessOutcomeSpec,
        MAX_HARNESS_ITEMS, MAX_HARNESS_PLAN_TASKS, valid_readable, valid_safe_id,
        valid_single_line,
    },
    safe_relative_path,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum HarnessTaskKind {
    Feature,
    Bugfix,
    Refactor,
    Test,
    Docs,
    Chore,
    ConflictResolution,
    Integration,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum HarnessDifficulty {
    Simple,
    Medium,
    Hard,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum HarnessBaseExpectation {
    Any,
    Pass,
    Fail,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum HarnessReviewMode {
    None,
    Model,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HarnessProposedCheck {
    pub id: String,
    pub program: String,
    pub args: Vec<String>,
    pub cwd: String,
    #[schemars(range(min = 1))]
    pub timeout_secs: u32,
    pub on_base: HarnessBaseExpectation,
}

impl HarnessProposedCheck {
    pub fn to_check_spec(&self) -> CheckSpec {
        CheckSpec {
            id: self.id.clone(),
            program: self.program.clone(),
            args: self.args.clone(),
            cwd: self.cwd.clone(),
            timeout_secs: self.timeout_secs,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HarnessProposedCriterion {
    pub id: String,
    pub text: String,
    pub check_ids: Vec<String>,
}

impl HarnessProposedCriterion {
    pub fn to_acceptance_criterion(&self) -> AcceptanceCriterion {
        AcceptanceCriterion {
            id: self.id.clone(),
            text: self.text.clone(),
            check_ids: self.check_ids.clone(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HarnessSizeEstimate {
    #[schemars(range(min = 1))]
    pub files: u16,
    #[schemars(range(min = 1))]
    pub changed_lines: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HarnessPlannedTask {
    pub key: String,
    pub kind: HarnessTaskKind,
    pub project_id: ProjectId,
    pub title: String,
    pub objective: String,
    pub non_goals: Vec<String>,
    pub owned_paths: Vec<String>,
    pub forbidden_paths: Vec<String>,
    pub read_first: Vec<String>,
    pub depends_on: Vec<String>,
    pub cross_project_after: Vec<String>,
    pub covers: Vec<String>,
    pub criteria: Vec<HarnessProposedCriterion>,
    pub checks: Vec<HarnessProposedCheck>,
    pub difficulty: HarnessDifficulty,
    pub size: HarnessSizeEstimate,
    pub required_capabilities: Vec<String>,
    pub review: HarnessReviewMode,
}

impl HarnessPlannedTask {
    pub fn task_id_for_order(&self, order_id: &str) -> Result<TaskId, HarnessError> {
        TaskId::new(format!("{order_id}.{}", self.key))
            .map_err(|_| HarnessError::Invalid(format!("invalid task id for key {}", self.key)))
    }

    /// Compiles a planned task into a validated v1 `TaskContract`.
    ///
    /// Uses `HARNESS_CONTRACT_MAX_ATTEMPTS` (64) as the reducer ceiling so the Captain
    /// can enforce its own logical coding-attempt cap while quota/infra failures do not
    /// exhaust the immutable contract limit.
    pub fn to_contract(
        &self,
        root_id: &RootId,
        order_id: &str,
        authority_ref: &str,
        simulated: bool,
    ) -> Result<TaskContract, HarnessError> {
        let task_id = self.task_id_for_order(order_id)?;
        let mut dependencies = Vec::with_capacity(self.depends_on.len());
        for dep_key in &self.depends_on {
            let dep_id = TaskId::new(format!("{order_id}.{dep_key}"))
                .map_err(|_| HarnessError::Invalid(format!("invalid dependency key {dep_key}")))?;
            dependencies.push(dep_id);
        }
        let contract = TaskContract {
            schema_version: crate::CONTRACT_VERSION,
            project_id: self.project_id.clone(),
            root_id: root_id.clone(),
            task_id,
            revision: 1,
            title: self.title.clone(),
            objective: self.objective.clone(),
            non_goals: self.non_goals.clone(),
            owned_paths: self.owned_paths.clone(),
            forbidden_paths: self.forbidden_paths.clone(),
            read_first: self.read_first.clone(),
            dependencies,
            criteria: self
                .criteria
                .iter()
                .map(HarnessProposedCriterion::to_acceptance_criterion)
                .collect(),
            checks: self
                .checks
                .iter()
                .map(HarnessProposedCheck::to_check_spec)
                .collect(),
            authority_ref: authority_ref.to_owned(),
            max_attempts: HARNESS_CONTRACT_MAX_ATTEMPTS,
            simulated,
        };
        contract
            .validate()
            .map_err(|error| HarnessError::Invalid(error.to_string()))?;
        Ok(contract)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HarnessOpenQuestion {
    pub id: String,
    pub question: String,
    pub blocking: bool,
    pub default_assumption: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HarnessPlanProposal {
    pub schema_version: u32,
    pub order_id: String,
    #[schemars(range(min = 1))]
    pub plan_revision: u32,
    pub base_commits: BTreeMap<String, String>,
    pub outcomes: Vec<HarnessOutcomeSpec>,
    pub tasks: Vec<HarnessPlannedTask>,
    pub final_checks: Vec<HarnessProposedCheck>,
    pub assumptions: Vec<String>,
    pub questions: Vec<HarnessOpenQuestion>,
}

impl HarnessPlanProposal {
    pub fn validate_structure(&self) -> Result<(), HarnessError> {
        let fail = |msg: &str| HarnessError::Invalid(msg.to_owned());
        if self.schema_version != HARNESS_SCHEMA_VERSION {
            return Err(fail("unsupported plan proposal schema_version"));
        }
        if !valid_safe_id(&self.order_id) || self.plan_revision == 0 {
            return Err(fail(
                "plan proposal requires valid order_id and positive plan_revision",
            ));
        }
        if self.tasks.is_empty() || self.tasks.len() > MAX_HARNESS_PLAN_TASKS {
            return Err(fail("plan proposal requires 1..=64 tasks"));
        }
        if self.outcomes.is_empty() || self.outcomes.len() > MAX_HARNESS_ITEMS {
            return Err(fail("plan proposal requires 1..=256 outcomes"));
        }
        if self.assumptions.len() > MAX_HARNESS_ITEMS || self.questions.len() > MAX_HARNESS_ITEMS {
            return Err(fail("plan proposal exceeds assumption/question bounds"));
        }
        for (project, oid) in &self.base_commits {
            if !valid_safe_id(project)
                || oid.len() < 40
                || oid.len() > 64
                || !oid.bytes().all(|b| b.is_ascii_hexdigit())
            {
                return Err(fail(
                    "base_commits must map project_id to full hex commit OID",
                ));
            }
        }
        for question in &self.questions {
            if !valid_safe_id(&question.id) || !valid_readable(&question.question, 2048) {
                return Err(fail("invalid open question in plan proposal"));
            }
        }
        for check in &self.final_checks {
            if !valid_safe_id(&check.id)
                || !valid_single_line(&check.program, 256)
                || check.timeout_secs == 0
                || !safe_relative_path(&check.cwd)
                || check.cwd.contains(':')
            {
                return Err(fail("invalid final_check in plan proposal"));
            }
        }
        Ok(())
    }
}
