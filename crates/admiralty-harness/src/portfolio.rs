//! Read-only portfolio analysis: blocker root-cause collapse and non-preemptive
//! capacity what-if previews reusing [`admiralty_core::harness::allocate_slots`]
//! against a cloned [`DeficitState`] (**zero state mutation, zero model turns**).

use admiralty_core::{
    ProjectId,
    harness::{
        ActiveUsage, AllocationOutcome, AllocatorConfig, DeficitState, HarnessAttentionItem,
        HarnessAttentionKind, HarnessOrderRecord, HarnessOrderState, OrderDemand, allocate_slots,
    },
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockerGroup {
    pub root_cause: String,
    pub kind: HarnessAttentionKind,
    pub affected_orders: Vec<String>,
    pub affected_projects: Vec<String>,
    pub count: usize,
    pub sample_title: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapacityWhatIfInput {
    pub target_order_id: Option<String>,
    pub extra_order: Option<HypotheticalOrder>,
    pub boost_priority: Option<u8>,
    pub override_max_workers: Option<u16>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HypotheticalOrder {
    pub order_id: String,
    pub project_id: ProjectId,
    pub pool_id: Option<String>,
    pub priority: u8,
    pub ready_tasks: u16,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapacityWhatIfPreview {
    pub non_preemptive: bool,
    pub delayed_by_host_guard: bool,
    pub serialized_orders: Vec<String>,
    pub baseline_granted_orders: Vec<String>,
    pub preview_granted_orders: Vec<String>,
    pub baseline: AllocationOutcome,
    pub preview: AllocationOutcome,
    pub blocker_groups: Vec<BlockerGroup>,
}

type BlockerAccum = (
    HarnessAttentionKind,
    BTreeSet<String>,
    BTreeSet<String>,
    usize,
    String,
);

/// Collapses duplicate or cascading attention items by root cause so operators and
/// voice/Hub consumers see distinct blockers instead of repetitive noise.
pub fn collapse_blockers(
    attention: &[HarnessAttentionItem],
    orders: &[HarnessOrderRecord],
) -> Vec<BlockerGroup> {
    let mut grouped: BTreeMap<(String, String), BlockerAccum> = BTreeMap::new();

    for item in attention {
        let key_cause = match item.kind {
            HarnessAttentionKind::PoolOutage => item.title.clone(),
            HarnessAttentionKind::HostGuard => "host_guard".to_owned(),
            HarnessAttentionKind::OverlapWarning => format!(
                "overlap:{}",
                item.project_id
                    .as_ref()
                    .map(|p| p.as_str())
                    .unwrap_or("unknown")
            ),
            HarnessAttentionKind::PlanReview => "plan_review".to_owned(),
            HarnessAttentionKind::BlockingQuestion => "blocking_question".to_owned(),
            HarnessAttentionKind::DeliveryApproval => "delivery_approval".to_owned(),
            HarnessAttentionKind::TaskEscalation => item.detail.clone(),
        };
        let key = (format!("{:?}", item.kind), key_cause);
        let entry = grouped.entry(key).or_insert_with(|| {
            (
                item.kind,
                BTreeSet::new(),
                BTreeSet::new(),
                0,
                item.title.clone(),
            )
        });
        entry.3 += 1;
        if let Some(oid) = &item.order_id {
            entry.1.insert(oid.clone());
        }
        if let Some(pid) = &item.project_id {
            entry.2.insert(pid.as_str().to_owned());
        }
    }

    // Also group any blocked orders not already covered by an attention item.
    for order in orders {
        if order.state == HarnessOrderState::Blocked {
            let reason = order
                .blocked_reason
                .clone()
                .unwrap_or_else(|| "order_blocked".to_owned());
            let key = (
                format!("{:?}", HarnessAttentionKind::TaskEscalation),
                reason,
            );
            let entry = grouped.entry(key).or_insert_with(|| {
                (
                    HarnessAttentionKind::TaskEscalation,
                    BTreeSet::new(),
                    BTreeSet::new(),
                    0,
                    format!("Order blocked: {}", order.spec.title),
                )
            });
            if entry.1.insert(order.order_id.clone()) && entry.3 == 0 {
                entry.3 = 1;
            }
            for t in &order.spec.targets {
                entry.2.insert(t.project_id.as_str().to_owned());
            }
        }
    }

    grouped
        .into_iter()
        .map(
            |((_, root_cause), (kind, ord_set, proj_set, count, sample_title))| BlockerGroup {
                root_cause,
                kind,
                affected_orders: ord_set.into_iter().collect(),
                affected_projects: proj_set.into_iter().collect(),
                count: count.max(1),
                sample_title,
            },
        )
        .collect()
}

/// Evaluates a purely hypothetical, non-preemptive capacity what-if preview by
/// running [`allocate_slots`] twice against **cloned** [`DeficitState`] snapshots.
///
/// Mirrors `Admiral::schedule_tick`: when `delayed_by_host_guard` is `true`
/// (`!host.healthy`), both baseline and preview emit empty grants.
#[allow(clippy::too_many_arguments)]
pub fn preview_capacity_what_if(
    demands: &[OrderDemand],
    active_usage: &ActiveUsage,
    base_cfg: &AllocatorConfig,
    base_deficit: &DeficitState,
    input: &CapacityWhatIfInput,
    attention: &[HarnessAttentionItem],
    orders: &[HarnessOrderRecord],
    delayed_by_host_guard: bool,
    serialized_orders: Vec<String>,
) -> CapacityWhatIfPreview {
    let blocker_groups = collapse_blockers(attention, orders);
    if delayed_by_host_guard {
        return CapacityWhatIfPreview {
            non_preemptive: true,
            delayed_by_host_guard: true,
            serialized_orders,
            baseline_granted_orders: Vec::new(),
            preview_granted_orders: Vec::new(),
            baseline: AllocationOutcome::default(),
            preview: AllocationOutcome::default(),
            blocker_groups,
        };
    }

    let mut baseline_deficit = base_deficit.clone();
    let baseline = allocate_slots(demands, active_usage, base_cfg, &mut baseline_deficit);

    let mut preview_cfg = base_cfg.clone();
    if let Some(max_w) = input.override_max_workers {
        preview_cfg.host_max_workers = max_w;
    }

    let mut preview_demands = demands.to_vec();
    if let (Some(target), Some(boost)) = (&input.target_order_id, input.boost_priority) {
        for demand in &mut preview_demands {
            if demand.order_id == *target {
                demand.priority = boost;
            }
        }
    }
    if let Some(extra) = &input.extra_order {
        preview_demands.push(OrderDemand {
            order_id: extra.order_id.clone(),
            project_id: extra.project_id.clone(),
            pool_id: extra.pool_id.clone(),
            priority: extra.priority,
            ready_tasks: extra.ready_tasks,
            active_workers: 0,
            oldest_waiting_secs: 0,
        });
    }

    let mut preview_deficit = base_deficit.clone();
    let preview = allocate_slots(
        &preview_demands,
        active_usage,
        &preview_cfg,
        &mut preview_deficit,
    );

    let baseline_granted_orders = baseline.grants.iter().map(|g| g.order_id.clone()).collect();
    let preview_granted_orders = preview.grants.iter().map(|g| g.order_id.clone()).collect();

    CapacityWhatIfPreview {
        non_preemptive: true,
        delayed_by_host_guard: false,
        serialized_orders,
        baseline_granted_orders,
        preview_granted_orders,
        baseline,
        preview,
        blocker_groups,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_if_reuses_cloned_allocator_without_mutating_state() {
        let p_alpha = ProjectId::new("alpha").expect("pid");
        let p_beta = ProjectId::new("beta").expect("pid");
        let demands = vec![
            OrderDemand {
                order_id: "wo-1".into(),
                project_id: p_alpha.clone(),
                pool_id: Some("pool-a".into()),
                priority: 1,
                ready_tasks: 2,
                active_workers: 0,
                oldest_waiting_secs: 10,
            },
            OrderDemand {
                order_id: "wo-2".into(),
                project_id: p_beta.clone(),
                pool_id: Some("pool-a".into()),
                priority: 1,
                ready_tasks: 2,
                active_workers: 0,
                oldest_waiting_secs: 10,
            },
        ];
        let mut cfg = AllocatorConfig {
            host_max_workers: 1,
            ..Default::default()
        };
        cfg.project_max_lanes.insert(p_alpha.clone(), 2);
        cfg.project_max_lanes.insert(p_beta.clone(), 2);
        cfg.pool_max_concurrent.insert("pool-a".into(), 2);

        let deficit = DeficitState::default();
        let before = deficit.clone();
        let result = preview_capacity_what_if(
            &demands,
            &ActiveUsage::default(),
            &cfg,
            &deficit,
            &CapacityWhatIfInput {
                target_order_id: Some("wo-2".into()),
                extra_order: None,
                boost_priority: Some(9),
                override_max_workers: Some(2),
            },
            &[],
            &[],
            false,
            Vec::new(),
        );

        assert!(result.non_preemptive);
        assert!(!result.delayed_by_host_guard);
        assert!(result.serialized_orders.is_empty());
        assert_eq!(deficit, before, "what-if must not mutate base deficit");
        let base_slots: u16 = result.baseline.grants.iter().map(|g| g.slots).sum();
        let preview_slots: u16 = result.preview.grants.iter().map(|g| g.slots).sum();
        assert_eq!(base_slots, 1);
        assert_eq!(preview_slots, 2);
        assert_eq!(
            result.preview_granted_orders.first().map(String::as_str),
            Some("wo-2")
        );

        let degraded = preview_capacity_what_if(
            &demands,
            &ActiveUsage::default(),
            &cfg,
            &deficit,
            &CapacityWhatIfInput {
                target_order_id: Some("wo-2".into()),
                extra_order: None,
                boost_priority: Some(9),
                override_max_workers: Some(4),
            },
            &[],
            &[],
            true,
            vec!["wo-2".into()],
        );
        assert!(degraded.delayed_by_host_guard);
        assert_eq!(degraded.serialized_orders, vec!["wo-2".to_owned()]);
        assert!(degraded.baseline.grants.is_empty());
        assert!(degraded.preview.grants.is_empty());
        assert!(degraded.baseline_granted_orders.is_empty());
        assert!(degraded.preview_granted_orders.is_empty());
    }

    #[test]
    fn what_if_exercises_fixed_capacity_displacement_occupied_leases_and_pool_exhaustion() {
        let p_alpha = ProjectId::new("alpha").expect("pid");
        let p_beta = ProjectId::new("beta").expect("pid");
        let demands = vec![
            OrderDemand {
                order_id: "wo-alpha".into(),
                project_id: p_alpha.clone(),
                pool_id: Some("pool-a".into()),
                priority: 2,
                ready_tasks: 2,
                active_workers: 1,
                oldest_waiting_secs: 60,
            },
            OrderDemand {
                order_id: "wo-beta".into(),
                project_id: p_beta.clone(),
                pool_id: Some("pool-a".into()),
                priority: 1,
                ready_tasks: 2,
                active_workers: 0,
                oldest_waiting_secs: 30,
            },
        ];

        // 1. Fixed-capacity displacement with 1 already-occupied slot and 1 active writer lease on alpha:
        //    host_max_workers=2 with host_active_workers=1 leaves exactly 1 free slot (never preempts!).
        //    project_max_lanes[alpha]=1 with project_active_lanes[alpha]=1 protects alpha's writer lease,
        //    so even when alpha has higher priority, beta receives the 1 free slot!
        let mut cfg = AllocatorConfig {
            host_max_workers: 2,
            ..Default::default()
        };
        cfg.project_max_lanes.insert(p_alpha.clone(), 1);
        cfg.project_max_lanes.insert(p_beta.clone(), 2);
        cfg.pool_max_concurrent.insert("pool-a".into(), 2);

        let mut occupied = ActiveUsage {
            host_active_workers: 1,
            ..ActiveUsage::default()
        };
        occupied.project_active_lanes.insert(p_alpha.clone(), 1);
        occupied.pool_active_workers.insert("pool-a".into(), 1);

        let deficit = DeficitState::default();
        let before_deficit = deficit.clone();
        let lease_protected = preview_capacity_what_if(
            &demands,
            &occupied,
            &cfg,
            &deficit,
            &CapacityWhatIfInput {
                target_order_id: Some("wo-alpha".into()),
                extra_order: None,
                boost_priority: Some(9),
                override_max_workers: None,
            },
            &[],
            &[],
            false,
            Vec::new(),
        );
        assert!(lease_protected.non_preemptive);
        assert_eq!(deficit, before_deficit);
        assert_eq!(lease_protected.baseline_granted_orders, vec!["wo-beta"]);
        assert_eq!(
            lease_protected.preview_granted_orders,
            vec!["wo-beta"],
            "occupied writer lease on alpha must prevent displacement/over-allocation"
        );

        // 2. Fixed-capacity displacement when both projects have open lane headroom and only 1 free host slot:
        //    baseline grants higher-priority wo-alpha; boosting wo-beta displaces wo-alpha at fixed capacity.
        cfg.project_max_lanes.insert(p_alpha.clone(), 2);
        let displaced = preview_capacity_what_if(
            &demands,
            &occupied,
            &cfg,
            &deficit,
            &CapacityWhatIfInput {
                target_order_id: Some("wo-beta".into()),
                extra_order: None,
                boost_priority: Some(9),
                override_max_workers: None,
            },
            &[],
            &[],
            false,
            Vec::new(),
        );
        assert_eq!(displaced.baseline_granted_orders, vec!["wo-alpha"]);
        assert_eq!(
            displaced.preview_granted_orders,
            vec!["wo-beta"],
            "boosting priority at fixed capacity must displace lower-priority demand for the 1 free slot"
        );
        assert_eq!(
            displaced
                .preview
                .grants
                .iter()
                .map(|g| g.slots)
                .sum::<u16>(),
            1
        );

        // 3. Exhausted pool / budget cap blocks all launches until expiry clears exhausted_pools.
        let mut exhausted = occupied.clone();
        exhausted.exhausted_pools.insert("pool-a".into());
        let blocked_pool = preview_capacity_what_if(
            &demands,
            &exhausted,
            &cfg,
            &deficit,
            &CapacityWhatIfInput {
                target_order_id: Some("wo-beta".into()),
                extra_order: None,
                boost_priority: Some(9),
                override_max_workers: Some(8),
            },
            &[],
            &[],
            false,
            Vec::new(),
        );
        assert!(blocked_pool.baseline.grants.is_empty());
        assert!(blocked_pool.preview.grants.is_empty());
    }
}
