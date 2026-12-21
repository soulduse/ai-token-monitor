//! "AI 근무 시간" — how long the coding agents were actually working.
//!
//! Session logs are read incrementally: each file remembers how far it has been
//! read, so after the first scan only appended lines are touched. Work is
//! folded straight into hourly buckets that are kept on disk, because Claude
//! Code deletes session logs after `cleanupPeriodDays` and the history would
//! otherwise vanish with them.
//!
//! What counts as work: within one session file, the time between two
//! consecutive events when the later one is the agent's (a reply, a tool call,
//! a tool result) and the gap is at most [`IDLE_GAP_MS`]. The time before a
//! human prompt is the human's, and the time after a turn ends is idle.
//! Every file is its own worker, so subagents running beside their parent add
//! up — `active` can exceed wall-clock time, and the ratio of the two is the
//! average number of agents running at once.
//!
//! No double counting: each file keeps a high-water mark (its last counted
//! event), and a file seen for the first time after a source has been scanned
//! starts at that scan's start. Events older than that are either already
//! counted (history a resume/fork copied into a new file, a log that came back
//! after its folder was briefly missing, a source toggled off and on) or were
//! never visible to this machine's scans, so they are not counted again.
//!
//! Stored in `~/.claude/ai-token-monitor-worktime.json`, separate from the
//! token cache so a problem here can never touch cost history.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, NaiveDateTime, TimeZone, Utc};
use serde::{Deserialize, Serialize};

use crate::providers::resilience::lock_unpoisoned;

/// A gap longer than this between two events is a break, not work.
const IDLE_GAP_MS: i64 = 5 * 60 * 1000;
const MINUTE_MS: i64 = 60 * 1000;
const HOUR_MS: i64 = 60 * MINUTE_MS;
/// Files untouched for longer than this are not read on the first scan, and
/// their progress entry is dropped afterwards (they will not change again).
const TRACK_DAYS: i64 = 60;
const RESCAN_INTERVAL: Duration = Duration::from_secs(30);
/// During a long first scan, save progress at least this often.
const SAVE_INTERVAL: Duration = Duration::from_secs(20);
const STORE_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Claude,
    Codex,
}

impl Source {
    pub fn key(self) -> &'static str {
        match self {
            Source::Claude => "claude",
            Source::Codex => "codex",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// A human prompt that starts a task (counted in "작업 수").
    Task = 0,
    /// A human message that does not start a separate task.
    Prompt = 1,
    /// Agent activity: replies, tool calls, tool results.
    Work = 2,
    /// The agent finished its turn; the time after is idle.
    End = 3,
}

impl Kind {
    fn from_u8(v: u8) -> Self {
        match v {
            0 => Kind::Task,
            1 => Kind::Prompt,
            3 => Kind::End,
            _ => Kind::Work,
        }
    }

