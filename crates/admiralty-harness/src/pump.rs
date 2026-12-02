//! Streaming event pump: tails `SessionHost` output journals, feeds provider
//! parsers, persists `events.ndjson` with restart-safe byte offsets, broadcasts
//! live events without back-pressure, and monitors deadlines & stalls.

use admiralty_core::harness::{HarnessAgentEventPayload, HarnessUsageTotals};
use admiralty_runtime::{
    providers::adapter::{AgentLaunchRequest, ExitClass, ExitInfo, ParserSummary, ProviderAdapter},
    session::{CaptureState, SessionError, SessionHost},
};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use tokio::sync::broadcast;

const TAIL_CHUNK_BYTES: usize = 64 * 1024;
const SYNC_BATCH_EVENTS: usize = 256;
const SYNC_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredEvent {
    pub seq: u64,
    pub byte_offset: u64,
    pub observed_utc: String,
    pub payload: HarnessAgentEventPayload,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunExitRecord {
    pub run_id: String,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub killed: bool,
    pub exit_class: ExitClass,
    pub journal_bytes: u64,
    pub summary: ParserSummary,
    pub usage: HarnessUsageTotals,
    pub finished_utc: String,
}

#[derive(Clone, Debug, Default)]
pub struct PumpSharedState {
    pub pid: u32,
    pub events_count: u64,
    pub bytes_read: u64,
    pub stalled: bool,
    pub running: bool,
    pub exit_record: Option<RunExitRecord>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct PumpCursor {
    seq: u64,
    byte_offset: u64,
}

pub struct PumpConfig {
    pub run_id: String,
    pub run_dir: PathBuf,
    pub host: Arc<SessionHost>,
    pub adapter: Arc<dyn ProviderAdapter>,
    pub launch_req: AgentLaunchRequest,
    pub deadline: Duration,
    pub stall_timeout: Duration,
    pub started_at: Instant,
    pub shared: Arc<Mutex<PumpSharedState>>,
    pub broadcaster: broadcast::Sender<StoredEvent>,
    pub stop_flag: Arc<AtomicBool>,
    pub externally_killed: Arc<AtomicBool>,
}

pub struct PumpHandle {
    pub stop_flag: Arc<AtomicBool>,
    pub join: Option<JoinHandle<()>>,
}

impl PumpHandle {
    pub fn request_detach(&self) {
        self.stop_flag.store(true, Ordering::SeqCst);
    }

    pub fn join_now(&mut self) {
        if let Some(handle) = self.join.take() {
            let _ = handle.join();
        }
    }
}

pub fn read_stored_events(
    events_path: &Path,
    after_seq: u64,
    limit: usize,
) -> std::io::Result<(Vec<StoredEvent>, u64, bool)> {
    if !events_path.exists() {
        return Ok((Vec::new(), after_seq, false));
    }
    let file = File::open(events_path)?;
    let reader = BufReader::new(file);
    let mut page = Vec::new();
    let mut last_seq = after_seq;
    let mut has_more = false;

    for line in reader.lines() {
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(ev) = serde_json::from_str::<StoredEvent>(trimmed) else {
            continue;
        };
        if ev.seq <= after_seq {
            continue;
        }
        if page.len() >= limit {
            has_more = true;
            break;
        }
        last_seq = ev.seq;
        page.push(ev);
    }
    Ok((page, last_seq, has_more))
}

/// Loads the durable checkpoint from `events.ndjson` (or `pump.cursor.json`) so a
/// restarted pump resumes strictly after the last durable `(seq, byte_offset)`.
fn load_resume_cursor(run_dir: &Path) -> PumpCursor {
    let events_path = run_dir.join("events.ndjson");
    let mut seq = 0_u64;
    let mut byte_offset = 0_u64;
    if let Ok(file) = File::open(&events_path) {
        let reader = BufReader::new(file);
        for line in reader.lines().map_while(Result::ok) {
            if let Ok(ev) = serde_json::from_str::<StoredEvent>(line.trim()) {
                seq = seq.max(ev.seq);
                byte_offset = byte_offset.max(ev.byte_offset);
            }
        }
    }
    let cursor_path = run_dir.join("pump.cursor.json");
    if let Ok(raw) = fs::read_to_string(&cursor_path)
        && let Ok(saved) = serde_json::from_str::<PumpCursor>(&raw)
        && saved.seq >= seq
    {
        seq = saved.seq;
        byte_offset = byte_offset.max(saved.byte_offset);
    }
    PumpCursor { seq, byte_offset }
}

fn save_cursor_atomic(run_dir: &Path, cursor: &PumpCursor) {
    let tmp = run_dir.join("pump.cursor.json.tmp");
    let dst = run_dir.join("pump.cursor.json");
    if let Ok(bytes) = serde_json::to_vec(cursor)
        && let Ok(mut f) = File::create(&tmp)
        && f.write_all(&bytes).is_ok()
        && f.sync_data().is_ok()
    {
        let _ = fs::rename(&tmp, &dst);
    }
}

fn write_exit_atomic(run_dir: &Path, record: &RunExitRecord) {
    let tmp = run_dir.join("exit.json.tmp");
    let dst = run_dir.join("exit.json");
    if let Ok(bytes) = serde_json::to_vec_pretty(record)
        && let Ok(mut f) = File::create(&tmp)
        && f.write_all(&bytes).is_ok()
        && f.sync_all().is_ok()
    {
        let _ = fs::rename(&tmp, &dst);
    }
}

pub fn spawn_event_pump(cfg: PumpConfig) -> PumpHandle {
    let stop_flag = Arc::clone(&cfg.stop_flag);
    let join = thread::Builder::new()
        .name(format!("admiralty-pump-{}", cfg.run_id))
        .spawn(move || run_pump_loop(cfg))
        .ok();
    PumpHandle { stop_flag, join }
}

fn run_pump_loop(cfg: PumpConfig) {
    let events_path = cfg.run_dir.join("events.ndjson");
    let cursor = load_resume_cursor(&cfg.run_dir);
    let mut seq = cursor.seq;
    let mut offset = cursor.byte_offset;

    let mut parser = cfg.adapter.parser(&cfg.launch_req);
    // If restarting mid-run, replay already-stored bytes through the fresh parser
    // without re-emitting stored events so cumulative summary/usage stay exact!
    if offset > 0 {
        let mut replay_off = 0_u64;
        while replay_off < offset {
            let max_bytes = usize::try_from((offset - replay_off).min(TAIL_CHUNK_BYTES as u64))
                .unwrap_or(TAIL_CHUNK_BYTES);
            let Ok(tail) = cfg.host.tail(&cfg.run_id, replay_off, max_bytes) else {
                break;
            };
            if tail.chunks.is_empty() {
                break;
            }
            for chunk in &tail.chunks {
                let _ = parser.push(chunk.stream, &chunk.bytes);
            }
            if tail.next_offset <= replay_off {
                break;
            }
            replay_off = tail.next_offset;
        }
    }

    let Ok(mut events_file) = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&events_path)
    else {
        return;
    };

    let mut last_output_at = Instant::now();
    let mut last_sync_at = Instant::now();
    let mut unsynced_events = 0_usize;
    let mut timed_out = false;

    loop {
        if cfg.stop_flag.load(Ordering::SeqCst) {
            let _ = events_file.flush();
            let _ = events_file.sync_data();
            save_cursor_atomic(
                &cfg.run_dir,
                &PumpCursor {
                    seq,
                    byte_offset: offset,
                },
            );
            return;
        }

        let mut progressed = false;
        while let Ok(tail) = cfg.host.tail(&cfg.run_id, offset, TAIL_CHUNK_BYTES) {
            if tail.chunks.is_empty() {
                break;
            }
            progressed = true;
            last_output_at = Instant::now();
            for chunk in tail.chunks {
                let chunk_end = chunk.offset + chunk.bytes.len() as u64;
                let payloads = parser.push(chunk.stream, &chunk.bytes);
                for payload in payloads {
                    seq += 1;
                    let stored = StoredEvent {
                        seq,
                        byte_offset: chunk_end,
                        observed_utc: Utc::now().to_rfc3339(),
                        payload,
                    };
                    if let Ok(line) = serde_json::to_string(&stored) {
                        let _ = writeln!(events_file, "{line}");
                        unsynced_events += 1;
                    }
                    // Broadcast never back-pressures: lagged subscribers drop old frames.
                    let _ = cfg.broadcaster.send(stored);
                }
            }
            offset = tail.next_offset;
            if unsynced_events >= SYNC_BATCH_EVENTS || last_sync_at.elapsed() >= SYNC_INTERVAL {
                let _ = events_file.flush();
                let _ = events_file.sync_data();
                save_cursor_atomic(
                    &cfg.run_dir,
                    &PumpCursor {
                        seq,
                        byte_offset: offset,
                    },
                );
                unsynced_events = 0;
                last_sync_at = Instant::now();
            }
            if cfg.stop_flag.load(Ordering::SeqCst) {
                let _ = events_file.flush();
                let _ = events_file.sync_data();
                save_cursor_atomic(
                    &cfg.run_dir,
                    &PumpCursor {
                        seq,
                        byte_offset: offset,
                    },
                );
                return;
            }
        }

        // `SessionHost::status` uses `try_lock` and reports `Busy` while the capture
        // threads hold a session lock; that is transient, so retry instead of
        // abandoning the run without an exit record.
        let st = match cfg.host.status(&cfg.run_id) {
            Ok(st) => st,
            Err(SessionError::Busy) => {
                thread::sleep(Duration::from_millis(10));
                continue;
            }
            Err(_) => break,
        };

        // Deadline enforcement: terminate process group, mark timed_out.
        if st.exit.is_none() && !timed_out && cfg.started_at.elapsed() >= cfg.deadline {
            timed_out = true;
            let _ = cfg.host.terminate(&cfg.run_id);
        }

        // Stall signal: observable only, never kills a running compile.
        let stalled = st.exit.is_none()
            && !cfg.stall_timeout.is_zero()
            && last_output_at.elapsed() >= cfg.stall_timeout;

        if let Ok(mut shared) = cfg.shared.lock() {
            shared.pid = st.pid;
            shared.events_count = seq;
            shared.bytes_read = offset;
            shared.stalled = stalled;
            shared.running = st.exit.is_none();
        }

        if unsynced_events > 0 && last_sync_at.elapsed() >= SYNC_INTERVAL {
            let _ = events_file.flush();
            let _ = events_file.sync_data();
            save_cursor_atomic(
                &cfg.run_dir,
                &PumpCursor {
                    seq,
                    byte_offset: offset,
                },
            );
            unsynced_events = 0;
            last_sync_at = Instant::now();
        }

        // Exit condition: child exited AND capture reached EOF/failed AND we drained all bytes.
        let capture_done = matches!(
            st.capture_state,
            CaptureState::Complete | CaptureState::Failed
        );
        let drained = st
            .final_output_offset
            .map(|final_off| offset >= final_off)
            .unwrap_or_else(|| capture_done && offset >= st.output_offset);

        if let Some((exit_code, _success)) = st.exit
            && capture_done
            && drained
        {
            let _ = events_file.flush();
            let _ = events_file.sync_data();
            save_cursor_atomic(
                &cfg.run_dir,
                &PumpCursor {
                    seq,
                    byte_offset: offset,
                },
            );

            let summary = parser.finish();
            let usage = summary.usage.clone();
            let killed = cfg.externally_killed.load(Ordering::SeqCst) || timed_out;
            let exit_info = ExitInfo {
                exit_code,
                timed_out,
                killed,
            };
            let exit_class = cfg.adapter.classify_exit(&exit_info, &summary);
            let record = RunExitRecord {
                run_id: cfg.run_id.clone(),
                exit_code,
                timed_out,
                killed,
                exit_class,
                journal_bytes: offset,
                summary,
                usage,
                finished_utc: Utc::now().to_rfc3339(),
            };
            write_exit_atomic(&cfg.run_dir, &record);
            if let Ok(mut shared) = cfg.shared.lock() {
                shared.events_count = seq;
                shared.bytes_read = offset;
                shared.stalled = false;
                shared.running = false;
                shared.exit_record = Some(record);
            }
            let _ = cfg.host.release_finished(&cfg.run_id);
            return;
        }

        if !progressed {
            thread::sleep(Duration::from_millis(10));
        }
    }
}
