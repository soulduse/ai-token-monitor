mod agy_usage;
mod ai_translate;
mod cli_translate;
mod commands;
mod fx_rates;
mod hydration;
mod oauth_usage;
mod providers;
mod system_region;
mod teamai_usage;
mod url_metadata;
mod webhooks;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::thread;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// When true, the window will not auto-hide on focus loss (e.g. during dialog).
pub(crate) static DIALOG_OPEN: AtomicBool = AtomicBool::new(false);

/// Timestamp (ms) when the window was last shown — prevents immediate focus-loss hide.
static LAST_SHOWN_MS: AtomicU64 = AtomicU64::new(0);

/// Timestamp (ms) of the last frontend heartbeat. The frontend beats on an
/// interval and on every visibilitychange→visible. If the window is shown and
/// no beat arrives shortly after, the webview's content process is dead
/// (WKWebView renders solid white and all JS stops) — we then reload it.
static WEBVIEW_HEARTBEAT_MS: AtomicU64 = AtomicU64::new(0);

/// Process start time — the watchdog never reloads during the cold-start
/// window, when heavy first-parse CPU contention can delay ping round-trips.
static PROCESS_START: OnceLock<Instant> = OnceLock::new();

/// Stores a deep-link URL that arrived before the frontend was ready (cold start).
/// The frontend can retrieve it via the `get_pending_deep_link` command.
static PENDING_DEEP_LINK: Mutex<Option<String>> = Mutex::new(None);

/// Set to true when the single-instance callback has already emitted the deep-link URL,
/// so the setup block doesn't store a duplicate into PENDING_DEEP_LINK.
static DEEP_LINK_EMITTED: AtomicBool = AtomicBool::new(false);
use notify::{Event, EventKind, RecursiveMode, Watcher};
use serde::{Deserialize, Serialize};
use tauri::tray::TrayIconBuilder;
use tauri::{Emitter, Manager};

use providers::traits::TokenProvider;
use providers::types::UserPreferences;

use std::collections::HashMap;

struct WindowAlertState {
    window_id: String,
    fired_thresholds: Vec<u32>,
    prev_utilization: f64,
}

struct AlertState {
    windows: HashMap<String, WindowAlertState>,
    last_notification_at: Option<Instant>,
}

static ALERT_STATE: Mutex<Option<AlertState>> = Mutex::new(None);

/// Check OAuth usage thresholds and fire OS notifications + webhooks for newly crossed thresholds.
fn check_and_fire_alerts(app_handle: &tauri::AppHandle) {
    let prefs = commands::get_preferences();
    if !prefs.usage_alerts_enabled {
        return;
    }

    let usage = match oauth_usage::get_cached_usage() {
        Some(u) => u,
        None => return,
    };

    let webhook_config = prefs.webhook_config.clone();
    let thresholds: Vec<u32> = webhook_config
        .as_ref()
        .map(|c| c.thresholds.clone())
        .unwrap_or_else(|| vec![50, 80, 90]);

    let has_webhooks = webhook_config
        .as_ref()
        .map(|c| c.discord_enabled || c.slack_enabled || c.telegram_enabled)
        .unwrap_or(false);

    // Determine which windows to monitor
    let monitored = webhook_config
        .as_ref()
        .map(|c| &c.monitored_windows)
        .cloned()
        .unwrap_or_default();

    // Build list of (name, utilization, window_id, resets_at) for each monitored window.
    // window_id combines the window name with resets_at (truncated to hour) so that:
    //   - It changes when the usage window resets → clears fired_thresholds
    //   - It doesn't change on minor timestamp drift within the same window
    // Name is Cow so it can hold both the fixed &'static labels and the
    // per-model "Weekly {model}" strings built at runtime without leaking.
    let mut windows_to_check: Vec<(std::borrow::Cow<'static, str>, f64, String, Option<String>)> =
        Vec::new();

    // Truncate resets_at to hour to avoid spurious resets from second-level drift.
    // resets_at is optional — a window with no scheduled reset still needs a
    // stable id, so fall back to a fixed marker instead of the timestamp.
    fn stable_window_id(name: &str, resets_at: Option<&str>) -> String {
        match resets_at {
            // Take first 13 chars of ISO timestamp (e.g. "2026-04-03T11") for hour-level stability
            Some(ts) => format!("{}:{}", name, &ts[..ts.len().min(13)]),
            None => format!("{}:none", name),
        }
    }

    if monitored.five_hour {
        if let Some(w) = &usage.five_hour {
            windows_to_check.push(("Session (5h)".into(), w.utilization, stable_window_id("5h", w.resets_at.as_deref()), w.resets_at.clone()));
        }
    }
    if monitored.seven_day {
        if let Some(w) = &usage.seven_day {
            windows_to_check.push(("Weekly".into(), w.utilization, stable_window_id("7d", w.resets_at.as_deref()), w.resets_at.clone()));
        }
    }
    // Per-model weekly limits (Sonnet/Opus/Fable/...) now arrive in the API's
    // `limits` array and are surfaced via `seven_day_models`; the legacy
    // `seven_day_sonnet`/`seven_day_opus` fields are permanently null. Drive
    // alerts off the live list so newly-introduced scoped models (e.g. Fable)
    // are covered too. Sonnet/Opus keep their dedicated opt-in toggles; any
    // other scoped model rides on the general weekly toggle.
    for m in &usage.seven_day_models {
        let enabled = match m.model.as_str() {
            "Sonnet" => monitored.seven_day_sonnet,
            "Opus" => monitored.seven_day_opus,
            _ => monitored.seven_day,
        };
        if !enabled {
            continue;
        }
        let name = format!("Weekly {}", m.model);
        let id = stable_window_id(&format!("7d-{}", m.model), m.window.resets_at.as_deref());
        windows_to_check.push((
            std::borrow::Cow::Owned(name),
            m.window.utilization,
            id,
            m.window.resets_at.clone(),
        ));
    }
    if monitored.extra_usage {
        if let Some(w) = &usage.extra_usage {
            if w.is_enabled {
                // Extra usage resets monthly; use monthly_limit as part of ID
                windows_to_check.push(("Extra Usage".into(), w.utilization, format!("extra:{}", w.monthly_limit), None));
            }
        }
    }

    if windows_to_check.is_empty() {
        return;
    }

    let mut state_guard = match ALERT_STATE.lock() {
        Ok(g) => g,
        Err(_) => return,
    };

    let state = state_guard.get_or_insert_with(|| AlertState {
        windows: HashMap::new(),
        last_notification_at: None,
    });

    // Cooldown: at least 60 seconds between notifications
    let cooldown_ok = state
        .last_notification_at
        .map(|last| last.elapsed().as_secs() >= 60)
        .unwrap_or(true);

    let mut webhook_alerts: Vec<webhooks::WebhookAlertType> = Vec::new();
    let mut os_notification: Option<(String, String)> = None;

    for (name, utilization, window_id, resets_at) in &windows_to_check {
        let win_state = state
            .windows
            .entry(name.to_string())
            .or_insert_with(|| WindowAlertState {
                window_id: window_id.clone(),
                fired_thresholds: Vec::new(),
                prev_utilization: 0.0,
            });

        // Reset detection: if window changed or utilization dropped to ~0
        if win_state.window_id != *window_id {
            // Check if this is a reset (prev was > 0)
            let was_active = win_state.prev_utilization > 5.0;
            win_state.window_id = window_id.clone();
            win_state.fired_thresholds.clear();

            if was_active
                && has_webhooks
                && webhook_config.as_ref().map(|c| c.notify_on_reset).unwrap_or(false)
            {
                webhook_alerts.push(webhooks::WebhookAlertType::ResetCompleted {
                    window_name: name.to_string(),
                });
            }
        }

        win_state.prev_utilization = *utilization;

        // Find newly crossed thresholds
        let new_thresholds: Vec<u32> = thresholds
            .iter()
            .filter(|&&t| *utilization >= t as f64)
            .filter(|t| !win_state.fired_thresholds.contains(t))
            .copied()
            .collect();

        if new_thresholds.is_empty() {
            continue;
        }

        if !cooldown_ok {
            continue;
        }

        let highest = new_thresholds.iter().copied().max().unwrap_or(50);

        // Mark ALL crossed thresholds as fired to prevent re-sending lower ones
        // on subsequent polls while usage remains high. Only the highest is sent.
        for t in &new_thresholds {
            if !win_state.fired_thresholds.contains(t) {
                win_state.fired_thresholds.push(*t);
            }
        }

        // OS notification (only for five_hour to avoid spam, or if it's the highest alert)
        if *name == "Session (5h)" || os_notification.is_none() {
            let body = if highest >= 90 {
                format!("{} usage at {:.0}% — may be throttled soon", name, utilization)
            } else {
                format!("{} usage at {:.0}%", name, utilization)
            };
            os_notification = Some(("AI Token Monitor".to_string(), body));
        }

        // Webhook alerts for all monitored windows
        if has_webhooks {
            webhook_alerts.push(webhooks::WebhookAlertType::ThresholdCrossed {
                window_name: name.to_string(),
                utilization: *utilization,
                threshold: highest,
                resets_at: resets_at.clone(),
            });
        }
    }

    // Fire OS notification
    if let Some((title, body)) = os_notification {
        use tauri_plugin_notification::NotificationExt;
        let _ = app_handle
            .notification()
            .builder()
            .title(&title)
            .body(&body)
            .show();
        state.last_notification_at = Some(Instant::now());
    }

    // Fire webhook alerts asynchronously
    if !webhook_alerts.is_empty() {
        if let Some(config) = webhook_config {
            tauri::async_runtime::spawn(async move {
                let secrets = match commands::get_ai_keys() {
                    Some(s) => s,
                    None => return,
                };
                for alert in webhook_alerts {
                    webhooks::send_webhook_alerts(&config, &secrets, &alert).await;
                }
            });
        }
    }
}


/// Last tray cost persisted to disk so a fresh launch can show it instantly.
/// Display-only: it never feeds back into any aggregation — the real number
/// is always recomputed from the JSONL logs, so tokens spent while the app
/// was closed or during the cold-start parse are fully counted the moment
/// the first parse lands.
#[derive(Serialize, Deserialize)]
struct TrayCostSnapshot {
    date: String,
    cost: f64,
}

fn tray_snapshot_path() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_default()
        .join(".claude")
        .join("ai-token-monitor-tray-cost.json")
}

