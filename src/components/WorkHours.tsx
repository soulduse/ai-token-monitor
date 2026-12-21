import { useCallback, useEffect, useMemo, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import type { WorkHoursData, WorkHourRow } from "../lib/types";
import { toLocalDateStr } from "../lib/format";
import { InfoTooltip } from "./InfoTooltip";
import { useI18n } from "../i18n/I18nContext";
import { useSettings } from "../contexts/SettingsContext";

type Range = "24h" | "7d" | "30d";
const RANGES: Range[] = ["24h", "7d", "30d"];
const HOUR_MS = 3_600_000;
/** Fetch the widest range once; the narrower views are slices of it. */
const FETCH_DAYS = 30;
const POLL_SCANNING_MS = 3_000;
const POLL_IDLE_MS = 60_000;

const PROVIDER_LABELS: Record<string, string> = { claude: "Claude", codex: "Codex" };

interface Props {
  /** Only poll while the sub-tab is on screen. */
  visible: boolean;
}

interface Totals {
  active: number;
  tasks: number;
  wall: number;
}

interface Bar extends Totals {
  start: number;
  label: string;
}

function rowTotals(row: WorkHourRow, filter: string): Totals {
  if (filter === "all") {
    let active = 0;
    let tasks = 0;
    for (const p of Object.values(row.providers)) {
      active += p.active_ms;
      tasks += p.tasks;
    }
    return { active, tasks, wall: row.wall_ms };
  }
  const p = row.providers[filter];
  return p ? { active: p.active_ms, tasks: p.tasks, wall: p.wall_ms } : { active: 0, tasks: 0, wall: 0 };
}

/** Bars for the range: hourly for 24h/7d, local days for 30d. */
function buildBars(rows: WorkHourRow[], range: Range, filter: string, locale: string): Bar[] {
  const now = Date.now();
  const byStart = new Map(rows.map((r) => [r.start_ms, r]));

  if (range === "30d") {
    const days: Bar[] = [];
    const index = new Map<string, Bar>();
    for (let i = 29; i >= 0; i--) {
      const d = new Date(now);
      d.setDate(d.getDate() - i);
      const key = toLocalDateStr(d);
      const bar: Bar = {
        start: d.getTime(),
        label: d.toLocaleDateString(locale, { month: "numeric", day: "numeric" }),
        active: 0, tasks: 0, wall: 0,
      };
      days.push(bar);
      index.set(key, bar);
    }
    for (const row of rows) {
      const bar = index.get(toLocalDateStr(new Date(row.start_ms)));
      if (!bar) continue;
      const t = rowTotals(row, filter);
      bar.active += t.active;
      bar.tasks += t.tasks;
      bar.wall += t.wall;
    }
    return days;
  }

  const count = range === "24h" ? 24 : 24 * 7;
  const current = Math.floor(now / HOUR_MS) * HOUR_MS;
  const bars: Bar[] = [];
  for (let i = count - 1; i >= 0; i--) {
    const start = current - i * HOUR_MS;
    const row = byStart.get(start);
    const t = row ? rowTotals(row, filter) : { active: 0, tasks: 0, wall: 0 };
    const d = new Date(start);
    bars.push({
      start,
      label: d.toLocaleString(locale, { month: "numeric", day: "numeric", hour: "numeric" }),
      ...t,
    });
  }
  return bars;
}

export function WorkHours({ visible }: Props) {
  const t = useI18n();
  const { prefs } = useSettings();
  const locale = prefs.language;
  const [data, setData] = useState<WorkHoursData | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [range, setRange] = useState<Range>("7d");
  const [filter, setFilter] = useState<string>("all");
  const [hovered, setHovered] = useState<number | null>(null);

  const load = useCallback(() => {
    invoke<WorkHoursData>("get_work_hours", { days: FETCH_DAYS })
      .then((d) => {
        setData(d);
        setError(null);
      })
      .catch((e) => setError(String(e)));
  }, []);

  useEffect(() => {
    if (!visible) return;
    load();
    const id = window.setInterval(load, data?.scanning ? POLL_SCANNING_MS : POLL_IDLE_MS);
    return () => window.clearInterval(id);
  }, [visible, load, data?.scanning]);

  const providers = useMemo(() => {
    const keys = new Set<string>();
    for (const row of data?.hours ?? []) Object.keys(row.providers).forEach((k) => keys.add(k));
    return [...keys].sort();
  }, [data]);

  // A provider that vanished (turned off in settings) falls back to "all".
  const activeFilter = filter === "all" || providers.includes(filter) ? filter : "all";

  const bars = useMemo(
    () => buildBars(data?.hours ?? [], range, activeFilter, locale),
    [data, range, activeFilter, locale],
  );

  const totals = useMemo(() => {
    const sum: Totals = { active: 0, tasks: 0, wall: 0 };
    let busiest: Bar | null = null;
    for (const b of bars) {
      sum.active += b.active;
      sum.tasks += b.tasks;
      sum.wall += b.wall;
      if (b.active > 0 && (!busiest || b.active > busiest.active)) busiest = b;
    }
    return { ...sum, busiest };
  }, [bars]);

  const formatHM = (ms: number) => {
    const minutes = Math.round(ms / 60_000);
    return t("workHours.hm", { h: Math.floor(minutes / 60), m: minutes % 60 });
  };
  const formatHours = (ms: number) => {
    const h = ms / HOUR_MS;
    const n = h >= 100 ? Math.round(h).toLocaleString() : h.toFixed(1);
    return t("workHours.hours", { n });
  };

  const ratio = totals.wall > 0 ? Math.round((totals.active / totals.wall) * 100) : 0;
  const hasData = totals.active > 0 || totals.tasks > 0;

  const W = 368;
  const H = 110;
  const yAxisWidth = 30;
  const chartW = W - yAxisWidth;
  const maxVal = Math.max(...bars.map((b) => b.active), 1);
  const slot = chartW / bars.length;
  const barWidth = Math.max(1, slot * (bars.length > 60 ? 0.8 : 0.7));
  const yTicks = [0, maxVal / 2, maxVal];
  const tickLabel = (v: number) => {
    const h = v / HOUR_MS;
    return h >= 10 ? `${Math.round(h)}h` : h >= 1 ? `${h.toFixed(1)}h` : `${Math.round(v / 60_000)}m`;
  };
  // Axis labels on round boundaries: every 6 hours, each local midnight, every 5 days.
  const xLabel = (b: Bar, i: number) => {
    const d = new Date(b.start);
    if (range === "24h") {
      return d.getHours() % 6 === 0 ? d.toLocaleTimeString(locale, { hour: "numeric" }) : null;
    }
    if (range === "7d") {
      return d.getHours() === 0 ? d.toLocaleDateString(locale, { month: "numeric", day: "numeric" }) : null;
    }
    return (bars.length - 1 - i) % 5 === 0 ? d.toLocaleDateString(locale, { month: "numeric", day: "numeric" }) : null;
  };
  // A 7-day label starts at its day's midnight bar; others center on their bar.
  // Either way, labels near an edge hang inward instead of being cut off.
  const labelAnchor = (x: number) => {
    if (x > W - 30) return "end";
    if (range === "7d" || x < yAxisWidth + 16) return "start";
    return "middle";
  };
  const hoveredBar = hovered !== null ? bars[hovered] : null;

  const tile = (label: string, value: string, hint: string, accent?: boolean) => (
    <div style={{
      flex: "1 1 45%",
      minWidth: 0,
      padding: "10px 12px",
      borderRadius: "var(--radius-md, 8px)",
      background: "var(--bg-primary)",
    }}>
      <div style={{ fontSize: 10, fontWeight: 700, color: "var(--text-secondary)" }}>{label}</div>
      <div style={{
        fontSize: 20,
        fontWeight: 800,
        color: accent ? "var(--accent-purple)" : "var(--text-primary)",
        marginTop: 2,
        whiteSpace: "nowrap",
        overflow: "hidden",
        textOverflow: "ellipsis",
      }}>{value}</div>
      <div style={{ fontSize: 10, color: "var(--text-muted)", marginTop: 2 }}>{hint}</div>
    </div>
  );

  const chip = (key: string, label: string, active: boolean, onClick: () => void) => (
    <button
      key={key}
      onClick={onClick}
      style={{
        padding: "3px 9px",
        border: "none",
        borderRadius: 999,
        background: active ? "var(--accent-purple)" : "var(--bg-primary)",
        color: active ? "#fff" : "var(--text-secondary)",
        fontSize: 11,
        fontWeight: 700,
        cursor: "pointer",
      }}
    >
      {label}
    </button>
  );

  return (
    <div style={{
      background: "var(--bg-card)",
      borderRadius: "var(--radius-lg)",
      padding: 16,
      boxShadow: "var(--shadow-card)",
      display: "flex",
      flexDirection: "column",
      gap: 12,
    }}>
      <div style={{ display: "flex", justifyContent: "space-between", alignItems: "center" }}>
        <div style={{
          fontSize: 11,
          fontWeight: 700,
          color: "var(--text-secondary)",
          textTransform: "uppercase",
          letterSpacing: "0.5px",
        }}>
          {t("workHours.title")}
          <InfoTooltip>
            <div style={{ fontWeight: 700, marginBottom: 4 }}>{t("workHours.tooltipTitle")}</div>
            <div>{t("workHours.tooltipDesc", { gap: data?.idle_gap_minutes ?? 5 })}</div>
            <div style={{ marginTop: 6, opacity: 0.7 }}>{t("workHours.tooltipParallel")}</div>
          </InfoTooltip>
        </div>
        <div style={{ display: "flex", gap: 4 }}>
          {RANGES.map((r) => chip(r, t(`workHours.range.${r}`), range === r, () => setRange(r)))}
        </div>
      </div>

      {providers.length > 1 && (
        <div style={{ display: "flex", gap: 4, flexWrap: "wrap" }}>
          {chip("all", t("workHours.filter.all"), activeFilter === "all", () => setFilter("all"))}
          {providers.map((p) =>
            chip(p, PROVIDER_LABELS[p] ?? p, activeFilter === p, () => setFilter(p)),
          )}
        </div>
      )}

      {error && <div style={{ fontSize: 11, color: "var(--accent-pink)" }}>{error}</div>}

      {data?.scanning && (
        <div style={{ fontSize: 11, color: "var(--text-muted)" }}>{t("workHours.scanning")}</div>
      )}

      {!hasData && !data?.scanning && data && (
        <div style={{ fontSize: 12, color: "var(--text-muted)", padding: "16px 0", textAlign: "center" }}>
          {t("workHours.empty")}
        </div>
      )}

      {hasData && (
        <>
          <div style={{ display: "flex", flexWrap: "wrap", gap: 8 }}>
            {tile(t("workHours.active"), formatHours(totals.active), t("workHours.activeHint"), true)}
            {tile(t("workHours.tasks"), t("workHours.tasksValue", { n: totals.tasks.toLocaleString() }), t("workHours.tasksHint"))}
            {tile(t("workHours.wall"), formatHours(totals.wall), t("workHours.wallHint"))}
            {tile(t("workHours.ratio"), `${ratio}%`, t("workHours.ratioHint"))}
          </div>

          {totals.busiest && (
            <div style={{ fontSize: 12, color: "var(--text-secondary)" }}>
              {t("workHours.busiest", { when: totals.busiest.label, dur: formatHM(totals.busiest.active) })}
            </div>
          )}

          <div>
            <div style={{ display: "flex", justifyContent: "space-between", fontSize: 11, color: "var(--text-secondary)", marginBottom: 6 }}>
              <span style={{ fontWeight: 700 }}>
                {t(range === "30d" ? "workHours.chart.daily" : "workHours.chart.hourly")}
              </span>
              {hoveredBar && (
                <span>
                  {hoveredBar.label} · {formatHM(hoveredBar.active)} · {t("workHours.tooltipTasks", { n: hoveredBar.tasks })}
                </span>
              )}
            </div>
            <svg
              width="100%"
              viewBox={`0 0 ${W} ${H + 16}`}
              style={{ display: "block" }}
              onMouseLeave={() => setHovered(null)}
            >
              {yTicks.map((v, i) => {
                const y = H - (v / maxVal) * (H - 8);
                return (
                  <g key={i}>
                    <line x1={yAxisWidth} x2={W} y1={y} y2={y} stroke="var(--text-muted)" strokeOpacity={0.15} />
                    <text x={yAxisWidth - 4} y={y + 3} fontSize={8} textAnchor="end" fill="var(--text-muted)">
                      {tickLabel(v)}
                    </text>
                  </g>
                );
              })}
              {bars.map((b, i) => {
                const h = (b.active / maxVal) * (H - 8);
                const x = yAxisWidth + i * slot + (slot - barWidth) / 2;
                const isBusiest = totals.busiest === b;
                const label = xLabel(b, i);
                return (
                  <g key={b.start} onMouseEnter={() => setHovered(i)}>
                    <rect x={yAxisWidth + i * slot} y={0} width={slot} height={H} fill="transparent" />
                    <rect
                      x={x}
                      y={H - h}
                      width={barWidth}
                      height={Math.max(h, b.active > 0 ? 1 : 0)}
                      rx={barWidth > 4 ? 2 : 0}
                      fill={isBusiest ? "var(--accent-pink)" : "var(--accent-purple)"}
                      opacity={hovered === null || hovered === i ? 1 : 0.45}
                    />
                    {label && (
                      <text x={x + barWidth / 2} y={H + 12} fontSize={8} textAnchor={labelAnchor(x + barWidth / 2)} fill="var(--text-muted)">
                        {label}
                      </text>
                    )}
                  </g>
                );
              })}
            </svg>
          </div>
        </>
      )}
    </div>
  );
}
