//! Antigravity CLI (`agy`) account quota, read from `agy usage --json`.
//!
//! Quota is grouped by model family, each group with a 5-hour and a weekly
//! bucket reported as a remaining fraction. Only the Gemini group is surfaced.
//! The JSON is the CLI's own output, not a documented contract, so every field
//! is optional and an unexpected shape degrades to "no data".

use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

const CLI_TIMEOUT: Duration = Duration::from_secs(20);
// `stats-updated` fires on every file-watcher refresh; the quota call goes
// over the network, so it is not repeated more often than this.
const CACHE_TTL: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct AgyWindow {
    /// 0–100
    pub used_percent: f64,
    /// ISO-8601, absent when the CLI reports no scheduled reset.
    pub resets_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct AgyUsage {
    pub five_hour: Option<AgyWindow>,
    pub weekly: Option<AgyWindow>,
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

#[derive(Deserialize)]
struct Bucket {
    window: Option<String>,
    remaining_fraction: Option<f64>,
    reset_time: Option<String>,
}

static CACHE: Mutex<Option<(Instant, Option<AgyUsage>)>> = Mutex::new(None);

pub fn read_usage() -> Option<AgyUsage> {
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, usage)) = cache.as_ref() {
        if at.elapsed() < CACHE_TTL {
            return usage.clone();
        }
    }
    let fresh = fetch().and_then(|json| parse_gemini(&json));
    // A failed call keeps the last good snapshot rather than blanking the bars.
    let usage = fresh.or_else(|| cache.as_ref().and_then(|(_, u)| u.clone()));
    *cache = Some((Instant::now(), usage.clone()));
    usage
}

fn agy_candidates() -> Vec<PathBuf> {
    let name = if cfg!(target_os = "windows") { "agy.exe" } else { "agy" };
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    if let Some(home) = dirs::home_dir() {
        dirs.push(home.join(".local/bin"));
    }
    if !cfg!(target_os = "windows") {
        dirs.push(PathBuf::from("/opt/homebrew/bin"));
        dirs.push(PathBuf::from("/usr/local/bin"));
    }
    dirs.into_iter().map(|d| d.join(name)).collect()
}

fn fetch() -> Option<String> {
    let path = agy_candidates().into_iter().find(|p| p.is_file())?;
    let mut child = Command::new(&path)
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
                let _ = child.kill();
                let _ = child.wait();
                eprintln!("[AGY] `agy usage` did not finish in {}s", CLI_TIMEOUT.as_secs());
                return None;
            }
        }
    }
    reader.join().ok()
}

fn parse_gemini(json: &str) -> Option<AgyUsage> {
    let output: UsageOutput = serde_json::from_str(json).ok()?;
    let group = output
        .command?
        .data?
        .groups
        .into_iter()
        .find(|g| g.name.to_ascii_lowercase().contains("gemini"))?;

    let window = |kind: &str| {
        group
            .buckets
            .iter()
            .find(|b| b.window.as_deref() == Some(kind))
            .and_then(|b| {
                let remaining = b.remaining_fraction?.clamp(0.0, 1.0);
                Some(AgyWindow {
                    used_percent: (1.0 - remaining) * 100.0,
                    resets_at: b.reset_time.clone().filter(|s| !s.is_empty()),
                })
            })
    };

    let usage = AgyUsage {
        five_hour: window("5h"),
        weekly: window("weekly"),
    };
    (usage.five_hour.is_some() || usage.weekly.is_some()).then_some(usage)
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
    fn reads_only_the_gemini_group() {
        let usage = parse_gemini(SAMPLE).expect("gemini group");
        let five = usage.five_hour.unwrap();
        assert_eq!(five.used_percent, 0.0);
        assert_eq!(five.resets_at.as_deref(), Some("2026-12-11T12:34:43Z"));
        let weekly = usage.weekly.unwrap();
        assert!((weekly.used_percent - 99.54).abs() < 0.01);
        assert_eq!(weekly.resets_at.as_deref(), Some("2026-12-13T08:46:06Z"));
    }

    #[test]
    fn missing_gemini_group_or_bad_json_is_no_data() {
        let no_gemini = r#"{"command":{"data":{"groups":[{"name":"Claude and GPT models","buckets":[{"window":"5h","remaining_fraction":1}]}]}}}"#;
        assert_eq!(parse_gemini(no_gemini), None);
        assert_eq!(parse_gemini("not json"), None);
        assert_eq!(parse_gemini(r#"{"status":"ERROR"}"#), None);
    }

    #[test]
    fn missing_reset_time_is_none() {
        let json = r#"{"command":{"data":{"groups":[{"name":"Gemini Models","buckets":[{"window":"5h","remaining_fraction":0.25,"reset_time":""}]}]}}}"#;
        let usage = parse_gemini(json).unwrap();
        assert_eq!(usage.five_hour, Some(AgyWindow { used_percent: 75.0, resets_at: None }));
        assert_eq!(usage.weekly, None);
    }
}
