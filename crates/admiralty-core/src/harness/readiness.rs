//! Pure, deterministic readiness evaluation for work-order task DAGs.
//!
//! Unifies slot-demand estimation (`Admiral`) and task dispatch (`CaptainRunner`)
//! under a single pure evaluator so unplanned orders, blocked predecessors,
//! cross-project dependencies, and cyclic plans are classified identically.

use crate::{
    SchedulingState, TaskId, TaskView,
    harness::{HarnessPlanProposal, HarnessPlannedTask},
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Explicit 6-population classification for tasks in a work order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskReadinessClass {
    /// Order has no recorded plan yet (or task has not been submitted into Store).
    Unplanned,
    /// Task exists but cannot run yet due to unaccepted predecessor/cross-project deps or Blocked state.
    Waiting,
    /// Task is `SchedulingState::Ready` in Store with all local/cross-project deps accepted,
    /// but already has an active attempt or is otherwise held.
    Ready,
    /// Task is `SchedulingState::Ready` with zero active attempts and all dependencies accepted;
    /// immediately dispatchable to a worker slot.
    Dispatchable,
    /// Task is currently `Claimed`, `Running`, or `AwaitingVerification`.
    Running,
    /// Task reached `SchedulingState::Accepted`.
    Accepted,
}

/// Deterministic readiness summary for one work order.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrderReadinessReport {
    pub unplanned: usize,
    pub waiting: usize,
    pub ready: usize,
    pub dispatchable: usize,
    pub running: usize,
    pub accepted: usize,
    pub dispatchable_keys: Vec<String>,
    pub has_cycle: bool,
    pub blocked_by_deps: BTreeMap<String, Vec<String>>,
}

impl OrderReadinessReport {
    /// Count of immediately dispatchable worker slots needed right now.
    pub fn dispatchable_u16(&self) -> u16 {
        u16::try_from(self.dispatchable).unwrap_or(u16::MAX)
    }
}

/// Evaluates an order's readiness deterministically from its optional plan and Store task views.
///
/// - When `proposal` is `None` (unplanned order), reports `unplanned = 1` and `dispatchable = 0`
///   rather than inflating ready-task demand before a plan exists.
/// - Detects dependency cycles across `depends_on` + `cross_project_after` via Kahn's algorithm.
/// - Checks both intra-order `depends_on` and `cross_project_after` predecessor acceptance.
pub fn evaluate_order_readiness(
    order_id: &str,
    proposal: Option<&HarnessPlanProposal>,
    tasks: &BTreeMap<TaskId, TaskView>,
) -> OrderReadinessReport {
    let Some(plan) = proposal else {
        return OrderReadinessReport {
            unplanned: 1,
            ..OrderReadinessReport::default()
        };
    };

    let has_cycle = detect_plan_cycle(&plan.tasks);
    let mut report = OrderReadinessReport {
        has_cycle,
        ..OrderReadinessReport::default()
    };

    for task in &plan.tasks {
        let Ok(task_id) = task.task_id_for_order(order_id) else {
            report.waiting += 1;
            continue;
        };
        let Some(view) = tasks.get(&task_id) else {
            report.unplanned += 1;
            continue;
        };

        match view.state {
            SchedulingState::Accepted => {
                report.accepted += 1;
            }
            SchedulingState::Claimed
            | SchedulingState::Running
            | SchedulingState::AwaitingVerification => {
                report.running += 1;
            }
            SchedulingState::Ready => {
                let missing = unsatisfied_deps(order_id, task, tasks);
                if has_cycle || !missing.is_empty() {
                    report.waiting += 1;
                    if !missing.is_empty() {
                        report.blocked_by_deps.insert(task.key.clone(), missing);
                    }
                } else if view.attempt_id.is_some() {
                    report.ready += 1;
                } else {
                    report.dispatchable += 1;
                    report.dispatchable_keys.push(task.key.clone());
                }
            }
            SchedulingState::Blocked | SchedulingState::Failed | SchedulingState::Cancelled => {
                let missing = unsatisfied_deps(order_id, task, tasks);
                if !missing.is_empty() {
                    report.blocked_by_deps.insert(task.key.clone(), missing);
                }
                report.waiting += 1;
            }
        }
    }

    report
}

