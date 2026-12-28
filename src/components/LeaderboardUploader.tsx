import { useEffect, useMemo } from "react";
import { useTokenStats } from "../hooks/useTokenStats";
import { useSnapshotUploader } from "../hooks/useSnapshotUploader";
import { useAuth } from "../hooks/useAuth";
import { useSettings } from "../contexts/SettingsContext";
import {
  registerBackfillRunner,
  type BackfillRunner,
} from "../lib/backfillRegistry";
import type { LeaderboardProvider } from "../lib/types";

/**
 * Headless component that keeps each enabled provider's *today* snapshot
 * synced with Supabase. Past-day backfill is no longer automatic; instead
 * each uploader exposes a `manualBackfill` runner via the backfill registry,
 * which the leaderboard UI calls on first visit (one-time) and via a
 * "Upload my past data" button.
 *
 * Renders nothing.
 */
export function LeaderboardUploader() {
  const { user } = useAuth();
  const { prefs } = useSettings();
  // Participation is per-account; uploading is per-device. A machine with
  // uploads disabled still views and keeps its identity — it just
  // never contributes rows, so overlapping logs on another machine are not
  // counted twice.
  const optedIn = !!prefs.leaderboard_opted_in && prefs.leaderboard_upload_enabled !== false;

  // Stats hooks are always called (rules of hooks) but uploads are gated by
  // `optedIn` and each provider's include flag inside `useSnapshotUploader`.
  const { stats: claudeStats } = useTokenStats("claude");
  const { stats: codexStats } = useTokenStats("codex");
  const { stats: opencodeStats } = useTokenStats("opencode");
  const { stats: kimiStats } = useTokenStats("kimi");
  const { stats: glmStats } = useTokenStats("glm");
  const { stats: gjcStats } = useTokenStats("gjc");
  const { stats: grokStats } = useTokenStats("grok");
  const { stats: kiroStats } = useTokenStats("kiro");
  const { stats: omoStats } = useTokenStats("omo");
  const { stats: hermesStats } = useTokenStats("hermes");
  const { stats: agyStats } = useTokenStats("agy");

  const claude = useSnapshotUploader({
    stats: prefs.include_claude ? claudeStats : null,
    user,
    optedIn,
    provider: "claude",
  });
  const codex = useSnapshotUploader({
    stats: prefs.include_codex ? codexStats : null,
    user,
    optedIn,
    provider: "codex",
  });
  const opencode = useSnapshotUploader({
    stats: prefs.include_opencode ? opencodeStats : null,
    user,
    optedIn,
    provider: "opencode",
  });
  const kimi = useSnapshotUploader({
    stats: prefs.include_kimi ? kimiStats : null,
    user,
    optedIn,
    provider: "kimi",
  });
  const glm = useSnapshotUploader({
    stats: prefs.include_glm ? glmStats : null,
    user,
    optedIn,
    provider: "glm",
  });
  const gjc = useSnapshotUploader({
    stats: prefs.include_gjc ? gjcStats : null,
    user,
    optedIn,
    provider: "gjc",
  });
  const grok = useSnapshotUploader({
    stats: prefs.include_grok ? grokStats : null,
    user,
    optedIn,
    provider: "grok",
  });
  const kiro = useSnapshotUploader({
    stats: prefs.include_kiro ? kiroStats : null,
    user,
    optedIn,
    provider: "kiro",
  });

  const omo = useSnapshotUploader({
    stats: prefs.include_omo ? omoStats : null,
    user,
    optedIn,
    provider: "omo",
  });

  const hermes = useSnapshotUploader({
    stats: prefs.include_hermes ? hermesStats : null,
    user,
    optedIn,
    provider: "hermes",
  });

  const agy = useSnapshotUploader({
    stats: prefs.include_agy ? agyStats : null,
    user,
    optedIn,
    provider: "agy",
  });

  const runners = useMemo<Partial<Record<LeaderboardProvider, BackfillRunner>>>(
    () => ({
      claude: prefs.include_claude && claude.ready ? claude.manualBackfill : undefined,
      codex: prefs.include_codex && codex.ready ? codex.manualBackfill : undefined,
      opencode: prefs.include_opencode && opencode.ready ? opencode.manualBackfill : undefined,
      kimi: prefs.include_kimi && kimi.ready ? kimi.manualBackfill : undefined,
      glm: prefs.include_glm && glm.ready ? glm.manualBackfill : undefined,
      gjc: prefs.include_gjc && gjc.ready ? gjc.manualBackfill : undefined,
      grok: prefs.include_grok && grok.ready ? grok.manualBackfill : undefined,
      kiro: prefs.include_kiro && kiro.ready ? kiro.manualBackfill : undefined,
      omo: prefs.include_omo && omo.ready ? omo.manualBackfill : undefined,
      hermes: prefs.include_hermes && hermes.ready ? hermes.manualBackfill : undefined,
      agy: prefs.include_agy && agy.ready ? agy.manualBackfill : undefined,
    }),
    [
      prefs.include_claude,
      prefs.include_codex,
      prefs.include_opencode,
      prefs.include_kimi,
      prefs.include_glm,
      prefs.include_gjc,
      prefs.include_grok,
      prefs.include_kiro,
      prefs.include_omo,
      prefs.include_hermes,
      prefs.include_agy,
      claude.ready,
      codex.ready,
      opencode.ready,
      kimi.ready,
      glm.ready,
      gjc.ready,
      grok.ready,
      kiro.ready,
      omo.ready,
      hermes.ready,
      agy.ready,
      claude.manualBackfill,
      codex.manualBackfill,
      opencode.manualBackfill,
      kimi.manualBackfill,
      glm.manualBackfill,
      gjc.manualBackfill,
      grok.manualBackfill,
      kiro.manualBackfill,
      omo.manualBackfill,
      hermes.manualBackfill,
      agy.manualBackfill,
    ],
  );

  useEffect(() => {
    return registerBackfillRunner(runners);
  }, [runners]);

  return null;
}
