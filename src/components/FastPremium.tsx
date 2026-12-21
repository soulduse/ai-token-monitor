import { formatCost } from "../lib/format";
import { useI18n } from "../i18n/I18nContext";

/** Below this the surcharge would render as "+$0.00" — not worth the noise. */
const MIN_VISIBLE_USD = 0.005;

/**
 * Codex Fast/Ultrafast surcharge, shown next to a cost figure as "+$X Fast".
 * The surcharge is kept out of `cost_usd`, so it only shows where this is used.
 * `format` lets a view that converts currency (What-if) render it the same way
 * as its own figures; the default is the app-wide USD format.
 */
export function FastPremium({ amount, format = formatCost }: { amount: number; format?: (usd: number) => string }) {
  const t = useI18n();
  if (!hasFastPremium(amount)) return null;
  return (
    <span
      title={t("cost.fastPremiumHint")}
      style={{ fontSize: 10, fontWeight: 600, color: "var(--accent-orange)", opacity: 0.8, cursor: "help" }}
    >
      +{format(amount)} Fast
    </span>
  );
}

/** True when a surcharge is large enough to be worth showing. */
export function hasFastPremium(amount: number): boolean {
  return amount >= MIN_VISIBLE_USD;
}