fn load_tray_snapshot(today: &str) -> Option<f64> {
    let snap: TrayCostSnapshot =
        serde_json::from_str(&std::fs::read_to_string(tray_snapshot_path()).ok()?).ok()?;
    // Yesterday's snapshot is not an estimate for today — today starts at $0.
    (snap.date == today).then_some(snap.cost)
}

fn save_tray_snapshot(today: &str, cost: f64) {
    let snap = TrayCostSnapshot { date: today.to_string(), cost };
    if let Ok(json) = serde_json::to_string(&snap) {
        let _ = std::fs::write(tray_snapshot_path(), json);
    }
}

pub fn update_tray_title(app_handle: &tauri::AppHandle) {
    let prefs_path = dirs::home_dir()
        .unwrap_or_default()
        .join(".claude")
        .join("ai-token-monitor-prefs.json");
    let prefs: UserPreferences = std::fs::read_to_string(&prefs_path)
        .ok()
        .and_then(|c| serde_json::from_str(&c).ok())
        .unwrap_or_default();

    let (title, tooltip) = if !prefs.show_tray_cost {
        (String::new(), "AI Token Monitor".to_string())
    } else {
        let today = chrono::Local::now().format("%Y-%m-%d").to_string();

        fn today_cost_of(stats: &Option<providers::types::AllStats>, today: &str) -> f64 {
            stats
                .as_ref()
                .and_then(|s| s.daily.iter().find(|d| d.date == today).map(|d| d.cost_usd))
                .unwrap_or(0.0)
        }

        // (warm, cost) per provider — a disabled provider counts as warm so it
        // never blocks the snapshot handoff below.
        let claude_stats = providers::claude_code::get_cached_stats();
        let (claude_warm, claude_cost) = (claude_stats.is_some(), today_cost_of(&claude_stats, &today));

        let (codex_warm, codex_cost) = if prefs.include_codex {
            let s = providers::codex::get_cached_stats();
            (s.is_some(), today_cost_of(&s, &today))
        } else {
            (true, 0.0)
        };

        let (opencode_warm, opencode_cost) = if prefs.include_opencode {
            let s = providers::opencode::get_cached_stats();
            (s.is_some(), today_cost_of(&s, &today))
        } else {
            (true, 0.0)
        };

        let (kimi_warm, kimi_cost) = if prefs.include_kimi {
            let s = providers::kimi::get_cached_stats();
            (s.is_some(), today_cost_of(&s, &today))
        } else {
            (true, 0.0)
        };

        let (glm_warm, glm_cost) = if prefs.include_glm {
            let s = providers::glm::get_cached_stats();
            (s.is_some(), today_cost_of(&s, &today))
        } else {
            (true, 0.0)
        };

        let (gjc_warm, gjc_cost) = if prefs.include_gjc {
            let s = providers::gjc::get_cached_stats();
            (s.is_some(), today_cost_of(&s, &today))
        } else {
            (true, 0.0)
        };

        let (grok_warm, grok_cost) = if prefs.include_grok {
            let s = providers::grok::get_cached_stats();
            (s.is_some(), today_cost_of(&s, &today))
        } else {
            (true, 0.0)
        };

        let (kiro_warm, kiro_cost) = if prefs.include_kiro {
            let s = providers::kiro::get_cached_stats();
            (s.is_some(), today_cost_of(&s, &today))
        } else {
            (true, 0.0)
        };

        let (omo_warm, omo_cost) = if prefs.include_omo {
            let s = providers::omo::get_cached_stats();
            (s.is_some(), today_cost_of(&s, &today))
        } else {
            (true, 0.0)
        };

        let (pi_warm, pi_cost) = if prefs.include_pi {
            let s = providers::pi::get_cached_stats();
            (s.is_some(), today_cost_of(&s, &today))
        } else {
            (true, 0.0)
        };

        let (omp_warm, omp_cost) = if prefs.include_omp {
            let s = providers::omp::get_cached_stats();
            (s.is_some(), today_cost_of(&s, &today))
        } else {
            (true, 0.0)
        };

        let (agy_warm, agy_cost) = if prefs.include_agy {
            let s = providers::agy::get_cached_stats();
            (s.is_some(), today_cost_of(&s, &today))
        } else {
            (true, 0.0)
        };

        let (hermes_warm, hermes_cost) = if prefs.include_hermes {
            let s = providers::hermes::get_cached_stats();
            (s.is_some(), today_cost_of(&s, &today))
        } else {
            (true, 0.0)
        };

        let (gemini_warm, gemini_cost) = if prefs.include_gemini {
            let s = providers::gemini::get_cached_stats();
            (s.is_some(), today_cost_of(&s, &today))
        } else {
            (true, 0.0)
        };

        let computed = claude_cost
            + codex_cost
            + opencode_cost
            + kimi_cost
            + glm_cost
            + gjc_cost
            + grok_cost
            + kiro_cost
            + omo_cost
            + pi_cost
            + agy_cost
            + omp_cost
            + hermes_cost
            + gemini_cost;
        let warm = claude_warm
            && codex_warm
            && opencode_warm
            && kimi_warm
            && glm_warm
            && gjc_warm
            && grok_warm
            && kiro_warm
            && omo_warm
            && pi_warm
            && agy_warm
            && omp_warm
            && hermes_warm
            && gemini_warm;

        let today_cost = if warm {
            // Every enabled provider has parsed — this is the real number.
            // Persist it so the next launch never shows $0.00.
            save_tray_snapshot(&today, computed);
            computed
        } else {
            // Cold/partial start: the JSONL parse hasn't finished, so `computed`
            // is an undercount. A day's cost only grows, so the better estimate
            // is whichever is larger: the partial sum or the last persisted
            // value from earlier today. Display-only — never saved.
            computed.max(load_tray_snapshot(&today).unwrap_or(0.0))
        };
        let cost_str = if today_cost >= 1.0 {
            format!("${:.0}", today_cost)
        } else {
            format!("${:.2}", today_cost)
        };
        let tooltip_str = format!("AI Token Monitor - Today: {}", cost_str);
        (cost_str, tooltip_str)
    };

    // Dispatch AppKit tray operations to main thread to avoid crash
    let handle = app_handle.clone();
    let _ = app_handle.run_on_main_thread(move || {
        if let Some(tray) = handle.tray_by_id("main-tray") {
            #[cfg(target_os = "macos")]
            let _ = tray.set_title(Some(&title));
            let _ = tray.set_tooltip(Some(&tooltip));
        }
    });
}

