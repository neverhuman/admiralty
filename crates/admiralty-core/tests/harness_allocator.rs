use admiralty_core::{
    ProjectId,
    harness::{
        ActiveUsage, AllocationSkipReason, AllocatorConfig, DeficitState, OrderDemand,
        allocate_slots,
    },
};
use std::collections::{BTreeMap, BTreeSet};

fn pid(name: &str) -> ProjectId {
    ProjectId::new(name).expect("valid project id")
}

fn demand(
    order_id: &str,
    project: &str,
    pool: Option<&str>,
    priority: u8,
    ready_tasks: u16,
    oldest_waiting_secs: u64,
) -> OrderDemand {
    OrderDemand {
        order_id: order_id.into(),
        project_id: pid(project),
        pool_id: pool.map(str::to_owned),
        priority,
        ready_tasks,
        active_workers: 0,
        oldest_waiting_secs,
    }
}

#[test]
fn equal_priority_orders_split_slots_evenly_across_single_and_batch_rounds() {
    let orders = vec![
        demand("ord-a", "proj-1", Some("codex"), 0, 10, 100),
        demand("ord-b", "proj-2", Some("codex"), 0, 10, 100),
    ];
    let config = AllocatorConfig {
        host_max_workers: 4,
        ..AllocatorConfig::default()
    };
    let mut state = DeficitState::default();
    let batch = allocate_slots(&orders, &ActiveUsage::default(), &config, &mut state);
    assert_eq!(batch.grants.len(), 2);
    assert_eq!(batch.grants[0].order_id, "ord-a");
    assert_eq!(batch.grants[0].slots, 2);
    assert_eq!(batch.grants[1].order_id, "ord-b");
    assert_eq!(batch.grants[1].slots, 2);

    // Same 50/50 split when 1 slot frees per round over 6 rounds.
    let single_cfg = AllocatorConfig {
        host_max_workers: 1,
        ..AllocatorConfig::default()
    };
    let mut single_state = DeficitState::default();
    let mut counts: BTreeMap<String, u16> = BTreeMap::new();
    for _ in 0..6 {
        let out = allocate_slots(
            &orders,
            &ActiveUsage::default(),
            &single_cfg,
            &mut single_state,
        );
        for grant in out.grants {
            *counts.entry(grant.order_id).or_default() += grant.slots;
        }
    }
    assert_eq!(counts.get("ord-a"), Some(&3));
    assert_eq!(counts.get("ord-b"), Some(&3));
}

#[test]
fn priority_weights_enforce_exact_proportional_ratio() {
    // priority 2 -> weight 3; priority 0 -> weight 1 (exact 3:1 ratio).
    let orders = vec![
        demand("ord-hi", "proj-1", None, 2, 20, 60),
        demand("ord-lo", "proj-2", None, 0, 20, 60),
    ];
    let single_cfg = AllocatorConfig {
        host_max_workers: 1,
        ..AllocatorConfig::default()
    };
    let mut state = DeficitState::default();
    let mut counts: BTreeMap<String, u16> = BTreeMap::new();
    for _ in 0..8 {
        let out = allocate_slots(&orders, &ActiveUsage::default(), &single_cfg, &mut state);
        for grant in out.grants {
            *counts.entry(grant.order_id).or_default() += grant.slots;
        }
    }
    assert_eq!(counts.get("ord-hi"), Some(&6));
    assert_eq!(counts.get("ord-lo"), Some(&2));
}

#[test]
fn tie_breaking_prefers_oldest_waiting_then_order_id() {
    let orders = vec![
        demand("ord-a", "proj-1", None, 0, 2, 10),
        demand("ord-b", "proj-2", None, 0, 2, 250),
    ];
    let cfg = AllocatorConfig {
        host_max_workers: 1,
        ..AllocatorConfig::default()
    };
    let mut state = DeficitState::default();
    let out = allocate_slots(&orders, &ActiveUsage::default(), &cfg, &mut state);
    assert_eq!(out.grants.len(), 1);
    assert_eq!(out.grants[0].order_id, "ord-b");

    // Equal age breaks by order_id ascending.
    let equal_age = vec![
        demand("ord-z", "proj-1", None, 0, 2, 50),
        demand("ord-a", "proj-2", None, 0, 2, 50),
    ];
    let mut state2 = DeficitState::default();
    let out2 = allocate_slots(&equal_age, &ActiveUsage::default(), &cfg, &mut state2);
    assert_eq!(out2.grants[0].order_id, "ord-a");
}

