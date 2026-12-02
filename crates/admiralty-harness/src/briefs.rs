//! Versioned prompt templates (`include_str!` + SHA-256 digest) and bounded
//! brief renderers for Planner, Worker, Reviewer, and Captain decision runs.

use admiralty_core::{
    TaskContract, compile_task_capsule,
    harness::{
        HarnessAttemptVerdict, HarnessLintDiagnostic, HarnessOrderSpec, HarnessWorkerHandoff,
    },
};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

pub const PLANNER_PROMPT_TEMPLATE: &str = include_str!("../prompts/planner.md");
pub const PLAN_PROPOSAL_SCHEMA: &str =
    include_str!("../../../schemas/harness-plan-proposal.schema.json");
pub const WORKER_PROMPT_TEMPLATE: &str = include_str!("../prompts/worker.md");
pub const REVIEWER_PROMPT_TEMPLATE: &str = include_str!("../prompts/reviewer.md");
pub const CAPTAIN_DECISION_PROMPT_TEMPLATE: &str = include_str!("../prompts/captain_decision.md");

const MAX_HANDOFF_SUMMARY_BYTES: usize = 600;
const MAX_FAILURE_TAIL_LINES: usize = 60;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenderedBrief {
    pub markdown: String,
    pub template_sha256: String,
}

