//! Antigravity CLI (`agy`) account quota, read from `agy usage --json`.
//!
//! Quota is grouped by model family (Gemini, Claude and GPT), each group with
//! a 5-hour and a weekly bucket reported as a remaining fraction. The Gemini
//! group is always surfaced; the others only once something has been used, so
//! an untouched group does not add two empty bars.
//! The JSON is the CLI's own output, not a documented contract, so every field
//! is optional and an unexpected shape degrades to "no data".

use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::oauth_usage::{kill_process_tree, prepare_cli_command, CliSearchEnv};

const CLI_TIMEOUT: Duration = Duration::from_secs(20);
// `stats-updated` fires on every file-watcher refresh while a session is
// active, and one `agy usage` run takes a few seconds plus a network call, so
// it is not repeated more often than this. Kept just under the frontend's
// 5-minute poll so each poll still reaches the CLI (the timestamp is taken
// after the call returns, so an equal TTL would serve every other poll cached).
const CACHE_TTL: Duration = Duration::from_secs(4 * 60);

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct AgyWindow {
    /// 0–100
    pub used_percent: f64,
    /// ISO-8601, absent when the CLI reports no scheduled reset.
    pub resets_at: Option<String>,
}

impl AgyWindow {
    fn is_used(&self) -> bool {
        self.used_percent > 0.0
    }

    /// A reset time already in the past means the number no longer holds.
    fn has_reset_by(&self, now: DateTime<Utc>) -> bool {
        self.resets_at
            .as_deref()
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .is_some_and(|at| at.with_timezone(&Utc) <= now)
    }
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct AgyGroup {
    /// Short family label from the CLI, e.g. "Gemini", "Claude and GPT".
    pub name: String,
    pub five_hour: Option<AgyWindow>,
    pub weekly: Option<AgyWindow>,
}

impl AgyGroup {
    fn is_gemini(&self) -> bool {
        self.name.to_ascii_lowercase().contains("gemini")
    }

    fn has_windows(&self) -> bool {
        self.five_hour.is_some() || self.weekly.is_some()
    }

    fn is_used(&self) -> bool {
        self.five_hour.as_ref().is_some_and(AgyWindow::is_used)
            || self.weekly.as_ref().is_some_and(AgyWindow::is_used)
    }

    fn drop_reset_windows(mut self, now: DateTime<Utc>) -> Self {
        self.five_hour = self.five_hour.filter(|w| !w.has_reset_by(now));
        self.weekly = self.weekly.filter(|w| !w.has_reset_by(now));
        self
    }
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct AgyUsage {
    /// Gemini first, then the other families that have been used.
    pub groups: Vec<AgyGroup>,
    /// True when the latest CLI call failed and this is an older snapshot.
    pub is_stale: bool,
}

impl AgyUsage {
    /// The last good snapshot, served after a failed call. Windows whose reset
    /// time has passed are dropped: their old percentage would be wrong.
    fn into_stale(self, now: DateTime<Utc>) -> Option<Self> {
        let groups: Vec<AgyGroup> = self
            .groups
            .into_iter()
            .map(|g| g.drop_reset_windows(now))
            .filter(AgyGroup::has_windows)
            .collect();
        (!groups.is_empty()).then_some(Self { groups, is_stale: true })
    }
}

#[derive(Deserialize)]
struct UsageOutput {
    command: Option<UsageCommand>,
}

#[derive(Deserialize)]
struct UsageCommand {
    data: Option<UsageData>,
}

#[derive(Deserialize)]
struct UsageData {
    #[serde(default)]
    groups: Vec<Group>,
}

#[derive(Deserialize)]
struct Group {
    #[serde(default)]
    name: String,
    #[serde(default)]
    buckets: Vec<Bucket>,
}

impl Group {
    fn window(&self, kind: &str) -> Option<AgyWindow> {
        let bucket = self.buckets.iter().find(|b| b.window.as_deref() == Some(kind))?;
        let remaining = bucket.remaining_fraction?.clamp(0.0, 1.0);
        Some(AgyWindow {
            used_percent: (1.0 - remaining) * 100.0,
            resets_at: bucket.reset_time.clone().filter(|s| !s.is_empty()),
        })
    }

    /// "Gemini Models" → "Gemini", "Claude and GPT models" → "Claude and GPT".
    fn short_name(&self) -> String {
        let name = self.name.trim();
        let lower = name.to_ascii_lowercase();
        lower
            .strip_suffix(" models")
            .map(|rest| name[..rest.len()].to_string())
            .unwrap_or_else(|| name.to_string())
    }
}

#[derive(Deserialize)]
struct Bucket {
    window: Option<String>,
    remaining_fraction: Option<f64>,
    reset_time: Option<String>,
}

/// The last good snapshot and the outcome of the latest CLI call.
struct Cache {
    fetched_at: Instant,
    last_good: Option<AgyUsage>,
    last_call_failed: bool,
}

impl Cache {
    fn is_fresh(&self) -> bool {
        self.fetched_at.elapsed() < CACHE_TTL
    }