fn get_all_watch_dirs() -> Vec<PathBuf> {
    let prefs = commands::get_preferences();
    let home = dirs::home_dir().unwrap_or_default();
    let expand = |d: &str| -> PathBuf {
        if let Some(rest) = d.strip_prefix("~/") { home.join(rest) } else { PathBuf::from(d) }
    };
    let mut dirs: Vec<PathBuf> = prefs.config_dirs.iter().map(|d| expand(d).join("projects")).collect();

    // Add Codex session directories from preferences
    // Always include ~/.codex because CodexProvider::new() unconditionally prepends it
    let default_codex = home.join(".codex");
    let mut codex_seen: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    for codex_dir in &prefs.codex_dirs {
        let expanded = expand(codex_dir);
        let canonical = expanded.canonicalize().unwrap_or_else(|_| expanded.clone());
        codex_seen.insert(canonical);
        dirs.push(expanded.join("sessions"));
        dirs.push(expanded.join("archived_sessions"));
    }
    let default_canonical = default_codex.canonicalize().unwrap_or_else(|_| default_codex.clone());
    if !codex_seen.contains(&default_canonical) {
        dirs.push(default_codex.join("sessions"));
        dirs.push(default_codex.join("archived_sessions"));
    }

    // Add OpenCode data directory
    let opencode_provider = providers::opencode::OpenCodeProvider::new();
    if opencode_provider.is_available() {
        dirs.push(opencode_provider.data_dir.clone());
    }

    // Add Kimi session directory
    let kimi_sessions = home.join(".kimi").join("sessions");
    if kimi_sessions.exists() {
        dirs.push(kimi_sessions);
    }

    // Grok: watch the provider's own dirs so GROK_HOME is honoured. `logs`
    // carries tokens and billing; `sessions` carries model/project metadata
    // that may arrive after the matching inference_done line.
    //
    // Gated on include_grok, unlike the session-based providers above: Grok's
    // log is mostly trace chatter (~92% of lines carry no tokens) written tens
    // of times a minute while the CLI runs. Watching it when the source is off
    // would fire the debounced refresh — which invalidates and re-parses *every*
    // provider, including Codex's ~175k session files — for nothing.
    if providers::grok::platform_supported() && prefs.include_grok {
        let grok = providers::grok::GrokProvider::new();
        let grok_logs = grok.logs_dir();
        if grok_logs.exists() {
            dirs.push(grok_logs);
        }
        let grok_sessions = grok.session_root();
        if grok_sessions.exists() {
            dirs.push(grok_sessions);
        }
    }

    // Add Kiro's interactive session store. The sibling `.jsonl` message log
    // is rewritten constantly, but only the `.json` carries usage, and both
    // live here — the debounce absorbs the extra wakeups.
    let kiro_sessions = home.join(".kiro").join("sessions").join("cli");
    if kiro_sessions.exists() {
        dirs.push(kiro_sessions);
    }

    // Add GLM session directories (future)
    let glm_sessions = home.join(".glm").join("sessions");
    if glm_sessions.exists() {
        dirs.push(glm_sessions);
    }
    let zhipu_sessions = home.join(".zhipu").join("sessions");
    if zhipu_sessions.exists() {
        dirs.push(zhipu_sessions);
    }

    // Add GJC session directories
    for gjc_dir in &prefs.gjc_dirs {
        let sessions = expand(gjc_dir).join("agent").join("sessions");
        if sessions.exists() {
            dirs.push(sessions);
        }
    }
    let default_gjc = home.join(".gjc").join("agent").join("sessions");
    if default_gjc.exists() && !dirs.contains(&default_gjc) {
        dirs.push(default_gjc);
    }

    // OmO: watch only the main session dirs — the sessions root (honours
    // OMO_CODING_AGENT_DIR), the OmO Desktop sessions root
    // (~/.omo/desktop/userdata/omo-sessions, recursive; picked up by the
    // periodic re-read below once it appears) plus a custom flat session dir
    // (OMO_CODING_AGENT_SESSION_DIR / settings `sessionDir`) when set.
    // Subagent sessions under <project>/.omo/senpi-task/children are not
    // watched: the provider re-stats a project's children whenever that
    // project's main session file changes. Gated on include_omo like Grok,
    // since OmO appends on every message and each event re-parses every
    // provider.
    if prefs.include_omo {
        dirs.extend(providers::omo::watch_dirs());
    }

    // Pi: sessions root (honours PI_CODING_AGENT_DIR) plus a custom flat
    // session dir (PI_CODING_AGENT_SESSION_DIR / settings `sessionDir`),
    // gated on include_pi for the same reason as OmO.
    if prefs.include_pi {
        dirs.extend(providers::pi::watch_dirs());
    }

    // Antigravity CLI: one SQLite db (+ WAL) per conversation in a flat
    // conversations dir; gated like Pi.
    if prefs.include_agy {
        dirs.extend(providers::agy::watch_dirs());
    }

    // omp (oh-my-pi): every sessions root (~/.omp default + profiles, XDG
    // tree). Watched recursively so subagent transcripts inside a session's
    // artifact dir refresh on their own; gated like Pi.
    if prefs.include_omp {
        dirs.extend(providers::omp::watch_dirs());
    }

    // Hermes Agent keeps a SQLite db (+ WAL sidecar) in its home dir
    // ($HERMES_HOME, default ~/.hermes) and in each profiles/<name> dir.
    // Gated on include_hermes like OmO: these dirs also hold config/plugins,
    // so watching them unconditionally would re-parse every provider on
    // unrelated writes.
    if prefs.include_hermes {
        for hermes_dir in providers::hermes::db_dirs() {
            if hermes_dir.exists() && !dirs.contains(&hermes_dir) {
                dirs.push(hermes_dir);
            }
        }
    }

    // Gemini CLI: `<home>/tmp` holds every project's chat recordings (plus
    // shell history and checkpoints). Gated on include_gemini like OmO, since
    // the CLI rewrites these on every turn and each event re-parses every
    // provider.
    if prefs.include_gemini {
        let gemini = providers::gemini::GeminiProvider::new(prefs.gemini_dirs.clone());
        for root in gemini.tmp_roots() {
            if root.exists() {
                dirs.push(root);
            }
        }
    }

    dirs
}

