import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import type { AgyUsage } from "../lib/types";

const POLL_MS = 5 * 60_000;

export function useAgyUsage(enabled: boolean) {
  const [usage, setUsage] = useState<AgyUsage | null>(null);
  const requestIdRef = useRef(0);

  const fetchUsage = useCallback(async () => {
    if (!enabled) {
      setUsage(null);
      return;
    }
    const requestId = ++requestIdRef.current;
    try {
      const data = await invoke<AgyUsage | null>("get_agy_usage");
      if (requestId === requestIdRef.current) {
        setUsage(data);
      }
    } catch {
      // Keep the last known snapshot on a transient failure.
    }
  }, [enabled]);

  useEffect(() => {
    fetchUsage();
    const unlisten = listen("stats-updated", () => {
      fetchUsage();
    }).catch(() => null);
    // Quota also moves when agy is used elsewhere, which never fires stats-updated.
    const timer = window.setInterval(fetchUsage, POLL_MS);
    return () => {
      window.clearInterval(timer);
      unlisten.then((fn) => fn?.());
    };
  }, [fetchUsage]);

  return { usage };
}
