//! Repository hygiene & architecture boundary policy tests for the Admiralty Harness.
//!
//! Enforces:
//! 1. Zero hardcoded deployment host/project names in non-test harness source files.
//! 2. `docs/AGENT_GUIDE.md` exists and remains concise (`<= 200` lines).
//! 3. Example configs (`configs/examples/harness.toml`, `configs/examples/fleet-deployment.json`)
//!    and `benchmarks/seeded/manifest.json` parse cleanly.
//! 4. `crates/admiralty-harness/src/` obeys `agent/boundaries.toml` (no direct SQLite/ORM bypass).

use admiralty_harness::{ExecutionProfile, HarnessConfig, SeededSuiteManifest};
use std::{
    fs,
    path::{Path, PathBuf},
};

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
}

fn collect_files(path: &Path, out: &mut Vec<PathBuf>) {
    if !path.exists() {
        return;
    }
    if path.is_file() {
        out.push(path.to_path_buf());
        return;
    }
    let Ok(entries) = fs::read_dir(path) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() {
            collect_files(&p, out);
        } else if p.is_file() {
            out.push(p);
        }
    }
}

fn strip_rust_cfg_test_tail(src: &str) -> &str {
    // Strip standard trailing `#[cfg(test)]` module in Rust production files.
    src.split("\n#[cfg(test)]").next().unwrap_or(src)
}

#[test]
fn harness_production_sources_contain_no_hardcoded_deployment_identifiers() {
    let root = repo_root();
    let forbidden = [
        "xbabe0",
        "xbabe1",
        "xbabe2",
        "xbabe3",
        "jopedime",
        "jarambit",
        "neverhuman",
    ];
    let scan_roots = [
        "crates/admiralty-core/src/harness",
        "crates/admiralty-store/src/harness.rs",
        "crates/admiralty-runtime/src",
        "crates/admiralty-harness/src",
        "crates/admiralty-server/src/services/harness_routes.rs",
        "apps/dashboard/src/features/orders",
        "apps/dashboard/src/features/agents",
        "apps/dashboard/src/features/worktrees",
        "apps/dashboard/src/features/attention",
        "configs/examples/harness.toml",
        "configs/examples/fleet-deployment.json",
        "benchmarks/seeded/manifest.json",
    ];

    let mut violations = Vec::new();
    for rel in scan_roots {
        let mut files = Vec::new();
        collect_files(&root.join(rel), &mut files);
        for file in files {
            let name = file.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name.ends_with(".test.ts") || name.ends_with(".test.tsx") {
                continue;
            }
            let raw = fs::read_to_string(&file).expect("read source");
            let body = if file.extension().and_then(|e| e.to_str()) == Some("rs") {
                strip_rust_cfg_test_tail(&raw)
            } else {
                raw.as_str()
            };
            let lower = body.to_ascii_lowercase();
            for token in forbidden {
                if lower.contains(token) {
                    violations.push(format!("{}: contains forbidden '{token}'", file.display()));
                }
            }
        }
    }
    assert!(
        violations.is_empty(),
        "hardcoded deployment identifiers found in harness/example sources:\n{}",
        violations.join("\n")
    );
}

#[test]
fn harness_crate_respects_store_sole_writer_boundary() {
    let root = repo_root();
    let mut files = Vec::new();
    collect_files(&root.join("crates/admiralty-harness/src"), &mut files);
    assert!(!files.is_empty());

    let forbidden_imports = ["rusqlite::", "sqlx::", "diesel::"];
    let mut violations = Vec::new();
    for file in files {
        let raw = fs::read_to_string(&file).expect("read harness rs");
        let body = strip_rust_cfg_test_tail(&raw);
        for token in forbidden_imports {
            if body.contains(token) {
                violations.push(format!(
                    "{}: forbidden direct DB import '{token}'",
                    file.display()
                ));
            }
        }
    }
    assert!(
        violations.is_empty(),
        "admiralty-harness must write exclusively through admiralty-store:\n{}",
        violations.join("\n")
    );
}

#[test]
fn agent_guide_and_example_configs_meet_policy() {
    let root = repo_root();

    let guide_path = root.join("docs/AGENT_GUIDE.md");
    let guide = fs::read_to_string(&guide_path).expect("docs/AGENT_GUIDE.md must exist");
    let line_count = guide.lines().count();
    assert!(
        line_count > 20 && line_count <= 200,
        "docs/AGENT_GUIDE.md must be between 21 and 200 lines (got {line_count})"
    );

    let harness_toml =
        fs::read_to_string(root.join("configs/examples/harness.toml")).expect("read harness.toml");
    let parsed = HarnessConfig::parse_str(&harness_toml).expect("parse example harness.toml");
    assert_eq!(parsed.execution_profile, ExecutionProfile::TrustedLocal);
    assert!(!parsed.projects.is_empty());

    let fleet_json = fs::read_to_string(root.join("configs/examples/fleet-deployment.json"))
        .expect("read fleet-deployment.json");
    let fleet_val: serde_json::Value =
        serde_json::from_str(&fleet_json).expect("valid fleet-deployment.json");
    assert!(fleet_val.is_object());

    let manifest = SeededSuiteManifest::from_path(&root.join("benchmarks/seeded/manifest.json"))
        .expect("parse benchmarks/seeded/manifest.json");
    assert_eq!(manifest.offline_seeded_faults.len(), 8);
    assert_eq!(manifest.opt_in_comparative_benchmark.orders.len(), 12);
}
