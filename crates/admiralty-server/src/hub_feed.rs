//! Authenticated `/hub/v1/snapshot` and `/hub/v1/events` (`isr.feed/v1`) state feed.
//!
//! Mounted whenever `admiraltyd` runs — even when the autonomous harness is disabled —
//! projecting observer snapshots (`config.legacy`) and optional harness state (`Admiral`)
//! into compact, validated `isr.feed/v1` leaves with a 4,096-delta ring buffer and
//! bounded 4-stream SSE admission.

use crate::{ApiError, AppState, ServerConfig, authorized, error};
use admiralty_core::hub_feed::{
    FeedBeat, FeedDelta, FeedEntity, FeedKind, FeedLeaf, FeedLevel, FeedSnapshot, HUB_FEED_SCHEMA,
    HUB_FEED_SOURCE, MAX_DELTA_OPS, MAX_SNAPSHOT_LEAVES, diff_leaves, merge_entities,
    normalize_forge_slug, project_harness, project_observer,
};
use admiralty_harness::Admiral;
use admiralty_store::Store;
use axum::{
    Json,
    extract::{Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{
        IntoResponse, Response, Sse,
        sse::{Event, KeepAlive},
    },
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, VecDeque},
    convert::Infallible,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::sync::{OnceCell, watch};

/// Dedicated concurrent SSE admission cap for Hub consumers (independent from dashboard views).
pub const MAX_HUB_STREAMS: usize = 4;
/// Bounded in-memory delta ring buffer size for `after=<gen>:<seq>` replay.
pub const MAX_DELTA_RING: usize = 4096;
/// Heartbeat cadence (strictly <= 5 s per `isr.feed/v1` contract).
pub const HUB_BEAT_INTERVAL: Duration = Duration::from_secs(4);
/// Observer file poll interval when no store mutation woke the projector.
const HUB_POLL_INTERVAL: Duration = Duration::from_secs(2);

static GEN_COUNTER: AtomicU64 = AtomicU64::new(1);

fn fresh_generation() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = GEN_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("adm-{}-{nanos:x}-{seq}", std::process::id())
}

fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

#[derive(Clone)]
struct HubState {
    seq: u64,
    observed_at: String,
    entities: Vec<FeedEntity>,
    leaves: BTreeMap<String, FeedLeaf>,
    ring: VecDeque<(u64, FeedDelta)>,
}

impl HubState {
    fn new() -> Self {
        Self {
            seq: 0,
            observed_at: now_rfc3339(),
            entities: Vec::new(),
            leaves: BTreeMap::new(),
            ring: VecDeque::new(),
        }
    }
}

pub(crate) struct HubFeed {
    generation: String,
    state: Mutex<HubState>,
    seq_tx: watch::Sender<u64>,
    initialized: watch::Sender<bool>,
    started: OnceCell<tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>>,
}

impl HubFeed {
    pub(crate) fn new() -> Arc<Self> {
        let (seq_tx, _) = watch::channel(0_u64);
        let (initialized, _) = watch::channel(false);
        Arc::new(Self {
            generation: fresh_generation(),
            state: Mutex::new(HubState::new()),
            seq_tx,
            initialized,
            started: OnceCell::new(),
        })
    }

    pub(crate) fn generation(&self) -> &str {
        &self.generation
    }

    async fn ensure_started(
        self: &Arc<Self>,
        store: Store,
        config: ServerConfig,
        harness: Option<Arc<Admiral>>,
        shutdown: watch::Receiver<bool>,
    ) {
        let mut initialized = self.initialized.subscribe();
        self.started
            .get_or_init(|| async {
                let weak = Arc::downgrade(self);
                let ready = self.initialized.clone();
                let task = tokio::spawn(async move {
                    if !*shutdown.borrow()
                        && let Some(feed) = weak.upgrade()
                    {
                        refresh_once(&feed, &store, &config, harness.as_ref()).await;
                    }
                    ready.send_replace(true);
                    run_loop(weak, store, config, harness, shutdown).await;
                });
                tokio::sync::Mutex::new(Some(task))
            })
            .await;
        while !*initialized.borrow_and_update() {
            if initialized.changed().await.is_err() {
                break;
            }
        }
    }

