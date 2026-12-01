//! Deterministic offline seeded-fault benchmark integration test.
//!
//! Loads `benchmarks/seeded/manifest.json` and executes all 8 seeded fault
//! scenarios against real SQLite `Store`, Git worktrees, `MergeTrain`, `Admiral`,
//! `reconcile_startup`, and `FakeClock`, proving:
//! - `false_accepts == 0`
//! - `lost_work == 0`
//! - `two_writer_violations == 0`
//! - `idle_launches == 0`

use admiralty_harness::{SeededSuiteManifest, run_seeded_benchmark};
use std::path::PathBuf;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
}

#[test]
fn seeded_fault_benchmark_passes_all_scenarios_with_zero_violations() {
    let manifest_path = repo_root().join("benchmarks/seeded/manifest.json");
    let manifest = SeededSuiteManifest::from_path(&manifest_path)
        .expect("parse benchmarks/seeded/manifest.json");

    assert_eq!(manifest.schema_version, 1);
    assert_eq!(manifest.offline_seeded_faults.len(), 8);
    assert!(manifest.opt_in_comparative_benchmark.opt_in_only);
    assert!(manifest.opt_in_comparative_benchmark.ci_excluded);
    assert_eq!(manifest.opt_in_comparative_benchmark.orders.len(), 12);
    assert_eq!(manifest.opt_in_comparative_benchmark.arms.len(), 4);

    let fake_bin = PathBuf::from(env!("CARGO_BIN_EXE_admiralty-fake-agent"));
    let scorecard =
        run_seeded_benchmark(&manifest, &fake_bin).expect("run offline seeded fault benchmark");

    assert_eq!(scorecard.total_scenarios, 8);
    assert_eq!(
        scorecard.passed_scenarios, 8,
        "seeded fault benchmark failures: {:#?}",
        scorecard.scenarios
    );
    assert_eq!(scorecard.false_accepts, 0);
    assert_eq!(scorecard.lost_work, 0);
    assert_eq!(scorecard.two_writer_violations, 0);
    assert_eq!(scorecard.idle_launches, 0);
    assert!(scorecard.all_passed());
}