    fn is_human(self) -> bool {
        matches!(self, Kind::Task | Kind::Prompt)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Event {
    ts_ms: i64,
    kind: Kind,
}

// --- Line classification ---------------------------------------------------

fn parse_ts(raw: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(raw).ok().map(|dt| dt.timestamp_millis())
}

/// The string value following `needle` at byte `at`.
fn string_at<'a>(line: &'a str, at: usize, needle: &str) -> Option<&'a str> {
    let rest = &line[at + needle.len()..];
    rest.find('"').map(|end| &rest[..end])
}

const TS_NEEDLE: &str = "\"timestamp\":\"";

/// Claude Code transcript line → event. Only `user` and `assistant` lines are
/// conversation; attachments, snapshots and mode markers are bookkeeping.
/// String values inside JSON are escaped, so an unescaped `"type":"…"` can only
/// be a real key. The top-level timestamp is written after the (large) message,
/// so the last occurrence is the one.
fn claude_event(line: &str) -> Option<Event> {
    let is_assistant = line.contains("\"type\":\"assistant\"");
    if !is_assistant && !line.contains("\"type\":\"user\"") {
        return None;
    }
    let at = line.rfind(TS_NEEDLE)?;
    let ts_ms = parse_ts(string_at(line, at, TS_NEEDLE)?)?;
    let human = !is_assistant
        && !line.contains("\"type\":\"tool_result\"")
        && !line.contains("\"isMeta\":true")
        && !line.contains("\"isCompactSummary\":true");
    Some(Event { ts_ms, kind: if human { Kind::Task } else { Kind::Work } })
}

/// Codex rollout line → event. Turns are bracketed by `task_started` /
/// `task_complete`, and the timestamp is the first key.
fn codex_event(line: &str) -> Option<Event> {
    let at = line.find(TS_NEEDLE)?;
    let ts_ms = parse_ts(string_at(line, at, TS_NEEDLE)?)?;
    let kind = if line.contains("\"type\":\"task_started\"") {
        Kind::Task
    } else if line.contains("\"type\":\"user_message\"") {
        Kind::Prompt
    } else if line.contains("\"type\":\"task_complete\"") || line.contains("\"type\":\"turn_aborted\"") {
        Kind::End
    } else {
        Kind::Work
    };
    Some(Event { ts_ms, kind })
}

fn classify(source: Source, line: &str) -> Option<Event> {
    match source {
        Source::Claude => claude_event(line),
        Source::Codex => codex_event(line),
    }
}

// --- Stored data -----------------------------------------------------------

/// One provider's work in one UTC hour. Stored as `[active_ms, tasks, "mask"]`
/// to keep the file small; `mask` has bit `m` set when anything ran in minute
/// `m`, so providers can be combined by OR without double-counting overlap.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "(u64, u32, String)", into = "(u64, u32, String)")]
pub struct Bucket {
    pub active_ms: u64,
    pub tasks: u32,
    pub minutes: u64,
}

impl From<(u64, u32, String)> for Bucket {
    fn from((active_ms, tasks, mask): (u64, u32, String)) -> Self {
        Bucket { active_ms, tasks, minutes: u64::from_str_radix(&mask, 16).unwrap_or(0) }
    }
}

impl From<Bucket> for (u64, u32, String) {
    fn from(b: Bucket) -> Self {
        (b.active_ms, b.tasks, format!("{:x}", b.minutes))
    }
}

/// Read progress of one session file: `[size, mtime_s, offset, last_ts_ms, last_kind]`.
/// `last_ts_ms` doubles as a high-water mark — events at or before it are never
/// counted again, whatever happens to the file.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
struct FileState(u64, u64, u64, i64, u8);

impl FileState {
    /// A file seen for the first time: count only events after `after_ms`
    /// (the source's last completed scan), or everything on the first scan.
    fn first_seen(after_ms: Option<i64>) -> Self {
        FileState(0, 0, 0, after_ms.unwrap_or(0), Kind::End as u8)
    }

    /// A shrunk or rewritten file: read again from the start, keeping the mark.
    fn restarted(&self) -> Self {
        FileState(0, 0, 0, self.3, self.4)
    }

    fn offset(&self) -> u64 {
        self.2
    }

    fn last(&self) -> Option<Event> {
        (self.3 > 0).then(|| Event { ts_ms: self.3, kind: Kind::from_u8(self.4) })
    }

    fn unchanged(&self, size: u64, mtime: u64) -> bool {
        self.0 == size && self.1 == mtime
    }

    fn grew_from(&self, size: u64) -> bool {
        size >= self.0
    }

    fn advance(&mut self, size: u64, mtime: u64, offset: u64) {
        self.0 = size;
        self.1 = mtime;
        self.2 = offset;
    }