pub fn sha256_hex(content: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(content.as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(7 + 64);
    out.push_str("sha256:");
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

pub fn render_planner_brief(
    spec: &HarnessOrderSpec,
    base_commits: &BTreeMap<String, String>,
    protected_paths: &[String],
    allowed_check_programs: &[String],
    repo_map: &str,
    repair_diagnostics: &[String],
) -> RenderedBrief {
    let mut out = String::new();
    out.push_str(PLANNER_PROMPT_TEMPLATE);
    out.push_str("\n## Work Order (Verbatim)\n\n");
    out.push_str(&format!("- **Order ID:** `{}`\n", spec.order_id));
    out.push_str(&format!("- **Title:** {}\n\n", spec.title));
    out.push_str("```\n");
    out.push_str(&spec.request_text);
    out.push_str("\n```\n\n## Required Outcomes\n\n");
    for outcome in &spec.outcomes {
        out.push_str(&format!("- `{}`: {}", outcome.id, outcome.text));
        if let Some(quote) = &outcome.source_quote {
            out.push_str(&format!(" (quote: `{quote}`)"));
        }
        out.push('\n');
    }
    out.push_str("\n## Target Repositories & Base Commits\n\n");
    for (proj, oid) in base_commits {
        out.push_str(&format!("- `{proj}`: `{oid}`\n"));
    }
    out.push_str(&format!(
        "\n## Policy\n- Allowed check programs: `{}`\n- Protected paths: `{}`\n",
        allowed_check_programs.join(", "),
        protected_paths.join(", "),
    ));
    // Give planners the exact output contract instead of making them discover it.
    out.push_str(
        "\n## `.admiralty/out/plan.json` JSON Schema (`HarnessPlanProposal`)\n\n```json\n",
    );
    out.push_str(PLAN_PROPOSAL_SCHEMA.trim_end());
    out.push_str("\n```\n");
    if !repo_map.trim().is_empty() {
        out.push_str("\n## Repository Map\n\n```\n");
        out.push_str(repo_map);
        out.push_str("\n```\n");
    }
    if !repair_diagnostics.is_empty() {
        out.push_str("\n## PREVIOUS PLAN REJECTED — FIX EXACTLY THESE DIAGNOSTICS\n\n");
        for diag in repair_diagnostics {
            out.push_str(&format!("- {diag}\n"));
        }
    }
    RenderedBrief {
        markdown: out,
        template_sha256: sha256_hex(PLANNER_PROMPT_TEMPLATE),
    }
}

pub fn format_lint_diagnostics(diags: &[HarnessLintDiagnostic]) -> Vec<String> {
    diags
        .iter()
        .map(|d| match &d.task_key {
            Some(k) => format!("[{:?}/{:?}] task `{k}`: {}", d.severity, d.code, d.message),
            None => format!("[{:?}/{:?}] {}", d.severity, d.code, d.message),
        })
        .collect()
}

pub fn render_worker_brief(
    contract: &TaskContract,
    attempt_number: u32,
    dependency_handoffs: &[(String, String, String)], // (task_id, commit, summary)
    prior_verdict: Option<&HarnessAttemptVerdict>,
    operator_notes: &[String],
) -> RenderedBrief {
    let mut out = String::new();
    out.push_str(WORKER_PROMPT_TEMPLATE);
    out.push_str("\n## Task Contract Capsule\n\n");
    let capsule = compile_task_capsule(contract, &format!("attempt-{attempt_number}"), 4_096)
        .map(|c| c.text)
        .unwrap_or_else(|_| {
            format!(
                "Task: {}\nTitle: {}\nObjective: {}\nOwned paths: {}\n",
                contract.task_id,
                contract.title,
                contract.objective,
                contract.owned_paths.join(", ")
            )
        });
    out.push_str(&capsule);
    out.push('\n');

    if !dependency_handoffs.is_empty() {
        out.push_str("\n## Context From Accepted Dependencies\n\n");
        for (dep_id, commit, summary) in dependency_handoffs {
            let trimmed = truncate_bytes(summary, MAX_HANDOFF_SUMMARY_BYTES);
            out.push_str(&format!("- `{dep_id}` (`{commit}`): {trimmed}\n"));
        }
    }

    if let Some(verdict) = prior_verdict {
        out.push_str("\n## PREVIOUS ATTEMPT FAILED — FIX THESE ISSUES\n\n");
        out.push_str(&format!(
            "- Reject reason: `{:?}`\n- Summary: {}\n",
            verdict.reject_reason, verdict.summary
        ));
        if !verdict.out_of_scope_paths.is_empty() {
            out.push_str(&format!(
                "- Out-of-scope paths (MUST NOT BE MODIFIED): `{}`\n",
                verdict.out_of_scope_paths.join("`, `")
            ));
        }
        if verdict.tree_mutated_by_check {
            out.push_str("- Verification failed because a check mutated the git tree.\n");
        }
        for chk in &verdict.checks {
            if !chk.passed {
                let lines: Vec<&str> = chk.output_tail.lines().collect();
                let start = lines.len().saturating_sub(MAX_FAILURE_TAIL_LINES);
                let excerpt = lines[start..].join("\n");
                out.push_str(&format!(
                    "\n### Failed Check `{}` (exit {:?}, timed_out={})\n```\n{}\n```\n",
                    chk.check_id, chk.exit_code, chk.timed_out, excerpt
                ));
            }
        }
    }

    if !operator_notes.is_empty() {
        out.push_str("\n## Operator Steering Notes\n\n");
        for note in operator_notes {
            out.push_str(&format!("- {note}\n"));
        }
    }

    RenderedBrief {
        markdown: out,
        template_sha256: sha256_hex(WORKER_PROMPT_TEMPLATE),
    }
}

pub fn render_reviewer_brief(contract: &TaskContract, diff_summary: &str) -> RenderedBrief {
    let mut out = String::new();
    out.push_str(REVIEWER_PROMPT_TEMPLATE);
    out.push_str(&format!(
        "\n## Task `{}` — {}\nObjective: {}\nOwned paths: {}\n\n## Candidate Diff Summary\n```diff\n{}\n```\n",
        contract.task_id,
        contract.title,
        contract.objective,
        contract.owned_paths.join(", "),
        truncate_bytes(diff_summary, 32 * 1024),
    ));
    RenderedBrief {
        markdown: out,
        template_sha256: sha256_hex(REVIEWER_PROMPT_TEMPLATE),
    }
}

pub fn render_captain_decision_brief(
    task_key: &str,
    objective: &str,
    attempts_used: u32,
    last_verdict: Option<&HarnessAttemptVerdict>,
    handoff: Option<&HarnessWorkerHandoff>,
) -> RenderedBrief {
    let mut out = String::new();
    out.push_str(CAPTAIN_DECISION_PROMPT_TEMPLATE);
    out.push_str(&format!(
        "\n## Task `{task_key}`\n- Objective: {objective}\n- Attempts used: {attempts_used}\n"
    ));
    if let Some(v) = last_verdict {
        out.push_str(&format!(
            "- Last verdict: accepted={}, reason={:?}, summary={}\n",
            v.accepted, v.reject_reason, v.summary
        ));
    }
    if let Some(h) = handoff {
        out.push_str(&format!(
            "- Worker handoff: status={:?}, summary={}, blocking_question={:?}\n",
            h.status, h.summary, h.blocking_question
        ));
    }
    RenderedBrief {
        markdown: out,
        template_sha256: sha256_hex(CAPTAIN_DECISION_PROMPT_TEMPLATE),
    }
}

fn truncate_bytes(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = s[..end].to_owned();
    out.push('…');
    out
}