/// Hermes keeps its db at the top of its home dir, which also holds the
/// installed agent repo and venv (`$HERMES_HOME/hermes-agent`), and of each
/// profile dir, which holds that profile's skills, sessions and caches.
/// Watching them recursively would re-parse every provider on `hermes update`
/// and, on Linux, spend an inotify watch per venv subdirectory. Pi/OmO custom
/// session dirs are flat, and a broad setting (`sessionDir: "~"`) must not
/// watch a whole tree.
fn watch_mode(dir: &Path) -> RecursiveMode {
    let flat_session_dir = |d: Option<PathBuf>| d.is_some_and(|d| d == dir);
    if providers::hermes::is_db_dir(dir, &[providers::hermes::hermes_home()])
        || flat_session_dir(providers::pi::flat_watch_dir())
        || flat_session_dir(providers::omo::flat_watch_dir())
    {
        RecursiveMode::NonRecursive
    } else {
        RecursiveMode::Recursive
    }
}

/// Whether a changed file can carry usage. Directly under Hermes' home or a
/// profile dir only the state db counts: the gateway re-stamps
/// `gateway_state.json` every minute and plugins keep their own `.db` files
/// there, and each event re-parses every provider. `hermes_homes` holds the
/// configured and canonical spellings, since FSEvents reports resolved paths.
fn is_stats_change(path: &Path, hermes_homes: &[PathBuf]) -> bool {
    if path
        .parent()
        .is_some_and(|dir| providers::hermes::is_db_dir(dir, hermes_homes))
    {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        return name == "state.db" || name == "state.db-wal";
    }
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    ext == "jsonl" || ext == "json" || ext == "db" || ext == "db-wal"
}