/// Returns references to immediately dispatchable planned tasks in plan order.
pub fn select_dispatchable_tasks<'a>(
    proposal: &'a HarnessPlanProposal,
    tasks: &BTreeMap<TaskId, TaskView>,
    order_id: &str,
) -> Vec<&'a HarnessPlannedTask> {
    let report = evaluate_order_readiness(order_id, Some(proposal), tasks);
    if report.dispatchable_keys.is_empty() {
        return Vec::new();
    }
    let dispatchable_set: BTreeSet<&str> = report
        .dispatchable_keys
        .iter()
        .map(String::as_str)
        .collect();
    proposal
        .tasks
        .iter()
        .filter(|t| dispatchable_set.contains(t.key.as_str()))
        .collect()
}

fn unsatisfied_deps(
    order_id: &str,
    task: &HarnessPlannedTask,
    tasks: &BTreeMap<TaskId, TaskView>,
) -> Vec<String> {
    let mut missing = Vec::new();
    for dep_key in task
        .depends_on
        .iter()
        .chain(task.cross_project_after.iter())
    {
        let accepted = TaskId::new(format!("{order_id}.{dep_key}"))
            .ok()
            .and_then(|dep_id| tasks.get(&dep_id))
            .is_some_and(|v| v.state == SchedulingState::Accepted);
        if !accepted && !missing.contains(dep_key) {
            missing.push(dep_key.clone());
        }
    }
    missing
}

