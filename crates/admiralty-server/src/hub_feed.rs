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
    generation: String,
    seq: u64,
    notify_rev: u64,
    observed_at: String,
    entities: Vec<FeedEntity>,
    leaves: BTreeMap<String, FeedLeaf>,
    ring: VecDeque<(u64, FeedDelta)>,
}

impl HubState {
    fn new() -> Self {
        Self {
            generation: fresh_generation(),
            seq: 0,
            notify_rev: 0,
            observed_at: now_rfc3339(),
            entities: Vec::new(),
            leaves: BTreeMap::new(),
            ring: VecDeque::new(),
        }
    }
}

#[derive(Clone, Debug)]
enum StreamStep {
    GenerationChanged {
        generation: String,
        seq: u64,
    },
    Evicted {
        generation: String,
        seq: u64,
    },
    Deltas {
        generation: String,
        deltas: Vec<(u64, FeedDelta)>,
    },
}

pub(crate) struct HubFeed {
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
            state: Mutex::new(HubState::new()),
            seq_tx,
            initialized,
            started: OnceCell::new(),
        })
    }

    #[cfg(test)]
    fn generation(&self) -> String {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.generation.clone()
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
            generation: guard.generation.clone(),
            seq: guard.seq.to_string(),
            observed_at: guard.observed_at.clone(),
            entities: guard.entities.clone(),
            leaves,
        }
    }

    fn current_gen_seq_and_time(&self) -> (String, u64, String) {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        (
            guard.generation.clone(),
            guard.seq,
            guard.observed_at.clone(),
        )
    }

    /// Evaluates a cursor `(client_gen, after_seq)` atomically against the current
    /// generation and bounded delta ring.
    fn stream_step(&self, client_gen: &str, after_seq: u64) -> StreamStep {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if client_gen != guard.generation {
            return StreamStep::GenerationChanged {
                generation: guard.generation.clone(),
                seq: guard.seq,
            };
        }
        if after_seq == guard.seq {
            return StreamStep::Deltas {
                generation: guard.generation.clone(),
                deltas: Vec::new(),
            };
        }
        if after_seq > guard.seq {
            return StreamStep::Evicted {
                generation: guard.generation.clone(),
                seq: guard.seq,
            };
        }
        let Some(oldest) = guard.ring.front().map(|(s, _)| *s) else {
            return StreamStep::Evicted {
                generation: guard.generation.clone(),
                seq: guard.seq,
            };
        };
        // If the client's last seen seq is older than `oldest - 1`, deltas were evicted.
        if after_seq + 1 < oldest {
            return StreamStep::Evicted {
                generation: guard.generation.clone(),
                seq: guard.seq,
            };
        }
        let missed = guard
            .ring
            .iter()
            .filter(|(s, _)| *s > after_seq)
            .cloned()
            .collect();
        StreamStep::Deltas {
            generation: guard.generation.clone(),
            deltas: missed,
        }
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
            guard.notify_rev = guard.notify_rev.saturating_add(1);
            let rev = guard.notify_rev;
            let _ = self.seq_tx.send(rev);
            return;
        }

        if entities_changed {
            // Entity registry metadata (id/name/say/aliases/refs) is carried only on
            // `/hub/v1/snapshot`. Rotate generation and clear the old ring so both live
            // subscribers and reconnecting clients with an older cursor receive `resnapshot`.
            guard.generation = fresh_generation();
            guard.seq = 0;
            guard.ring.clear();
            guard.notify_rev = guard.notify_rev.saturating_add(1);
            let rev = guard.notify_rev;
            let _ = self.seq_tx.send(rev);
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
        guard.notify_rev = guard.notify_rev.saturating_add(1);
        let rev = guard.notify_rev;
        let _ = self.seq_tx.send(rev);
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
        let snap_tasks = store
            .snapshot()
            .map(|snap| snap.projection.tasks.len())
            .map_err(|e| e.to_string());
        obs_leaves.push(non_observer_meta_leaf(
            snap_tasks.as_ref().copied().map_err(String::as_str),
            harness.is_some(),
            observed_at,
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

fn non_observer_meta_leaf(
    store_tasks: Result<usize, &str>,
    harness_enabled: bool,
    observed_at: &str,
) -> FeedLeaf {
    match store_tasks {
        Ok(task_count) => FeedLeaf::known(
            None,
            "admiralty/_meta",
            Vec::new(),
            FeedKind::State,
            json!({
                "generated_utc": observed_at,
                "stale": false,
                "harness_enabled": harness_enabled,
                "store_tasks": task_count,
            }),
            FeedLevel::Info,
            observed_at,
            Some(60_000),
            Some("Admiralty hub feed active".into()),
            None,
            Vec::new(),
        ),
        Err(_) => FeedLeaf::unknown_fact(
            None,
            "admiralty/_meta",
            FeedKind::State,
            FeedLevel::Warn,
            observed_at,
            Some(60_000),
            Some("Admiralty store snapshot unavailable".into()),
            None,
        ),
    }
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
    // Subscribe BEFORE sampling the initial generation/cursor so any projection
    // committed concurrently cannot be missed by the live stream loop.
    let mut seq_rx = feed.seq_tx.subscribe();
    let _ = seq_rx.borrow_and_update();
    let (mut generation, mut last_sent_seq, _) = feed.current_gen_seq_and_time();
    let mut backlog: VecDeque<Event> = VecDeque::new();

    if let Some(raw) = cursor_raw.as_deref() {
        match parse_cursor(raw) {
            Some((client_gen, client_seq)) => match feed.stream_step(client_gen, client_seq) {
                StreamStep::Deltas {
                    generation: cur_gen,
                    deltas,
                } => {
                    generation = cur_gen;
                    for (seq, delta) in deltas {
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
                StreamStep::Evicted {
                    generation: cur_gen,
                    seq: cur_seq,
                } => {
                    generation = cur_gen;
                    last_sent_seq = cur_seq;
                    backlog.push_back(
                        Event::default()
                            .id(format!("{generation}:{last_sent_seq}"))
                            .event("resnapshot")
                            .data(json!({"reason": "cursor_evicted_or_ahead"}).to_string()),
                    );
                }
                StreamStep::GenerationChanged {
                    generation: cur_gen,
                    seq: cur_seq,
                } => {
                    generation = cur_gen;
                    last_sent_seq = cur_seq;
                    backlog.push_back(
                        Event::default()
                            .id(format!("{generation}:{last_sent_seq}"))
                            .event("resnapshot")
                            .data(json!({"reason": "generation_mismatch"}).to_string()),
                    );
                }
            },
            None => {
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
        |(
            feed,
            mut generation,
            mut backlog,
            mut last_sent_seq,
            mut seq_rx,
            mut shutdown,
            permit,
        )| async move {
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
                    match feed.stream_step(&generation, last_sent_seq) {
                        StreamStep::Deltas {
                            generation: cur_gen,
                            deltas,
                        } if !deltas.is_empty() => {
                            generation = cur_gen;
                            for (seq, delta) in deltas {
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
                        StreamStep::GenerationChanged {
                            generation: cur_gen,
                            seq: cur_seq,
                        } => {
                            generation = cur_gen;
                            last_sent_seq = cur_seq;
                            backlog.push_back(
                                Event::default()
                                    .id(format!("{generation}:{last_sent_seq}"))
                                    .event("resnapshot")
                                    .data(json!({"reason": "entities_changed"}).to_string()),
                            );
                        }
                        StreamStep::Evicted {
                            generation: cur_gen,
                            seq: cur_seq,
                        } => {
                            generation = cur_gen;
                            last_sent_seq = cur_seq;
                            backlog.push_back(
                                Event::default()
                                    .id(format!("{generation}:{last_sent_seq}"))
                                    .event("resnapshot")
                                    .data(json!({"reason": "stream_lagged"}).to_string()),
                            );
                        }
                        StreamStep::Deltas { .. } => {}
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
                    // Never advance `last_sent_seq` past undelivered deltas on heartbeat:
                    // inspect `stream_step` and enqueue missed deltas / resnapshot first,
                    // emitting `beat` only at the actually delivered cursor.
                    match feed.stream_step(&generation, last_sent_seq) {
                        StreamStep::Deltas {
                            generation: cur_gen,
                            deltas,
                        } if !deltas.is_empty() => {
                            generation = cur_gen;
                            for (seq, delta) in deltas {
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
                        StreamStep::GenerationChanged {
                            generation: cur_gen,
                            seq: cur_seq,
                        } => {
                            generation = cur_gen;
                            last_sent_seq = cur_seq;
                            backlog.push_back(
                                Event::default()
                                    .id(format!("{generation}:{last_sent_seq}"))
                                    .event("resnapshot")
                                    .data(json!({"reason": "entities_changed"}).to_string()),
                            );
                        }
                        StreamStep::Evicted {
                            generation: cur_gen,
                            seq: cur_seq,
                        } => {
                            generation = cur_gen;
                            last_sent_seq = cur_seq;
                            backlog.push_back(
                                Event::default()
                                    .id(format!("{generation}:{last_sent_seq}"))
                                    .event("resnapshot")
                                    .data(json!({"reason": "stream_lagged"}).to_string()),
                            );
                        }
                        StreamStep::Deltas { .. } => {}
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

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_entity(id: &str, say: &str, alias: &str) -> FeedEntity {
        FeedEntity {
            kind: "project".into(),
            id: id.into(),
            name: id.into(),
            say: Some(say.into()),
            aliases: vec![alias.into()],
            refs: BTreeMap::from([("forge".into(), format!("neverhuman/{id}"))]),
        }
    }

    fn sample_leaf(entity: &str, value: Value) -> FeedLeaf {
        FeedLeaf::known(
            Some(format!("project:{entity}")),
            "work/progress",
            Vec::new(),
            FeedKind::State,
            value,
            FeedLevel::Info,
            "2026-12-13T04:00:00Z",
            Some(60_000),
            None,
            None,
            Vec::new(),
        )
    }

    #[test]
    fn entity_metadata_change_rotates_generation_and_forces_resnapshot() {
        let feed = HubFeed::new();
        let initial_gen = feed.generation();
        feed.apply_projection(
            vec![sample_entity("alpha", "alpha", "a1")],
            vec![sample_leaf("alpha", json!({"done": 1}))],
            "2026-12-13T04:00:00Z".into(),
        );
        assert_eq!(feed.generation(), initial_gen);

        // Leaf-only change emits a normal delta on the same generation.
        feed.apply_projection(
            vec![sample_entity("alpha", "alpha", "a1")],
            vec![sample_leaf("alpha", json!({"done": 2}))],
            "2026-12-13T04:00:05Z".into(),
        );
        assert_eq!(feed.generation(), initial_gen);
        match feed.stream_step(&initial_gen, 0) {
            StreamStep::Deltas { deltas, .. } => assert_eq!(deltas.len(), 1),
            other => panic!("expected leaf delta, got {other:?}"),
        }

        // Entity-only rename/alias change with identical leaves MUST rotate generation
        // so both live streams and reconnecting older cursors receive `resnapshot`.
        feed.apply_projection(
            vec![sample_entity("alpha", "alpha prime", "a2")],
            vec![sample_leaf("alpha", json!({"done": 2}))],
            "2026-12-13T04:00:10Z".into(),
        );
        let new_gen = feed.generation();
        assert_ne!(new_gen, initial_gen);
        assert!(matches!(
            feed.stream_step(&initial_gen, 1),
            StreamStep::GenerationChanged { .. }
        ));
        assert!(matches!(
            feed.stream_step(&initial_gen, 0),
            StreamStep::GenerationChanged { .. }
        ));
        let snap = feed.current_snapshot();
        assert_eq!(snap.generation, new_gen);
        assert_eq!(snap.entities[0].say.as_deref(), Some("alpha prime"));
    }

    #[test]
    fn non_observer_failed_store_read_reports_unknown_meta_instead_of_zero() {
        let meta = non_observer_meta_leaf(Err("store closed"), false, "2026-12-13T04:00:00Z");
        assert!(meta.unknown, "failed store read must preserve unknown=true");
        assert!(
            meta.value.is_null(),
            "failed store read must emit null value"
        );
        assert_eq!(meta.level, FeedLevel::Warn);
        meta.validate().expect("unknown meta leaf valid");

        let ok_meta = non_observer_meta_leaf(Ok(3), true, "2026-12-13T04:00:00Z");
        assert!(!ok_meta.unknown);
        assert_eq!(ok_meta.value["store_tasks"], 3);
        assert_eq!(ok_meta.value["stale"], false);
        ok_meta.validate().expect("known meta leaf valid");
    }

    #[test]
    fn subscribe_before_sample_captures_concurrent_same_generation_leaf_delta() {
        let feed = HubFeed::new();
        feed.apply_projection(
            vec![sample_entity("alpha", "alpha", "a1")],
            vec![sample_leaf("alpha", json!({"done": 1}))],
            "2026-12-13T04:00:00Z".into(),
        );

        // Subscribe BEFORE sampling the baseline cursor.
        let mut seq_rx = feed.seq_tx.subscribe();
        let _ = seq_rx.borrow_and_update();
        let (sampled_gen, sampled_seq, _) = feed.current_gen_seq_and_time();
        assert_eq!(sampled_seq, 0);

        // Same-generation leaf delta lands immediately after sampling.
        feed.apply_projection(
            vec![sample_entity("alpha", "alpha", "a1")],
            vec![sample_leaf("alpha", json!({"done": 2}))],
            "2026-12-13T04:00:01Z".into(),
        );

        // The pre-subscribed receiver MUST see the change, and stream_step from the
        // delivered cursor must return the exact missed delta (never skipped by heartbeat).
        assert!(
            seq_rx.has_changed().expect("watch open"),
            "subscribe-before-sample must observe concurrent leaf delta"
        );
        match feed.stream_step(&sampled_gen, sampled_seq) {
            StreamStep::Deltas { generation, deltas } => {
                assert_eq!(generation, sampled_gen);
                assert_eq!(deltas.len(), 1);
                assert_eq!(deltas[0].0, 1);
            }
            other => panic!("expected missed same-generation delta, got {other:?}"),
        }
    }
}
