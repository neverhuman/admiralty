//! Integration tests for `WorktreeManager`: concurrency, dirty-retire preservation,
//! live-process quarantine, symlink refusal, rebase conflicts, CAS ref updates,
//! reconciliation, disk/lane guards, and main checkout immutability (I1, I6, I11).

use admiralty_core::{ProjectId, harness::HarnessLaneKind};
use admiralty_runtime::workspace::worktree::{
    DetachedRequest, LaneRequest, RebaseOutcome, RetireOutcome, WorktreeConfig, WorktreeError,
    WorktreeManager, integration_branch_name,
};
use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Arc,
    thread,
    time::Duration,
};

fn git(cwd: &Path, args: &[&str]) -> String {
    let out = Command::new("/usr/bin/git")
        .args(args)
        .current_dir(cwd)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("LC_ALL", "C")
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {:?} in {} failed: {}",
        args,
        cwd.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn init_repo(root: &Path) -> (PathBuf, String) {
    let repo = root.join("repo");
    fs::create_dir_all(&repo).expect("create repo dir");
    git(&repo, &["init", "-b", "main"]);
    fs::write(repo.join("shared.txt"), "line1\nline2\n").expect("write shared");
    git(&repo, &["add", "shared.txt"]);
    git(
        &repo,
        &[
            "-c",
            "user.name=Owner",
            "-c",
            "user.email=owner@example.com",
            "commit",
            "--no-gpg-sign",
            "-m",
            "initial commit",
        ],
    );
    let head = git(&repo, &["rev-parse", "HEAD"]);
    (repo, head)
}

fn assert_main_checkout_clean(repo: &Path, expected_head: &str) {
    assert_eq!(git(repo, &["rev-parse", "HEAD"]), expected_head);
    assert_eq!(git(repo, &["status", "--porcelain=v1"]), "");
}

fn project() -> ProjectId {
    ProjectId::new("wt-test-proj").expect("project id")
}

#[test]
fn twenty_concurrent_lanes_commit_independently_and_keep_main_checkout_clean() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (repo, base_head) = init_repo(tmp.path());
    let mgr = Arc::new(
        WorktreeManager::new(WorktreeConfig {
            min_free_disk_bytes: 0,
            max_active_lanes_per_project: 24,
            git_timeout: Duration::from_secs(60),
        })
        .expect("manager"),
    );

    let mut handles = Vec::new();
    for idx in 0..20_u32 {
        let mgr = Arc::clone(&mgr);
        let repo = repo.clone();
        let base_head = base_head.clone();
        handles.push(thread::spawn(move || {
            let lane = mgr
                .create_worker(&LaneRequest {
                    project_id: project(),
                    repo_path: repo,
                    worktree_root: None,
                    order_id: "ord-20".into(),
                    task_key: format!("t{idx:02}"),
                    attempt: 1,
                    base_commit: base_head,
                })
                .expect("create worker lane");
            let file_path = lane.worktree_path.join(format!("file_{idx:02}.txt"));
            fs::write(&file_path, format!("worker {idx}\n")).expect("write file");
            let trailers = vec![
                ("Agent-Task".into(), format!("ord-20.t{idx:02}")),
                ("Agent-Model".into(), "fake-v1".into()),
                ("Agent-Session".into(), format!("sess-{idx}")),
            ];
            let snap = mgr
                .snapshot(&lane, &format!("task {idx}"), &trailers, &[])
                .expect("snapshot");
            assert!(snap.committed_snapshot);
            assert!(mgr.disk_bytes(&lane).expect("disk_bytes") > 0);
            (lane, snap.head_commit)
        }));
    }

    let mut commits = BTreeSet::new();
    let mut branches = BTreeSet::new();
    let mut lanes = Vec::new();
    for h in handles {
        let (lane, commit) = h.join().expect("thread joined");
        assert!(commits.insert(commit), "duplicate commit across lanes");
        assert!(
            branches.insert(lane.branch.clone().expect("branch")),
            "duplicate branch across lanes"
        );
        lanes.push(lane);
    }
    assert_eq!(commits.len(), 20);
    assert_eq!(branches.len(), 20);

    // Check .agent/ and .admiralty/ were added to info/exclude
    let exclude = fs::read_to_string(repo.join(".git/info/exclude")).expect("info/exclude");
    assert!(exclude.contains(".agent/"));
    assert!(exclude.contains(".admiralty/"));

    for lane in &lanes {
        let outcome = mgr.retire(lane, &[], &[]).expect("retire");
        assert_eq!(outcome, RetireOutcome::Retired);
    }
    assert_main_checkout_clean(&repo, &base_head);
}