    pub(crate) async fn shutdown(&self) -> Result<(), tokio::task::JoinError> {
        if let Some(started) = self.started.get()
            && let Some(task) = started.lock().await.take()
        {
            task.await?;
        }
        Ok(())
    }

    fn current_snapshot(&self) -> FeedSnapshot {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let leaves: Vec<FeedLeaf> = guard
            .leaves
            .values()
            .take(MAX_SNAPSHOT_LEAVES)
            .cloned()
            .collect();
        FeedSnapshot {
            schema: HUB_FEED_SCHEMA.to_owned(),
            source: HUB_FEED_SOURCE.to_owned(),
            generation: self.generation.clone(),
            seq: guard.seq.to_string(),
            observed_at: guard.observed_at.clone(),
            entities: guard.entities.clone(),
            leaves,
        }
    }

    fn current_seq_and_time(&self) -> (u64, String) {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        (guard.seq, guard.observed_at.clone())
    }

    /// Returns either deltas strictly after `after_seq`, or `None` if `after_seq`
    /// is outside the ring buffer window and requires a `resnapshot`.
    fn deltas_since(&self, after_seq: u64) -> Option<Vec<(u64, FeedDelta)>> {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if after_seq == guard.seq {
            return Some(Vec::new());
        }
        if after_seq > guard.seq {
            return None;
        }
        let oldest = guard.ring.front().map(|(s, _)| *s)?;
        // If the client's last seen seq is older than `oldest - 1`, deltas were evicted.
        if after_seq + 1 < oldest {
            return None;
        }
        let missed = guard
            .ring
            .iter()
            .filter(|(s, _)| *s > after_seq)
            .cloned()
            .collect();
        Some(missed)
    }

    fn apply_projection(
        &self,
        entities: Vec<FeedEntity>,
        leaves: Vec<FeedLeaf>,
        observed_at: String,
    ) {
        let mut next_map = BTreeMap::new();
        for leaf in leaves {
            if leaf.validate().is_ok() {
                next_map.insert(leaf.map_key(), leaf);
            }
        }

        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let ops = diff_leaves(&guard.leaves, &next_map);
        let entities_changed = guard.entities != entities;
        if ops.is_empty() && !entities_changed {
            // Unchanged state: never emit a spurious delta, only update baseline on first init.
            if guard.seq == 0 && guard.leaves.is_empty() && next_map.is_empty() {
                guard.observed_at = observed_at;
            }
            return;
        }

        let is_initial = guard.seq == 0 && guard.leaves.is_empty() && guard.entities.is_empty();
        guard.entities = entities;
        guard.leaves = next_map;
        guard.observed_at = observed_at.clone();

        if is_initial {
            // Initial cut establishes baseline seq = 0 without filling the delta ring.
            let _ = self.seq_tx.send(0);
            return;
        }

        if ops.is_empty() {
            // Entities changed with identical leaves: emit an empty-ops delta or refresh meta.
            guard.seq = guard.seq.saturating_add(1);
            let seq = guard.seq;
            let delta = FeedDelta {
                seq: seq.to_string(),
                observed_at,
                ops: Vec::new(),
            };
            push_ring(&mut guard.ring, seq, delta);
            let _ = self.seq_tx.send(seq);
            return;
        }

        for chunk in ops.chunks(MAX_DELTA_OPS) {
            guard.seq = guard.seq.saturating_add(1);
            let seq = guard.seq;
            let delta = FeedDelta {
                seq: seq.to_string(),
                observed_at: observed_at.clone(),
                ops: chunk.to_vec(),
            };
            push_ring(&mut guard.ring, seq, delta);
        }
        let latest = guard.seq;
        let _ = self.seq_tx.send(latest);
    }
}

