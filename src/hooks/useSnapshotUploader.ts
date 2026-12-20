import { sendSnapshot, type SyncResult } from "../lib/snapshotSync";
import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { supabase } from "../lib/supabase";
import type { AllStats, DailyUsage, LeaderboardProvider } from "../lib/types";
import { creditsFromCostUsd, isCreditProvider, toMilliCredits } from "../lib/kiro";
import { getTotalTokens, toLocalDateStr } from "../lib/format";
import { isMockTauriSession } from "../lib/devMode";
import type { User } from "@supabase/supabase-js";

interface UseSnapshotUploaderProps {
  stats: AllStats | null;
  user: User | null;
  optedIn: boolean;
  provider: LeaderboardProvider;
}

// Invalidation only. A device never knows the merged multi-device total.
export const SNAPSHOT_UPLOADED_EVENT = "leaderboard-snapshot-uploaded";

export interface SnapshotUploadedDetail {
  userId: string;
  provider: LeaderboardProvider;
  today?: string; // omitted for historical backfill, including stale cleanup
}

// 15 min auto-upload floor. File watcher fires on every Claude/Codex write,
// which without this gate caused ~37 RPC/min cluster-wide (PR #117).
const MIN_AUTO_UPLOAD_INTERVAL_MS = 15 * 60 * 1000;
const BACKFILL_DAYS = 60;

// Shared caches so multiple uploader instances (e.g. one per provider)
// don't re-derive device IDs.
const stableDeviceIdCache = new Map<string, string>();

interface UploadState {
  lastUploadAt: number;
  lastTodayPayload: string | null;
  lastCleanupAt: number;
  pending?: Promise<SyncResult>;
  retryAt?: number;
}

const uploadStateByKey = new Map<string, UploadState>();

function getUploadState(key: string): UploadState {
  let state = uploadStateByKey.get(key);
  if (!state) {
    state = { lastUploadAt: 0, lastTodayPayload: null, lastCleanupAt: 0 };
    uploadStateByKey.set(key, state);
  }
  return state;
}

interface RowPayload {
  date: string;
  total_tokens: number;
  cost_usd: number;
  messages: number;
  sessions: number;
}

/**
 * The quantity a provider is ranked by. Every token-based provider reports its
 * summed token counts; Kiro has none (it meters credits) so it reports
 * millicredits instead — see `lib/kiro.ts` for why the scaling is needed.
 */
function rankedQuantity(entry: DailyUsage, provider: LeaderboardProvider): number {
  if (isCreditProvider(provider)) {
    return toMilliCredits(creditsFromCostUsd(entry.cost_usd));
  }
  return getTotalTokens(entry.tokens);
}

function buildTodayRow(
  stats: AllStats,
  today: string,
  provider: LeaderboardProvider,
): RowPayload | null {
  const todayEntry = stats.daily.find((d) => d.date === today);
  if (!todayEntry) return null;
  // A hydrated "today" means no local activity yet on this machine — the value
  // came from the server, so re-uploading it would register this device as a
  // second source of the same usage.
  if (todayEntry.hydrated) return null;
  return {
    date: today,
    total_tokens: rankedQuantity(todayEntry, provider),
    cost_usd: todayEntry.cost_usd,
    messages: todayEntry.messages,
    sessions: todayEntry.sessions,
  };
}

function payloadFingerprint(row: RowPayload): string {
  return `${row.date}|${row.total_tokens}|${row.cost_usd}|${row.messages}|${row.sessions}`;
}

function buildStaleDates(stats: AllStats, today: string): string[] {
  const start = new Date();
  start.setDate(start.getDate() - (BACKFILL_DAYS - 1));
  const startStr = toLocalDateStr(start);
  const local = new Set(
    stats.daily.filter((d) => d.date >= startStr && d.date <= today).map((d) => d.date),
  );
  const all: string[] = [];
  const cursor = new Date(startStr);
  while (toLocalDateStr(cursor) <= today) {
    const ds = toLocalDateStr(cursor);
    if (!local.has(ds)) all.push(ds);
    cursor.setDate(cursor.getDate() + 1);
  }
  return all;
}