#[test]
fn dirty_lane_retire_snapshots_work_and_preserves_branch() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (repo, base_head) = init_repo(tmp.path());
    let mgr = WorktreeManager::new(WorktreeConfig {
        min_free_disk_bytes: 0,
        max_active_lanes_per_project: 8,
        git_timeout: Duration::from_secs(30),
    })
    .expect("manager");

    let lane = mgr
        .create_worker(&LaneRequest {
            project_id: project(),
            repo_path: repo.clone(),
            worktree_root: None,
            order_id: "ord-dirty".into(),
            task_key: "dirty".into(),
            attempt: 1,
            base_commit: base_head.clone(),
        })
        .expect("create lane");
    fs::write(
        lane.worktree_path.join("uncommitted.txt"),
        "precious work\n",
    )
    .expect("write");

    let outcome = mgr
        .retire(
            &lane,
            &[("Agent-Task".into(), "ord-dirty.dirty".into())],
            &[],
        )
        .expect("retire dirty lane");
    assert_eq!(outcome, RetireOutcome::Retired);
    assert!(!lane.worktree_path.exists());

    let branch = lane.branch.as_deref().expect("branch");
    let preserved = git(&repo, &["show", &format!("{branch}:uncommitted.txt")]);
    assert_eq!(preserved, "precious work");
    assert_main_checkout_clean(&repo, &base_head);
}

#[cfg(target_os = "linux")]
#[test]
fn retire_with_live_process_cwd_quarantines_without_deleting() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (repo, base_head) = init_repo(tmp.path());
    let mgr = WorktreeManager::new(WorktreeConfig {
        min_free_disk_bytes: 0,
        max_active_lanes_per_project: 8,
        git_timeout: Duration::from_secs(30),
    })
    .expect("manager");

    let lane = mgr
        .create_worker(&LaneRequest {
            project_id: project(),
            repo_path: repo.clone(),
            worktree_root: None,
            order_id: "ord-live".into(),
            task_key: "busy".into(),
            attempt: 1,
            base_commit: base_head.clone(),
        })
        .expect("create lane");

    let mut sleeper = Command::new("/bin/sleep")
        .arg("30")
        .current_dir(&lane.worktree_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn sleeper");

    let outcome = mgr.retire(&lane, &[], &[]).expect("retire busy lane");
    assert!(
        matches!(outcome, RetireOutcome::Quarantined { .. }),
        "live cwd process must quarantine lane, got {outcome:?}"
    );
    assert!(lane.worktree_path.exists());

    let _ = sleeper.kill();
    let _ = sleeper.wait();

    let after = mgr.retire(&lane, &[], &[]).expect("retire after exit");
    assert_eq!(after, RetireOutcome::Retired);
    assert_main_checkout_clean(&repo, &base_head);
}