fn detect_plan_cycle(tasks: &[HarnessPlannedTask]) -> bool {
    let known: BTreeSet<&str> = tasks.iter().map(|t| t.key.as_str()).collect();
    let mut in_degree: BTreeMap<&str, usize> = known.iter().map(|&k| (k, 0)).collect();
    let mut adj: BTreeMap<&str, Vec<&str>> = BTreeMap::new();

    for task in tasks {
        let mut seen = BTreeSet::new();
        for dep in task
            .depends_on
            .iter()
            .chain(task.cross_project_after.iter())
        {
            let dep_s = dep.as_str();
            if known.contains(dep_s) && seen.insert(dep_s) {
                adj.entry(dep_s).or_default().push(task.key.as_str());
                if let Some(d) = in_degree.get_mut(task.key.as_str()) {
                    *d += 1;
                }
            }
        }
    }

    let mut queue: Vec<&str> = in_degree
        .iter()
        .filter_map(|(&k, &deg)| (deg == 0).then_some(k))
        .collect();
    let mut visited = 0usize;
    while let Some(node) = queue.pop() {
        visited += 1;
        if let Some(children) = adj.get(node) {
            for &child in children {
                if let Some(deg) = in_degree.get_mut(child) {
                    *deg = deg.saturating_sub(1);
                    if *deg == 0 {
                        queue.push(child);
                    }
                }
            }
        }
    }
    visited < known.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        ProjectId, RootId,
        harness::{
            HARNESS_SCHEMA_VERSION, HarnessBaseExpectation, HarnessDifficulty, HarnessOutcomeSpec,
            HarnessProposedCheck, HarnessProposedCriterion, HarnessReviewMode, HarnessSizeEstimate,
            HarnessTaskKind,
        },
    };

    fn planned_task(key: &str, deps: &[&str], cross: &[&str]) -> HarnessPlannedTask {
        HarnessPlannedTask {
            key: key.into(),
            project_id: ProjectId::new("alpha").expect("pid"),
            kind: HarnessTaskKind::Feature,
            title: format!("Task {key}"),
            objective: format!("Do {key}"),
            non_goals: Vec::new(),
            owned_paths: vec![format!("src/{key}.rs")],
            forbidden_paths: Vec::new(),
            read_first: Vec::new(),
            depends_on: deps.iter().map(|s| (*s).to_owned()).collect(),
            cross_project_after: cross.iter().map(|s| (*s).to_owned()).collect(),
            covers: vec!["O1".into()],
            criteria: vec![HarnessProposedCriterion {
                id: "C1".into(),
                text: "Passes check".into(),
                check_ids: vec!["chk1".into()],
            }],
            checks: vec![HarnessProposedCheck {
                id: "chk1".into(),
                program: "cargo".into(),
                args: vec!["test".into()],
                cwd: ".".into(),
                timeout_secs: 60,
                on_base: HarnessBaseExpectation::Any,
            }],
            difficulty: HarnessDifficulty::Simple,
            size: HarnessSizeEstimate {
                files: 1,
                changed_lines: 10,
            },
            required_capabilities: Vec::new(),
            review: HarnessReviewMode::None,
        }
    }

    fn proposal(tasks: Vec<HarnessPlannedTask>) -> HarnessPlanProposal {
        HarnessPlanProposal {
            schema_version: HARNESS_SCHEMA_VERSION,
            order_id: "wo-1".into(),
            plan_revision: 1,
            base_commits: BTreeMap::new(),
            outcomes: vec![HarnessOutcomeSpec {
                id: "O1".into(),
                text: "Ship".into(),
                source_quote: None,
            }],
            tasks,
            final_checks: Vec::new(),
            assumptions: Vec::new(),
            questions: Vec::new(),
        }
    }

    fn view_for(task: &HarnessPlannedTask, state: SchedulingState) -> (TaskId, TaskView) {
        let root = RootId::new("root-1").expect("root");
        let contract = task
            .to_contract(&root, "wo-1", "test", true)
            .expect("contract");
        let id = contract.task_id.clone();
        (
            id,
            TaskView {
                contract,
                state,
                attempt_id: None,
                owner: None,
                candidate_ref: None,
                lifecycle: None,
            },
        )
    }

    #[test]
    fn unplanned_order_reports_zero_dispatchable() {
        let r = evaluate_order_readiness("wo-1", None, &BTreeMap::new());
        assert_eq!(r.unplanned, 1);
        assert_eq!(r.dispatchable, 0);
        assert_eq!(r.dispatchable_u16(), 0);
    }

    #[test]
    fn diamond_dag_respects_predecessor_and_cross_project_acceptance() {
        let t1 = planned_task("t1", &[], &[]);
        let t2 = planned_task("t2", &["t1"], &[]);
        let t3 = planned_task("t3", &[], &["t2"]);
        let plan = proposal(vec![t1.clone(), t2.clone(), t3.clone()]);

        let mut tasks = BTreeMap::new();
        let (id1, v1) = view_for(&t1, SchedulingState::Accepted);
        let (id2, v2) = view_for(&t2, SchedulingState::Ready);
        let (id3, v3) = view_for(&t3, SchedulingState::Ready);
        tasks.insert(id1, v1);
        tasks.insert(id2, v2);
        tasks.insert(id3, v3);

        let r = evaluate_order_readiness("wo-1", Some(&plan), &tasks);
        assert!(!r.has_cycle);
        assert_eq!(r.accepted, 1);
        assert_eq!(r.dispatchable, 1);
        assert_eq!(r.dispatchable_keys, vec!["t2"]);
        assert_eq!(r.waiting, 1);
        assert_eq!(r.blocked_by_deps.get("t3"), Some(&vec!["t2".to_owned()]));

        let selected = select_dispatchable_tasks(&plan, &tasks, "wo-1");
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].key, "t2");
    }

    #[test]
    fn cycle_prevents_dispatch_and_flags_has_cycle() {
        let t1 = planned_task("t1", &["t2"], &[]);
        let t2 = planned_task("t2", &["t1"], &[]);
        let plan = proposal(vec![t1.clone(), t2.clone()]);
        let mut tasks = BTreeMap::new();
        let (id1, v1) = view_for(&t1, SchedulingState::Ready);
        let (id2, v2) = view_for(&t2, SchedulingState::Ready);
        tasks.insert(id1, v1);
        tasks.insert(id2, v2);

        let r = evaluate_order_readiness("wo-1", Some(&plan), &tasks);
        assert!(r.has_cycle);
        assert_eq!(r.dispatchable, 0);
        assert_eq!(r.waiting, 2);
    }
}
