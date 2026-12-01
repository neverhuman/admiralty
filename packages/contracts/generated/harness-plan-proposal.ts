/**
 * Generated from schemas/harness-plan-proposal.schema.json by json-schema-to-typescript@16.0.0.
 * Source SHA-256: cfa3a93eb4ad77cfbca2c0027dd65ed8f12afe6205e69a87d523280bde37b354
 * Do not edit. Rust domain validation still applies at runtime.
 */

/**
 * This interface was referenced by `HarnessPlanProposal`'s JSON-Schema
 * via the `definition` "HarnessBaseExpectation".
 */
export type HarnessBaseExpectation = 'any' | 'pass' | 'fail';
/**
 * This interface was referenced by `HarnessPlanProposal`'s JSON-Schema
 * via the `definition` "HarnessDifficulty".
 */
export type HarnessDifficulty = 'simple' | 'medium' | 'hard';
/**
 * This interface was referenced by `HarnessPlanProposal`'s JSON-Schema
 * via the `definition` "HarnessTaskKind".
 */
export type HarnessTaskKind =
  | 'feature'
  | 'bugfix'
  | 'refactor'
  | 'test'
  | 'docs'
  | 'chore'
  | 'conflict_resolution'
  | 'integration';
/**
 * This interface was referenced by `HarnessPlanProposal`'s JSON-Schema
 * via the `definition` "ProjectId".
 */
export type ProjectId = string;
/**
 * This interface was referenced by `HarnessPlanProposal`'s JSON-Schema
 * via the `definition` "HarnessReviewMode".
 */
export type HarnessReviewMode = 'none' | 'model';

export interface HarnessPlanProposal {
  assumptions: string[];
  base_commits: {
    [k: string]: string;
  };
  final_checks: HarnessProposedCheck[];
  order_id: string;
  outcomes: HarnessOutcomeSpec[];
  plan_revision: number;
  questions: HarnessOpenQuestion[];
  schema_version: number;
  tasks: HarnessPlannedTask[];
}
/**
 * This interface was referenced by `HarnessPlanProposal`'s JSON-Schema
 * via the `definition` "HarnessProposedCheck".
 */
export interface HarnessProposedCheck {
  args: string[];
  cwd: string;
  id: string;
  on_base: HarnessBaseExpectation;
  program: string;
  timeout_secs: number;
}
/**
 * This interface was referenced by `HarnessPlanProposal`'s JSON-Schema
 * via the `definition` "HarnessOutcomeSpec".
 */
export interface HarnessOutcomeSpec {
  id: string;
  source_quote?: string | null;
  text: string;
}
/**
 * This interface was referenced by `HarnessPlanProposal`'s JSON-Schema
 * via the `definition` "HarnessOpenQuestion".
 */
export interface HarnessOpenQuestion {
  blocking: boolean;
  default_assumption?: string | null;
  id: string;
  question: string;
}
/**
 * This interface was referenced by `HarnessPlanProposal`'s JSON-Schema
 * via the `definition` "HarnessPlannedTask".
 */
export interface HarnessPlannedTask {
  checks: HarnessProposedCheck[];
  covers: string[];
  criteria: HarnessProposedCriterion[];
  cross_project_after: string[];
  depends_on: string[];
  difficulty: HarnessDifficulty;
  forbidden_paths: string[];
  key: string;
  kind: HarnessTaskKind;
  non_goals: string[];
  objective: string;
  owned_paths: string[];
  project_id: ProjectId;
  read_first: string[];
  required_capabilities: string[];
  review: HarnessReviewMode;
  size: HarnessSizeEstimate;
  title: string;
}
/**
 * This interface was referenced by `HarnessPlanProposal`'s JSON-Schema
 * via the `definition` "HarnessProposedCriterion".
 */
export interface HarnessProposedCriterion {
  check_ids: string[];
  id: string;
  text: string;
}
/**
 * This interface was referenced by `HarnessPlanProposal`'s JSON-Schema
 * via the `definition` "HarnessSizeEstimate".
 */
export interface HarnessSizeEstimate {
  changed_lines: number;
  files: number;
}