    /// After a failed call the last good snapshot is kept (flagged stale)
    /// rather than blanking the bars, re-checked against the clock each time.
    fn snapshot(&self) -> Option<AgyUsage> {
        let usage = self.last_good.clone()?;
        if self.last_call_failed {
            usage.into_stale(Utc::now())
        } else {
            Some(usage)
        }
    }
}

static CACHE: Mutex<Option<Cache>> = Mutex::new(None);

pub fn read_usage() -> Option<AgyUsage> {
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if !cache.as_ref().is_some_and(Cache::is_fresh) {
        let previous = cache.take().and_then(|c| c.last_good);
        let fresh = fetch().and_then(|json| parse_usage(&json));
        *cache = Some(Cache {
            fetched_at: Instant::now(),
            last_call_failed: fresh.is_none(),
            last_good: fresh.or(previous),
        });
    }
    cache.as_ref()?.snapshot()
}

fn agy_candidates() -> Vec<PathBuf> {
    let windows = cfg!(target_os = "windows");
    let name = if windows { "agy.exe" } else { "agy" };
    let env = CliSearchEnv::current();
    let mut dirs = env.search_dirs(windows);
    if let Some(home) = &env.home {
        dirs.push(home.join(".local/bin"));
    }
    if !windows {
        dirs.push(PathBuf::from("/opt/homebrew/bin"));
        dirs.push(PathBuf::from("/usr/local/bin"));
    }
    dirs.into_iter().map(|d| d.join(name)).collect()
}

fn find_cli_in(candidates: &[PathBuf]) -> Option<PathBuf> {
    candidates.iter().find(|p| p.is_file()).cloned()
}

/// True when the `agy` CLI binary exists in a known install location, even if
/// no local conversation `.db` files exist yet (e.g. Desktop-only or cloud
/// remote-agent users).
pub fn is_cli_available() -> bool {
    find_cli_in(&agy_candidates()).is_some()
}

fn fetch() -> Option<String> {
    let path = find_cli_in(&agy_candidates())?;
    let mut cmd = Command::new(&path);
    // No console window flashing on Windows, and a process group on Unix so a
    // timeout takes down anything the CLI spawned.
    prepare_cli_command(&mut cmd);
    let mut child = cmd
        .args(["usage", "--json"])
        .current_dir(std::env::temp_dir())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;

    let mut stdout = child.stdout.take()?;
    let reader = thread::spawn(move || {
        let mut buf = String::new();
        let _ = stdout.read_to_string(&mut buf);
        buf
    });

    let start = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(Some(_)) => return None,
            Ok(None) if start.elapsed() < CLI_TIMEOUT => thread::sleep(Duration::from_millis(100)),
            _ => {
                kill_process_tree(&mut child);
                eprintln!("[AGY] `agy usage` did not finish in {}s", CLI_TIMEOUT.as_secs());
                return None;
            }
        }
    }
    reader.join().ok()
}