fn start_file_watcher(app_handle: tauri::AppHandle) {
    thread::spawn(move || {
        let (tx, rx) = mpsc::channel();

        let hermes_home = providers::hermes::hermes_home();
        let hermes_homes: Vec<PathBuf> = std::iter::once(hermes_home.clone())
            .chain(hermes_home.canonicalize().ok())
            .collect();
        let mut watcher = match notify::recommended_watcher(move |res: Result<Event, _>| {
            if let Ok(event) = res {
                if matches!(event.kind, EventKind::Modify(_) | EventKind::Create(_)) {
                    let dominated = event
                        .paths
                        .iter()
                        .any(|p| is_stats_change(p, &hermes_homes));
                    if dominated {
                        let _ = tx.send(());
                    }
                }
            }
        }) {
            Ok(w) => w,
            Err(_) => return,
        };

        let mut watched_dirs: Vec<PathBuf> = Vec::new();
        for dir in get_all_watch_dirs() {
            if dir.exists() {
                let _ = watcher.watch(&dir, watch_mode(&dir));
                watched_dirs.push(dir);
            }
        }

        // Adaptive debounce: escalate during burst activity. Long-running agent
        // sessions append to their JSONL every few seconds, so a short burst window
        // just re-parses the same hot files over and over — 30s keeps the tray at
        // most half a minute stale while cutting parse cycles by 3x.
        let mut recent_triggers: Vec<std::time::Instant> = Vec::new();
        let base_debounce = std::time::Duration::from_secs(2);
        let burst_debounce = std::time::Duration::from_secs(30);

        loop {
            match rx.recv_timeout(std::time::Duration::from_secs(60)) {
                Ok(()) => {
                    // Detect burst: count triggers in last 10 seconds
                    let now = std::time::Instant::now();
                    recent_triggers
                        .retain(|t| now.duration_since(*t) < std::time::Duration::from_secs(10));
                    recent_triggers.push(now);

                    let debounce = if recent_triggers.len() >= 3 {
                        burst_debounce
                    } else {
                        base_debounce
                    };

                    // Debounce: drain events for the debounce duration
                    loop {
                        match rx.recv_timeout(debounce) {
                            Ok(()) => continue,
                            Err(mpsc::RecvTimeoutError::Timeout) => break,
                            Err(mpsc::RecvTimeoutError::Disconnected) => return,
                        }
                    }
                    eprintln!(
                        "[WATCH] file changed (debounce={}s), invalidating cache",
                        debounce.as_secs()
                    );
                    providers::claude_code::invalidate_stats_cache();
                    providers::codex::invalidate_stats_cache();
                    providers::opencode::invalidate_stats_cache();
                    providers::kimi::invalidate_stats_cache();
                    providers::glm::invalidate_stats_cache();
                    providers::gjc::invalidate_stats_cache();
                    providers::grok::invalidate_stats_cache();
                    providers::kiro::invalidate_stats_cache();
                    providers::omo::invalidate_stats_cache();
                    providers::pi::invalidate_stats_cache();
                    providers::agy::invalidate_stats_cache();
                    providers::omp::invalidate_stats_cache();
                    providers::gemini::invalidate_stats_cache();
                    providers::hermes::invalidate_stats_cache();
                    // Re-parse in background, then notify the frontend. Emitting only
                    // after the parse completes means the frontend's get_*_stats calls
                    // hit the warm cache instead of racing this thread and parsing the
                    // same files a second time.
                    let app_for_refresh = app_handle.clone();
                    thread::spawn(move || {
                        let prefs = commands::get_preferences();
                        let provider = providers::claude_code::ClaudeCodeProvider::new(prefs.config_dirs.clone());
                        let _ = provider.fetch_stats();
                        if prefs.include_codex {
                            let _ = providers::codex::CodexProvider::new(prefs.codex_dirs.clone()).fetch_stats();
                        }
                        if prefs.include_opencode {
                            let _ = providers::opencode::OpenCodeProvider::new().fetch_stats();
                        }
                        if prefs.include_kimi {
                            let _ = providers::kimi::KimiProvider::new().fetch_stats();
                        }
                        if prefs.include_glm {
                            let _ = providers::glm::GlmProvider::new().fetch_stats();
                        }
                        if prefs.include_gjc {
                            let _ = providers::gjc::GjcProvider::new(prefs.gjc_dirs.clone()).fetch_stats();
                        }
                        if prefs.include_grok {
                            let _ = providers::grok::GrokProvider::new().fetch_stats();
                        }
                        if prefs.include_kiro {
                            let _ = providers::kiro::KiroProvider::new().fetch_stats();
                        }
                        if prefs.include_omo {
                            let _ = providers::omo::OmoProvider::new().fetch_stats();
                        }
                        if prefs.include_pi {
                            let _ = providers::pi::PiProvider::new().fetch_stats();
                        }
                        if prefs.include_agy {
                            let _ = providers::agy::AgyProvider::new().fetch_stats();
                        }
                        if prefs.include_omp {
                            let _ = providers::omp::OmpProvider::new().fetch_stats();
                        }
                        if prefs.include_hermes {
                            let _ = providers::hermes::HermesProvider::new().fetch_stats();
                        }
                        if prefs.include_gemini {
                            let _ = providers::gemini::GeminiProvider::new(prefs.gemini_dirs.clone()).fetch_stats();
                        }
                        update_tray_title(&app_for_refresh);
                        let _ = app_for_refresh.emit("stats-updated", ());
                    });
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    // Re-read watch dirs and update if changed
                    let new_watch: Vec<PathBuf> = get_all_watch_dirs()
                        .into_iter()
                        .filter(|p| p.exists())
                        .collect();
                    if new_watch != watched_dirs {
                        for dir in &watched_dirs {
                            let _ = watcher.unwatch(dir);
                        }
                        for dir in &new_watch {
                            let _ = watcher.watch(dir, watch_mode(dir));
                        }
                        watched_dirs = new_watch;
                        providers::claude_code::invalidate_stats_cache();
                        providers::codex::invalidate_stats_cache();
                        providers::opencode::invalidate_stats_cache();
                        providers::kimi::invalidate_stats_cache();
                        providers::glm::invalidate_stats_cache();
                        providers::gjc::invalidate_stats_cache();
                        providers::grok::invalidate_stats_cache();
                        providers::kiro::invalidate_stats_cache();
                        providers::omo::invalidate_stats_cache();
                        providers::pi::invalidate_stats_cache();
                        providers::agy::invalidate_stats_cache();
                        providers::omp::invalidate_stats_cache();
                        providers::gemini::invalidate_stats_cache();
                        providers::hermes::invalidate_stats_cache();
                        let _ = app_handle.emit("stats-updated", ());
                    }
                    update_tray_title(&app_handle);
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
    });
}

/// Bring the app to the foreground so WKWebView renders and input methods
/// (Korean/CJK IME composition) work — both require an active app.
/// Required on macOS 26 Tahoe where the app runs as Accessory policy
/// and won't auto-activate — without this the window appears but content is white.
#[cfg(target_os = "macos")]
fn activate_app() {
    #[allow(deprecated)]
    use cocoa::appkit::NSApplication;
    // `YES` rather than a bare `true`: objc types BOOL as `bool` on arm64 but
    // as `i8` on x86_64, so a literal only compiles for one of the two targets.
    #[allow(deprecated)]
    use cocoa::base::{nil, YES};
    unsafe {
        #[allow(deprecated)]
        let ns_app = NSApplication::sharedApplication(nil);
        #[allow(deprecated)]
        ns_app.activateIgnoringOtherApps_(YES);
    }
}

/// Check if the current Space is a fullscreen Space.
/// Uses NSApplication's currentSystemPresentationOptions.
#[cfg(target_os = "macos")]
fn is_fullscreen_space() -> bool {
    use objc::{msg_send, sel, sel_impl};
    unsafe {
        #[allow(deprecated)]
        let ns_app: cocoa::base::id =
            msg_send![objc::class!(NSApplication), sharedApplication];
        let options: u64 = msg_send![ns_app, currentSystemPresentationOptions];
        // NSApplicationPresentationFullScreen = 1 << 10
        (options & (1 << 10)) != 0
    }
}

/// Check if our app is still the frontmost (active) application.
/// System panels like the emoji picker steal window focus but keep the app active.
#[cfg(target_os = "macos")]
fn is_app_active() -> bool {
    #[allow(deprecated)]
    use cocoa::appkit::NSApplication;
    #[allow(deprecated)]
    use cocoa::base::nil;
    use objc::{msg_send, sel, sel_impl};
    unsafe {
        #[allow(deprecated)]
        let ns_app = NSApplication::sharedApplication(nil);
        let active: bool = msg_send![ns_app, isActive];
        active
    }
}

/// macOS window levels (from NSWindow.h)
#[cfg(target_os = "macos")]
const NS_FLOATING_WINDOW_LEVEL: i64 = 3;
#[cfg(target_os = "macos")]
const NS_STATUS_WINDOW_LEVEL: i64 = 25;

/// Temporarily lower window level so system panels (emoji picker) can appear above us.
#[cfg(target_os = "macos")]
fn lower_window_level(window: &tauri::WebviewWindow) {
    #[allow(deprecated)]
    use cocoa::appkit::NSWindow;
    if let Ok(ns_win) = window.ns_window() {
        unsafe {
            #[allow(deprecated)]
            let ns_win = ns_win as cocoa::base::id;
            #[allow(deprecated)]
            ns_win.setLevel_(NS_FLOATING_WINDOW_LEVEL);
        }
    }
}

/// Promote NSWindow to a custom NSPanel subclass for fullscreen overlay support.
/// Must be called once at startup. The NonActivatingPanel style mask bit (1 << 7)
/// tells the fullscreen compositor to render this panel above fullscreen apps.
/// The custom subclass overrides canBecomeKeyWindow → YES for WKWebView rendering.
#[cfg(target_os = "macos")]
fn promote_to_panel(window: &tauri::WebviewWindow) {
    use objc::runtime::{Class, Object, Sel, BOOL, YES};
    use objc::{msg_send, sel, sel_impl};
    use std::sync::Once;

    extern "C" {
        fn object_setClass(obj: *mut Object, cls: *const Class) -> *const Class;
    }

    extern "C" fn yes_method(_: &Object, _: Sel) -> BOOL {
        YES
    }

    const NS_NON_ACTIVATING_PANEL_MASK: u64 = 1 << 7;

    static PROMOTED: Once = Once::new();

    PROMOTED.call_once(|| {
        let panel_class = unsafe {
            let superclass = objc::class!(NSPanel);
            objc::declare::ClassDecl::new("TauriFullscreenPanel", superclass)
                .map(|mut cls| {
                    cls.add_method(
                        sel!(canBecomeKeyWindow),
                        yes_method as extern "C" fn(&Object, Sel) -> BOOL,
                    );
                    cls.add_method(
                        sel!(canBecomeMainWindow),
                        yes_method as extern "C" fn(&Object, Sel) -> BOOL,
                    );
                    cls.register()
                })
                .unwrap_or_else(|| objc::class!(TauriFullscreenPanel))
        };

        if let Ok(ns_win) = window.ns_window() {
            unsafe {
                #[allow(deprecated)]
                let ns_win = ns_win as cocoa::base::id;
                object_setClass(ns_win as *mut _, panel_class);
                let mask: u64 = msg_send![ns_win, styleMask];
                let _: () = msg_send![ns_win, setStyleMask: mask | NS_NON_ACTIVATING_PANEL_MASK];
                let _: () = msg_send![ns_win, setHidesOnDeactivate: false];
            }
        }
    });
}

/// Apply collection behavior + hidesOnDeactivate so the window can appear in
/// fullscreen Spaces and won't auto-hide when another app takes activation.
#[cfg(target_os = "macos")]
fn prepare_window_space_behavior(window: &tauri::WebviewWindow) {
    #[allow(deprecated)]
    use cocoa::appkit::NSWindow;
    #[allow(deprecated)]
    use cocoa::appkit::NSWindowCollectionBehavior;
    use objc::{msg_send, sel, sel_impl};

    if let Ok(ns_win) = window.ns_window() {
        unsafe {
            #[allow(deprecated)]
            let ns_win = ns_win as cocoa::base::id;
            #[allow(deprecated)]
            ns_win.setCollectionBehavior_(
                NSWindowCollectionBehavior::NSWindowCollectionBehaviorCanJoinAllSpaces
                    | NSWindowCollectionBehavior::NSWindowCollectionBehaviorFullScreenAuxiliary
                    | NSWindowCollectionBehavior::NSWindowCollectionBehaviorIgnoresCycle,
            );
            // Prevent auto-hide when another app activates (important in fullscreen)
            let _: () = msg_send![ns_win, setHidesOnDeactivate: false];
        }
    }
}

/// Restore window level only — used when focus is regained and the window is
/// already visible (no ordering needed).
#[cfg(target_os = "macos")]
fn restore_window_level(window: &tauri::WebviewWindow) {
    #[allow(deprecated)]
    use cocoa::appkit::NSWindow;

    if let Ok(ns_win) = window.ns_window() {
        unsafe {
            #[allow(deprecated)]
            let ns_win = ns_win as cocoa::base::id;
            #[allow(deprecated)]
            ns_win.setLevel_(NS_STATUS_WINDOW_LEVEL);
        }
    }
}

/// Show the window using raw AppKit calls for fullscreen compatibility.
/// Tauri's window.show() internally calls orderFront: which does nothing
/// when the app is inactive (Accessory policy). We use orderFrontRegardless
/// which works regardless of activation state.
#[cfg(target_os = "macos")]
fn show_window_native(window: &tauri::WebviewWindow) {
    #[allow(deprecated)]
    use cocoa::appkit::NSWindow;
    #[allow(deprecated)]
    use cocoa::base::nil;
    use objc::{msg_send, sel, sel_impl};

    if let Ok(ns_win) = window.ns_window() {
        unsafe {
            #[allow(deprecated)]
            let ns_win = ns_win as cocoa::base::id;
            #[allow(deprecated)]
            ns_win.setLevel_(NS_STATUS_WINDOW_LEVEL);
            // orderFrontRegardless works even when app is not active —
            // unlike orderFront:/makeKeyAndOrderFront: which are no-ops
            // for inactive apps
            let _: () = msg_send![ns_win, orderFrontRegardless];

            let in_fullscreen = is_fullscreen_space();
            if in_fullscreen {
                // The panel is already frontmost on the fullscreen Space via
                // orderFrontRegardless + CanJoinAllSpaces + FullScreenAuxiliary,
                // so activating the app here does not reorder windows into
                // another Space. Activation is REQUIRED for text input: macOS
                // input methods only compose inside the active app — without
                // it, Korean typing in chat degrades to raw compatibility jamo
                // ("자모 분리", user report 2026-07-13).
                activate_app();
                let _: () = msg_send![ns_win, makeKeyWindow];
            } else {
                // Normal desktop: activate app (needed for WKWebView on Tahoe)
                // and bring to front with keyboard focus
                activate_app();
                #[allow(deprecated)]
                ns_win.makeKeyAndOrderFront_(nil);
            }
        }
    }
}


#[tauri::command]
fn get_home_dir() -> Option<String> {
    dirs::home_dir().map(|p| p.to_string_lossy().to_string())
}

#[tauri::command]
fn set_dialog_open(open: bool) {
    DIALOG_OPEN.store(open, Ordering::Relaxed);
    eprintln!("[CMD] set_dialog_open({})", open);
}

#[tauri::command]
fn hide_window(window: tauri::WebviewWindow) {
    eprintln!("[CMD] hide_window called");
    let _ = window.hide();
}

#[tauri::command]
fn heartbeat() {
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    WEBVIEW_HEARTBEAT_MS.store(now_ms, Ordering::SeqCst);
}

/// After showing the window, verify the webview is actually alive by pinging
/// it directly: eval() runs in the page and answers with a heartbeat within
/// milliseconds, while a dead content process silently drops the eval. If no
/// beat lands within the wait window, reload (native WKWebView reload
/// re-spawns the process; a dead page can never recover on its own and leaves
/// an uncloseable blank white popover). The ping is deliberate — macOS
/// visibilitychange is not guaranteed to fire across native orderOut/
/// orderFrontRegardless transitions, so the frontend's own beats can lag.
fn watchdog_check_after_show(window: tauri::WebviewWindow, shown_at_ms: u64) {
    // Cold-start grace: the first full JSONL parse can saturate CPU for
    // minutes on heavy corpora, delaying ping round-trips far past any fixed
    // window — and a content process that died this early is practically
    // impossible. Reloading here would restart the frontend's stats fetches
    // mid-parse and make startup dramatically slower, not faster.
    let in_cold_start = PROCESS_START
        .get()
        .map_or(true, |s| s.elapsed() < std::time::Duration::from_secs(180));
    if in_cold_start {
        return;
    }
    // Safety: eval() runs a fixed compile-time constant in our own webview —
    // no user or external input is interpolated into the script.
    let _ = window.eval("window.__heartbeat && window.__heartbeat()");
    std::thread::spawn(move || {
        // Two strikes before reloading: a single ping can lose the race
        // against momentary CPU saturation (large JSONL re-parses); a
        // genuinely dead content process fails both.
        for attempt in 0..2 {
            std::thread::sleep(std::time::Duration::from_millis(3000));
            if !window.is_visible().unwrap_or(false) {
                return;
            }
            if WEBVIEW_HEARTBEAT_MS.load(Ordering::SeqCst) >= shown_at_ms {
                return;
            }
            if attempt == 0 {
                let _ = window.eval("window.__heartbeat && window.__heartbeat()");
            }
        }
        eprintln!("[WATCHDOG] no heartbeat after show — reloading dead webview");
        let _ = window.reload();
    });
}

#[tauri::command]
fn show_window(window: tauri::WebviewWindow) {
    eprintln!("[CMD] show_window called");
    let _ = window.show();
    let _ = window.set_focus();
}

#[tauri::command]
fn get_pending_deep_link() -> Option<String> {
    PENDING_DEEP_LINK.lock().ok().and_then(|mut guard| guard.take())
}

#[tauri::command]
fn quit_app(app: tauri::AppHandle) {
    eprintln!("[CMD] quit_app called");
    app.exit(0);
}

/// Exit current process, then let a detached helper re-launch the app.
/// Direct spawn fails because the single-instance plugin holds a lock;
/// the new process sees the lock, sends a message to old, and quits —
/// then the old process exits too, leaving nothing running.
/// Fix: spawn a shell that sleeps past our exit, then opens the app.
#[tauri::command]
fn restart_app(app: tauri::AppHandle) -> Result<(), String> {
    eprintln!("[CMD] restart_app called");
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;

    #[cfg(target_os = "macos")]
    {
        // exe: …/AI Token Monitor.app/Contents/MacOS/AI Token Monitor
        // Navigate up to the .app bundle for `open`
        let app_bundle = exe
            .parent() // MacOS/
            .and_then(|p| p.parent()) // Contents/
            .and_then(|p| p.parent()) // .app
            .ok_or("Could not determine .app bundle path")?;
        eprintln!("[CMD] scheduling relaunch of {:?}", app_bundle);
        std::process::Command::new("sh")
            .arg("-c")
            .arg(format!("sleep 1 && open '{}'", app_bundle.display()))
            .spawn()
            .map_err(|e| e.to_string())?;
    }

    #[cfg(target_os = "windows")]
    {
        eprintln!("[CMD] scheduling relaunch of {:?}", exe);
        std::process::Command::new("cmd")
            .args([
                "/C",
                &format!("ping -n 2 127.0.0.1 >nul && start \"\" \"{}\"", exe.display()),
            ])
            .spawn()
            .map_err(|e| e.to_string())?;
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        eprintln!("[CMD] scheduling relaunch of {:?}", exe);
        std::process::Command::new("sh")
            .arg("-c")
            .arg(format!("sleep 1 && '{}'", exe.display()))
            .spawn()
            .map_err(|e| e.to_string())?;
    }

    // Exit immediately — the detached shell outlives us and restarts the app
    // after the single-instance lock is released.
    app.exit(0);
    Ok(())
}

/// Record panics to `~/.claude/ai-token-monitor-panic.log` (append, best-effort)
/// on top of the default stderr report. Stderr is lost for Finder-launched apps,
/// so before this a parse-thread panic left no trace at all — the stats just
/// froze until relaunch, with nothing to diagnose from.
fn install_panic_logger() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if let Some(dir) = dirs::home_dir() {
            let path = dir.join(".claude").join("ai-token-monitor-panic.log");
            let thread = std::thread::current();
            let line = format!(
                "[{}] version={} thread={} {}\n",
                chrono::Local::now().format("%Y-%m-%dT%H:%M:%S%z"),
                env!("CARGO_PKG_VERSION"),
                thread.name().unwrap_or("<unnamed>"),
                info
            );
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
                use std::io::Write;
                let _ = f.write_all(line.as_bytes());
            }
        }
        previous(info);
    }));
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    install_panic_logger();
    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
            // Windows에서 deep link는 새 프로세스의 CLI arg로 전달되며,
            // single-instance 플러그인이 이를 가로챈다.
            // deep-link 플러그인의 onOpenUrl에 도달하지 않을 수 있으므로
            // 여기서 직접 프론트엔드에 emit한다.
            if let Some(url) = args.iter().find(|a| a.contains("auth/callback")) {
                eprintln!("[SINGLE-INSTANCE] OAuth callback detected, emitting to frontend: {}", url);
                DEEP_LINK_EMITTED.store(true, Ordering::SeqCst);
                let _ = app.emit("deep-link-auth", url.clone());
                return;
            }

            if let Some(window) = app.get_webview_window("main") {
                let _ = window.show();
                let _ = window.set_focus();
            }
        }))
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_deep_link::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_clipboard_manager::init())
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            None,
        ))
        .invoke_handler(tauri::generate_handler![
            commands::get_all_stats,
            commands::get_codex_stats,
            commands::is_codex_available,
            commands::get_opencode_stats,
            commands::is_opencode_available,
            commands::get_kimi_stats,
            commands::is_kimi_available,
            commands::get_grok_stats,
            commands::is_grok_available,
            commands::get_grok_usage,
            commands::get_kiro_stats,
            commands::get_kiro_breakdown,
            commands::is_kiro_available,
            commands::get_glm_stats,
            commands::is_glm_available,
            commands::get_gjc_stats,
            commands::is_gjc_available,
            commands::get_omo_stats,
            commands::is_omo_available,
            commands::get_pi_stats,
            commands::is_pi_available,
            commands::get_agy_stats,
            commands::is_agy_available,
            commands::get_omp_stats,
            commands::is_omp_available,
            commands::get_hermes_stats,
            commands::is_hermes_available,
            commands::get_teamai_usage,
            commands::get_agy_usage,
            commands::is_teamai_available,
            commands::get_preferences,
            commands::set_preferences,
            commands::get_stable_device_id,
            commands::set_server_history,
            commands::clear_server_history,
            commands::detect_claude_dirs,
            commands::validate_claude_dir,
            commands::detect_codex_dirs,
            commands::validate_codex_dir,
            commands::get_gemini_stats,
            commands::is_gemini_available,
            get_home_dir,
            set_dialog_open,
            hide_window,
            heartbeat,
            show_window,
            get_pending_deep_link,
            quit_app,
            restart_app,
            commands::capture_window,
            commands::copy_png_to_clipboard,
            commands::save_png_to_file,
            commands::save_capture_png,
            commands::get_pricing_table,
            commands::get_oauth_usage,
            commands::get_oauth_usage_status,
            commands::get_claude_subscription,
            commands::get_fx_rates,
            commands::get_system_region,
            commands::get_oauth_rate_limit_remaining,
            commands::refresh_oauth_usage,
            commands::enable_usage_tracking,
            commands::get_ai_keys,
            commands::test_webhook,
            ai_translate::translate_text,
            ai_translate::translate_reply,
            url_metadata::fetch_url_metadata,
            commands::detect_cli_tools
        ])
        .setup(|app| {
            // Build tray icon — direct click toggle
            let _tray = TrayIconBuilder::with_id("main-tray")
                .icon(app.default_window_icon().cloned().unwrap())
                .tooltip("AI Token Monitor")
                .on_tray_icon_event(|tray, event| {
                    // Only handle mouse DOWN — Click fires for both Down and Up
                    if let tauri::tray::TrayIconEvent::Click {
                        button_state: tauri::tray::MouseButtonState::Down,
                        ..
                    } = event
                    {
                        let app = tray.app_handle();
                        if let Some(window) = app.get_webview_window("main") {
                            let visible = window.is_visible().unwrap_or(false);
                            if visible {
                                let _ = window.hide();
                            } else {
                                let _ = app.emit("stats-updated", ());
                                let _ = position_window_near_tray(&window, tray);

                                let now_ms = SystemTime::now()
                                    .duration_since(UNIX_EPOCH)
                                    .map(|d| d.as_millis() as u64)
                                    .unwrap_or(0);
                                LAST_SHOWN_MS.store(now_ms, Ordering::SeqCst);

                                #[cfg(target_os = "macos")]
                                {
                                    // 1. Set collection behavior so window can join fullscreen Spaces
                                    prepare_window_space_behavior(&window);
                                    // 2. Show via raw AppKit — handles fullscreen vs desktop differently
                                    show_window_native(&window);
                                }
                                #[cfg(not(target_os = "macos"))]
                                {
                                    let _ = window.show();
                                    let _ = window.set_focus();
                                }

                                watchdog_check_after_show(window.clone(), now_ms);
                            }
                        }
                    }
                })
                .build(app)?;

            // Cold start (Windows only): check if the app was launched with a deep-link URL as arg.
            // macOS delivers deep links via Apple Events, not process args.
            #[cfg(target_os = "windows")]
            {
                if !DEEP_LINK_EMITTED.load(Ordering::SeqCst) {
                    let args: Vec<String> = std::env::args().collect();
                    if let Some(url) = args.iter().find(|a| a.contains("auth/callback")) {
                        eprintln!("[SETUP] Deep-link URL found in launch args: {}", url);
                        if let Ok(mut guard) = PENDING_DEEP_LINK.lock() {
                            *guard = Some(url.clone());
                        }
                    }
                }
            }

            // Hide from dock on macOS
            #[cfg(target_os = "macos")]
            {
                app.set_activation_policy(tauri::ActivationPolicy::Accessory);
            }

            let main_window = app.get_webview_window("main").unwrap();

            #[cfg(target_os = "macos")]
            promote_to_panel(&main_window);

            // Set collection behavior early so it persists across hide/show cycles
            #[cfg(target_os = "macos")]
            prepare_window_space_behavior(&main_window);

            let win_clone = main_window.clone();
            main_window.on_window_event(move |event| {
                match event {
                    tauri::WindowEvent::Focused(focused) => {
                        if !focused {
                            if DIALOG_OPEN.load(Ordering::Relaxed) { return; }
                            let win = win_clone.clone();
                            std::thread::spawn(move || {
                                std::thread::sleep(std::time::Duration::from_millis(200));
                                if win.is_focused().unwrap_or(true) { return; }
                                // Grace period: ignore focus-loss immediately after show
                                let now_ms = SystemTime::now()
                                    .duration_since(UNIX_EPOCH)
                                    .map(|d| d.as_millis() as u64)
                                    .unwrap_or(0);
                                if now_ms.saturating_sub(LAST_SHOWN_MS.load(Ordering::SeqCst)) < 400 {
                                    return;
                                }
                                // All AppKit calls must run on the main thread
                                #[cfg(target_os = "macos")]
                                {
                                    let w = win.clone();
                                    let _ = win.run_on_main_thread(move || {
                                        // In fullscreen Space: don't hide — the window was
                                        // shown without activation, so focus state is unreliable
                                        if is_fullscreen_space() {
                                            lower_window_level(&w);
                                            return;
                                        }
                                        // Don't hide if our app is still active (e.g. emoji picker)
                                        // Instead, lower window level so system panels appear above us
                                        if is_app_active() {
                                            lower_window_level(&w);
                                        } else {
                                            let _ = w.hide();
                                        }
                                    });
                                    return;
                                }
                                #[cfg(not(target_os = "macos"))]
                                let _ = win.hide();
                            });
                        } else {
                            // Focus regained — restore space behavior and level only
                            // (no orderFront needed, window already has focus)
                            #[cfg(target_os = "macos")]
                            {
                                let w = win_clone.clone();
                                let _ = win_clone.run_on_main_thread(move || {
                                    prepare_window_space_behavior(&w);
                                    restore_window_level(&w);
                                });
                            }
                        }
                    }
                    _ => {}
                }
            });

            let _ = PROCESS_START.set(Instant::now());

            // Initial tray cost update
            update_tray_title(&app.handle());

            // Start file watcher
            start_file_watcher(app.handle().clone());

            // Migrate existing users: auto-enable usage tracking if prefs file exists
            {
                let prefs_file = commands::prefs_path();
                if prefs_file.exists() {
                    let mut prefs = commands::get_preferences();
                    if !prefs.usage_tracking_migrated {
                        prefs.usage_tracking_enabled = true;
                        prefs.usage_tracking_migrated = true;
                        if let Ok(json) = serde_json::to_string_pretty(&prefs) {
                            let _ = std::fs::write(&prefs_file, json);
                        }
                    }
                }
            }

            // Start OAuth usage polling (5-minute interval, only when tracking enabled)
            {
                let handle = app.handle().clone();
                thread::spawn(move || {
                    let rt = tauri::async_runtime::handle();
                    loop {
                        let poll_result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            let prefs = commands::get_preferences();
                            if prefs.usage_tracking_enabled {
                                // Skip if cache was recently populated (e.g. by enable_usage_tracking)
                                if !oauth_usage::is_cache_fresh(30) {
                                    if let Some(_) = rt.block_on(oauth_usage::fetch_and_cache_usage()) {
                                        let _ = handle.emit("usage-updated", ());
                                        if prefs.usage_alerts_enabled {
                                            check_and_fire_alerts(&handle);
                                        }
                                    }
                                }
                                thread::sleep(std::time::Duration::from_secs(300));
                            } else {
                                thread::sleep(std::time::Duration::from_secs(5));
                            }
                        }));

                        if let Err(panic_info) = poll_result {
                            let msg = if let Some(s) = panic_info.downcast_ref::<&str>() {
                                s.to_string()
                            } else if let Some(s) = panic_info.downcast_ref::<String>() {
                                s.clone()
                            } else {
                                "unknown panic".to_string()
                            };
                            eprintln!("[OAUTH-POLL] panic caught, will retry: {}", msg);
                            thread::sleep(std::time::Duration::from_secs(30));
                        }
                    }
                });
            }

            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