    fn record(&mut self, last: Event) {
        self.3 = last.ts_ms;
        self.4 = last.kind as u8;
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Store {
    #[serde(default)]
    version: u32,
    /// UTC hour (`YYYY-MM-DDTHH`) → provider → bucket.
    #[serde(default)]
    hours: BTreeMap<String, BTreeMap<String, Bucket>>,
    /// `<source>:<path hash>` → read progress.
    #[serde(default)]
    files: HashMap<String, FileState>,
    /// Source → start (epoch ms) of its last completed scan.
    #[serde(default)]
    scanned: BTreeMap<String, i64>,
}

fn hour_key(hour_index: i64) -> String {
    Utc.timestamp_millis_opt(hour_index * HOUR_MS)
        .single()
        .map(|dt| dt.format("%Y-%m-%dT%H").to_string())
        .unwrap_or_default()
}

fn hour_index_of_key(key: &str) -> Option<i64> {
    let dt = NaiveDateTime::parse_from_str(&format!("{key}:00"), "%Y-%m-%dT%H:%M").ok()?;
    Some(dt.and_utc().timestamp_millis() / HOUR_MS)
}

impl Store {
    fn bucket(&mut self, hour_index: i64, source: Source) -> &mut Bucket {
        self.hours
            .entry(hour_key(hour_index))
            .or_default()
            .entry(source.key().to_string())
            .or_default()
    }

    /// Add the work interval `[start, end)` to every hour it touches.
    fn add_interval(&mut self, source: Source, start: i64, end: i64) {
        let mut cursor = start;
        while cursor < end {
            let hour = cursor.div_euclid(HOUR_MS);
            let hour_end = ((hour + 1) * HOUR_MS).min(end);
            let first_min = (cursor - hour * HOUR_MS) / MINUTE_MS;
            let last_min = (hour_end - 1 - hour * HOUR_MS) / MINUTE_MS;
            let bucket = self.bucket(hour, source);
            bucket.active_ms += (hour_end - cursor) as u64;
            for m in first_min..=last_min.min(59) {
                bucket.minutes |= 1u64 << m;
            }
            cursor = hour_end;
        }
    }

    fn add_task(&mut self, source: Source, ts_ms: i64) {
        self.bucket(ts_ms.div_euclid(HOUR_MS), source).tasks += 1;
    }

    /// Fold one file's new events into the buckets, continuing from `state`.
    fn fold(&mut self, source: Source, state: &mut FileState, events: &[Event]) {
        let mut last = state.last();
        for &ev in events {
            if last.is_some_and(|l| ev.ts_ms <= l.ts_ms) {
                continue; // already counted (or out of order)
            }
            if ev.kind == Kind::Task {
                self.add_task(source, ev.ts_ms);
            }
            if let Some(prev) = last {
                let gap = ev.ts_ms - prev.ts_ms;
                if !ev.kind.is_human() && prev.kind != Kind::End && gap <= IDLE_GAP_MS {
                    self.add_interval(source, prev.ts_ms, ev.ts_ms);
                }
            }
            last = Some(ev);
        }
        if let Some(l) = last {
            state.record(l);
        }
    }
}

// --- Persistence -----------------------------------------------------------

fn store_path() -> PathBuf {
    dirs::home_dir().unwrap_or_default().join(".claude").join("ai-token-monitor-worktime.json")
}

fn load_store(path: &Path) -> Store {
    let Ok(content) = fs::read_to_string(path) else {
        return Store { version: STORE_VERSION, ..Default::default() };
    };
    match serde_json::from_str::<Store>(&content) {
        Ok(store) => store,
        Err(e) => {
            // Keep the unreadable file for inspection instead of overwriting it.
            let stamp = Utc::now().format("%Y%m%d%H%M%S");
            let aside = path.with_file_name(format!("ai-token-monitor-worktime.unreadable-{stamp}.json"));
            let _ = fs::rename(path, &aside);
            eprintln!("[worktime] unreadable store moved to {}: {e}", aside.display());
            Store { version: STORE_VERSION, ..Default::default() }
        }
    }
}

/// Write via a temp file + rename so a crash never leaves half a file.
/// Serializes under the lock but writes outside it, so readers don't wait on disk.
fn save_store(path: &Path) {
    let Some(json) = with_store(|s| serde_json::to_string(s).ok()) else { return };
    let tmp = path.with_extension("json.tmp");
    if fs::write(&tmp, json).is_ok() {
        let _ = fs::rename(&tmp, path);
    }
}

// --- Scanning --------------------------------------------------------------

/// Persisted key for a session file. FNV-1a, not `DefaultHasher`, because the
/// key must stay the same across Rust releases — a changed key would make
/// every file look new.
fn path_key(source: Source, path: &Path) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in path.to_string_lossy().bytes() {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{}:{hash:016x}", source.key())
}

fn secs(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Read complete lines from `offset`, returning their events and the offset
/// past the last complete line (a line still being written is left for later).
fn read_events(source: Source, path: &Path, offset: u64) -> Option<(Vec<Event>, u64)> {
    let mut file = fs::File::open(path).ok()?;
    if offset > 0 {
        file.seek(SeekFrom::Start(offset)).ok()?;
    }
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut buf = Vec::with_capacity(8 * 1024);
    let mut events = Vec::new();
    let mut pos = offset;
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if buf.last() != Some(&b'\n') {
                    break;
                }
                pos += n as u64;
                if let Ok(line) = std::str::from_utf8(&buf) {
                    if let Some(ev) = classify(source, line) {
                        events.push(ev);
                    }
                }
            }
            Err(_) => break,
        }
    }
    Some((events, pos))
}

fn list_files(roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for root in roots {
        let pattern = root.join("**").join("*.jsonl").to_string_lossy().to_string();
        if let Ok(paths) = glob::glob(&pattern) {
            files.extend(paths.flatten());
        }
    }
    files
}

struct State {
    store: Option<Store>,
    last_scan: Option<Instant>,
}

static STATE: Mutex<State> = Mutex::new(State { store: None, last_scan: None });
static SCANNING: AtomicBool = AtomicBool::new(false);

fn with_store<R>(f: impl FnOnce(&mut Store) -> R) -> R {
    let mut state = lock_unpoisoned(&STATE);
    let store = state.store.get_or_insert_with(|| load_store(&store_path()));
    f(store)
}

/// Scan `sources` for new log lines and fold them in. Holds the lock only per
/// file, so readers see progress during a long first scan.
fn scan(sources: &[(Source, Vec<PathBuf>)], path: &Path) {
    let started_ms = Utc::now().timestamp_millis();
    let track_cutoff = secs(SystemTime::now()).saturating_sub((TRACK_DAYS * 24 * 3600) as u64);
    // Progress to keep: files listed this scan that may still change. A file
    // that failed to read stays listed so its progress is not lost.
    let mut keep: HashSet<String> = HashSet::new();
    let mut last_save = Instant::now();
    let mut dirty = false;

    for &(source, ref roots) in sources {
        let scanned_after = with_store(|s| s.scanned.get(source.key()).copied());
        for file in list_files(roots) {
            let key = path_key(source, &file);
            let Ok(meta) = fs::metadata(&file) else {
                keep.insert(key);
                continue;
            };
            let (size, mtime) = (meta.len(), secs(meta.modified().unwrap_or(UNIX_EPOCH)));
            if mtime >= track_cutoff {
                keep.insert(key.clone());
            }
            let previous = with_store(|s| s.files.get(&key).copied());
            let mut state = match previous {
                Some(st) if st.unchanged(size, mtime) => continue,
                Some(st) if st.grew_from(size) => st,
                Some(st) => st.restarted(),
                None if mtime < track_cutoff => continue,
                None => FileState::first_seen(scanned_after),
            };
            let Some((events, offset)) = read_events(source, &file, state.offset()) else {
                keep.insert(key);
                continue;
            };
            state.advance(size, mtime, offset);
            with_store(|s| {
                s.fold(source, &mut state, &events);
                s.files.insert(key, state);
            });
            dirty = true;
            if last_save.elapsed() >= SAVE_INTERVAL {
                save_store(path);
                last_save = Instant::now();
            }
        }
    }

    let pruned = with_store(|s| {
        // Drop progress only for files of the scanned sources that are gone or
        // too old to change again; other sources' progress is left alone.
        let scanned: Vec<String> = sources.iter().map(|(src, _)| format!("{}:", src.key())).collect();
        let before = s.files.len();
        s.files.retain(|k, _| keep.contains(k) || !scanned.iter().any(|p| k.starts_with(p.as_str())));
        for (source, _) in sources {
            s.scanned.insert(source.key().to_string(), started_ms);
        }
        s.version = STORE_VERSION;
        s.files.len() != before
    });
    // The scan time alone is not worth a write: an older value on disk only
    // makes the next first-seen file count from slightly earlier.
    if dirty || pruned {
        save_store(path);
    }
}

/// Start a background scan unless one is running or one finished recently.
pub fn refresh(sources: Vec<(Source, Vec<PathBuf>)>) {
    {
        let state = lock_unpoisoned(&STATE);
        if state.last_scan.is_some_and(|t| t.elapsed() < RESCAN_INTERVAL) {
            return;
        }
    }
    if SCANNING.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(move || {
        let started = Instant::now();
        let result = std::panic::catch_unwind(|| scan(&sources, &store_path()));
        lock_unpoisoned(&STATE).last_scan = Some(Instant::now());
        SCANNING.store(false, Ordering::SeqCst);
        if result.is_err() {
            eprintln!("[worktime] scan panicked");
        } else {
            eprintln!("[PERF] worktime scan: {:?}", started.elapsed());
        }
    });
}

pub fn is_scanning() -> bool {
    SCANNING.load(Ordering::SeqCst)
}

// --- Query -----------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct ProviderHour {
    pub active_ms: u64,
    pub tasks: u32,
    pub wall_ms: u64,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct HourRow {
    /// Start of the UTC hour, epoch milliseconds.
    pub start_ms: i64,
    pub providers: BTreeMap<String, ProviderHour>,
    /// Minutes in which any provider ran, as milliseconds.
    pub wall_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct WorkHours {
    pub scanning: bool,
    pub idle_gap_minutes: u32,
    pub hours: Vec<HourRow>,
}

fn rows_since(store: &Store, from_hour: i64) -> Vec<HourRow> {
    let from_key = hour_key(from_hour);
    store
        .hours
        .range(from_key..)
        .filter_map(|(key, providers)| {
            let start_ms = hour_index_of_key(key)? * HOUR_MS;
            let mut union = 0u64;
            let providers = providers
                .iter()
                .map(|(name, b)| {
                    union |= b.minutes;
                    let wall_ms = b.minutes.count_ones() as u64 * MINUTE_MS as u64;
                    (name.clone(), ProviderHour { active_ms: b.active_ms, tasks: b.tasks, wall_ms })
                })
                .collect();
            Some(HourRow { start_ms, providers, wall_ms: union.count_ones() as u64 * MINUTE_MS as u64 })
        })
        .collect()
}

/// Hourly rows for the last `days` days.
pub fn snapshot(days: u32) -> WorkHours {
    let now_hour = Utc::now().timestamp_millis().div_euclid(HOUR_MS);
    let from_hour = now_hour - days as i64 * 24;
    let hours = with_store(|s| rows_since(s, from_hour));
    WorkHours { scanning: is_scanning(), idle_gap_minutes: (IDLE_GAP_MS / MINUTE_MS) as u32, hours }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(s: &str) -> i64 {
        parse_ts(s).unwrap()
    }

    fn ev(s: &str, kind: Kind) -> Event {
        Event { ts_ms: ms(s), kind }
    }

    fn total_active(store: &Store) -> u64 {
        store.hours.values().flat_map(|p| p.values()).map(|b| b.active_ms).sum()
    }

    #[test]
    fn claude_lines_are_classified() {
        let prompt = r#"{"type":"user","message":{"role":"user","content":"hi"},"uuid":"u1","timestamp":"2026-12-21T09:00:00.000Z"}"#;
        let tool = r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","content":"x"}]},"uuid":"u2","timestamp":"2026-12-21T09:00:05.000Z"}"#;
        let meta = r#"{"type":"user","isMeta":true,"message":{"content":"x"},"timestamp":"2026-12-21T09:00:06.000Z"}"#;
        let reply = r#"{"message":{"content":[{"type":"text","text":"\"timestamp\":\"nope\""}]},"type":"assistant","uuid":"a1","timestamp":"2026-12-21T09:00:03.000Z"}"#;
        let attachment = r#"{"type":"attachment","timestamp":"2026-12-21T09:00:00.000Z"}"#;
        assert_eq!(claude_event(prompt), Some(ev("2026-12-21T09:00:00.000Z", Kind::Task)));
        assert_eq!(claude_event(tool).unwrap().kind, Kind::Work);
        assert_eq!(claude_event(meta).unwrap().kind, Kind::Work);
        assert_eq!(claude_event(reply), Some(ev("2026-12-21T09:00:03.000Z", Kind::Work)));
        assert_eq!(claude_event(attachment), None);
    }

    #[test]
    fn codex_lines_are_classified() {
        let start = r#"{"timestamp":"2026-12-21T09:00:00.000Z","type":"event_msg","payload":{"type":"task_started"}}"#;
        let done = r#"{"timestamp":"2026-12-21T09:01:00.000Z","type":"event_msg","payload":{"type":"task_complete"}}"#;
        let item = r#"{"timestamp":"2026-12-21T09:00:30.000Z","type":"response_item","payload":{"type":"reasoning"}}"#;
        assert_eq!(codex_event(start).unwrap().kind, Kind::Task);
        assert_eq!(codex_event(done).unwrap().kind, Kind::End);
        assert_eq!(codex_event(item).unwrap().kind, Kind::Work);
    }

    #[test]
    fn only_agent_time_within_the_idle_gap_counts() {
        let mut store = Store::default();
        let mut st = FileState::default();
        let events = [
            ev("2026-12-21T09:00:00Z", Kind::Task),
            ev("2026-12-21T09:00:30Z", Kind::Work), // +30s agent
            ev("2026-12-21T09:02:00Z", Kind::Work), // +90s agent
            ev("2026-12-21T09:20:00Z", Kind::Work), // 18 min gap → break
            ev("2026-12-21T09:21:00Z", Kind::Task), // human time, not counted
            ev("2026-12-21T09:22:00Z", Kind::Work), // +60s agent
        ];
        store.fold(Source::Claude, &mut st, &events);
        assert_eq!(total_active(&store), 180_000);
        let b = store.hours["2026-12-21T09"]["claude"];
        assert_eq!(b.tasks, 2);
        assert_eq!(b.minutes, 0b11 | (1 << 21));
    }

    #[test]
    fn idle_after_codex_turn_end_is_not_work() {
        let mut store = Store::default();
        let mut st = FileState::default();
        let events = [
            ev("2026-12-21T09:00:00Z", Kind::Task),
            ev("2026-12-21T09:01:00Z", Kind::End),
            ev("2026-12-21T09:02:00Z", Kind::Work), // after end: idle
        ];
        store.fold(Source::Codex, &mut st, &events);
        assert_eq!(total_active(&store), 60_000);
    }

    #[test]
    fn intervals_split_across_hours() {
        let mut store = Store::default();
        store.add_interval(Source::Claude, ms("2026-12-21T09:58:00Z"), ms("2026-12-21T10:01:00Z"));
        assert_eq!(store.hours["2026-12-21T09"]["claude"].active_ms, 120_000);
        assert_eq!(store.hours["2026-12-21T10"]["claude"].active_ms, 60_000);
        assert_eq!(store.hours["2026-12-21T09"]["claude"].minutes, (1 << 58) | (1 << 59));
        assert_eq!(store.hours["2026-12-21T10"]["claude"].minutes, 1);
    }

    #[test]
    fn folding_continues_across_appends_without_double_counting() {
        let mut store = Store::default();
        let mut st = FileState::default();
        store.fold(Source::Claude, &mut st, &[ev("2026-12-21T09:00:00Z", Kind::Task), ev("2026-12-21T09:01:00Z", Kind::Work)]);
        // Appended chunk continues the chain from the last event.
        store.fold(Source::Claude, &mut st, &[ev("2026-12-21T09:02:00Z", Kind::Work)]);
        // A rewritten file re-read from the start adds nothing already counted.
        store.fold(
            Source::Claude,
            &mut st,
            &[ev("2026-12-21T09:00:00Z", Kind::Task), ev("2026-12-21T09:01:00Z", Kind::Work), ev("2026-12-21T09:02:00Z", Kind::Work)],
        );
        assert_eq!(total_active(&store), 120_000);
        assert_eq!(store.hours["2026-12-21T09"]["claude"].tasks, 1);
    }

    #[test]
    fn a_file_first_seen_after_a_scan_counts_only_newer_events() {
        // A resume/fork copies old history into a new file, or a log comes back
        // after its folder was missing: what predates the last scan is not new.
        let mut store = Store::default();
        let mut st = FileState::first_seen(Some(ms("2026-12-21T12:00:00Z")));
        let events = [
            ev("2026-12-21T09:00:00Z", Kind::Task),
            ev("2026-12-21T09:01:00Z", Kind::Work),
            ev("2026-12-21T12:00:10Z", Kind::Work), // follows the mark (End): no interval
            ev("2026-12-21T12:00:40Z", Kind::Work),
        ];
        store.fold(Source::Claude, &mut st, &events);
        assert_eq!(total_active(&store), 30_000);
        assert!(!store.hours.contains_key("2026-12-21T09"));

        // Before any scan, a file is read in full (the first backfill).
        let mut store = Store::default();
        let mut st = FileState::first_seen(None);
        store.fold(Source::Claude, &mut st, &events);
        assert_eq!(total_active(&store), 60_000 + 30_000); // 09:01→12:00 is a break
    }

    #[test]
    fn path_keys_are_stable_and_per_source() {
        let p = Path::new("/home/u/.claude/projects/a/b.jsonl");
        assert_eq!(path_key(Source::Claude, p), path_key(Source::Claude, p));
        assert_ne!(path_key(Source::Claude, p), path_key(Source::Codex, p));
        // Pinned value: the key is persisted, so the hash must never change.
        assert_eq!(path_key(Source::Codex, Path::new("a")), "codex:af63dc4c8601ec8c");
    }

    #[test]
    fn scanning_one_source_keeps_the_others_progress() {
        let dir = std::env::temp_dir().join(format!("worktime-prune-{}", std::process::id()));
        let claude = dir.join("claude");
        fs::create_dir_all(&claude).unwrap();
        fs::write(
            claude.join("s.jsonl"),
            concat!(
                r#"{"type":"user","message":{"content":"hi"},"timestamp":"2026-12-21T09:00:00.000Z"}"#, "\n",
                r#"{"type":"assistant","message":{},"timestamp":"2026-12-21T09:00:30.000Z"}"#, "\n",
            ),
        )
        .unwrap();
        let codex_key = "codex:0000000000000001".to_string();
        lock_unpoisoned(&STATE).store = Some(Store {
            files: HashMap::from([(codex_key.clone(), FileState(1, 1, 1, 1, 2))]),
            ..Default::default()
        });
        scan(&[(Source::Claude, vec![claude.clone()])], &dir.join("store.json"));
        let (has_codex, claude_files, active, scanned) = with_store(|s| {
            (s.files.contains_key(&codex_key), s.files.len() - 1, total_active(s), s.scanned.contains_key("claude"))
        });
        assert!(has_codex, "a source that was not scanned keeps its progress");
        assert_eq!(claude_files, 1);
        assert_eq!(active, 30_000);
        assert!(scanned);

        // Scanning again without changes adds nothing.
        scan(&[(Source::Claude, vec![claude])], &dir.join("store.json"));
        assert_eq!(with_store(|s| total_active(s)), 30_000);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn store_round_trips_in_compact_form() {
        let mut store = Store { version: STORE_VERSION, ..Default::default() };
        store.add_interval(Source::Codex, ms("2026-12-21T09:00:00Z"), ms("2026-12-21T09:02:00Z"));
        store.files.insert("abc".into(), FileState(10, 20, 10, 5, 2));
        let json = serde_json::to_string(&store).unwrap();
        assert!(json.contains(r#""2026-12-21T09":{"codex":[120000,0,"3"]}"#), "{json}");
        assert!(json.contains(r#""abc":[10,20,10,5,2]"#), "{json}");
        let back: Store = serde_json::from_str(&json).unwrap();
        assert_eq!(back.hours, store.hours);
        assert_eq!(back.files, store.files);
    }

    #[test]
    fn response_matches_the_frontend_types() {
        // Field names the UI reads (src/lib/types.ts WorkHoursData).
        let mut store = Store::default();
        store.add_interval(Source::Claude, ms("2026-12-21T09:00:00Z"), ms("2026-12-21T09:01:00Z"));
        let body = WorkHours { scanning: false, idle_gap_minutes: 5, hours: rows_since(&store, 0) };
        let v = serde_json::to_value(&body).unwrap();
        assert_eq!(v["idle_gap_minutes"], 5);
        assert_eq!(v["scanning"], false);
        let row = &v["hours"][0];
        assert_eq!(row["start_ms"], ms("2026-12-21T09:00:00Z"));
        assert_eq!(row["wall_ms"], 60_000);
        assert_eq!(row["providers"]["claude"]["active_ms"], 60_000);
        assert_eq!(row["providers"]["claude"]["tasks"], 0);
        assert_eq!(row["providers"]["claude"]["wall_ms"], 60_000);
    }

    #[test]
    fn rows_union_minutes_across_providers() {
        let mut store = Store::default();
        store.add_interval(Source::Claude, ms("2026-12-21T09:00:00Z"), ms("2026-12-21T09:02:00Z"));
        store.add_interval(Source::Codex, ms("2026-12-21T09:01:00Z"), ms("2026-12-21T09:03:00Z"));
        let rows = rows_since(&store, ms("2026-12-21T00:00:00Z") / HOUR_MS);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].start_ms, ms("2026-12-21T09:00:00Z"));
        assert_eq!(rows[0].wall_ms, 3 * 60_000);
        assert_eq!(rows[0].providers["claude"].active_ms + rows[0].providers["codex"].active_ms, 240_000);
    }

    /// Real-data dry run against this machine's logs, saving to a temp file:
    /// `cargo test --lib worktime_real -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn worktime_real_logs_dry_run() {
        let home = dirs::home_dir().unwrap();
        lock_unpoisoned(&STATE).store = Some(Store { version: STORE_VERSION, ..Default::default() });
        let out = std::env::temp_dir().join("worktime-dry-run.json");
        let sources = vec![
            (Source::Claude, vec![home.join(".claude/projects")]),
            (Source::Codex, vec![home.join(".codex/sessions"), home.join(".config/teamai/codex-home/sessions")]),
        ];
        let t = Instant::now();
        scan(&sources, &out);
        let first = t.elapsed();
        let t = Instant::now();
        scan(&sources, &out);
        let second = t.elapsed();
        let snap = snapshot(7);
        let active: u64 = snap.hours.iter().flat_map(|h| h.providers.values()).map(|p| p.active_ms).sum();
        let tasks: u32 = snap.hours.iter().flat_map(|h| h.providers.values()).map(|p| p.tasks).sum();
        let wall: u64 = snap.hours.iter().map(|h| h.wall_ms).sum();
        let size = fs::metadata(&out).map(|m| m.len()).unwrap_or(0);
        let (hours, files) = with_store(|s| (s.hours.len(), s.files.len()));
        println!("first scan {first:?}, rescan {second:?}, store {size} bytes, {hours} hours, {files} files");
        println!("7d: active {:.1}h, wall {:.1}h, tasks {tasks}, ratio {:.0}%",
            active as f64 / 3.6e6, wall as f64 / 3.6e6, active as f64 / wall.max(1) as f64 * 100.0);
        for h in snap.hours.iter().rev().take(6) {
            println!("{} {:?} wall {}m", hour_key(h.start_ms / HOUR_MS), h.providers, h.wall_ms / 60_000);
        }
    }
}