async function callSyncRpc(
  userId: string,
  provider: LeaderboardProvider,
  deviceId: string,
  rows: RowPayload[],
  staleDates: string[],
): Promise<SyncResult> {
  const client = supabase;
  if (!client || (!rows.length && !staleDates.length) || isMockTauriSession()) return "invalid";
  const result = await sendSnapshot(userId, async () => {
    const { data } = await client.auth.getSession();
    return data.session ?? undefined;
  }, token => client.rpc("sync_device_snapshots", {
    p_provider: provider,
    p_device_id: deviceId,
    p_rows: rows,
    p_stale_dates: staleDates,
  }).setHeader("Authorization", "Bearer " + token));
  if (result !== "ok") console.warn("[leaderboard] upload deferred", provider, result);
  return result;
}

function dispatchUploaded(userId: string, provider: LeaderboardProvider, today?: string) {
  window.dispatchEvent(new CustomEvent<SnapshotUploadedDetail>(SNAPSHOT_UPLOADED_EVENT, {
    detail: { userId, provider, today },
  }));
}

/**
 * Uploads the user's *today* snapshot for a given provider to Supabase on a
 * throttled, change-only basis. Past-day backfill is no longer automatic — it
 * runs once per (user, provider) on first leaderboard entry, plus on demand
 * via the `manualBackfill` returned function.
 *
 * Why: Supabase Free/Nano hit the IO Budget because the previous policy
 * uploaded today + 60 days of history every time stats changed (~240 DB ops
 * per call). Restricting auto uploads to today only, with a 15-minute floor
 * and value-change skip, drops per-call ops to ~2 and call frequency by orders
 * of magnitude.
 */