fn position_window_near_tray(
    window: &tauri::WebviewWindow,
    tray: &tauri::tray::TrayIcon,
) -> Result<(), Box<dyn std::error::Error>> {
    let tray_rect = tray.rect()?.ok_or("Could not get tray rect")?;
    let scale = window.scale_factor()?;

    let tray_pos = tray_rect.position.to_logical::<f64>(scale);
    let tray_size = tray_rect.size.to_logical::<f64>(scale);

    let tray_center_x = tray_pos.x + (tray_size.width / 2.0);

    // Get the monitor where the tray is located
    if let Some(monitor) = window.available_monitors()?.into_iter().find(|m| {
        let pos = m.position().to_logical::<f64>(scale);
        let size = m.size().to_logical::<f64>(scale);
        tray_pos.x >= pos.x && tray_pos.x < pos.x + size.width
    }) {
        let monitor_pos = monitor.position().to_logical::<f64>(scale);
        let monitor_size = monitor.size().to_logical::<f64>(scale);
        let screen_mid_y = monitor_pos.y + (monitor_size.height / 2.0);

        // Detect if tray is at the bottom or top of the screen
        let tray_at_bottom = tray_pos.y > screen_mid_y;
        let padding = 12.0;

        if tray_at_bottom {
            // Windows-style: taskbar at bottom, show popup above tray
            let available_height = (tray_pos.y - monitor_pos.y - padding).max(400.0);
            let desired_height = available_height.min(900.0);

            let _ = window.set_size(tauri::Size::Logical(tauri::LogicalSize {
                width: 440.0,
                height: desired_height,
            }));

            let window_size = window.outer_size()?.to_logical::<f64>(scale);
            let x = tray_center_x - (window_size.width / 2.0);
            let y = tray_pos.y - window_size.height - padding;

            window.set_position(tauri::Position::Logical(tauri::LogicalPosition { x, y }))?;
        } else {
            // macOS-style: menu bar at top, show popup below tray
            let y = tray_pos.y + tray_size.height;
            let screen_bottom = monitor_pos.y + monitor_size.height;
            let max_height = (screen_bottom - y - padding).max(400.0);
            let desired_height = max_height.min(900.0);

            let _ = window.set_size(tauri::Size::Logical(tauri::LogicalSize {
                width: 440.0,
                height: desired_height,
            }));

            let window_size = window.outer_size()?.to_logical::<f64>(scale);
            let x = tray_center_x - (window_size.width / 2.0);

            window.set_position(tauri::Position::Logical(tauri::LogicalPosition { x, y }))?;
        }
    } else {
        // Fallback: no monitor found, just position below tray
        let y = tray_pos.y + tray_size.height;
        let window_size = window.outer_size()?.to_logical::<f64>(scale);
        let x = tray_center_x - (window_size.width / 2.0);

        window.set_position(tauri::Position::Logical(tauri::LogicalPosition { x, y }))?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hermes_home_changes_count_only_for_state_db() {
        let home = PathBuf::from("/home/u/.hermes");
        let homes = [home.clone()];
        assert!(is_stats_change(&home.join("state.db"), &homes));
        assert!(is_stats_change(&home.join("state.db-wal"), &homes));
        assert!(!is_stats_change(&home.join("gateway_state.json"), &homes));
        assert!(!is_stats_change(&home.join("response_store.db"), &homes));
        // Profile dirs get the same filter; profiles made after startup match too.
        let work = home.join("profiles").join("work");
        assert!(is_stats_change(&work.join("state.db"), &homes));
        assert!(is_stats_change(&work.join("state.db-wal"), &homes));
        assert!(!is_stats_change(&work.join("gateway_state.json"), &homes));
        assert!(!is_stats_change(&work.join("kanban.db"), &homes));
        // Other providers' dirs keep the extension filter.
        assert!(is_stats_change(Path::new("/home/u/.claude/projects/a/s.jsonl"), &homes));
        assert!(is_stats_change(Path::new("/home/u/.local/share/opencode/opencode.db-wal"), &homes));
        assert!(!is_stats_change(Path::new("/home/u/.claude/projects/a/notes.md"), &homes));
    }
}
