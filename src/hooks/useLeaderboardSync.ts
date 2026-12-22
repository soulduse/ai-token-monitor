import { LeaderboardCache } from "../lib/leaderboardCache";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { supabase } from "../lib/supabase";
import { viewIncludesProvider, type LeaderboardView } from "../lib/types";
import { toLocalDateStr } from "../lib/format";
import { SNAPSHOT_UPLOADED_EVENT, type SnapshotUploadedDetail } from "./useSnapshotUploader";

export interface LeaderboardEntry {
  user_id: string;
  nickname: string;
  avatar_url: string | null;
  total_tokens: number;
  cost_usd: number;
  messages: number;
  sessions: number;
}

interface UseLeaderboardSyncProps {
  provider: LeaderboardView;
  period: LeaderboardPeriod;
  userId?: string;
  /** Anchor date (YYYY-MM-DD) for the `today` period — enables browsing past
   *  days. Ignored for other periods; defaults to the actual today. */
  anchorDate?: string;
}

const LEADERBOARD_POLL_INTERVAL = 30 * 60_000; // 30 minutes

export type LeaderboardPeriod = "today" | "week" | "month" | "grid";

export function useLeaderboardSync({ provider, period, userId, anchorDate }: UseLeaderboardSyncProps) {
  const [leaderboard, setLeaderboard] = useState<LeaderboardEntry[]>([]);
  const [loading, setLoading] = useState(false);
  const cache = useMemo(() => new LeaderboardCache<LeaderboardEntry[]>(), [userId]);
  const [today, setToday] = useState(() => toLocalDateStr(new Date()));
  // Monotonic request counter — discards out-of-order RPC responses when the
  // user navigates dates faster than the network answers.
  const requestSeqRef = useRef(0);

  const dateRange = useMemo(() => {
    const now = new Date();

    if (period === "today") {
      const anchor = anchorDate && anchorDate < today ? anchorDate : today;
      return { from: anchor, to: anchor };
    }
    if (period === "week") {
      const dow = now.getDay();
      const mondayOffset = dow === 0 ? 6 : dow - 1;
      const monday = new Date(now);
      monday.setDate(now.getDate() - mondayOffset);
      return { from: toLocalDateStr(monday), to: today };
    }
    if (period === "grid") {
      const weekAgo = new Date(now);
      weekAgo.setDate(now.getDate() - 6);
      return { from: toLocalDateStr(weekAgo), to: today };
    }
    const firstOfMonth = new Date(now.getFullYear(), now.getMonth(), 1);
    return { from: toLocalDateStr(firstOfMonth), to: today };
  }, [period, anchorDate, today]);

  const fetchLeaderboard = useCallback(async (force = false) => {
    const client = supabase;
    if (!client || period === "grid" || document.hidden) return;
    const current = toLocalDateStr(new Date());
    if (current !== today) {
      setToday(current);
      return;
    }
    const seq = ++requestSeqRef.current;
    setLoading(true);
    try {
      const entries = await cache.read(provider, dateRange.from, dateRange.to, async () => {
        const { data, error } = await client.rpc("get_leaderboard_entries", {
          p_provider: provider,
          p_date_from: dateRange.from,
          p_date_to: dateRange.to,
        });
        if (error || !data) throw new Error("leaderboard read failed");
        return (data as LeaderboardEntry[]).map(e => ({ ...e, cost_usd: Number(e.cost_usd) }));
      }, force);
      if (seq === requestSeqRef.current) setLeaderboard(entries);
    } catch {
      // A failed refresh must not cache an empty board.
    } finally {
      if (seq === requestSeqRef.current) setLoading(false);
    }
  }, [cache, provider, period, dateRange, today]);

  useEffect(() => {
    setLeaderboard([]);
    setLoading(false);
    void fetchLeaderboard();
    let timer: ReturnType<typeof setTimeout> | undefined;
    const upload = (event: Event) => {
      const detail = (event as CustomEvent<SnapshotUploadedDetail>).detail;
      if (!userId || !detail || detail.userId !== userId) return;
      const matches = (view: string) => viewIncludesProvider(view as LeaderboardView, detail.provider);
      const day = detail.today;
      cache.invalidate(matches, day);
      if (!matches(provider) || period === "grid") return;
      if (day && day === today && (day < dateRange.from || day > dateRange.to)) return;
      ++requestSeqRef.current;
      setLoading(false);
      // Only the server has the merged multi-device totals.
      clearTimeout(timer);
      if (!document.hidden) timer = setTimeout(() => void fetchLeaderboard(), 500);
    };
    const refresh = () => void fetchLeaderboard();
    const interval = setInterval(refresh, LEADERBOARD_POLL_INTERVAL);
    window.addEventListener(SNAPSHOT_UPLOADED_EVENT, upload);
    document.addEventListener("visibilitychange", refresh);
    return () => {
      ++requestSeqRef.current;
      clearInterval(interval);
      clearTimeout(timer);
      window.removeEventListener(SNAPSHOT_UPLOADED_EVENT, upload);
      document.removeEventListener("visibilitychange", refresh);
    };
  }, [cache, userId, provider, period, dateRange, today, fetchLeaderboard]);

  return { leaderboard, loading, dateRange, refetch: () => fetchLeaderboard(true) };
}