export function useSnapshotUploader({ stats, user, optedIn, provider }: UseSnapshotUploaderProps) {
  const [device, setDevice] = useState<{ owner: string; id: string } | null>(null);
  const deviceId = device && device.owner === user?.id ? device.id : null;
  const debounceRef = useRef<ReturnType<typeof setTimeout>>(undefined);
  const throttleRetryRef = useRef<ReturnType<typeof setTimeout>>(undefined);
  const statsRef = useRef<AllStats | null>(null);
  statsRef.current = stats;

  // Resolve stable device id once per user
  useEffect(() => {
    let cancelled = false;

    if (!user) {
      setDevice(null);
      return () => { cancelled = true; };
    }

    const cached = stableDeviceIdCache.get(user.id);
    if (cached) {
      setDevice({ owner: user.id, id: cached });
      return () => { cancelled = true; };
    }

    invoke<string>("get_stable_device_id", { userId: user.id })
      .then((derivedId) => {
        if (cancelled) return;
        stableDeviceIdCache.set(user.id, derivedId);
        setDevice({ owner: user.id, id: derivedId });
      })
      .catch(() => {
        if (!cancelled) setDevice(null);
      });

    return () => { cancelled = true; };
  }, [user?.id]);

  const stateKey = user && deviceId ? `${user.id}:${provider}:${deviceId}` : null;

  // A backfill may wait for another upload or be invoked by an old runner.
  const activeKey = useRef<string | null>(null);
  useEffect(() => {
    activeKey.current = optedIn ? stateKey : null;
    return () => { activeKey.current = null; };
  }, [stateKey, optedIn]);

  // Auto upload: today only, 15min throttle, skipped if values unchanged.
  // If a stats change lands inside the throttle window, we don't drop it —
  // we defer it via `throttleRetryRef` so the very last observed value still
  // makes it to Supabase when the floor expires.
  useEffect(() => {
    if (!supabase || !user || !optedIn || !stats || !deviceId || !stateKey) return;

    let cancelled = false;
    const attempt = async () => {
      if (cancelled) return;
      throttleRetryRef.current = undefined;
      const liveStats = statsRef.current;
      if (!liveStats) return;

      const today = toLocalDateStr(new Date());
      const todayRow = buildTodayRow(liveStats, today, provider);
      if (!todayRow) return;

      const state = getUploadState(stateKey);
      const fingerprint = payloadFingerprint(todayRow);
      const now = Date.now();

      if (state.pending) {
        await state.pending;
        if (!cancelled) throttleRetryRef.current = setTimeout(attempt, 500);
        return;
      }
      if (state.lastTodayPayload === fingerprint) return;
      const wait = Math.max(state.retryAt ?? 0, state.lastUploadAt + MIN_AUTO_UPLOAD_INTERVAL_MS) - now;
      if (wait > 0) {
        throttleRetryRef.current = setTimeout(attempt, wait);
        return;
      }

      // Stale-date cleanup is intentionally skipped on the auto-upload path:
      // a 60-day scan every 24h per (user × provider) was dominating Disk IO
      // on the Nano instance. The 30-day cutoff inside sync_device_snapshots
      // already self-prunes unused device entries, and manualBackfill still
      // runs buildStaleDates when users trigger a full resync.
      state.pending = callSyncRpc(user.id, provider, deviceId, [todayRow], []);
      const result = await state.pending;
      state.pending = undefined;
      if (result === "ok") {
        state.retryAt = 0;
        state.lastUploadAt = Date.now();
        state.lastTodayPayload = fingerprint;
        dispatchUploaded(user.id, provider, todayRow.date);
      } else {
        const delay = result === "invalid" ? MIN_AUTO_UPLOAD_INTERVAL_MS : 60_000;
        state.retryAt = Date.now() + delay;
        if (!cancelled) throttleRetryRef.current = setTimeout(attempt, delay);
      }
    };

    if (debounceRef.current) clearTimeout(debounceRef.current);
    debounceRef.current = setTimeout(attempt, 500);

    return () => {
      cancelled = true;
      clearTimeout(throttleRetryRef.current);
      clearTimeout(debounceRef.current);
    };
  }, [stats, user, optedIn, provider, deviceId, stateKey]);

  // Explicit backfill entry point. Called by:
  //   1. Leaderboard first-visit auto-trigger (one-time, gated by localStorage flag)
  //   2. Manual "Upload my past data" button
  const manualBackfill = useCallback(
    async (days: number = BACKFILL_DAYS): Promise<boolean> => {
      if (!supabase || !user || !optedIn || !deviceId || !stateKey) return false;
      const state = getUploadState(stateKey);
      while (state.pending) await state.pending;
      // Build the backfill from the latest local values only after acquiring the slot.
      const current = statsRef.current;
      if (!current || activeKey.current !== stateKey) return false;
      const today = toLocalDateStr(new Date());
      const start = new Date();
      start.setDate(start.getDate() - (days - 1));
      const startStr = toLocalDateStr(start);

      const rows: RowPayload[] = current.daily
        // Hydrated days are server-sourced — echoing them back would double-count
        // them under this device until the original device entry expires.
        .filter((d) => d.date >= startStr && d.date <= today && !d.hydrated)
        .map((d) => ({
          date: d.date,
          total_tokens: rankedQuantity(d, provider),
          cost_usd: d.cost_usd,
          messages: d.messages,
          sessions: d.sessions,
        }));

      const staleDates = buildStaleDates(current, today);
      state.pending = callSyncRpc(user.id, provider, deviceId, rows, staleDates);
      const ok = await state.pending === "ok";
      state.pending = undefined;
      if (ok) {
        state.retryAt = 0;
        state.lastUploadAt = Date.now();
        state.lastCleanupAt = Date.now();
        const todayRow = rows.find((r) => r.date === today) ?? null;
        if (todayRow) state.lastTodayPayload = payloadFingerprint(todayRow);
        dispatchUploaded(user.id, provider);
      }
      return ok;
    },
    [user, optedIn, deviceId, provider, stateKey],
  );

  return { manualBackfill, deviceId, ready: !!stateKey };
}
