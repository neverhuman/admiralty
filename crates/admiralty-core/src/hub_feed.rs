//! Pure `isr.feed/v1` projection for Admiralty's `/hub/v1` state feed.
//!
//! Projects observer snapshots (`ViewsHub` / legacy status JSON) and harness
//! state (`HarnessSummaryResponse`, orders, agents, projects) into compact,
//! disjoint `FeedLeaf` entries (`work/*`, `observed/*`, `fleet/*`,
//! `attn/admiralty/*`, `admiralty/_meta`) strictly conforming to
//! `isr.feed.v1.schema.json`.
//!
//! No filesystem, clock, or network I/O occurs here.

use crate::{
    content_digest,
    harness::{
        HarnessAgentsResponse, HarnessAttentionItem, HarnessAttentionKind, HarnessOrderRecord,
        HarnessOrderState, HarnessProjectEntry, HarnessSummaryResponse,
    },
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;

pub const HUB_FEED_SCHEMA: &str = "isr.feed/v1";
pub const HUB_FEED_SOURCE: &str = "admiralty";
pub const MAX_LEAF_BYTES: usize = 4096;
pub const MAX_DELTA_OPS: usize = 256;
pub const MAX_SNAPSHOT_LEAVES: usize = 20_000;
pub const MAX_SUMMARY_CHARS: usize = 300;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FeedKind {
    State,
    Count,
    Progress,
    Percent,
    DurationS,
    MoneyUsd,
    Timestamp,
    Ref,
    Text,
    List,
    Bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FeedLevel {
    Info,
    Warn,
    Page,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FeedEffect {
    Read,
    WriteReversible,
    WriteIrreversible,
    ExternalComms,
    Spend,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FeedEntity {
    #[serde(rename = "type")]
    pub kind: String,
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    pub say: Option<String>,
    #[serde(default)]
    pub refs: BTreeMap<String, String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FeedAction {
    pub id: String,
    pub label: String,
    pub tool: String,
    pub args: BTreeMap<String, Value>,
    pub effect: FeedEffect,
    pub digest: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FeedLeaf {
    pub entity: Option<String>,
    pub path: String,
    #[serde(default)]
    pub about: Vec<String>,
    pub kind: FeedKind,
    pub value: Value,
    pub level: FeedLevel,
    pub observed_at: String,
    pub ttl_ms: Option<u32>,
    pub unknown: bool,
    pub summary: Option<String>,
    pub href: Option<String>,
    #[serde(default)]
    pub actions: Vec<FeedAction>,
}

impl FeedLeaf {
    /// Constructs a known leaf (guarantees `value` is non-null when `unknown == false`).
    #[allow(clippy::too_many_arguments)]
    pub fn known(
        entity: Option<String>,
        path: impl Into<String>,
        about: Vec<String>,
        kind: FeedKind,
        value: Value,
        level: FeedLevel,
        observed_at: impl Into<String>,
        ttl_ms: Option<u32>,
        summary: Option<String>,
        href: Option<String>,
        actions: Vec<FeedAction>,
    ) -> Self {
        let is_unknown = value.is_null();
        Self {
            entity,
            path: path.into(),
            about,
            kind,
            value,
            level,
            observed_at: observed_at.into(),
            ttl_ms,
            unknown: is_unknown,
            summary: summary.map(|s| sanitize_summary(&s)),
            href,
            actions,
        }
    }

    /// Constructs an unknown leaf (`unknown: true`, `value: null`).
    #[allow(clippy::too_many_arguments)]
    pub fn unknown_fact(
        entity: Option<String>,
        path: impl Into<String>,
        kind: FeedKind,
        level: FeedLevel,
        observed_at: impl Into<String>,
        ttl_ms: Option<u32>,
        summary: Option<String>,
        href: Option<String>,
    ) -> Self {
        Self {
            entity,
            path: path.into(),
            about: Vec::new(),
            kind,
            value: Value::Null,
            level,
            observed_at: observed_at.into(),
            ttl_ms,
            unknown: true,
            summary: summary.map(|s| sanitize_summary(&s)),
            href,
            actions: Vec::new(),
        }
    }

    /// Canonical key within the projector map (`entity|path`).
    pub fn map_key(&self) -> String {
        match self.entity.as_deref() {
            Some(ent) => format!("{ent}|{}", self.path),
            None => format!("global|{}", self.path),
        }
    }

    /// Validates all `isr.feed/v1` invariants for an Admiralty leaf.
    pub fn validate(&self) -> Result<(), String> {
        let path_ok = self.path.split('/').all(|seg| {
            !matches!(seg, "" | "." | "..")
                && !seg.contains(['\\', '%'])
                && !seg.chars().any(char::is_control)
        });
        let prefix_ok = if self.entity.is_some() {
            self.path.starts_with("work/") || self.path.starts_with("observed/")
        } else {
            self.path.starts_with("fleet/")
                || self.path.starts_with("attn/admiralty/")
                || self.path.starts_with("admiralty/_meta/")
                || self.path == "admiralty/_meta"
        };
        if !path_ok || !prefix_ok {
            return Err(format!("invalid admiralty feed path: {}", self.path));
        }
        if self.value.is_null() != self.unknown {
            return Err(format!(
                "leaf {} violates unknown<->null invariant",
                self.path
            ));
        }
        if self.summary.as_ref().is_some_and(|s| {
            s.chars().count() > MAX_SUMMARY_CHARS || s.chars().any(char::is_control)
        }) {
            return Err(format!("leaf {} has invalid summary", self.path));
        }
        for action in &self.actions {
            if !action.tool.starts_with("admiralty.") || action.digest.is_empty() {
                return Err(format!(
                    "leaf {} has invalid action {}",
                    self.path, action.id
                ));
            }
        }
        let bytes = serde_json::to_vec(self).map_err(|e| e.to_string())?;
        if bytes.len() > MAX_LEAF_BYTES {
            return Err(format!(
                "leaf {} exceeds {MAX_LEAF_BYTES} bytes ({})",
                self.path,
                bytes.len()
            ));
        }
        Ok(())
    }

    /// Returns a clone with `observed_at` normalized for content-equality diffing.
    fn comparable(&self) -> Self {
        let mut c = self.clone();
        c.observed_at.clear();
        c
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum FeedOp {
    Put {
        leaf: Box<FeedLeaf>,
    },
    Del {
        entity: Option<String>,
        path: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FeedSnapshot {
    pub schema: String,
    pub source: String,
    pub generation: String,
    pub seq: String,
    pub observed_at: String,
    pub entities: Vec<FeedEntity>,
    pub leaves: Vec<FeedLeaf>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FeedDelta {
    pub seq: String,
    pub observed_at: String,
    pub ops: Vec<FeedOp>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct FeedBeat {
    pub seq: String,
    pub observed_at: String,
}

fn sanitize_summary(raw: &str) -> String {
    raw.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(MAX_SUMMARY_CHARS)
        .collect::<String>()
        .trim()
        .to_owned()
}

fn str_of(v: &Value) -> Option<&str> {
    v.as_str().filter(|s| !s.is_empty())
}

/// Normalize a git remote URL into `owner/repo` for `refs.forge`.
pub fn normalize_forge_slug(url: &str) -> Option<String> {
    let trimmed = url.trim().trim_end_matches('/').trim_end_matches(".git");
    if trimmed.is_empty() {
        return None;
    }
    let tail = if let Some(idx) = trimmed.find("://") {
        let after = &trimmed[idx + 3..];
        let slash = after.find('/')?;
        &after[slash + 1..]
    } else if let Some(idx) = trimmed.find(':') {
        &trimmed[idx + 1..]
    } else {
        return None;
    };
    let tail = tail.strip_prefix("git/").unwrap_or(tail);
    let parts: Vec<&str> = tail.split('/').filter(|s| !s.is_empty()).collect();
    if parts.len() >= 2 {
        Some(format!(
            "{}/{}",
            parts[parts.len() - 2],
            parts[parts.len() - 1]
        ))
    } else {
        None
    }
}

/// Projects an observer/legacy producer JSON snapshot into entities and `isr.feed/v1` leaves.
pub fn project_observer(
    snapshot: &Value,
    observed_at: &str,
    base_href: Option<&str>,
) -> (Vec<FeedEntity>, Vec<FeedLeaf>) {
    let mut entities = Vec::new();
    let mut leaves = Vec::new();
    let obs = str_of(&snapshot["generated_utc"]).unwrap_or(observed_at);

    // Collect ordered unique project IDs.
    let mut ids: Vec<String> = snapshot["order"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(str::to_owned))
        .collect();
    for map_key in ["projects", "git_health", "git_metrics"] {
        if let Some(obj) = snapshot[map_key].as_object() {
            for k in obj.keys() {
                if !ids.contains(k) {
                    ids.push(k.clone());
                }
            }
        }
    }

    // Index optional `project_catalog` entries for `say` / `aliases` / `repository` / `forge`.
    let mut catalog_by_id: BTreeMap<&str, &Value> = BTreeMap::new();
    if let Some(catalog) = snapshot["project_catalog"].as_array() {
        for entry in catalog {
            if let Some(cid) = str_of(&entry["id"]) {
                catalog_by_id.insert(cid, entry);
            }
        }
    }

    for id in &ids {
        let proj = &snapshot["projects"][id];
        let cat = catalog_by_id.get(id.as_str()).copied();
        let entity_key = format!("project:{id}");
        let name = str_of(&proj["name"])
            .or_else(|| cat.and_then(|c| str_of(&c["name"])))
            .unwrap_or(id)
            .to_owned();
        let mut aliases: Vec<String> = proj["aliases"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect();
        if let Some(cat_aliases) = cat.and_then(|c| c["aliases"].as_array()) {
            for a in cat_aliases.iter().filter_map(|v| v.as_str()) {
                if !aliases.iter().any(|x| x == a) {
                    aliases.push(a.to_owned());
                }
            }
        }
        let say = str_of(&proj["say"])
            .or_else(|| cat.and_then(|c| str_of(&c["say"])))
            .map(str::to_owned);
        let mut refs = BTreeMap::new();
        if let Some(p) = str_of(&proj["repository"])
            .or_else(|| str_of(&proj["path"]))
            .or_else(|| cat.and_then(|c| str_of(&c["repository"])))
        {
            refs.insert("path".into(), p.to_owned());
        }
        if let Some(origin) = str_of(&proj["origin_url"]).or_else(|| str_of(&proj["remote_url"]))
            && let Some(slug) = normalize_forge_slug(origin)
        {
            refs.insert("forge".into(), slug);
        }
        if let Some(slug) = str_of(&proj["forge"]).or_else(|| cat.and_then(|c| str_of(&c["forge"])))
        {
            refs.insert("forge".into(), slug.to_owned());
        }
        refs.insert("observed".into(), "true".into());
        entities.push(FeedEntity {
            kind: "project".into(),
            id: id.clone(),
            name,
            aliases,
            say,
            refs,
        });

        let detail_href = base_href.map(|b| format!("{b}/#/detail?project={id}"));

        // proj/<id>/work/progress
        let counts = &proj["counts"];
        if let (Some(done), Some(total)) = (counts["done"].as_u64(), counts["total"].as_u64()) {
            let blocked = counts["blocked"].as_u64().unwrap_or(0);
            let summary = if blocked > 0 {
                format!("{done} of {total} tasks done, {blocked} blocked")
            } else {
                format!("{done} of {total} tasks done")
            };
            leaves.push(FeedLeaf::known(
                Some(entity_key.clone()),
                "work/progress",
                Vec::new(),
                FeedKind::Progress,
                json!({ "done": done, "total": total }),
                FeedLevel::Info,
                obs,
                Some(60_000),
                Some(summary),
                detail_href.clone(),
                Vec::new(),
            ));
        } else {
            leaves.push(FeedLeaf::unknown_fact(
                Some(entity_key.clone()),
                "work/progress",
                FeedKind::Progress,
                FeedLevel::Info,
                obs,
                Some(60_000),
                Some("Task progress unknown".into()),
                detail_href.clone(),
            ));
        }

        // proj/<id>/work/in_progress
        if let Some(ip) = counts["in_progress"].as_u64() {
            leaves.push(FeedLeaf::known(
                Some(entity_key.clone()),
                "work/in_progress",
                Vec::new(),
                FeedKind::Count,
                json!(ip),
                FeedLevel::Info,
                obs,
                Some(60_000),
                Some(format!("{ip} tasks in progress")),
                detail_href.clone(),
                Vec::new(),
            ));
        } else {
            leaves.push(FeedLeaf::unknown_fact(
                Some(entity_key.clone()),
                "work/in_progress",
                FeedKind::Count,
                FeedLevel::Info,
                obs,
                Some(60_000),
                None,
                detail_href.clone(),
            ));
        }

        // proj/<id>/work/blocked
        if let Some(blk) = counts["blocked"].as_u64() {
            let level = if blk > 0 {
                FeedLevel::Warn
            } else {
                FeedLevel::Info
            };
            leaves.push(FeedLeaf::known(
                Some(entity_key.clone()),
                "work/blocked",
                Vec::new(),
                FeedKind::Count,
                json!(blk),
                level,
                obs,
                Some(60_000),
                Some(format!("{blk} blocked tasks")),
                detail_href.clone(),
                Vec::new(),
            ));
        } else {
            leaves.push(FeedLeaf::unknown_fact(
                Some(entity_key.clone()),
                "work/blocked",
                FeedKind::Count,
                FeedLevel::Info,
                obs,
                Some(60_000),
                None,
                detail_href.clone(),
            ));
        }

        // proj/<id>/work/agents
        if let Some(agents_arr) = proj["agents"].as_array() {
            let mut by_model: BTreeMap<String, u64> = BTreeMap::new();
            for agent in agents_arr {
                let model = str_of(&agent["model"]).unwrap_or("unknown").to_owned();
                *by_model.entry(model).or_insert(0) += 1;
            }
            let n = agents_arr.len() as u64;
            leaves.push(FeedLeaf::known(
                Some(entity_key.clone()),
                "work/agents",
                Vec::new(),
                FeedKind::State,
                json!({ "n": n, "by_model": by_model }),
                FeedLevel::Info,
                obs,
                Some(60_000),
                Some(format!("{n} active agents")),
                detail_href.clone(),
                Vec::new(),
            ));
        }

        // proj/<id>/observed/pr
        let pr = &proj["pr"];
        if let Some(num) = pr["number"].as_u64() {
            let pr_state = str_of(&pr["state"]).unwrap_or("unknown");
            let ci = str_of(&pr["ci"]).unwrap_or("unknown");
            let level = if ci == "failure" || ci == "failing" {
                FeedLevel::Warn
            } else {
                FeedLevel::Info
            };
            leaves.push(FeedLeaf::known(
                Some(entity_key.clone()),
                "observed/pr",
                Vec::new(),
                FeedKind::Ref,
                json!({ "number": num, "state": pr_state, "ci": ci }),
                level,
                obs,
                Some(60_000),
                Some(format!("PR #{num} is {pr_state}, CI {ci}")),
                str_of(&pr["url"])
                    .map(str::to_owned)
                    .or_else(|| detail_href.clone()),
                Vec::new(),
            ));
        }

        // proj/<id>/observed/git
        let git_health = &snapshot["git_health"][id];
        let git_metrics = &snapshot["git_metrics"][id];
        if git_health.is_object() || git_metrics.is_object() {
            let actionable = git_health["actionable"].as_bool().unwrap_or(false);
            let level = if actionable {
                FeedLevel::Warn
            } else {
                FeedLevel::Info
            };
            let val = json!({
                "actionable": actionable,
                "branches": git_metrics["branches_compared"],
                "merged": git_metrics["merged"],
                "ahead": git_metrics["ahead"],
                "diverged": git_metrics["diverged"],
                "old30d": git_metrics["old30d"],
                "checkouts": git_metrics["checkouts"],
                "dirty": git_metrics["dirty"],
                "unknown": git_metrics["unknown"],
                "int24h": git_metrics["integrated_24h"],
                "tip_age_s": git_metrics["tip_age_s"],
                "partial": git_metrics["partial"],
            });
            leaves.push(FeedLeaf::known(
                Some(entity_key.clone()),
                "observed/git",
                Vec::new(),
                FeedKind::State,
                val,
                level,
                obs,
                Some(60_000),
                Some(if actionable {
                    "Git checkout health needs attention".into()
                } else {
                    "Git checkout health normal".into()
                }),
                detail_href.clone(),
                Vec::new(),
            ));
        }

        // proj/<id>/observed/quality (from admiralty-observe/src/jankurai.rs)
        let quality = &snapshot["jankurai"]["projects"][id];
        if quality.is_object() {
            let status = str_of(&quality["status"]).unwrap_or("unknown");
            if status == "observed" && quality["score"].is_number() {
                let score = quality["score"].as_f64().unwrap_or(0.0);
                let min_score = quality["minimum_score"].as_f64();
                let below = min_score.is_some_and(|m| score < m);
                let level = if below || quality["hard_findings"].as_u64().unwrap_or(0) > 0 {
                    FeedLevel::Warn
                } else {
                    FeedLevel::Info
                };
                let val = json!({
                    "status": status,
                    "score": quality["score"],
                    "decision": quality["decision"],
                    "minimum": quality["minimum_score"],
                    "caps": quality["caps_applied"],
                    "weakest_dimension": quality["weakest_dimension"],
                    "findings_by_severity": quality["findings"],
                    "generated_at": quality["generated_at"],
                });
                leaves.push(FeedLeaf::known(
                    Some(entity_key.clone()),
                    "observed/quality",
                    Vec::new(),
                    FeedKind::State,
                    val,
                    level,
                    obs,
                    Some(60_000),
                    Some(format!(
                        "Observed quality score {:.0} ({})",
                        score,
                        str_of(&quality["decision"]).unwrap_or("observed")
                    )),
                    detail_href.clone(),
                    Vec::new(),
                ));
            } else {
                leaves.push(FeedLeaf::unknown_fact(
                    Some(entity_key.clone()),
                    "observed/quality",
                    FeedKind::State,
                    FeedLevel::Info,
                    obs,
                    Some(60_000),
                    Some(format!("Observed quality {status}")),
                    detail_href.clone(),
                ));
            }
        }
    }

    // fleet/hosts/<host>
    if let Some(hosts) = snapshot["hosts"].as_object() {
        for (host_id, host_val) in hosts {
            let reachable = host_val["reachable"].as_bool().unwrap_or(true);
            let severity = str_of(&host_val["severity"]).unwrap_or("green");
            let level = if !reachable {
                FeedLevel::Page
            } else if matches!(severity, "amber" | "red" | "warn" | "critical") {
                FeedLevel::Warn
            } else {
                FeedLevel::Info
            };
            leaves.push(FeedLeaf::known(
                None,
                format!("fleet/hosts/{host_id}"),
                vec![format!("host:{host_id}")],
                FeedKind::State,
                json!({
                    "reachable": reachable,
                    "load_pct": host_val["load_pct"],
                    "mem_avail_pct": host_val["mem_avail_pct"],
                    "root_pct": host_val["root_pct"],
                    "full_in_h": host_val["full_in_h"],
                    "gpu_pct": host_val["gpu_pct"],
                }),
                level,
                obs,
                Some(60_000),
                Some(if !reachable {
                    format!("Host {host_id} is unreachable")
                } else {
                    format!("Host {host_id} status {severity}")
                }),
                None,
                Vec::new(),
            ));
        }
    }

    // fleet/usage
    let usage = &snapshot["usage"];
    if usage.is_object() {
        leaves.push(FeedLeaf::known(
            None,
            "fleet/usage",
            Vec::new(),
            FeedKind::State,
            json!({
                "tok_15m": usage["tok_15m"],
                "tok_60m": usage["tok_60m"],
                "lower_bound": usage["lower_bound"],
                "quota_pct": usage["quota_pct"],
                "burn_pct_h": usage["burn_pct_h"],
                "cost_index": usage["cost_index"],
            }),
            FeedLevel::Info,
            obs,
            Some(60_000),
            None,
            None,
            Vec::new(),
        ));
    }

    // admiralty/_meta
    let cycle_ms = snapshot["collector"]["duration_ms"].clone();
    let stale = snapshot["stale"].as_bool().unwrap_or(false);
    leaves.push(FeedLeaf::known(
        None,
        "admiralty/_meta",
        Vec::new(),
        FeedKind::State,
        json!({
            "generated_utc": str_of(&snapshot["generated_utc"]),
            "stale": stale,
            "cycle_ms": cycle_ms,
        }),
        if stale {
            FeedLevel::Warn
        } else {
            FeedLevel::Info
        },
        obs,
        Some(60_000),
        Some(if stale {
            "Observer snapshot is stale".into()
        } else {
            "Admiralty observer active".into()
        }),
        None,
        Vec::new(),
    ));

    (entities, leaves)
}

/// Projects native harness state into `isr.feed/v1` entities and leaves.
pub fn project_harness(
    summary: &HarnessSummaryResponse,
    orders: &[HarnessOrderRecord],
    agents: &HarnessAgentsResponse,
    projects: &[HarnessProjectEntry],
    observed_at: &str,
    base_href: Option<&str>,
) -> (Vec<FeedEntity>, Vec<FeedLeaf>) {
    let mut entities = Vec::new();
    let mut leaves = Vec::new();

    for proj in projects {
        let mut refs = BTreeMap::new();
        refs.insert("path".into(), proj.repo_path.clone());
        refs.insert("harness".into(), "true".into());
        entities.push(FeedEntity {
            kind: "project".into(),
            id: proj.project_id.as_str().to_owned(),
            name: proj.project_id.as_str().to_owned(),
            aliases: Vec::new(),
            say: None,
            refs,
        });

        let entity_key = format!("project:{}", proj.project_id.as_str());
        leaves.push(FeedLeaf::known(
            Some(entity_key),
            "work/lanes",
            Vec::new(),
            FeedKind::Count,
            json!({
                "active": proj.active_lanes,
                "max_active_lanes": proj.max_active_lanes
            }),
            FeedLevel::Info,
            observed_at,
            None,
            Some(format!(
                "{} of {} active lanes",
                proj.active_lanes, proj.max_active_lanes
            )),
            base_href.map(|b| format!("{b}/#/worktrees?project={}", proj.project_id.as_str())),
            Vec::new(),
        ));
    }

    for order in orders {
        let Some(first_target) = order.spec.targets.first() else {
            continue;
        };
        let pid = first_target.project_id.as_str();
        let entity_key = format!("project:{pid}");
        let level = match order.state {
            HarnessOrderState::Blocked | HarnessOrderState::Failed => FeedLevel::Warn,
            HarnessOrderState::PlanReview => FeedLevel::Warn,
            _ => FeedLevel::Info,
        };
        let order_href = base_href.map(|b| format!("{b}/#/order?id={}", order.order_id));
        let actions = actions_for_order(order);
        let summary_line = match order.state {
            HarnessOrderState::PlanReview => {
                format!(
                    "Plan ready for review on {}: {}",
                    order.order_id, order.spec.title
                )
            }
            HarnessOrderState::Blocked => format!(
                "Order {} blocked: {}",
                order.order_id,
                order.blocked_reason.as_deref().unwrap_or("needs attention")
            ),
            _ => format!(
                "Order {} is {}: {}",
                order.order_id,
                order.state.as_str(),
                order.spec.title
            ),
        };
        leaves.push(FeedLeaf::known(
            Some(entity_key),
            format!("work/orders/{}", order.order_id),
            vec![format!("order:{}", order.order_id)],
            FeedKind::State,
            json!({
                "state": order.state.as_str(),
                "title": order.spec.title,
                "revision": order.revision.get().to_string(),
                "active_plan_revision": order.active_plan_revision,
                "blocked_reason": order.blocked_reason,
                "updated_utc": order.updated_utc,
            }),
            level,
            &order.updated_utc,
            None,
            Some(summary_line),
            order_href,
            actions,
        ));
    }

    // fleet/harness/host
    let host = &summary.host;
    leaves.push(FeedLeaf::known(
        None,
        "fleet/harness/host",
        Vec::new(),
        FeedKind::State,
        json!({
            "healthy": host.healthy,
            "active_workers": host.active_workers,
            "max_workers": host.max_workers,
            "degraded_reasons": host.degraded_reasons,
            "active_runs": agents.active_runs.len(),
        }),
        if host.healthy {
            FeedLevel::Info
        } else {
            FeedLevel::Page
        },
        observed_at,
        None,
        Some(if host.healthy {
            format!(
                "Harness host healthy, {} of {} workers active",
                host.active_workers, host.max_workers
            )
        } else {
            format!(
                "Harness host degraded: {}",
                host.degraded_reasons.join(", ")
            )
        }),
        None,
        Vec::new(),
    ));

    // fleet/pools/<pool_id>
    for pool in &summary.pools {
        let exhausted = pool.exhausted_until_utc.is_some();
        leaves.push(FeedLeaf::known(
            None,
            format!("fleet/pools/{}", pool.pool_id),
            Vec::new(),
            FeedKind::State,
            json!({
                "active": pool.active,
                "max_concurrent": pool.max_concurrent,
                "exhausted_until_utc": pool.exhausted_until_utc,
                "last_reason": pool.last_reason,
            }),
            if exhausted {
                FeedLevel::Page
            } else {
                FeedLevel::Info
            },
            pool.updated_utc.as_deref().unwrap_or(observed_at),
            None,
            Some(if exhausted {
                format!("Pool {} exhausted", pool.pool_id)
            } else {
                format!(
                    "Pool {}: {} of {} active",
                    pool.pool_id, pool.active, pool.max_concurrent
                )
            }),
            None,
            Vec::new(),
        ));
    }

    // attn/admiralty/<attention_id>
    let order_by_id: BTreeMap<&str, &HarnessOrderRecord> =
        orders.iter().map(|o| (o.order_id.as_str(), o)).collect();
    for item in &summary.attention {
        let mut about = Vec::new();
        if let Some(pid) = &item.project_id {
            about.push(format!("project:{}", pid.as_str()));
        }
        if let Some(oid) = &item.order_id {
            about.push(format!("order:{oid}"));
        }
        let level = match item.kind {
            HarnessAttentionKind::PoolOutage | HarnessAttentionKind::HostGuard => FeedLevel::Page,
            HarnessAttentionKind::PlanReview
            | HarnessAttentionKind::BlockingQuestion
            | HarnessAttentionKind::TaskEscalation
            | HarnessAttentionKind::DeliveryApproval => FeedLevel::Warn,
            HarnessAttentionKind::OverlapWarning => FeedLevel::Info,
        };
        let item_digest = attention_item_digest(item);
        let order_ref = item
            .order_id
            .as_deref()
            .and_then(|oid| order_by_id.get(oid).copied());
        let actions = actions_for_attention(item, order_ref, &item_digest);
        leaves.push(FeedLeaf::known(
            None,
            format!("attn/admiralty/{}", item.attention_id),
            about,
            FeedKind::State,
            json!({
                "kind": item.kind,
                "title": item.title,
                "detail": item.detail,
                "order_id": item.order_id,
                "task_id": item.task_id,
                "project_id": item.project_id,
                "created_utc": item.created_utc,
                "digest": item_digest,
            }),
            level,
            &item.created_utc,
            None,
            Some(format!("{}: {}", item.title, item.detail)),
            item.order_id
                .as_deref()
                .and_then(|oid| base_href.map(|b| format!("{b}/#/order?id={oid}"))),
            actions,
        ));
    }

    (entities, leaves)
}

/// Deterministic SHA-256 digest of a `HarnessAttentionItem` for "approve only what you heard".
///
/// Hashes immutable identity and actionable state while excluding volatile presentation
/// timestamps (`created_utc`) so unchanged overlap/host-guard attention digests do not
/// spuriously expire across clock ticks.
pub fn attention_item_digest(item: &HarnessAttentionItem) -> String {
    content_digest(&json!({
        "attention_id": item.attention_id,
        "kind": item.kind,
        "order_id": item.order_id,
        "task_id": item.task_id,
        "project_id": item.project_id,
        "title": item.title,
        "detail": item.detail,
        "actions": item.actions,
    }))
    .unwrap_or_else(|_| format!("sha256:{}", item.attention_id))
}

/// Deterministic SHA-256 digest of a `HarnessOrderRecord` for CAS / "approve only what you heard".
pub fn order_digest(order: &HarnessOrderRecord) -> String {
    content_digest(&json!({
        "order_id": order.order_id,
        "state": order.state.as_str(),
        "revision": order.revision.get(),
        "active_plan_revision": order.active_plan_revision,
    }))
    .unwrap_or_else(|_| format!("sha256:{}:r{}", order.order_id, order.revision.get()))
}

fn actions_for_order(order: &HarnessOrderRecord) -> Vec<FeedAction> {
    let digest = order_digest(order);
    let rev = order.revision.get().to_string();
    match order.state {
        HarnessOrderState::PlanReview => vec![
            FeedAction {
                id: "approve".into(),
                label: "Approve plan".into(),
                tool: "admiralty.order_approve".into(),
                args: BTreeMap::from([
                    ("order_id".into(), json!(order.order_id)),
                    (
                        "plan_revision".into(),
                        json!(order.active_plan_revision.max(1)),
                    ),
                    ("expected_revision".into(), json!(rev)),
                ]),
                effect: FeedEffect::WriteIrreversible,
                digest: digest.clone(),
            },
            FeedAction {
                id: "reject".into(),
                label: "Reject plan".into(),
                tool: "admiralty.order_reject".into(),
                args: BTreeMap::from([
                    ("order_id".into(), json!(order.order_id)),
                    ("expected_revision".into(), json!(rev)),
                ]),
                effect: FeedEffect::WriteIrreversible,
                digest,
            },
        ],
        HarnessOrderState::Blocked | HarnessOrderState::Paused => vec![
            FeedAction {
                id: "resume".into(),
                label: "Resume order".into(),
                tool: "admiralty.order_resume".into(),
                args: BTreeMap::from([
                    ("order_id".into(), json!(order.order_id)),
                    ("expected_revision".into(), json!(rev)),
                ]),
                effect: FeedEffect::WriteReversible,
                digest: digest.clone(),
            },
            FeedAction {
                id: "cancel".into(),
                label: "Cancel order".into(),
                tool: "admiralty.order_cancel".into(),
                args: BTreeMap::from([
                    ("order_id".into(), json!(order.order_id)),
                    ("expected_revision".into(), json!(rev)),
                ]),
                effect: FeedEffect::WriteIrreversible,
                digest,
            },
        ],
        HarnessOrderState::Delivering => vec![FeedAction {
            id: "land".into(),
            label: "Land delivery".into(),
            tool: "admiralty.order_land".into(),
            args: BTreeMap::from([
                ("order_id".into(), json!(order.order_id)),
                ("expected_revision".into(), json!(rev)),
            ]),
            effect: FeedEffect::WriteIrreversible,
            digest,
        }],
        _ => Vec::new(),
    }
}

fn actions_for_attention(
    item: &HarnessAttentionItem,
    order: Option<&HarnessOrderRecord>,
    digest: &str,
) -> Vec<FeedAction> {
    let mut out = Vec::new();
    let rev = order.map(|o| o.revision.get().to_string());
    let plan_rev = order.map(|o| o.active_plan_revision.max(1)).unwrap_or(1);

    for action in &item.actions {
        let mut args = BTreeMap::new();
        if let Some(oid) = &item.order_id {
            args.insert("order_id".into(), json!(oid));
        }
        if let Some(r) = &rev {
            args.insert("expected_revision".into(), json!(r));
        }
        let mapped = match action.as_str() {
            "approve" | "approve_plan" => {
                args.insert("plan_revision".into(), json!(plan_rev));
                Some((
                    "Approve plan",
                    "admiralty.order_approve",
                    FeedEffect::WriteIrreversible,
                ))
            }
            "reject" | "reject_plan" => Some((
                "Reject plan",
                "admiralty.order_reject",
                FeedEffect::WriteIrreversible,
            )),
            "resume" | "unblock" => Some((
                "Resume order",
                "admiralty.order_resume",
                FeedEffect::WriteReversible,
            )),
            "cancel" => Some((
                "Cancel order",
                "admiralty.order_cancel",
                FeedEffect::WriteIrreversible,
            )),
            "land" => Some((
                "Land delivery",
                "admiralty.order_land",
                FeedEffect::WriteIrreversible,
            )),
            "retry" | "retry_task" => {
                if let Some(tid) = &item.task_id {
                    args.insert("task_id".into(), json!(tid.as_str()));
                }
                Some((
                    "Retry task",
                    "admiralty.task_retry",
                    FeedEffect::WriteIrreversible,
                ))
            }
            _ => None,
        };
        if let Some((label, tool, effect)) = mapped {
            out.push(FeedAction {
                id: action.clone(),
                label: label.into(),
                tool: tool.into(),
                args,
                effect,
                digest: digest.to_owned(),
            });
        }
    }
    out
}

/// Unions observer and harness project entities so half-enrolled projects remain visible.
pub fn merge_entities(observer: Vec<FeedEntity>, harness: Vec<FeedEntity>) -> Vec<FeedEntity> {
    let mut by_id: BTreeMap<String, FeedEntity> = BTreeMap::new();
    for ent in observer {
        by_id.insert(ent.id.clone(), ent);
    }
    for ent in harness {
        if let Some(existing) = by_id.get_mut(&ent.id) {
            for (k, v) in ent.refs {
                existing.refs.entry(k).or_insert(v);
            }
            if existing.say.is_none() {
                existing.say = ent.say;
            }
            for alias in ent.aliases {
                if !existing.aliases.contains(&alias) {
                    existing.aliases.push(alias);
                }
            }
        } else {
            by_id.insert(ent.id.clone(), ent);
        }
    }
    by_id.into_values().collect()
}

/// Computes minimal `FeedOp`s between two leaf maps, ignoring `observed_at` timestamps
/// so an unchanged fleet produces zero deltas (heartbeats only).
pub fn diff_leaves(
    prev: &BTreeMap<String, FeedLeaf>,
    next: &BTreeMap<String, FeedLeaf>,
) -> Vec<FeedOp> {
    let mut ops = Vec::new();
    for (key, leaf) in next {
        let changed = prev
            .get(key)
            .is_none_or(|old| old.comparable() != leaf.comparable());
        if changed {
            ops.push(FeedOp::Put {
                leaf: Box::new(leaf.clone()),
            });
        }
    }
    for (key, old_leaf) in prev {
        if !next.contains_key(key) {
            ops.push(FeedOp::Del {
                entity: old_leaf.entity.clone(),
                path: old_leaf.path.clone(),
            });
        }
    }
    ops
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn observer_projection_is_deterministic_and_honors_unknown_is_not_zero() {
        let snapshot = json!({
            "generated_utc": "2026-12-13T01:00:00Z",
            "order": ["widgets", "mystery"],
            "projects": {
                "widgets": {
                    "name": "Widgets",
                    "say": "widgets",
                    "aliases": ["dee widgets"],
                    "repository": "/srv/projects/widgets",
                    "origin_url": "https://git.jeryu.ai/git/dee/widgets.git",
                    "counts": { "done": 61, "total": 65, "in_progress": 2, "blocked": 1 },
                    "pr": { "number": 1, "state": "open", "ci": "failure" }
                },
                "mystery": {
                    "name": "Mystery",
                    "repository": "/srv/projects/mystery",
                    "counts": {}
                }
            },
            "jankurai": {
                "projects": {
                    "widgets": { "status": "observed", "score": 91, "decision": "pass", "minimum_score": 85, "hard_findings": 0 },
                    "mystery": { "status": "missing" }
                }
            },
            "hosts": {
                "xbabe2": { "reachable": true, "severity": "green", "load_pct": 42.5 }
            },
            "collector": { "duration_ms": 420 }
        });

        let (entities, leaves) = project_observer(&snapshot, "2026-12-13T01:00:01Z", None);
        assert_eq!(entities.len(), 2);
        assert_eq!(
            entities[0].refs.get("forge").map(String::as_str),
            Some("dee/widgets")
        );
        for leaf in &leaves {
            leaf.validate()
                .expect("every projected leaf must satisfy isr.feed/v1");
        }
        let mystery_prog = leaves
            .iter()
            .find(|l| l.entity.as_deref() == Some("project:mystery") && l.path == "work/progress")
            .expect("mystery progress leaf");
        assert!(mystery_prog.unknown);
        assert!(mystery_prog.value.is_null());

        // Byte-identical projection & zero delta on unchanged snapshot.
        let (_, leaves2) = project_observer(&snapshot, "2026-12-13T01:00:05Z", None);
        let map1: BTreeMap<String, FeedLeaf> =
            leaves.into_iter().map(|l| (l.map_key(), l)).collect();
        let map2: BTreeMap<String, FeedLeaf> =
            leaves2.into_iter().map(|l| (l.map_key(), l)).collect();
        assert!(diff_leaves(&map1, &map2).is_empty());
    }

    #[test]
    fn attention_item_digest_ignores_clock_ticks_and_detects_state_changes() {
        let base = HarnessAttentionItem {
            attention_id: "overlap:alpha:wo-1:wo-2".into(),
            kind: HarnessAttentionKind::OverlapWarning,
            order_id: Some("wo-2".into()),
            task_id: None,
            project_id: Some(crate::ProjectId::new("alpha").expect("pid")),
            title: "Cross-Captain path overlap on 'alpha' (serialize)".into(),
            detail: "Orders 'wo-1' and 'wo-2' overlap on src/shared.rs".into(),
            created_utc: "2026-12-13T01:00:00Z".into(),
            actions: vec!["pause".into(), "resume".into()],
        };
        let mut later_tick = base.clone();
        later_tick.created_utc = "2026-12-13T01:05:00Z".into();
        assert_eq!(
            attention_item_digest(&base),
            attention_item_digest(&later_tick),
            "unchanged overlap attention must retain the same digest across clock ticks"
        );

        let mut changed_paths = base.clone();
        changed_paths.detail =
            "Orders 'wo-1' and 'wo-2' overlap on src/shared.rs, src/other.rs".into();
        assert_ne!(
            attention_item_digest(&base),
            attention_item_digest(&changed_paths),
            "genuine state change must invalidate attention digest"
        );
    }
}