#[test]
fn starvation_aging_guarantees_progress_for_low_priority_order() {
    let orders = vec![
        demand("ord-urgent", "proj-1", None, 9, 10, 5),
        demand("ord-aged", "proj-2", None, 0, 5, 950),
    ];
    let cfg = AllocatorConfig {
        host_max_workers: 1,
        aging_secs: 900,
        ..AllocatorConfig::default()
    };
    let mut state = DeficitState::default();
    let out = allocate_slots(&orders, &ActiveUsage::default(), &cfg, &mut state);
    assert_eq!(out.grants.len(), 1);
    assert_eq!(out.grants[0].order_id, "ord-aged");
    assert!(out.grants[0].aged_starvation_boost);
}

#[test]
fn respects_project_lane_caps_pool_caps_pool_backoff_and_host_cap() {
    let orders = vec![
        demand("ord-proj-capped", "proj-small", Some("p1"), 2, 5, 100),
        demand("ord-backoff", "proj-big", Some("p-down"), 2, 5, 100),
        demand("ord-pool-capped", "proj-big", Some("p-tight"), 1, 5, 100),
        demand("ord-ok", "proj-big", Some("p1"), 0, 5, 100),
    ];
    let mut project_max_lanes = BTreeMap::new();
    project_max_lanes.insert(pid("proj-small"), 2);
    project_max_lanes.insert(pid("proj-big"), 8);
    let mut pool_max_concurrent = BTreeMap::new();
    pool_max_concurrent.insert("p-tight".into(), 1);
    pool_max_concurrent.insert("p1".into(), 4);

    let cfg = AllocatorConfig {
        host_max_workers: 5,
        aging_secs: 900,
        project_max_lanes,
        pool_max_concurrent,
    };

    let mut project_active_lanes = BTreeMap::new();
    project_active_lanes.insert(pid("proj-small"), 2); // Already at cap!
    let mut pool_active_workers = BTreeMap::new();
    pool_active_workers.insert("p-tight".into(), 1); // Already at cap!
    let mut exhausted_pools = BTreeSet::new();
    exhausted_pools.insert("p-down".into());

    let active = ActiveUsage {
        host_active_workers: 3, // Only 2 host slots free!
        project_active_lanes,
        pool_active_workers,
        exhausted_pools,
    };
    let mut state = DeficitState::default();
    let out = allocate_slots(&orders, &active, &cfg, &mut state);

    assert_eq!(out.grants.len(), 1);
    assert_eq!(out.grants[0].order_id, "ord-ok");
    assert_eq!(out.grants[0].slots, 2);
    assert_eq!(
        out.skipped.get("ord-proj-capped"),
        Some(&AllocationSkipReason::ProjectLaneCap)
    );
    assert_eq!(
        out.skipped.get("ord-backoff"),
        Some(&AllocationSkipReason::PoolBackoff)
    );
    assert_eq!(
        out.skipped.get("ord-pool-capped"),
        Some(&AllocationSkipReason::PoolCap)
    );
}

#[test]
fn idle_orders_do_not_hoard_deficit_credit() {
    let cfg = AllocatorConfig {
        host_max_workers: 1,
        ..AllocatorConfig::default()
    };
    let mut state = DeficitState::default();
    state.deficits.insert("ord-idle".into(), 500);
    let orders = vec![
        demand("ord-idle", "proj-1", None, 0, 0, 0),
        demand("ord-active", "proj-2", None, 0, 3, 10),
    ];
    let out = allocate_slots(&orders, &ActiveUsage::default(), &cfg, &mut state);
    assert!(!state.deficits.contains_key("ord-idle"));
    assert_eq!(out.grants.len(), 1);
    assert_eq!(out.grants[0].order_id, "ord-active");
    assert_eq!(
        out.skipped.get("ord-idle"),
        Some(&AllocationSkipReason::NoReadyTasks)
    );
}