fn parse_usage(json: &str) -> Option<AgyUsage> {
    let output: UsageOutput = serde_json::from_str(json).ok()?;
    let mut groups: Vec<AgyGroup> = output
        .command?
        .data?
        .groups
        .iter()
        .map(|g| AgyGroup {
            name: g.short_name(),
            five_hour: g.window("5h"),
            weekly: g.window("weekly"),
        })
        .filter(|g| g.has_windows() && (g.is_gemini() || g.is_used()))
        .collect();
    // Stable sort: Gemini first, the rest in CLI order.
    groups.sort_by_key(|g| !g.is_gemini());
    (!groups.is_empty()).then_some(AgyUsage { groups, is_stale: false })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"{"conversation_id":"","status":"SUCCESS","response":"...","command":{"name":"usage","data":{"groups":[
        {"name":"Gemini Models","buckets":[
            {"id":"gemini-weekly","window":"weekly","remaining_fraction":0.004576549865305424,"reset_time":"2026-12-13T08:46:06Z"},
            {"id":"gemini-5h","window":"5h","remaining_fraction":1,"reset_time":"2026-12-11T12:34:43Z"}]},
        {"name":"Claude and GPT models","buckets":[
            {"id":"3p-weekly","window":"weekly","remaining_fraction":0.77,"reset_time":"2026-12-12T18:36:19Z"},
            {"id":"3p-5h","window":"5h","remaining_fraction":1}]}]}}}"#;

    #[test]
    fn reads_gemini_and_used_groups() {
        let usage = parse_usage(SAMPLE).expect("usage");
        assert!(!usage.is_stale);
        assert_eq!(usage.groups.len(), 2);

        let gemini = &usage.groups[0];
        assert_eq!(gemini.name, "Gemini");
        let five = gemini.five_hour.as_ref().unwrap();
        assert_eq!(five.used_percent, 0.0);
        assert_eq!(five.resets_at.as_deref(), Some("2026-12-11T12:34:43Z"));
        let weekly = gemini.weekly.as_ref().unwrap();
        assert!((weekly.used_percent - 99.54).abs() < 0.01);
        assert_eq!(weekly.resets_at.as_deref(), Some("2026-12-13T08:46:06Z"));

        let third_party = &usage.groups[1];
        assert_eq!(third_party.name, "Claude and GPT");
        assert!((third_party.weekly.as_ref().unwrap().used_percent - 23.0).abs() < 0.01);
    }

    #[test]
    fn unused_non_gemini_group_is_hidden() {
        let json = r#"{"command":{"data":{"groups":[
            {"name":"Claude and GPT models","buckets":[{"window":"weekly","remaining_fraction":1},{"window":"5h","remaining_fraction":1}]},
            {"name":"Gemini Models","buckets":[{"window":"5h","remaining_fraction":1}]}]}}}"#;
        let usage = parse_usage(json).unwrap();
        assert_eq!(usage.groups.len(), 1);
        assert_eq!(usage.groups[0].name, "Gemini");
    }

    #[test]
    fn gemini_is_listed_first() {
        let json = r#"{"command":{"data":{"groups":[
            {"name":"Claude and GPT models","buckets":[{"window":"weekly","remaining_fraction":0.5}]},
            {"name":"Gemini Models","buckets":[{"window":"weekly","remaining_fraction":0.9}]}]}}}"#;
        let names: Vec<String> = parse_usage(json).unwrap().groups.into_iter().map(|g| g.name).collect();
        assert_eq!(names, ["Gemini", "Claude and GPT"]);
    }

    #[test]
    fn no_usable_group_or_bad_json_is_no_data() {
        let unused_only = r#"{"command":{"data":{"groups":[{"name":"Claude and GPT models","buckets":[{"window":"5h","remaining_fraction":1}]}]}}}"#;
        assert_eq!(parse_usage(unused_only), None);
        assert_eq!(parse_usage("not json"), None);
        assert_eq!(parse_usage(r#"{"status":"ERROR"}"#), None);
    }

    #[test]
    fn missing_reset_time_is_none() {
        let json = r#"{"command":{"data":{"groups":[{"name":"Gemini Models","buckets":[{"window":"5h","remaining_fraction":0.25,"reset_time":""}]}]}}}"#;
        let usage = parse_usage(json).unwrap();
        assert_eq!(
            usage.groups[0].five_hour,
            Some(AgyWindow { used_percent: 75.0, resets_at: None })
        );
        assert_eq!(usage.groups[0].weekly, None);
    }

    #[test]
    fn stale_snapshot_drops_windows_past_their_reset() {
        let usage = parse_usage(SAMPLE).unwrap();
        // After the Gemini 5h (12-11) and 3p weekly (12-12) resets, before the
        // Gemini weekly one (12-13 08:46).
        let now = DateTime::parse_from_rfc3339("2026-12-13T00:00:00Z").unwrap().with_timezone(&Utc);
        let stale = usage.into_stale(now).unwrap();
        assert!(stale.is_stale);
        assert_eq!(stale.groups.len(), 2);
        assert_eq!(stale.groups[0].five_hour, None);
        assert!(stale.groups[0].weekly.is_some());
        // 3p 5h has no reset time, so it stays.
        assert!(stale.groups[1].five_hour.is_some());
        assert_eq!(stale.groups[1].weekly, None);
    }

    #[test]
    fn stale_snapshot_with_every_window_reset_is_no_data() {
        let json = r#"{"command":{"data":{"groups":[{"name":"Gemini Models","buckets":[{"window":"5h","remaining_fraction":0.5,"reset_time":"2026-12-11T00:00:00Z"}]}]}}}"#;
        let now = DateTime::parse_from_rfc3339("2026-12-12T00:00:00Z").unwrap().with_timezone(&Utc);
        assert_eq!(parse_usage(json).unwrap().into_stale(now), None);
    }

    #[test]
    fn find_cli_in_returns_first_existing_file() {
        let dir = std::env::temp_dir().join(format!("agy-cli-find-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let missing = dir.join("missing-agy");
        let existing = dir.join("agy");
        std::fs::write(&existing, b"").unwrap();

        assert_eq!(find_cli_in(&[missing.clone(), dir.clone()]), None);
        assert_eq!(
            find_cli_in(&[missing, dir.clone(), existing.clone()]),
            Some(existing)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
