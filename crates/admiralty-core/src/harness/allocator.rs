//! Pure weighted deficit round-robin slot allocator with starvation aging.
//!
//! Coordinates worker slots across concurrent work orders and repositories
//! without any I/O, clock access, or global state. Uses smooth weighted
//! round-robin (SWRR) per slot so allocation ratios are exact regardless of
//! whether slots become available one at a time or in batches.

use crate::ProjectId;
use serde::{Deserialize, Serialize};
use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet},
};

pub const DEFAULT_STARVATION_AGING_SECS: u64 = 900;
const MAX_DEFICIT_ABS: i64 = 100_000;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AllocatorConfig {
    pub host_max_workers: u16,
    /// Age threshold (seconds) after which a waiting order receives starvation protection.
    pub aging_secs: u64,
    /// Per-project active lane limit. Projects absent from this map default to `host_max_workers`.
    pub project_max_lanes: BTreeMap<ProjectId, u16>,
    /// Per-pool concurrent worker limit. Pools absent from this map default to `host_max_workers`.
    pub pool_max_concurrent: BTreeMap<String, u16>,
}

impl Default for AllocatorConfig {
    fn default() -> Self {
        Self {
            host_max_workers: 8,
            aging_secs: DEFAULT_STARVATION_AGING_SECS,
            project_max_lanes: BTreeMap::new(),
            pool_max_concurrent: BTreeMap::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OrderDemand {
    pub order_id: String,
    pub project_id: ProjectId,
    pub pool_id: Option<String>,
    /// Zero-based priority; effective weight is `priority + 1`.
    pub priority: u8,
    /// Number of ready, dispatchable tasks in this order right now.
    pub ready_tasks: u16,
    /// Number of currently running workers for this order.
    pub active_workers: u16,
    /// Age in seconds of the oldest waiting ready task in this order.
    pub oldest_waiting_secs: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActiveUsage {
    pub host_active_workers: u16,
    pub project_active_lanes: BTreeMap<ProjectId, u16>,
    pub pool_active_workers: BTreeMap<String, u16>,
    pub exhausted_pools: BTreeSet<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeficitState {
    pub round: u64,
    pub deficits: BTreeMap<String, i64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AllocationSkipReason {
    NoReadyTasks,
    HostCap,
    ProjectLaneCap,
    PoolCap,
    PoolBackoff,
    NoFreeSlots,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SlotGrant {
    pub order_id: String,
    pub project_id: ProjectId,
    pub pool_id: Option<String>,
    pub slots: u16,
    pub aged_starvation_boost: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AllocationOutcome {
    pub grants: Vec<SlotGrant>,
    pub skipped: BTreeMap<String, AllocationSkipReason>,
}

/// Allocates available worker slots across competing work orders using smooth
/// weighted deficit round-robin with starvation aging.
pub fn allocate_slots(
    orders: &[OrderDemand],
    active: &ActiveUsage,
    config: &AllocatorConfig,
    state: &mut DeficitState,
) -> AllocationOutcome {
    state.round = state.round.saturating_add(1);

    let mut outcome = AllocationOutcome::default();

    // Prevent idle orders from hoarding deficit credit across rounds.
    let active_demand_ids: BTreeSet<&str> = orders
        .iter()
        .filter(|o| o.ready_tasks > 0)
        .map(|o| o.order_id.as_str())
        .collect();
    state
        .deficits
        .retain(|order_id, _| active_demand_ids.contains(order_id.as_str()));

    let mut free_host = config
        .host_max_workers
        .saturating_sub(active.host_active_workers);
    let mut project_remaining: BTreeMap<ProjectId, u16> = BTreeMap::new();
    let mut pool_remaining: BTreeMap<String, u16> = BTreeMap::new();

    for order in orders {
        let proj_cap = config
            .project_max_lanes
            .get(&order.project_id)
            .copied()
            .unwrap_or(config.host_max_workers);
        let proj_used = active
            .project_active_lanes
            .get(&order.project_id)
            .copied()
            .unwrap_or(0);
        project_remaining
            .entry(order.project_id.clone())
            .or_insert_with(|| proj_cap.saturating_sub(proj_used));

        if let Some(pool) = &order.pool_id {
            let pool_cap = config
                .pool_max_concurrent
                .get(pool)
                .copied()
                .unwrap_or(config.host_max_workers);
            let pool_used = active.pool_active_workers.get(pool).copied().unwrap_or(0);
            pool_remaining
                .entry(pool.clone())
                .or_insert_with(|| pool_cap.saturating_sub(pool_used));
        }
    }

    // Track per-order granted counts in deterministic order index.
    let mut granted: Vec<u16> = vec![0; orders.len()];
    let mut granted_aged: Vec<bool> = vec![false; orders.len()];

    if free_host == 0 {
        for order in orders {
            let reason = if order.ready_tasks == 0 {
                AllocationSkipReason::NoReadyTasks
            } else {
                AllocationSkipReason::HostCap
            };
            outcome.skipped.insert(order.order_id.clone(), reason);
        }
        return outcome;
    }

    // Assign one slot at a time using smooth weighted round-robin so ratios are
    // invariant to whether slots arrive singly or in batches.
    while free_host > 0 {
        let eligible_indices: Vec<usize> = orders
            .iter()
            .enumerate()
            .filter_map(|(idx, order)| {
                if order.ready_tasks <= granted[idx] {
                    return None;
                }
                if project_remaining
                    .get(&order.project_id)
                    .copied()
                    .unwrap_or(0)
                    == 0
                {
                    return None;
                }
                if let Some(pool) = &order.pool_id {
                    if active.exhausted_pools.contains(pool) {
                        return None;
                    }
                    if pool_remaining.get(pool).copied().unwrap_or(0) == 0 {
                        return None;
                    }
                }
                Some(idx)
            })
            .collect();

        if eligible_indices.is_empty() {
            break;
        }

        // Compute effective weights for all currently eligible orders and advance deficits.
        let mut total_weight: i64 = 0;
        for &idx in &eligible_indices {
            let order = &orders[idx];
            let weight = i64::from(order.priority) + 1;
            total_weight += weight;
            let entry = state.deficits.entry(order.order_id.clone()).or_insert(0);
            *entry = (*entry + weight).clamp(-MAX_DEFICIT_ABS, MAX_DEFICIT_ABS);
        }

        // Pick winner:
        // 1. Starvation aging: an eligible order waiting >= aging_secs that has
        //    not yet received a slot in this round wins first (oldest first).
        // 2. Highest SWRR deficit.
        // 3. Oldest waiting task.
        // 4. Deterministic tiebreak by order_id ascending.
        let winner_idx = eligible_indices.iter().copied().max_by_key(|&idx| {
            let order = &orders[idx];
            let starving = config.aging_secs > 0
                && order.oldest_waiting_secs >= config.aging_secs
                && granted[idx] == 0;
            let deficit = state.deficits.get(&order.order_id).copied().unwrap_or(0);
            (
                starving,
                deficit,
                order.oldest_waiting_secs,
                Reverse(order.order_id.as_str()),
            )
        });

        let Some(winner_idx) = winner_idx else {
            break;
        };

        let winner = &orders[winner_idx];
        let was_starving = config.aging_secs > 0
            && winner.oldest_waiting_secs >= config.aging_secs
            && granted[winner_idx] == 0;
        if let Some(entry) = state.deficits.get_mut(&winner.order_id) {
            *entry = (*entry - total_weight).clamp(-MAX_DEFICIT_ABS, MAX_DEFICIT_ABS);
        }

        granted[winner_idx] += 1;
        if was_starving {
            granted_aged[winner_idx] = true;
        }
        free_host -= 1;

        if let Some(rem) = project_remaining.get_mut(&winner.project_id) {
            *rem = rem.saturating_sub(1);
        }
        if let Some(pool) = &winner.pool_id
            && let Some(rem) = pool_remaining.get_mut(pool)
        {
            *rem = rem.saturating_sub(1);
        }
    }

    for (idx, order) in orders.iter().enumerate() {
        if granted[idx] > 0 {
            outcome.grants.push(SlotGrant {
                order_id: order.order_id.clone(),
                project_id: order.project_id.clone(),
                pool_id: order.pool_id.clone(),
                slots: granted[idx],
                aged_starvation_boost: granted_aged[idx],
            });
        } else {
            let reason = if order.ready_tasks == 0 {
                AllocationSkipReason::NoReadyTasks
            } else if order
                .pool_id
                .as_ref()
                .is_some_and(|pool| active.exhausted_pools.contains(pool))
            {
                AllocationSkipReason::PoolBackoff
            } else if project_remaining
                .get(&order.project_id)
                .copied()
                .unwrap_or(0)
                == 0
            {
                AllocationSkipReason::ProjectLaneCap
            } else if order
                .pool_id
                .as_ref()
                .is_some_and(|pool| pool_remaining.get(pool).copied().unwrap_or(0) == 0)
            {
                AllocationSkipReason::PoolCap
            } else {
                AllocationSkipReason::NoFreeSlots
            };
            outcome.skipped.insert(order.order_id.clone(), reason);
        }
    }

    // Keep grants ordered deterministically by order_id.
    outcome.grants.sort_by(|a, b| a.order_id.cmp(&b.order_id));
    outcome
}