fn push_ring(ring: &mut VecDeque<(u64, FeedDelta)>, seq: u64, delta: FeedDelta) {
    if ring.len() >= MAX_DELTA_RING {
        ring.pop_front();
    }
    ring.push_back((seq, delta));
}

async fn run_loop(
    weak: Weak<HubFeed>,
    store: Store,
    config: ServerConfig,
    harness: Option<Arc<Admiral>>,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut changes = store.subscribe_changes();
    loop {
        if *shutdown.borrow() {
            break;
        }
        tokio::select! {
            biased;
            _ = shutdown.changed() => break,
            res = changes.changed() => {
                if res.is_err() {
                    tokio::time::sleep(HUB_POLL_INTERVAL).await;
                }
            }
            _ = tokio::time::sleep(HUB_POLL_INTERVAL) => {}
        }
        if *shutdown.borrow() {
            break;
        }
        let Some(feed) = weak.upgrade() else { break };
        refresh_once(&feed, &store, &config, harness.as_ref()).await;
    }
}

async fn refresh_once(
    feed: &HubFeed,
    store: &Store,
    config: &ServerConfig,
    harness: Option<&Arc<Admiral>>,
) {
    let observed_at = now_rfc3339();
    let cfg = config.clone();
    let store_clone = store.clone();
    let harness_clone = harness.cloned();
    let obs = observed_at.clone();

    let projected = tokio::task::spawn_blocking(move || {
        build_projection(&store_clone, &cfg, harness_clone.as_deref(), &obs)
    })
    .await;

    if let Ok((entities, leaves)) = projected {
        feed.apply_projection(entities, leaves, observed_at);
    }
}

fn build_projection(
    store: &Store,
    config: &ServerConfig,
    harness: Option<&Admiral>,
    observed_at: &str,
) -> (Vec<FeedEntity>, Vec<FeedLeaf>) {
    let mut obs_entities = Vec::new();
    let mut obs_leaves = Vec::new();

    if let Some(legacy) = &config.legacy {
        if let Ok(raw) = read_bounded_json(&legacy.status_file, crate::legacy::MAX_STATUS_BYTES) {
            let (e, l) = project_observer(&raw, observed_at, None);
            obs_entities = e;
            obs_leaves = l;
        } else {
            obs_leaves.push(FeedLeaf::known(
                None,
                "admiralty/_meta",
                Vec::new(),
                FeedKind::State,
                json!({
                    "generated_utc": Value::Null,
                    "stale": true,
                    "harness_enabled": harness.is_some(),
                }),
                FeedLevel::Warn,
                observed_at,
                Some(60_000),
                Some("Observer snapshot file unavailable".into()),
                None,
                Vec::new(),
            ));
        }
    } else {
        let task_count = store
            .snapshot()
            .map(|s| s.projection.tasks.len())
            .unwrap_or(0);
        obs_leaves.push(FeedLeaf::known(
            None,
            "admiralty/_meta",
            Vec::new(),
            FeedKind::State,
            json!({
                "generated_utc": observed_at,
                "stale": false,
                "harness_enabled": harness.is_some(),
                "store_tasks": task_count,
            }),
            FeedLevel::Info,
            observed_at,
            Some(60_000),
            Some("Admiralty hub feed active".into()),
            None,
            Vec::new(),
        ));
    }

    let mut harness_entities = Vec::new();
    let mut harness_leaves = Vec::new();
    if let Some(admiral) = harness
        && let (Ok(summary), Ok(orders), Ok(agents), Ok(projects)) = (
            admiral.summary(),
            admiral.query_orders(None, 256),
            admiral.agents_overview(),
            admiral.projects_list(),
        )
    {
        let (mut ents, leaves) =
            project_harness(&summary, &orders, &agents, &projects, observed_at, None);
        // Enrich harness entities with configured `say`, `aliases`, and `forge` metadata.
        for ent in &mut ents {
            if let Some(pcfg) = admiral
                .config()
                .projects
                .iter()
                .find(|p| p.id.as_str() == ent.id)
            {
                if ent.say.is_none() {
                    ent.say = pcfg.say.clone();
                }
                for a in &pcfg.aliases {
                    if !ent.aliases.contains(a) {
                        ent.aliases.push(a.clone());
                    }
                }
                if let Some(slug) = &pcfg.forge_slug {
                    ent.refs.entry("forge".into()).or_insert_with(|| {
                        normalize_forge_slug(slug).unwrap_or_else(|| slug.clone())
                    });
                }
            }
        }
        harness_entities = ents;
        harness_leaves = leaves;
    }

    let entities = merge_entities(obs_entities, harness_entities);
    let mut leaves = obs_leaves;
    leaves.extend(harness_leaves);
    (entities, leaves)
}