#[cfg(unix)]
#[test]
fn symlinked_worktree_root_is_refused() {
    use std::os::unix::fs::symlink;
    let tmp = tempfile::tempdir().expect("tempdir");
    let (repo, base_head) = init_repo(tmp.path());
    let real_target = tmp.path().join("real-target");
    fs::create_dir_all(&real_target).expect("real target");
    let sym_root = tmp.path().join("symlink-root");
    symlink(&real_target, &sym_root).expect("symlink");

    let mgr = WorktreeManager::new(WorktreeConfig {
        min_free_disk_bytes: 0,
        max_active_lanes_per_project: 8,
        git_timeout: Duration::from_secs(30),
    })
    .expect("manager");

    let err = mgr
        .create_worker(&LaneRequest {
            project_id: project(),
            repo_path: repo.clone(),
            worktree_root: Some(sym_root),
            order_id: "ord-sym".into(),
            task_key: "t1".into(),
            attempt: 1,
            base_commit: base_head.clone(),
        })
        .expect_err("symlink worktree root must be refused");
    assert!(matches!(err, WorktreeError::SymlinkRefused(_)));
    assert_main_checkout_clean(&repo, &base_head);
}

#[test]
fn rebase_conflict_leaves_verify_lane_clean_and_advance_ref_enforces_cas() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (repo, base_head) = init_repo(tmp.path());
    let mgr = WorktreeManager::new(WorktreeConfig {
        min_free_disk_bytes: 0,
        max_active_lanes_per_project: 8,
        git_timeout: Duration::from_secs(30),
    })
    .expect("manager");

    let (int_branch, int_oid) = mgr
        .ensure_integration_branch(&repo, "ord-conf", &base_head)
        .expect("integration branch");
    assert_eq!(int_branch, integration_branch_name("ord-conf"));
    assert_eq!(int_oid, base_head);

    let lane1 = mgr
        .create_worker(&LaneRequest {
            project_id: project(),
            repo_path: repo.clone(),
            worktree_root: None,
            order_id: "ord-conf".into(),
            task_key: "a".into(),
            attempt: 1,
            base_commit: base_head.clone(),
        })
        .expect("lane1");
    fs::write(
        lane1.worktree_path.join("shared.txt"),
        "from lane A\nline2\n",
    )
    .expect("write A");
    let snap1 = mgr.snapshot(&lane1, "lane A", &[], &[]).expect("snap1");

    let lane2 = mgr
        .create_worker(&LaneRequest {
            project_id: project(),
            repo_path: repo.clone(),
            worktree_root: None,
            order_id: "ord-conf".into(),
            task_key: "b".into(),
            attempt: 1,
            base_commit: base_head.clone(),
        })
        .expect("lane2");
    fs::write(
        lane2.worktree_path.join("shared.txt"),
        "from lane B\nline2\n",
    )
    .expect("write B");
    let snap2 = mgr.snapshot(&lane2, "lane B", &[], &[]).expect("snap2");

    // Verify changed_paths helper
    let changed = mgr
        .changed_paths(&lane1, &base_head, &snap1.head_commit)
        .expect("changed_paths");
    assert_eq!(changed.len(), 1);
    assert_eq!(changed[0].path, "shared.txt");

    // Advance integration branch to lane1 via CAS
    let ref_name = format!("refs/heads/{int_branch}");
    mgr.advance_ref(&repo, &ref_name, &snap1.head_commit, &base_head)
        .expect("CAS advance 1");

    // Stale CAS with old base_head MUST fail
    let cas_err = mgr
        .advance_ref(&repo, &ref_name, &snap2.head_commit, &base_head)
        .expect_err("stale CAS must fail");
    assert!(matches!(cas_err, WorktreeError::CasRefConflict { .. }));

    // Rebase lane2 onto integration head in detached verify lane -> Conflict on shared.txt, verify lane left clean!
    let verify = mgr
        .create_detached(&DetachedRequest {
            project_id: project(),
            repo_path: repo.clone(),
            worktree_root: None,
            order_id: "ord-conf".into(),
            kind: HarnessLaneKind::Verify,
            slot_name: "slot1".into(),
            commit: snap1.head_commit.clone(),
        })
        .expect("verify lane");

    let outcome = mgr
        .rebase_onto(&verify, &snap1.head_commit, &base_head, &snap2.head_commit)
        .expect("rebase_onto");
    assert_eq!(
        outcome,
        RebaseOutcome::Conflict {
            paths: vec!["shared.txt".into()]
        }
    );
    assert_eq!(
        git(&verify.worktree_path, &["status", "--porcelain=v1"]),
        ""
    );

    assert_eq!(
        mgr.retire(&lane1, &[], &[]).expect("r1"),
        RetireOutcome::Retired
    );
    assert_eq!(
        mgr.retire(&lane2, &[], &[]).expect("r2"),
        RetireOutcome::Retired
    );
    assert_eq!(
        mgr.retire(&verify, &[], &[]).expect("rv"),
        RetireOutcome::Retired
    );
    assert_main_checkout_clean(&repo, &base_head);
}