fn read_bounded_json(path: &std::path::Path, max_bytes: u64) -> Result<Value, String> {
    let meta = std::fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err("observer status path must be a regular non-symlink file".into());
    }
    if meta.len() > max_bytes {
        return Err("observer status exceeds size bound".into());
    }
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    serde_json::from_slice(&bytes).map_err(|e| e.to_string())
}

#[derive(Deserialize)]
pub(crate) struct HubEventsQuery {
    after: Option<String>,
}

fn parse_cursor(raw: &str) -> Option<(&str, u64)> {
    let (gen_part, seq_part) = raw.split_once(':')?;
    if gen_part.is_empty() {
        return None;
    }
    let seq = seq_part.parse::<u64>().ok()?;
    Some((gen_part, seq))
}

pub(crate) async fn snapshot(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    authorized(&state, &headers)?;
    let _permit = state
        .reads
        .try_acquire()
        .map_err(|_| error(StatusCode::TOO_MANY_REQUESTS, "hub read limit reached"))?;
    state
        .hub_feed
        .ensure_started(
            state.store.clone(),
            state.config.clone(),
            state.harness.clone(),
            state.shutdown.clone(),
        )
        .await;
    // Perform an on-demand refresh when harness is active so immediate read-after-write sees fresh state.
    refresh_once(
        &state.hub_feed,
        &state.store,
        &state.config,
        state.harness.as_ref(),
    )
    .await;
    let snap = state.hub_feed.current_snapshot();
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(snap)).into_response())
}