#[test]
fn reconcile_lane_cap_and_disk_guard() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let (repo, base_head) = init_repo(tmp.path());

    // 1. Disk guard refusal when required > available
    let strict_disk = WorktreeManager::new(WorktreeConfig {
        min_free_disk_bytes: u64::MAX,
        max_active_lanes_per_project: 4,
        git_timeout: Duration::from_secs(30),
    })
    .expect("strict disk mgr");
    let disk_err = strict_disk
        .create_worker(&LaneRequest {
            project_id: project(),
            repo_path: repo.clone(),
            worktree_root: None,
            order_id: "ord-disk".into(),
            task_key: "t1".into(),
            attempt: 1,
            base_commit: base_head.clone(),
        })
        .expect_err("disk guard must reject");
    assert!(matches!(disk_err, WorktreeError::InsufficientDisk { .. }));

    // 2. Lane cap enforcement (cap = 2)
    let capped = WorktreeManager::new(WorktreeConfig {
        min_free_disk_bytes: 0,
        max_active_lanes_per_project: 2,
        git_timeout: Duration::from_secs(30),
    })
    .expect("capped mgr");

    let l1 = capped
        .create_worker(&LaneRequest {
            project_id: project(),
            repo_path: repo.clone(),
            worktree_root: None,
            order_id: "ord-cap".into(),
            task_key: "t1".into(),
            attempt: 1,
            base_commit: base_head.clone(),
        })
        .expect("l1");
    let l2 = capped
        .create_worker(&LaneRequest {
            project_id: project(),
            repo_path: repo.clone(),
            worktree_root: None,
            order_id: "ord-cap".into(),
            task_key: "t2".into(),
            attempt: 1,
            base_commit: base_head.clone(),
        })
        .expect("l2");
    let cap_err = capped
        .create_worker(&LaneRequest {
            project_id: project(),
            repo_path: repo.clone(),
            worktree_root: None,
            order_id: "ord-cap".into(),
            task_key: "t3".into(),
            attempt: 1,
            base_commit: base_head.clone(),
        })
        .expect_err("cap must reject 3rd lane");
    assert!(matches!(
        cap_err,
        WorktreeError::LaneCapReached { active: 2, max: 2 }
    ));

    // 3. Reconcile reports missing known path and untracked extra lane without deleting anything
    let ghost = repo.join(".agent/worktrees/wo-ord-cap/t-ghost-a1");
    let report = capped
        .reconcile(&repo, None, &[l1.worktree_path.clone(), ghost.clone()])
        .expect("reconcile");
    assert_eq!(report.registered_ok.len(), 1);
    assert_eq!(report.missing_on_disk.len(), 1);
    assert_eq!(report.untracked_on_disk.len(), 1);
    assert!(l2.worktree_path.exists(), "reconcile must never delete");

    assert_eq!(
        capped.retire(&l1, &[], &[]).expect("r1"),
        RetireOutcome::Retired
    );
    assert_eq!(
        capped.retire(&l2, &[], &[]).expect("r2"),
        RetireOutcome::Retired
    );
    assert_main_checkout_clean(&repo, &base_head);
}