pub(crate) async fn events(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<HubEventsQuery>,
) -> Result<Response, ApiError> {
    authorized(&state, &headers)?;
    let permit = state
        .hub_streams
        .clone()
        .try_acquire_owned()
        .map_err(|_| error(StatusCode::TOO_MANY_REQUESTS, "hub stream limit reached"))?;
    state
        .hub_feed
        .ensure_started(
            state.store.clone(),
            state.config.clone(),
            state.harness.clone(),
            state.shutdown.clone(),
        )
        .await;

    let cursor_raw = query.after.or_else(|| {
        headers
            .get("last-event-id")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
    });

    let feed = Arc::clone(&state.hub_feed);
    let generation = feed.generation().to_owned();
    let mut backlog: VecDeque<Event> = VecDeque::new();
    let mut last_sent_seq = feed.current_seq_and_time().0;

    if let Some(raw) = cursor_raw.as_deref() {
        match parse_cursor(raw) {
            Some((client_gen, client_seq)) if client_gen == generation => {
                match feed.deltas_since(client_seq) {
                    Some(missed) => {
                        for (seq, delta) in missed {
                            if let Ok(data) = serde_json::to_string(&delta) {
                                backlog.push_back(
                                    Event::default()
                                        .id(format!("{generation}:{seq}"))
                                        .event("delta")
                                        .data(data),
                                );
                                last_sent_seq = seq;
                            }
                        }
                    }
                    None => {
                        backlog.push_back(
                            Event::default()
                                .id(format!("{generation}:{last_sent_seq}"))
                                .event("resnapshot")
                                .data(json!({"reason": "cursor_evicted_or_ahead"}).to_string()),
                        );
                    }
                }
            }
            _ => {
                backlog.push_back(
                    Event::default()
                        .id(format!("{generation}:{last_sent_seq}"))
                        .event("resnapshot")
                        .data(json!({"reason": "generation_mismatch"}).to_string()),
                );
            }
        }
    } else {
        let beat = FeedBeat {
            seq: last_sent_seq.to_string(),
            observed_at: now_rfc3339(),
        };
        if let Ok(data) = serde_json::to_string(&beat) {
            backlog.push_back(
                Event::default()
                    .id(format!("{generation}:{last_sent_seq}"))
                    .event("beat")
                    .data(data),
            );
        }
    }

    let seq_rx = feed.seq_tx.subscribe();
    let shutdown = state.shutdown.clone();

    let stream = futures_util::stream::unfold(
        (
            feed,
            generation,
            backlog,
            last_sent_seq,
            seq_rx,
            shutdown,
            permit,
        ),
        |(feed, generation, mut backlog, mut last_sent_seq, mut seq_rx, mut shutdown, permit)| async move {
            if let Some(ev) = backlog.pop_front() {
                return Some((
                    Ok::<Event, Infallible>(ev),
                    (
                        feed,
                        generation,
                        backlog,
                        last_sent_seq,
                        seq_rx,
                        shutdown,
                        permit,
                    ),
                ));
            }
            if *shutdown.borrow() {
                return None;
            }
            tokio::select! {
                biased;
                _ = shutdown.changed() => None,
                changed = seq_rx.changed() => {
                    if changed.is_err() {
                        return None;
                    }
                    match feed.deltas_since(last_sent_seq) {
                        Some(missed) if !missed.is_empty() => {
                            for (seq, delta) in missed {
                                if let Ok(data) = serde_json::to_string(&delta) {
                                    backlog.push_back(
                                        Event::default()
                                            .id(format!("{generation}:{seq}"))
                                            .event("delta")
                                            .data(data),
                                    );
                                    last_sent_seq = seq;
                                }
                            }
                        }
                        None => {
                            last_sent_seq = feed.current_seq_and_time().0;
                            backlog.push_back(
                                Event::default()
                                    .id(format!("{generation}:{last_sent_seq}"))
                                    .event("resnapshot")
                                    .data(json!({"reason": "stream_lagged"}).to_string()),
                            );
                        }
                        _ => {}
                    }
                    let ev = backlog.pop_front().unwrap_or_else(|| {
                        let beat = FeedBeat {
                            seq: last_sent_seq.to_string(),
                            observed_at: now_rfc3339(),
                        };
                        Event::default()
                            .id(format!("{generation}:{last_sent_seq}"))
                            .event("beat")
                            .data(serde_json::to_string(&beat).unwrap_or_else(|_| "{}".into()))
                    });
                    Some((
                        Ok::<Event, Infallible>(ev),
                        (feed, generation, backlog, last_sent_seq, seq_rx, shutdown, permit),
                    ))
                }
                _ = tokio::time::sleep(HUB_BEAT_INTERVAL) => {
                    let (cur_seq, _) = feed.current_seq_and_time();
                    last_sent_seq = last_sent_seq.max(cur_seq);
                    let beat = FeedBeat {
                        seq: last_sent_seq.to_string(),
                        observed_at: now_rfc3339(),
                    };
                    let ev = Event::default()
                        .id(format!("{generation}:{last_sent_seq}"))
                        .event("beat")
                        .data(serde_json::to_string(&beat).unwrap_or_else(|_| "{}".into()));
                    Some((
                        Ok::<Event, Infallible>(ev),
                        (feed, generation, backlog, last_sent_seq, seq_rx, shutdown, permit),
                    ))
                }
            }
        },
    );

    let mut response = Sse::new(stream)
        .keep_alive(
            KeepAlive::new()
                .interval(Duration::from_secs(15))
                .text("keepalive"),
        )
        .into_response();
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    Ok(response)
}
