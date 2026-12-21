use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};

/// Embedded pricing JSON (compile-time fallback)
const EMBEDDED_PRICING: &str = include_str!("../../pricing.json");

static PRICING: OnceLock<PricingConfig> = OnceLock::new();

// --- JSON schema types ---

#[derive(Deserialize)]
struct PricingConfig {
    claude: ProviderConfig,
    codex: ProviderConfig,
    #[serde(default)]
    opencode: Option<ProviderConfig>,
    #[serde(default)]
    kimi: Option<ProviderConfig>,
    #[serde(default)]
    glm: Option<ProviderConfig>,
    #[serde(default)]
    grok: Option<ProviderConfig>,
    #[serde(default)]
    gemini: Option<ProviderConfig>,
}

#[derive(Deserialize)]
struct ProviderConfig {
    default: String,
    models: Vec<PricingEntry>,
}

#[derive(Deserialize)]
struct PricingEntry {
    #[serde(rename = "match")]
    match_pattern: String,
    #[serde(default)]
    label: String,
    input: f64,
    output: f64,
    #[serde(default)]
    cache_read: f64,
    #[serde(default)]
    cache_write: f64,
    #[serde(default)]
    cache_write_1h: f64,
    #[serde(default)]
    cached_input: f64,
    /// Date-scheduled price overrides. When a model's price changes on a known
    /// future date (e.g. an introductory price ending), list the new prices
    /// with a `from` date. On lookup, the latest schedule whose `from` is
    /// on/before today (UTC) overrides the base fields.
    #[serde(default)]
    scheduled: Vec<ScheduledPrice>,
    /// Higher rates for long-context requests. xAI bills *every* token in a
    /// request at the higher rate once the prompt reaches the threshold (200k),
    /// so the tier has to be picked per request — this only carries the rates,
    /// and the caller (provider) does the picking.
    #[serde(default)]
    high_context: Option<HighContextTier>,
    /// OpenAI "Fast" (formerly Priority) processing rate as a multiple of the
    /// Standard rate (gpt-6.x / 5.6 = 2x, gpt-5.5 = 2.5x). The long-context tier
    /// is scaled by the same factor: that matches OpenAI's table where it lists
    /// long-context Fast rates (gpt-6.x / 5.6), and is an estimate for models
    /// where it doesn't (gpt-5.5 / 5.4).
    /// 0 = no Fast price published, so a Fast request is billed at Standard.
    #[serde(default)]
    fast_multiplier: f64,
    /// OpenAI "Ultrafast" rate as a multiple of Standard. 0 falls back to
    /// `fast_multiplier` — still an underestimate, but closer than Standard.
    #[serde(default)]
    ultrafast_multiplier: f64,
}

/// Rates that apply when a prompt reaches `threshold_tokens`.
#[derive(Deserialize, Clone, Copy)]
struct HighContextTier {
    threshold_tokens: u64,
    #[serde(default)]
    input: f64,
    #[serde(default)]
    output: f64,
    #[serde(default)]
    cached_input: f64,
    /// Long-context cache write rates. Only Anthropic raises these with the
    /// tier (Haiku 5.5); 0 keeps the base cache write rate.
    #[serde(default)]
    cache_write: f64,
    #[serde(default)]
    cache_write_1h: f64,
}

/// A price override that takes effect on `from` (inclusive, UTC). Any field
/// left unset (0.0) keeps the value in effect before it — the base value or an
/// earlier schedule's — so a multiplier-only schedule never undoes a price change.
#[derive(Deserialize)]
struct ScheduledPrice {
    from: String,
    #[serde(default)]
    input: f64,
    #[serde(default)]
    output: f64,
    #[serde(default)]
    cache_read: f64,
    #[serde(default)]
    cache_write: f64,
    #[serde(default)]
    cache_write_1h: f64,
    #[serde(default)]
    cached_input: f64,
    /// Scheduled high-context rates. Base and high tiers live in the same entry,
    /// so a price change has to be able to move both — otherwise the base shifts
    /// on the `from` date while the high tier silently keeps the old rate.
    #[serde(default)]
    high_context: Option<HighContextTier>,
    #[serde(default)]
    fast_multiplier: f64,
    /// e.g. a promotional Ultrafast multiplier ending on a known date.
    #[serde(default)]
    ultrafast_multiplier: f64,
}

#[cfg(test)]
impl ScheduledPrice {
    /// False for a schedule that only moves service-tier multipliers.
    fn changes_prices(&self) -> bool {
        [self.input, self.output, self.cache_read, self.cache_write, self.cache_write_1h, self.cached_input]
            .iter()
            .any(|v| *v > 0.0)
            || self.high_context.is_some()
    }
}

/// Prices for one model, already resolved for the current date. This is what
/// callers read from — it hides the base-vs-scheduled distinction.
struct ResolvedPrice {
    input: f64,
    output: f64,
    cache_read: f64,
    cache_write: f64,
    cache_write_1h: f64,
    cached_input: f64,
    /// The entry's high-context rates, replaced wholesale by a schedule that
    /// carries its own.
    high_context: Option<HighContextTier>,
    fast_multiplier: f64,
    ultrafast_multiplier: f64,
}

impl ResolvedPrice {
    /// Factor applied to every Standard rate for a request on `tier`. Tiers
    /// without a published price fall back one step (Ultrafast → Fast →
    /// Standard) rather than to an invented number.
    fn tier_multiplier(&self, tier: ServiceTier) -> f64 {
        let fast = if self.fast_multiplier > 0.0 { self.fast_multiplier } else { 1.0 };
        match tier {
            ServiceTier::Standard => 1.0,
            ServiceTier::Fast => fast,
            ServiceTier::Ultrafast if self.ultrafast_multiplier > 0.0 => self.ultrafast_multiplier,
            ServiceTier::Ultrafast => fast,
        }
    }
}

/// OpenAI processing tier a Codex request was sent on — Codex records it as
/// `service_tier` in `thread_settings_applied` events. Ordered by price so the
/// higher of two observations can be kept.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum ServiceTier {
    Standard,
    Fast,
    Ultrafast,
}

impl ServiceTier {
    /// Map Codex's `service_tier` value. `"priority"` is the API name of the
    /// tier OpenAI now markets as Fast; anything unrecognised (`"default"`,
    /// `"unset"`, missing) is Standard.
    pub fn from_codex(value: Option<&str>) -> Self {
        match value {
            Some("priority") | Some("fast") => ServiceTier::Fast,
            Some("ultrafast") => ServiceTier::Ultrafast,
            _ => ServiceTier::Standard,
        }
    }
}

impl PricingEntry {
    /// Resolve this entry's prices for `today` (a UTC `YYYY-MM-DD` string),
    /// applying every schedule effective on/before it in date order, so each
    /// one only overrides the fields it sets. Schedules are compared as ISO
    /// date strings, which sort chronologically.
    fn resolve_for(&self, today: &str) -> ResolvedPrice {
        let mut price = ResolvedPrice {
            input: self.input,
            output: self.output,
            cache_read: self.cache_read,
            cache_write: self.cache_write,
            cache_write_1h: self.cache_write_1h,
            cached_input: self.cached_input,
            high_context: self.high_context,
            fast_multiplier: self.fast_multiplier,
            ultrafast_multiplier: self.ultrafast_multiplier,
        };
        let mut effective: Vec<&ScheduledPrice> =
            self.scheduled.iter().filter(|s| s.from.as_str() <= today).collect();
        effective.sort_by(|a, b| a.from.cmp(&b.from));
        for sched in effective {
            if sched.input > 0.0 { price.input = sched.input; }
            if sched.output > 0.0 { price.output = sched.output; }
            if sched.cache_read > 0.0 { price.cache_read = sched.cache_read; }
            if sched.cache_write > 0.0 { price.cache_write = sched.cache_write; }
            if sched.cache_write_1h > 0.0 { price.cache_write_1h = sched.cache_write_1h; }
            if sched.cached_input > 0.0 { price.cached_input = sched.cached_input; }
            if sched.high_context.is_some() { price.high_context = sched.high_context; }
            if sched.fast_multiplier > 0.0 { price.fast_multiplier = sched.fast_multiplier; }
            if sched.ultrafast_multiplier > 0.0 { price.ultrafast_multiplier = sched.ultrafast_multiplier; }
        }
        price
    }
}

/// Today's date as a UTC `YYYY-MM-DD` string, used to resolve scheduled prices.
fn today_utc() -> String {
    chrono::Utc::now().format("%Y-%m-%d").to_string()
}

// --- Public pricing types (used by providers) ---

pub struct ClaudePricing {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write_5m: f64,
    pub cache_write_1h: f64,
}

pub struct CodexPricing {
    pub input: f64,
    pub output: f64,
    pub cached_input: f64,
    /// 0 means a single flat tier (no threshold).
    pub high_threshold_tokens: u64,
    pub high_input: f64,
    pub high_output: f64,
    pub high_cached_input: f64,
}

impl CodexPricing {
    pub(crate) fn flat(input: f64, output: f64, cached_input: f64) -> Self {
        Self {
            input,
            output,
            cached_input,
            high_threshold_tokens: 0,
            high_input: input,
            high_output: output,
            high_cached_input: cached_input,
        }
    }

    /// Rates for one request. OpenAI bills the whole request at the
    /// long-context rate once its input (cached tokens included) is over the
    /// threshold ("Long context: >272K input tokens").
    pub fn tier_for(&self, prompt_tokens: u64) -> CodexPricing {
        if self.high_threshold_tokens > 0 && prompt_tokens > self.high_threshold_tokens {
            CodexPricing::flat(self.high_input, self.high_output, self.high_cached_input)
        } else {
            CodexPricing::flat(self.input, self.output, self.cached_input)
        }
    }
}

pub struct OpenCodePricing {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
    /// 0 means a single flat tier (no threshold).
    pub high_threshold_tokens: u64,
    pub high_input: f64,
    pub high_output: f64,
    pub high_cache_read: f64,
    pub high_cache_write: f64,
}

impl OpenCodePricing {
    fn flat(input: f64, output: f64, cache_read: f64, cache_write: f64) -> Self {
        Self {
            input,
            output,
            cache_read,
            cache_write,
            high_threshold_tokens: 0,
            high_input: input,
            high_output: output,
            high_cache_read: cache_read,
            high_cache_write: cache_write,
        }
    }

    /// (input, output, cache_read, cache_write) rates for one request: models
    /// with a long-context tier (Gemini Pro) bill the whole request at the
    /// higher rates once its prompt exceeds the threshold.
    pub fn tier_for(&self, prompt_tokens: u64) -> (f64, f64, f64, f64) {
        if self.high_threshold_tokens > 0 && prompt_tokens > self.high_threshold_tokens {
            (self.high_input, self.high_output, self.high_cache_read, self.high_cache_write)
        } else {
            (self.input, self.output, self.cache_read, self.cache_write)
        }
    }
}

pub struct KimiPricing {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
}

#[allow(dead_code)]
pub struct GlmPricing {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
}

/// Grok rates. xAI splits pricing into two tiers by prompt length, and once a
/// request crosses the threshold every token in it bills at the higher rate.
/// Call [`GrokPricing::tier_for`] per request to get the rates that apply.
pub struct GrokPricing {
    pub input: f64,
    pub output: f64,
    pub cached_input: f64,
    /// 0 means a single flat tier (no threshold).
    pub high_threshold_tokens: u64,
    pub high_input: f64,
    pub high_output: f64,
    pub high_cached_input: f64,
}

/// The rates that actually apply to one request.
pub struct GrokTier {
    pub input: f64,
    pub output: f64,
    pub cached_input: f64,
}

impl GrokPricing {
    /// Pick the tier from this request's prompt size — at or above the
    /// threshold, the higher rates apply.
    pub fn tier_for(&self, prompt_tokens: u64) -> GrokTier {
        if self.high_threshold_tokens > 0 && prompt_tokens >= self.high_threshold_tokens {
            GrokTier {
                input: self.high_input,
                output: self.high_output,
                cached_input: self.high_cached_input,
            }
        } else {
            GrokTier {
                input: self.input,
                output: self.output,
                cached_input: self.cached_input,
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct GeminiPricing {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    /// 0 means a single flat tier (no threshold).
    pub high_threshold_tokens: u64,
    pub high_input: f64,
    pub high_output: f64,
    pub high_cache_read: f64,
}

impl GeminiPricing {
    /// Flat rates for one request: Pro models bill the whole request at the
    /// long-context rates once its prompt exceeds the threshold (200k).
    pub fn tier_for(&self, prompt_tokens: u64) -> (f64, f64, f64) {
        if self.high_threshold_tokens > 0 && prompt_tokens > self.high_threshold_tokens {
            (self.high_input, self.high_output, self.high_cache_read)
        } else {
            (self.input, self.output, self.cache_read)
        }
    }
}

// --- Loading ---

fn config() -> &'static PricingConfig {
    PRICING.get_or_init(|| {
        // Try loading from user's ~/.claude/pricing.json first
        if let Some(home) = dirs::home_dir() {
            let user_path = home.join(".claude").join("pricing.json");
            if let Ok(contents) = std::fs::read_to_string(&user_path) {
                if let Ok(cfg) = serde_json::from_str(&contents) {
                    eprintln!("[PRICING] Loaded from {}", user_path.display());
                    return cfg;
                }
            }
        }

        // Fallback to embedded
        eprintln!("[PRICING] Using embedded pricing data");
        serde_json::from_str(EMBEDDED_PRICING).expect("embedded pricing.json must be valid")
    })
}

/// Normalize a model id so cosmetic spelling differences don't defeat matching.
///
/// Proxies and gateways (omniroute, LiteLLM, Bedrock, …) rewrite the model id
/// on its way into the log, so the same model arrives under several spellings:
/// `claude-opus-4.8` (dots for hyphens), `CLAUDE5_SONNET` (upper snake), or
/// `kiro/claude-opus-5` (vendor prefix). The patterns in `pricing.json` use one
/// spelling — lowercase, hyphenated — so a dotted id like `claude-opus-4.8`
/// misses `opus-4-8` and falls through to the broader `opus-4` entry, billing
/// Opus 4.8 at Opus 4.1 rates (3x). Folding both sides to the same shape makes
/// the match spelling-independent.
///
/// This only folds spelling; it leaves vendor prefixes alone, since patterns
/// match as substrings and `kiro/claude-opus-5` already contains `opus-5`.
/// Stripping the prefix is [`normalize_model_id`]'s job.
fn canonical_model(model: &str) -> String {
    model
        .chars()
        .map(|c| match c {
            '.' | '_' => '-',
            c => c.to_ascii_lowercase(),
        })
        .collect()
}

/// Model ids already reported as unmatched, so the warning fires once per id
/// rather than once per message.
static WARNED_UNMATCHED: Mutex<Option<HashSet<String>>> = Mutex::new(None);

/// Warn once that `model` matched no pattern and is being billed at
/// `provider`'s default rates. A silent fallback is how a new model id ends up
/// mispriced with nothing to point at, so each unknown id gets one line.
fn warn_unmatched(provider_name: &str, model: &str, default: &str) {
    let mut guard = match WARNED_UNMATCHED.lock() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    };
    let seen = guard.get_or_insert_with(HashSet::new);
    if seen.insert(format!("{}:{}", provider_name, model)) {
        eprintln!(
            "[PRICING] No pattern matched model {:?} in the {} table — billing at the default ({:?}) rates. \
             Add an entry to pricing.json if this model has its own price.",
            model, provider_name, default
        );
    }
}

/// Find the entry for `model`, or the provider's default when nothing matches.
/// `provider_name` only labels the unmatched-model warning.
fn find_pricing_in<'a>(
    provider: &'a ProviderConfig,
    provider_name: &str,
    model: &str,
) -> &'a PricingEntry {
    // Compare canonical forms so dotted/upper/underscored ids from proxies land
    // on the same entry as the hyphenated lowercase ids the patterns are written in.
    let canonical = canonical_model(model);
    // First match wins (order in JSON matters)
    provider
        .models
        .iter()
        .find(|e| canonical.contains(&canonical_model(&e.match_pattern)))
        .unwrap_or_else(|| {
            warn_unmatched(provider_name, model, &provider.default);
            // Fallback to default model
            provider
                .models
                .iter()
                .find(|e| e.match_pattern == provider.default)
                .unwrap_or(&provider.models[0])
        })
}

// --- Public API ---

/// Entry lookup without a provider label, for tests asserting which entry a
/// model id lands on.
#[cfg(test)]
fn find_pricing<'a>(provider: &'a ProviderConfig, model: &str) -> &'a PricingEntry {
    find_pricing_in(provider, "test", model)
}

/// Look up and date-resolve a model's prices in one step.
fn resolved_pricing(provider: &ProviderConfig, provider_name: &str, model: &str) -> ResolvedPrice {
    find_pricing_in(provider, provider_name, model).resolve_for(&today_utc())
}

/// Prefixes a gateway prepends to name the endpoint it routed through. They
/// describe the route, not the model, so they only ever split one model across
/// several rows in the breakdown.
const VENDOR_PREFIXES: &[&str] = &[
    "anthropic", "openai", "azure", "bedrock", "vertex", "google", "xai",
    "moonshot", "zhipu", "kiro", "litellm", "omniroute", "openrouter",
];

/// Stable identity for a model, for use as an aggregation key.
///
/// A proxy can emit the same model under several spellings, and each distinct
/// string becomes its own row in the model breakdown — `claude-opus-4-8` and
/// `claude-opus-4.8` show up as two models, as do `gpt-5.6-sol` and
/// `anthropic-gpt-5.6-sol`. Folding to one form collapses them back into one row.
///
/// Two prefixes are dropped:
/// - a leading `vendor/` path segment (`kiro/claude-opus-5` → `claude-opus-5`),
///   which is unambiguously routing metadata;
/// - a leading `vendor-` token *only when the remainder belongs to a different
///   vendor's family* (`anthropic-gpt-5.6-sol` → `gpt-5-6-sol`). That guard is
///   what keeps `claude-opus-5` intact: stripping `claude-` would leave `opus-5`,
///   an Anthropic family, so no strip happens.
///
/// The result still matches `pricing.json` patterns, which are compared in the
/// same canonical form — every table's patterns are bare model families with no
/// vendor path, so dropping the prefix cannot cost a match.
pub fn normalize_model_id(model: &str) -> String {
    let canonical = canonical_model(model);
    // Routing path segment: the model is whatever follows the last slash.
    let without_path = canonical.rsplit('/').next().unwrap_or(&canonical);
    // Strip a vendor token only when what follows still names a model family.
    // `moonshot` is both a vendor and part of real model ids (`moonshot-v1-8k`),
    // and there the remainder (`v1-8k`) names no family — so it is left alone.
    for vendor in VENDOR_PREFIXES {
        if let Some(rest) = without_path.strip_prefix(&format!("{}-", vendor)) {
            if names_a_family(rest) {
                return rest.to_string();
            }
        }
    }
    without_path.to_string()
}

/// Anthropic model families, as they appear inside a model id.
const ANTHROPIC_FAMILIES: &[&str] =
    &["claude", "opus", "sonnet", "haiku", "fable", "mythos"];

/// True when `id` names a recognizable model family (Anthropic or otherwise).
/// Used to tell a vendor prefix apart from a vendor name that is genuinely part
/// of the model id.
fn names_a_family(id: &str) -> bool {
    !id.is_empty()
        && (ANTHROPIC_FAMILIES.iter().any(|f| id.contains(f))
            || foreign_table(id).is_some()
            || OTHER_FAMILIES.iter().any(|f| id.contains(f)))
}

/// Which non-Anthropic pricing table a model id belongs to, if any.
///
/// Claude Code's log records whatever model id the endpoint reported, so a
/// gateway pointing it at a non-Anthropic model leaves a foreign id in a
/// Claude-shaped log (omniroute writes `anthropic-gpt-5.6-sol` — an OpenAI model
/// behind an Anthropic-compatible endpoint). Matching is on the model family in
/// the id, never on the vendor prefix, precisely because that prefix lies here.
///
/// Returns `None` for Anthropic models and for anything unrecognized, so the
/// caller falls through to the claude table and its unmatched-model warning.
fn foreign_table(canonical: &str) -> Option<&'static str> {
    // Anthropic families first: an Anthropic id must never be routed away, even
    // if some future name happens to contain a foreign substring.
    if ANTHROPIC_FAMILIES.iter().any(|f| canonical.contains(f)) {
        return None;
    }
    // OpenAI/Codex: gpt-*, o3/o4 reasoning models, and the codex variants.
    if canonical.contains("gpt")
        || canonical.contains("codex")
        || canonical.contains("o3-")
        || canonical.contains("o4-")
    {
        return Some("codex");
    }
    if canonical.contains("grok") {
        return Some("grok");
    }
    if canonical.contains("kimi") || canonical.contains("moonshot") {
        return Some("kimi");
    }
    if canonical.contains("glm") {
        return Some("glm");
    }
    None
}

/// Families that are recognizable model names beyond the provider tables above.
/// Only [`names_a_family`] consults these: a vendor prefix in front of
/// `gemini-3` is routing metadata, so it is stripped to keep one model key.
const OTHER_FAMILIES: &[&str] = &["gemini", "deepseek", "qwen", "llama", "mistral"];

/// Price a non-Anthropic model found in a Claude-shaped log, expressed as
/// [`ClaudePricing`] so the caller's cost math is unchanged.
///
/// These providers quote a single discounted rate for cached input rather than
/// Anthropic's separate read/write rates, so `cached_input` maps onto
/// `cache_read` and the cache-write rates are zero — matching how the codex and
/// grok providers already bill their own logs.
fn foreign_model_pricing(model: &str) -> Option<ClaudePricing> {
    let canonical = canonical_model(model);
    let table = foreign_table(&canonical)?;
    let cfg = config();
    let (provider, cached_as_read) = match table {
        "codex" => (&cfg.codex, true),
        "grok" => (cfg.grok.as_ref()?, true),
        "kimi" => (cfg.kimi.as_ref()?, false),
        "glm" => (cfg.glm.as_ref()?, false),
        _ => return None,
    };
    let p = resolved_pricing(provider, table, model);
    Some(ClaudePricing {
        input: p.input,
        output: p.output,
        cache_read: if cached_as_read { p.cached_input } else { p.cache_read },
        cache_write_5m: p.cache_write,
        cache_write_1h: if p.cache_write_1h > 0.0 { p.cache_write_1h } else { p.cache_write },
    })
}

pub fn get_claude_pricing(model: &str) -> ClaudePricing {
    // Claude Code's log can carry non-Anthropic models when a proxy/gateway
    // routes them (omniroute reports e.g. `anthropic-gpt-5.6-sol`). Those have
    // no entry in the claude table, so without this they'd silently bill at the
    // Sonnet default. Route by model family, not by which log file it came from.
    if let Some(p) = foreign_model_pricing(model) {
        return p;
    }
    let p = resolved_pricing(&config().claude, "claude", model);
    ClaudePricing {
        input: p.input,
        output: p.output,
        cache_read: p.cache_read,
        cache_write_5m: p.cache_write,
        cache_write_1h: if p.cache_write_1h > 0.0 { p.cache_write_1h } else { p.cache_write },
    }
}

pub fn get_codex_pricing(model: &str) -> CodexPricing {
    get_codex_pricing_with_tier(model, ServiceTier::Standard).0
}

/// Standard Codex rates plus the factor a request on `tier` pays on top of
/// them. Fast/Ultrafast scale every rate (short and long context) by that one
/// factor, so a request's cost on `tier` is its Standard cost times it.
pub fn get_codex_pricing_with_tier(model: &str, tier: ServiceTier) -> (CodexPricing, f64) {
    let p = resolved_pricing(&config().codex, "codex", model);
    let high = p.high_context;
    let pricing = CodexPricing {
        input: p.input,
        output: p.output,
        cached_input: p.cached_input,
        high_threshold_tokens: high.map_or(0, |h| h.threshold_tokens),
        high_input: high.map_or(p.input, |h| h.input),
        high_output: high.map_or(p.output, |h| h.output),
        high_cached_input: high.map_or(p.cached_input, |h| h.cached_input),
    };
    (pricing, p.tier_multiplier(tier))
}

pub fn get_kimi_pricing(model: &str) -> KimiPricing {
    let cfg = config();
    if let Some(ref kimi) = cfg.kimi {
        let p = resolved_pricing(kimi, "kimi", model);
        return KimiPricing {
            input: p.input,
            output: p.output,
            cache_read: p.cache_read,
        };
    }
    // Fallback defaults
    KimiPricing { input: 0.60, output: 2.00, cache_read: 0.0 }
}

#[allow(dead_code)]
pub fn get_glm_pricing(model: &str) -> GlmPricing {
    let cfg = config();
    if let Some(ref glm) = cfg.glm {
        let p = resolved_pricing(glm, "glm", model);
        return GlmPricing {
            input: p.input,
            output: p.output,
            cache_read: p.cache_read,
        };
    }
    // Fallback defaults
    GlmPricing { input: 0.50, output: 1.00, cache_read: 0.0 }
}

pub fn get_grok_pricing(model: &str) -> GrokPricing {
    let cfg = config();
    if let Some(ref grok) = cfg.grok {
        let p = resolved_pricing(grok, "grok", model);
        let high = p.high_context;
        return GrokPricing {
            input: p.input,
            output: p.output,
            cached_input: p.cached_input,
            high_threshold_tokens: high.map_or(0, |h| h.threshold_tokens),
            high_input: high.map_or(p.input, |h| h.input),
            high_output: high.map_or(p.output, |h| h.output),
            high_cached_input: high.map_or(p.cached_input, |h| h.cached_input),
        };
    }
    // Fallback defaults (Grok 4.6 rates) when pricing.json has no grok section.
    GrokPricing {
        input: 2.00,
        output: 6.00,
        cached_input: 0.50,
        high_threshold_tokens: 200_000,
        high_input: 4.00,
        high_output: 12.00,
        high_cached_input: 1.00,
    }
}

/// Claude-log cost lookup that applies per-request long-context tiers (Grok's
/// 200k doubling, OpenAI's 272k tier, Haiku 5.5's 100k tier).
///
/// [`get_claude_pricing`] can only return one flat rate, so these tiers would
/// otherwise be skipped. Call this at cost time with the full prompt size
/// (`input + cache_read + cache writes`).
pub fn claude_pricing_for(model: &str, prompt_tokens: u64) -> ClaudePricing {
    let canonical = canonical_model(model);
    if foreign_table(&canonical) == Some("grok") {
        let tier = get_grok_pricing(model).tier_for(prompt_tokens);
        return ClaudePricing {
            input: tier.input,
            output: tier.output,
            cache_read: tier.cached_input,
            cache_write_5m: 0.0,
            cache_write_1h: 0.0,
        };
    }
    let mut p = get_claude_pricing(model);
    if foreign_table(&canonical) == Some("codex") {
        let tier = get_codex_pricing(model).tier_for(prompt_tokens);
        p.input = tier.input;
        p.output = tier.output;
        p.cache_read = tier.cached_input;
        return p;
    }
    // Haiku 5.5 bills the whole request at higher rates once its prompt is
    // over 100k tokens (Anthropic counts cache reads and writes in the prompt).
    if foreign_table(&canonical).is_none() {
        let high = resolved_pricing(&config().claude, "claude", model).high_context;
        if let Some(h) = high.filter(|h| prompt_tokens > h.threshold_tokens) {
            p.input = h.input;
            p.output = h.output;
            p.cache_read = h.cached_input;
            if h.cache_write > 0.0 { p.cache_write_5m = h.cache_write; }
            if h.cache_write_1h > 0.0 { p.cache_write_1h = h.cache_write_1h; }
        }
    }
    p
}

pub fn get_opencode_pricing(model: &str) -> OpenCodePricing {
    let cfg = config();
    // Use dedicated opencode pricing if available, otherwise try to match
    // against claude or codex pricing tables based on model name.
    if let Some(ref oc) = cfg.opencode {
        let p = resolved_pricing(oc, "opencode", model);
        let high = p.high_context;
        return OpenCodePricing {
            high_threshold_tokens: high.map_or(0, |h| h.threshold_tokens),
            high_input: high.map_or(p.input, |h| h.input),
            high_output: high.map_or(p.output, |h| h.output),
            high_cache_read: high.map_or(p.cache_read, |h| h.cached_input),
            high_cache_write: high.filter(|h| h.cache_write > 0.0).map_or(p.cache_write, |h| h.cache_write),
            ..OpenCodePricing::flat(p.input, p.output, p.cache_read, p.cache_write)
        };
    }

    // Fallback: try claude pricing first (for claude-* models), then codex
    if model.contains("claude") || model.contains("fable") || model.contains("mythos") || model.contains("sonnet") || model.contains("opus") || model.contains("haiku") {
        let p = resolved_pricing(&cfg.claude, "claude", model);
        OpenCodePricing::flat(p.input, p.output, p.cache_read, p.cache_write)
    } else {
        let p = resolved_pricing(&cfg.codex, "codex", model);
        OpenCodePricing::flat(p.input, p.output, p.cached_input, 0.0)
    }
}

pub fn get_gemini_pricing(model: &str) -> GeminiPricing {
    let cfg = config();
    // Dedicated gemini table first, then the opencode table's gemini rows.
    if let Some(table) = cfg.gemini.as_ref().map(|g| (g, "gemini"))
        .or_else(|| cfg.opencode.as_ref().map(|oc| (oc, "opencode")))
    {
        let p = resolved_pricing(table.0, table.1, model);
        let high = p.high_context;
        return GeminiPricing {
            input: p.input,
            output: p.output,
            cache_read: p.cache_read,
            high_threshold_tokens: high.map_or(0, |h| h.threshold_tokens),
            high_input: high.map_or(p.input, |h| h.input),
            high_output: high.map_or(p.output, |h| h.output),
            high_cache_read: high.map_or(p.cache_read, |h| h.cached_input),
        };
    }
    // Last resort defaults (Gemini 2.5 Pro)
    GeminiPricing {
        input: 1.25,
        output: 10.0,
        cache_read: 0.125,
        high_threshold_tokens: 200_000,
        high_input: 2.50,
        high_output: 15.0,
        high_cache_read: 0.25,
    }
}

// --- Frontend API (pricing table for tooltip display) ---

#[derive(Serialize, Clone)]
pub struct PricingRow {
    pub model: String,
    pub input: String,
    pub output: String,
    pub cache_read: String,
    pub cache_write: String,
}

#[derive(Serialize, Clone)]
pub struct PricingTable {
    pub version: String,
    pub last_updated: String,
    pub claude: Vec<PricingRow>,
    pub codex: Vec<PricingRow>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub opencode: Vec<PricingRow>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub kimi: Vec<PricingRow>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub glm: Vec<PricingRow>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub grok: Vec<PricingRow>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub gemini: Vec<PricingRow>,
}

fn format_price(val: f64) -> String {
    if val == 0.0 {
        "—".to_string()
    } else if val < 0.01 {
        format!("${:.3}", val)
    } else if val == val.floor() {
        format!("${:.0}", val)
    } else {
        format!("${:.2}", val)
    }
}

fn deduplicated_rows(provider: &ProviderConfig, use_cached_input: bool) -> Vec<PricingRow> {
    let today = today_utc();
    let mut rows = Vec::new();
    let mut seen_labels = std::collections::HashSet::new();
    for entry in &provider.models {
        let label = if entry.label.is_empty() { &entry.match_pattern } else { &entry.label };
        if seen_labels.insert(label.to_string()) {
            // Show the price effective today so scheduled changes (e.g. Sonnet 5
            // introductory → standard) surface in the tooltip automatically.
            let p = entry.resolve_for(&today);
            rows.push(PricingRow {
                model: label.to_string(),
                input: format_price(p.input),
                output: format_price(p.output),
                cache_read: format_price(if use_cached_input { p.cached_input } else { p.cache_read }),
                cache_write: if use_cached_input { "—".to_string() } else { format_price(p.cache_write) },
            });
        }
    }
    rows
}

pub fn get_pricing_table() -> PricingTable {
    let cfg = config();
    // Read version/last_updated from the raw JSON
    let raw: serde_json::Value = serde_json::from_str(EMBEDDED_PRICING).unwrap_or_default();
    PricingTable {
        version: raw.get("version").and_then(|v| v.as_str()).unwrap_or("unknown").to_string(),
        last_updated: raw.get("last_updated").and_then(|v| v.as_str()).unwrap_or("unknown").to_string(),
        claude: deduplicated_rows(&cfg.claude, false),
        codex: deduplicated_rows(&cfg.codex, true),
        opencode: cfg.opencode.as_ref().map(|oc| deduplicated_rows(oc, false)).unwrap_or_default(),
        kimi: cfg.kimi.as_ref().map(|k| deduplicated_rows(k, false)).unwrap_or_default(),
        glm: cfg.glm.as_ref().map(|g| deduplicated_rows(g, false)).unwrap_or_default(),
        // Grok quotes a discounted cached-input rate, like Codex — so the cache
        // column reads from cached_input rather than cache_read.
        grok: cfg.grok.as_ref().map(|g| deduplicated_rows(g, true)).unwrap_or_default(),
        gemini: cfg.gemini.as_ref().map(|g| deduplicated_rows(g, false)).unwrap_or_default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_json_parses() {
        let cfg: PricingConfig = serde_json::from_str(EMBEDDED_PRICING).unwrap();
        assert!(!cfg.claude.models.is_empty());
        assert!(!cfg.codex.models.is_empty());
        assert!(cfg.opencode.is_some());
        assert!(!cfg.opencode.unwrap().models.is_empty());
        assert!(cfg.kimi.is_some());
        assert!(!cfg.kimi.unwrap().models.is_empty());
        assert!(cfg.glm.is_some());
        assert!(!cfg.glm.unwrap().models.is_empty());
        assert!(cfg.grok.is_some());
        assert!(!cfg.grok.unwrap().models.is_empty());
    }

    #[test]
    fn grok_45_pricing() {
        let p = get_grok_pricing("grok-4.5");
        assert_eq!(p.input, 2.00);
        assert_eq!(p.output, 6.00);
        assert_eq!(p.cached_input, 0.30);
        assert_eq!(p.high_threshold_tokens, 200_000);
    }

    #[test]
    fn grok_build_variant_bills_as_grok_45() {
        // The CLI reports the agent variant as its model id on some turns.
        let variant = get_grok_pricing("grok-4.5-build");
        let base = get_grok_pricing("grok-4.5");
        assert_eq!(variant.input, base.input);
        assert_eq!(variant.output, base.output);
    }

    #[test]
    fn grok_code_fast_is_cheaper_than_45() {
        let fast = get_grok_pricing("grok-code-fast-1");
        assert_eq!(fast.input, 1.00);
        assert_eq!(fast.output, 2.00);
        // grok-build-0.1 is the same model under its versioned id.
        assert_eq!(get_grok_pricing("grok-build-0.1").input, fast.input);
    }

    #[test]
    fn grok_43_not_billed_as_45() {
        let p43 = get_grok_pricing("grok-4.3");
        assert_eq!(p43.input, 1.25);
        assert_ne!(p43.output, get_grok_pricing("grok-4.5").output);
    }

    #[test]
    fn grok_unknown_model_defaults_to_46() {
        let unknown = get_grok_pricing("grok-9.9-experimental");
        assert_eq!(unknown.input, get_grok_pricing("grok-4.6").input);
        assert_eq!(unknown.cached_input, get_grok_pricing("grok-4.6").cached_input);
    }

    #[test]
    fn grok_46_not_billed_as_45() {
        let p46 = get_grok_pricing("grok-4.6");
        let p45 = get_grok_pricing("grok-4.5");
        assert_eq!(p46.input, p45.input);
        assert_eq!(p46.output, p45.output);
        assert!(p46.cached_input > p45.cached_input);
        assert_eq!(p46.cached_input, 0.50);
        assert_eq!(p46.high_cached_input, 1.00);
    }

    // Regression guard: "grok-4.7" (released 2026-09-21) must match its own
    // entry. Rates equal 4.6 today, but without an entry it only lands there via
    // the default fallback (with an unmatched-model warning) and would silently
    // keep 4.6's rates if the two ever diverge.
    #[test]
    fn grok_47_matches_own_entry() {
        let cfg: PricingConfig = serde_json::from_str(EMBEDDED_PRICING).unwrap();
        let grok = cfg.grok.as_ref().expect("grok config present");
        assert_eq!(find_pricing(grok, "grok-4.7").label, "Grok 4.7");
        let p = get_grok_pricing("grok-4.7");
        assert_eq!(p.input, 2.00);
        assert_eq!(p.output, 6.00);
        assert_eq!(p.cached_input, 0.50);
        assert_eq!(p.high_input, 4.00);
        assert_eq!(p.high_cached_input, 1.00);
    }

    #[test]
    fn grok_46_build_variant_bills_as_46() {
        let variant = get_grok_pricing("grok-4.6-build");
        let base = get_grok_pricing("grok-4.6");
        assert_eq!(variant.cached_input, base.cached_input);
    }

    // Regression guard: Grok 4.7 Fast (Grok Build / Cursor only, id
    // "grok-4.7-build-fast") bills at 2x Grok 4.7. Its id contains "grok-4-7"
    // after canonicalization, so without its own entry it is under-billed by half.
    #[test]
    fn grok_47_fast_not_billed_as_47() {
        for id in ["grok-4.7-build-fast", "grok-4.7-fast"] {
            let p = get_grok_pricing(id);
            assert_eq!(p.input, 4.00, "{id}");
            assert_eq!(p.output, 12.00, "{id}");
            assert_eq!(p.cached_input, 1.00, "{id}");
            assert_eq!(p.high_input, 6.00, "{id}");
            assert_eq!(p.high_output, 18.00, "{id}");
            assert_eq!(p.high_cached_input, 1.50, "{id}");
        }
        // The plain agent variant stays on the standard 4.7 rate.
        assert_eq!(get_grok_pricing("grok-4.7-build").input, 2.00);
    }

    // Regression guard: Kimi K3 ($3/$15) matches no kimi-k2 pattern and falls to
    // the bare "kimi" row at K2 rates ($0.60/$2) — under-billed 5x. K2.6 and
    // K2.7 Code canonicalize to "kimi-k2-6"/"kimi-k2-7-code", which contain
    // "kimi-k2", so they need their own rows above it.
    #[test]
    fn kimi_k3_and_k2x_not_billed_as_k2() {
        let k3 = get_kimi_pricing("kimi-k3");
        assert_eq!(k3.input, 3.00);
        assert_eq!(k3.output, 15.00);
        assert_eq!(k3.cache_read, 0.30);
        // Claude-shaped logs (Kimi via an Anthropic-compatible endpoint) carry
        // cache writes, billed at K3's 5m/1h rates.
        let via_claude = get_claude_pricing("kimi-k3");
        assert!((via_claude.cache_write_5m - 3.00).abs() < 0.001);
        assert!((via_claude.cache_write_1h - 6.00).abs() < 0.001);

        let code = get_kimi_pricing("kimi-k2.7-code");
        assert_eq!((code.input, code.output, code.cache_read), (0.95, 4.00, 0.19));
        let fast = get_kimi_pricing("kimi-k2.7-code-highspeed");
        assert_eq!((fast.input, fast.output, fast.cache_read), (1.90, 8.00, 0.38));
        // K3.1 Pro (10-24) canonicalizes to "kimi-k3-1-pro", which contains
        // "kimi-k3" — without its own rows it bills at K3 ($3/$15), 1.5x over.
        let k31 = get_kimi_pricing("kimi-k3.1-pro");
        assert_eq!((k31.input, k31.output, k31.cache_read), (2.00, 10.00, 0.20));
        let k31_fast = get_kimi_pricing("kimi-k3.1-pro-highspeed");
        assert_eq!((k31_fast.input, k31_fast.output, k31_fast.cache_read), (4.00, 20.00, 0.20));
        let k31_claude = get_claude_pricing("kimi-k3.1-pro");
        assert!((k31_claude.cache_write_5m - 2.00).abs() < 0.001);
        assert!((k31_claude.cache_write_1h - 4.00).abs() < 0.001);
        let k31_fast_claude = get_claude_pricing("kimi-k3.1-pro-highspeed");
        assert!((k31_fast_claude.cache_write_5m - 4.00).abs() < 0.001);
        assert!((k31_fast_claude.cache_write_1h - 8.00).abs() < 0.001);

        let k26 = get_kimi_pricing("kimi-k2.6");
        assert_eq!((k26.input, k26.output, k26.cache_read), (0.95, 4.00, 0.16));
    }

    // Regression guard: GLM-5.x minors canonicalize to "glm-5-N", which contains
    // "glm-5" — without their own rows GLM-5.3 ($1.40/$4.40) bills at GLM-5 and
    // the Flash variants ($0.15-$0.37 input) are over-billed. FlashX must sit
    // above Flash since "glm-5-3-flashx" contains "glm-5-3-flash".
    #[test]
    fn glm_5x_minors_not_billed_as_glm_5() {
        let cases = [
            ("glm-5.3", 1.40, 4.40, 0.26),
            ("glm-5.1", 1.40, 4.40, 0.26),
            ("glm-5.3-flash", 0.15, 0.50, 0.03),
            ("glm-5.3-flashx", 0.37, 1.25, 0.075),
            ("glm-5.3-flashx-legal", 0.37, 1.25, 0.075),
            ("glm-5", 1.00, 3.20, 0.20),
            ("glm-4.7", 0.60, 2.20, 0.11),
            ("glm-4.5-air", 0.20, 1.10, 0.03),
        ];
        for (id, input, output, cache_read) in cases {
            let p = get_glm_pricing(id);
            assert_eq!((p.input, p.output, p.cache_read), (input, output, cache_read), "{id}");
        }
        assert_eq!(get_glm_pricing("glm-4.7-flash").input, 0.0, "GLM-4.7 Flash is free");
        assert_eq!(get_glm_pricing("glm-4.7-flashx").input, 0.07);
    }

    // Regression guard: DeepSeek V4 ids all contain "deepseek" and fell to the V3
    // row ($0.27/$1.10). Off-peak rates are used since peak/off-peak is decided
    // by wall-clock time, which the logs don't price per request.
    #[test]
    fn opencode_deepseek_v4_not_billed_as_v3() {
        for id in ["deepseek-flash", "deepseek/deepseek-flash", "deepseek-v4-flash"] {
            let p = get_opencode_pricing(id);
            assert!((p.input - 0.15).abs() < 0.001, "{id}");
            assert!((p.output - 0.60).abs() < 0.001, "{id}");
            assert!((p.cache_read - 0.003).abs() < 0.0001, "{id}");
        }
        let pro = get_opencode_pricing("deepseek-v4-pro");
        assert!((pro.input - 0.66).abs() < 0.001);
        assert!((pro.output - 1.98).abs() < 0.001);
    }

    #[test]
    fn scheduled_override_moves_the_high_context_tier_too() {
        // Base and high rates live in one entry, so a scheduled price change has
        // to move both — otherwise the base shifts on the `from` date while long
        // prompts keep billing at the old high rate, with nothing to signal it.
        let entry: PricingEntry = serde_json::from_str(
            r#"{ "match": "grok-test", "input": 2.0, "output": 6.0, "cached_input": 0.3,
                 "high_context": { "threshold_tokens": 200000, "input": 4.0, "output": 12.0, "cached_input": 0.6 },
                 "scheduled": [ { "from": "2026-01-01", "input": 3.0, "output": 9.0,
                   "high_context": { "threshold_tokens": 200000, "input": 6.0, "output": 18.0, "cached_input": 0.9 } } ] }"#,
        )
        .unwrap();

        let resolved = entry.resolve_for("2026-07-29");
        assert_eq!(resolved.input, 3.0);
        let high = resolved.high_context.expect("scheduled high tier");
        assert_eq!(high.input, 6.0);
        assert_eq!(high.output, 18.0);
    }

    #[test]
    fn schedule_without_high_context_keeps_the_base_tier() {
        let entry: PricingEntry = serde_json::from_str(
            r#"{ "match": "grok-test", "input": 2.0, "output": 6.0,
                 "high_context": { "threshold_tokens": 200000, "input": 4.0, "output": 12.0, "cached_input": 0.6 },
                 "scheduled": [ { "from": "2026-01-01", "input": 3.0 } ] }"#,
        )
        .unwrap();

        let resolved = entry.resolve_for("2026-07-29");
        assert_eq!(resolved.input, 3.0);
        assert_eq!(resolved.high_context.expect("base high tier").input, 4.0);
    }

    #[test]
    fn grok_high_context_tier_doubles_rates() {
        let p = get_grok_pricing("grok-4.5");
        let below = p.tier_for(199_999);
        let above = p.tier_for(200_000);
        assert_eq!(below.input, 2.00);
        assert_eq!(above.input, 4.00);
        assert_eq!(above.output, 12.00);
        assert_eq!(above.cached_input, 0.60);
    }

    #[test]
    fn claude_opus_pricing() {
        let p = get_claude_pricing("claude-opus-4-6-20260320");
        assert!((p.input - 5.0).abs() < 0.001);
        assert!((p.output - 25.0).abs() < 0.001);
        assert!((p.cache_write_5m - 6.25).abs() < 0.001);
        assert!((p.cache_write_1h - 10.0).abs() < 0.001);
    }

    // Regression guard: "opus-4-7" must match its own entry, not fall through
    // to the "opus-4" substring and get billed at Opus 4.1 rates ($15/$75).
    #[test]
    fn claude_opus_47_not_billed_as_41() {
        let p = get_claude_pricing("claude-opus-4-7-20260416");
        assert!((p.input - 5.0).abs() < 0.001, "Opus 4.7 input must be $5/MTok, got ${}", p.input);
        assert!((p.output - 25.0).abs() < 0.001, "Opus 4.7 output must be $25/MTok, got ${}", p.output);
        assert!((p.cache_read - 0.50).abs() < 0.001);
        assert!((p.cache_write_5m - 6.25).abs() < 0.001);
        assert!((p.cache_write_1h - 10.0).abs() < 0.001);
    }

    #[test]
    fn opencode_opus_47_not_billed_as_41() {
        let p = get_opencode_pricing("anthropic/claude-opus-4-7-20260416");
        assert!((p.input - 5.0).abs() < 0.001, "Opencode Opus 4.7 input must be $5/MTok, got ${}", p.input);
        assert!((p.output - 25.0).abs() < 0.001);
    }

    // Regression guard: "opus-4-8" must match its own entry, not fall through
    // to the "opus-4" substring and get billed at Opus 4.1 rates ($15/$75).
    // Opus 4.8 shares 4.5/4.6/4.7 pricing ($5/$25) but needs its own entry
    // so the substring match does not land on "opus-4" (Opus 4.1/4).
    #[test]
    fn claude_opus_48_not_billed_as_41() {
        let p = get_claude_pricing("claude-opus-4-8-20260528");
        assert!((p.input - 5.0).abs() < 0.001, "Opus 4.8 input must be $5/MTok, got ${}", p.input);
        assert!((p.output - 25.0).abs() < 0.001, "Opus 4.8 output must be $25/MTok, got ${}", p.output);
        assert!((p.cache_read - 0.50).abs() < 0.001);
        assert!((p.cache_write_5m - 6.25).abs() < 0.001);
        assert!((p.cache_write_1h - 10.0).abs() < 0.001);
    }

    #[test]
    fn opencode_opus_48_not_billed_as_41() {
        let p = get_opencode_pricing("anthropic/claude-opus-4-8-20260528");
        assert!((p.input - 5.0).abs() < 0.001, "Opencode Opus 4.8 input must be $5/MTok, got ${}", p.input);
        assert!((p.output - 25.0).abs() < 0.001);
    }

    // Regression guard: "claude-fable-5" must resolve to its own Fable entry
    // ($10/$50), not fall through to the "sonnet" default and get under-billed
    // at Sonnet rates ($3/$15). Fable 5 is the top tier above Opus.
    #[test]
    fn claude_fable_5_not_billed_as_sonnet() {
        let p = get_claude_pricing("claude-fable-5");
        assert!((p.input - 10.0).abs() < 0.001, "Fable 5 input must be $10/MTok, got ${}", p.input);
        assert!((p.output - 50.0).abs() < 0.001, "Fable 5 output must be $50/MTok, got ${}", p.output);
        assert!((p.cache_read - 1.00).abs() < 0.001);
        assert!((p.cache_write_5m - 12.5).abs() < 0.001);
        assert!((p.cache_write_1h - 20.0).abs() < 0.001);
    }

    #[test]
    fn opencode_fable_5_not_billed_as_sonnet() {
        let p = get_opencode_pricing("anthropic/claude-fable-5");
        assert!((p.input - 10.0).abs() < 0.001, "Opencode Fable 5 input must be $10/MTok, got ${}", p.input);
        assert!((p.output - 50.0).abs() < 0.001);
    }

    // Regression guard: "claude-fable-5-1" contains the substring "fable-5", so
    // without its own entry it would fall back to Fable 5 and bill cache reads
    // at $1.00 instead of $0.25 (Fable 5.1 cut cache reads to 0.025x base input;
    // input/output/cache writes are unchanged). The 5-1 entry must sit above 5.
    #[test]
    fn claude_fable_51_cache_read_not_billed_as_fable_5() {
        let p = get_claude_pricing("claude-fable-5-1");
        assert!((p.input - 10.0).abs() < 0.001, "Fable 5.1 input must be $10/MTok, got ${}", p.input);
        assert!((p.output - 50.0).abs() < 0.001, "Fable 5.1 output must be $50/MTok, got ${}", p.output);
        assert!((p.cache_read - 0.25).abs() < 0.001, "Fable 5.1 cache read must be $0.25/MTok, got ${}", p.cache_read);
        assert!((p.cache_write_5m - 12.5).abs() < 0.001);
        assert!((p.cache_write_1h - 20.0).abs() < 0.001);
    }

    #[test]
    fn opencode_fable_51_cache_read_not_billed_as_fable_5() {
        let p = get_opencode_pricing("anthropic/claude-fable-5-1");
        assert!((p.input - 10.0).abs() < 0.001, "Opencode Fable 5.1 input must be $10/MTok, got ${}", p.input);
        assert!((p.cache_read - 0.25).abs() < 0.001, "Opencode Fable 5.1 cache read must be $0.25/MTok, got ${}", p.cache_read);
    }

    #[test]
    fn claude_mythos_51_cache_read_not_billed_as_mythos_5() {
        let p = get_claude_pricing("claude-mythos-5-1");
        assert!((p.input - 10.0).abs() < 0.001, "Mythos 5.1 input must be $10/MTok, got ${}", p.input);
        assert!((p.cache_read - 0.25).abs() < 0.001, "Mythos 5.1 cache read must be $0.25/MTok, got ${}", p.cache_read);
    }

    // Regression guard: Fable 5.2 / Mythos 5.2 (2026-11) cut prices to $8/$40,
    // cache read $0.20 (0.025x), cache write $10 (5m) / $16 (1h). Without their own
    // entries "claude-fable-5-2" canonicalizes past "fable-5-1" and lands on
    // "fable-5" — billed at $10/$50 with $1.00 cache reads (1.25x input/output,
    // 5x cache read over-billing). The 5-2 entries must sit above 5-1 / 5.
    #[test]
    fn claude_fable_52_not_billed_as_fable_5() {
        for id in ["claude-fable-5-2", "claude-fable-5-2[1m]", "claude-fable-5.2"] {
            let p = get_claude_pricing(id);
            assert!((p.input - 8.0).abs() < 0.001, "{id} input must be $8/MTok, got ${}", p.input);
            assert!((p.output - 40.0).abs() < 0.001, "{id} output must be $40/MTok, got ${}", p.output);
            assert!((p.cache_read - 0.20).abs() < 0.001, "{id} cache read must be $0.20/MTok, got ${}", p.cache_read);
            assert!((p.cache_write_5m - 10.0).abs() < 0.001, "{id} 5m cache write must be $10/MTok");
            assert!((p.cache_write_1h - 16.0).abs() < 0.001, "{id} 1h cache write must be $16/MTok");
        }
    }

    #[test]
    fn opencode_fable_52_not_billed_as_fable_5() {
        let p = get_opencode_pricing("anthropic/claude-fable-5-2");
        assert!((p.input - 8.0).abs() < 0.001, "Opencode Fable 5.2 input must be $8/MTok, got ${}", p.input);
        assert!((p.output - 40.0).abs() < 0.001, "Opencode Fable 5.2 output must be $40/MTok, got ${}", p.output);
        assert!((p.cache_read - 0.20).abs() < 0.001, "Opencode Fable 5.2 cache read must be $0.20/MTok, got ${}", p.cache_read);
    }

    #[test]
    fn claude_mythos_52_not_billed_as_mythos_5() {
        let p = get_claude_pricing("claude-mythos-5-2");
        assert!((p.input - 8.0).abs() < 0.001, "Mythos 5.2 input must be $8/MTok, got ${}", p.input);
        assert!((p.output - 40.0).abs() < 0.001, "Mythos 5.2 output must be $40/MTok, got ${}", p.output);
        assert!((p.cache_read - 0.20).abs() < 0.001, "Mythos 5.2 cache read must be $0.20/MTok, got ${}", p.cache_read);
        let o = get_opencode_pricing("anthropic/claude-mythos-5-2");
        assert!((o.input - 8.0).abs() < 0.001, "Opencode Mythos 5.2 input must be $8/MTok, got ${}", o.input);
        assert!((o.cache_read - 0.20).abs() < 0.001, "Opencode Mythos 5.2 cache read must be $0.20/MTok");
    }

    #[test]
    fn claude_mythos_52_variants_resolve() {
        for id in ["claude-mythos-5-2[1m]", "claude-mythos-5.2"] {
            let p = get_claude_pricing(id);
            assert!((p.input - 8.0).abs() < 0.001, "{id} input must be $8/MTok, got ${}", p.input);
            assert!((p.cache_write_1h - 16.0).abs() < 0.001, "{id} 1h cache write must be $16/MTok");
        }
    }

    // Substring matching has no boundary check: a dated Fable/Mythos 5 snapshot
    // ("claude-fable-5-20261105") contains "fable-5-2" and would be under-billed at
    // 5.2 prices. The "fable-5-202" / "mythos-5-202" guard rows sit above 5-2 and
    // keep those IDs on Fable/Mythos 5, while a dated 5.2 ID ("…-5-2-20261201")
    // still reaches 5.2 (it contains "5-2-2", not "5-202").
    #[test]
    fn dated_fable_5_snapshot_not_billed_as_fable_52() {
        let cfg: PricingConfig = serde_json::from_str(EMBEDDED_PRICING).unwrap();
        assert_eq!(find_pricing(&cfg.claude, "claude-fable-5-20261105").label, "Fable 5");
        assert_eq!(find_pricing(&cfg.claude, "claude-mythos-5-20261105").label, "Mythos 5");
        assert_eq!(find_pricing(&cfg.claude, "claude-fable-5-2-20261201").label, "Fable 5.2");
        assert_eq!(find_pricing(&cfg.claude, "claude-mythos-5-2-20261201").label, "Mythos 5.2");
        assert!((get_opencode_pricing("anthropic/claude-fable-5-20261105").cache_read - 1.00).abs() < 0.001);
    }

    #[test]
    fn claude_fable_52_ordering_keeps_51_entries() {
        let cfg: PricingConfig = serde_json::from_str(EMBEDDED_PRICING).unwrap();
        assert_eq!(find_pricing(&cfg.claude, "claude-fable-5-1").label, "Fable 5.1");
        assert_eq!(find_pricing(&cfg.claude, "claude-mythos-5-1").label, "Mythos 5.1");
        assert_eq!(find_pricing(&cfg.claude, "claude-fable-5-2").label, "Fable 5.2");
        assert_eq!(find_pricing(&cfg.claude, "claude-mythos-5-2").label, "Mythos 5.2");
    }

    // Plain "claude-fable-5" (and 1M-context "claude-fable-5-1[1m]") must keep
    // landing on their own entries after the 5-1 entry was added above them.
    #[test]
    fn claude_fable_51_ordering_is_safe() {
        let cfg: PricingConfig = serde_json::from_str(EMBEDDED_PRICING).unwrap();
        let fable5 = find_pricing(&cfg.claude, "claude-fable-5");
        assert_eq!(fable5.label, "Fable 5");
        assert!((fable5.cache_read - 1.00).abs() < 0.001, "Fable 5 cache read must stay $1.00/MTok");
        let fable51_1m = find_pricing(&cfg.claude, "claude-fable-5-1[1m]");
        assert_eq!(fable51_1m.label, "Fable 5.1");
    }

    // Regression guard: "claude-mythos-5" (Project Glasswing, limited availability)
    // shares Fable 5 pricing ($10/$50) and must not fall through to the "sonnet"
    // default ($3/$15).
    #[test]
    fn claude_mythos_5_not_billed_as_sonnet() {
        let p = get_claude_pricing("claude-mythos-5");
        assert!((p.input - 10.0).abs() < 0.001, "Mythos 5 input must be $10/MTok, got ${}", p.input);
        assert!((p.output - 50.0).abs() < 0.001, "Mythos 5 output must be $50/MTok, got ${}", p.output);
        assert!((p.cache_read - 1.00).abs() < 0.001);
        assert!((p.cache_write_5m - 12.5).abs() < 0.001);
        assert!((p.cache_write_1h - 20.0).abs() < 0.001);
    }

    // Regression guard: "claude-opus-5" must resolve to its own "Opus 5" entry.
    // Its price ($5/$25) coincides with the generic "opus" fallback, so the
    // label is the signal that the match landed on the right entry — without a
    // dedicated entry the tooltip/breakdown would mislabel it "Opus 4.8/4.7/4.6/4.5".
    #[test]
    fn claude_opus_5_matches_own_entry() {
        let p = get_claude_pricing("claude-opus-5");
        assert!((p.input - 5.0).abs() < 0.001, "Opus 5 input must be $5/MTok, got ${}", p.input);
        assert!((p.output - 25.0).abs() < 0.001, "Opus 5 output must be $25/MTok, got ${}", p.output);
        assert!((p.cache_read - 0.50).abs() < 0.001);
        assert!((p.cache_write_5m - 6.25).abs() < 0.001);
        assert!((p.cache_write_1h - 10.0).abs() < 0.001);

        let cfg: PricingConfig = serde_json::from_str(EMBEDDED_PRICING).unwrap();
        let entry = find_pricing(&cfg.claude, "claude-opus-5");
        assert_eq!(entry.label, "Opus 5", "claude-opus-5 must match its own entry, not the generic opus fallback");
    }

    // "opus-5" must not shadow the opus-4-x entries ("claude-opus-4-5..." does
    // not contain "opus-5"), and 1M-context variants like "claude-opus-5[1m]"
    // must still land on the Opus 5 entry.
    #[test]
    fn claude_opus_5_ordering_is_safe() {
        let cfg: PricingConfig = serde_json::from_str(EMBEDDED_PRICING).unwrap();
        let opus45 = find_pricing(&cfg.claude, "claude-opus-4-5-20251101");
        assert_eq!(opus45.label, "Opus 4.8/4.7/4.6/4.5");
        let opus5_1m = find_pricing(&cfg.claude, "claude-opus-5[1m]");
        assert_eq!(opus5_1m.label, "Opus 5");
    }

    // Regression guard: "claude-opus-5-5" (released 2026-09-22) contains "opus-5",
    // so without its own entry it lands on Opus 5 ($5/$25, cache read $0.50) —
    // over-billed 1.25x on tokens and 2.5x on cache reads (0.05x multiplier).
    #[test]
    fn claude_opus_5_5_not_billed_as_opus_5() {
        for id in ["claude-opus-5-5", "claude-opus-5-5[1m]", "claude-opus-5.5"] {
            let p = get_claude_pricing(id);
            assert!((p.input - 4.0).abs() < 0.001, "{id} input must be $4/MTok, got ${}", p.input);
            assert!((p.output - 20.0).abs() < 0.001, "{id} output must be $20/MTok, got ${}", p.output);
            assert!((p.cache_read - 0.20).abs() < 0.001, "{id} cache read must be $0.20/MTok, got ${}", p.cache_read);
            assert!((p.cache_write_5m - 5.0).abs() < 0.001);
            assert!((p.cache_write_1h - 8.0).abs() < 0.001);
        }
        let cfg: PricingConfig = serde_json::from_str(EMBEDDED_PRICING).unwrap();
        assert_eq!(find_pricing(&cfg.claude, "claude-opus-5").label, "Opus 5");
    }

    #[test]
    fn opencode_opus_5_5_not_billed_as_opus_5() {
        let p = get_opencode_pricing("anthropic/claude-opus-5-5");
        assert!((p.input - 4.0).abs() < 0.001, "Opencode Opus 5.5 input must be $4/MTok, got ${}", p.input);
        assert!((p.output - 20.0).abs() < 0.001);
        assert!((p.cache_read - 0.20).abs() < 0.001);
    }

    #[test]
    fn opencode_opus_5_pricing() {
        let p = get_opencode_pricing("anthropic/claude-opus-5");
        assert!((p.input - 5.0).abs() < 0.001, "Opencode Opus 5 input must be $5/MTok, got ${}", p.input);
        assert!((p.output - 25.0).abs() < 0.001);

        let cfg: PricingConfig = serde_json::from_str(EMBEDDED_PRICING).unwrap();
        let oc = cfg.opencode.as_ref().expect("opencode config present");
        let entry = find_pricing(oc, "anthropic/claude-opus-5");
        assert_eq!(entry.label, "Claude Opus 5");
    }

    #[test]
    fn claude_sonnet_pricing() {
        let p = get_claude_pricing("claude-sonnet-4-6-20260320");
        assert!((p.input - 3.0).abs() < 0.001);
        assert!((p.output - 15.0).abs() < 0.001);
        assert!((p.cache_write_5m - 3.75).abs() < 0.001);
        assert!((p.cache_write_1h - 6.0).abs() < 0.001);
    }

    // Regression guard: "claude-sonnet-5" must match its own entry, not fall
    // through to the "sonnet" default (Sonnet 4.x, $3/$15). Its entry sits above
    // the "sonnet" fallback so the substring match lands correctly.
    #[test]
    fn claude_sonnet_5_not_billed_as_sonnet_4x() {
        let cfg: PricingConfig = serde_json::from_str(EMBEDDED_PRICING).unwrap();
        let entry = find_pricing(&cfg.claude, "claude-sonnet-5");
        // Introductory window: $2/$10.
        let intro = entry.resolve_for("2026-07-01");
        assert!((intro.input - 2.0).abs() < 0.001, "Sonnet 5 intro input must be $2/MTok, got ${}", intro.input);
        assert!((intro.output - 10.0).abs() < 0.001, "Sonnet 5 intro output must be $10/MTok, got ${}", intro.output);
        assert!((intro.cache_read - 0.20).abs() < 0.001);
        assert!((intro.cache_write - 2.50).abs() < 0.001);
        assert!((intro.cache_write_1h - 4.0).abs() < 0.001);
    }

    // Anthropic cancelled the scheduled 2026-09-01 increase to $3/$15 — the
    // introductory $2/$10 is now the standard price. The `scheduled` override
    // was removed, so on/after 9/1 the price must stay $2/$10.
    #[test]
    fn claude_sonnet_5_stays_at_2_10_after_cancelled_increase() {
        let cfg: PricingConfig = serde_json::from_str(EMBEDDED_PRICING).unwrap();
        let entry = find_pricing(&cfg.claude, "claude-sonnet-5");

        let on = entry.resolve_for("2026-09-01");
        assert!((on.input - 2.0).abs() < 0.001, "on 9/1 input must stay $2, got ${}", on.input);
        assert!((on.output - 10.0).abs() < 0.001, "on 9/1 output must stay $10, got ${}", on.output);
        assert!((on.cache_read - 0.20).abs() < 0.001);
        assert!((on.cache_write - 2.50).abs() < 0.001);
        assert!((on.cache_write_1h - 4.0).abs() < 0.001);

        let after = entry.resolve_for("2027-01-01");
        assert!((after.input - 2.0).abs() < 0.001);
    }

    // Entries without a `scheduled` array resolve to their base values unchanged.
    #[test]
    fn unscheduled_entry_resolves_to_base() {
        let cfg: PricingConfig = serde_json::from_str(EMBEDDED_PRICING).unwrap();
        let entry = find_pricing(&cfg.claude, "claude-opus-4-8-20260528");
        let p = entry.resolve_for("2026-09-01");
        assert!((p.input - 5.0).abs() < 0.001);
        assert!((p.output - 25.0).abs() < 0.001);
    }

    // Regression guard: "claude-sonnet-5-5" (released 2026-09) contains
    // "sonnet-5". Prices match Sonnet 5 today, but without its own entry it is
    // labelled "Sonnet 5" and would silently inherit any future Sonnet 5 change.
    #[test]
    fn claude_sonnet_5_5_has_own_entry() {
        let cfg: PricingConfig = serde_json::from_str(EMBEDDED_PRICING).unwrap();
        for id in ["claude-sonnet-5-5", "claude-sonnet-5-5[1m]", "claude-sonnet-5.5"] {
            assert_eq!(find_pricing(&cfg.claude, id).label, "Sonnet 5.5", "{id}");
            let p = get_claude_pricing(id);
            assert!((p.input - 2.0).abs() < 0.001, "{id} input must be $2/MTok, got ${}", p.input);
            assert!((p.output - 10.0).abs() < 0.001, "{id} output must be $10/MTok, got ${}", p.output);
            // Cache hits are 0.05x base on Sonnet 5.5 (Sonnet 5 stays at 0.1x).
            assert!((p.cache_read - 0.10).abs() < 0.001, "{id} cache read must be $0.10/MTok, got ${}", p.cache_read);
            assert!((p.cache_write_5m - 2.50).abs() < 0.001);
            assert!((p.cache_write_1h - 4.0).abs() < 0.001);
        }
        assert_eq!(find_pricing(&cfg.claude, "claude-sonnet-5").label, "Sonnet 5");
        assert!((get_claude_pricing("claude-sonnet-5").cache_read - 0.20).abs() < 0.001);
    }

    #[test]
    fn opencode_sonnet_5_5_has_own_entry() {
        let cfg: PricingConfig = serde_json::from_str(EMBEDDED_PRICING).unwrap();
        let oc = cfg.opencode.as_ref().expect("opencode config present");
        assert_eq!(find_pricing(oc, "anthropic/claude-sonnet-5-5").label, "Claude Sonnet 5.5");
        let p = get_opencode_pricing("anthropic/claude-sonnet-5-5");
        assert!((p.input - 2.0).abs() < 0.001);
        assert!((p.output - 10.0).abs() < 0.001);
        assert!((p.cache_read - 0.10).abs() < 0.001);
    }

    // Regression guard: "claude-haiku-5-5" (released 2026-10-07) contains
    // "haiku". Without its own entry it falls through to Haiku 4.5 ($1/$5) and
    // is over-billed 10x.
    #[test]
    fn claude_haiku_5_5_not_billed_as_haiku_45() {
        let cfg: PricingConfig = serde_json::from_str(EMBEDDED_PRICING).unwrap();
        for id in ["claude-haiku-5-5", "claude-haiku-5-5-20261007", "claude-haiku-5.5"] {
            assert_eq!(find_pricing(&cfg.claude, id).label, "Haiku 5.5", "{id}");
            let p = claude_pricing_for(id, 50_000);
            assert!((p.input - 0.10).abs() < 0.001, "{id} input must be $0.10/MTok, got ${}", p.input);
            assert!((p.output - 0.50).abs() < 0.001, "{id}");
            assert!((p.cache_read - 0.01).abs() < 0.0001, "{id}");
            assert!((p.cache_write_5m - 0.125).abs() < 0.0001, "{id}");
            assert!((p.cache_write_1h - 0.20).abs() < 0.0001, "{id}");
        }
    }

    // Haiku 5.5 bills a whole request at 5x once its prompt is over 100k
    // tokens; exactly 100k stays on the base tier.
    #[test]
    fn claude_haiku_5_5_long_prompt_tier() {
        let base = claude_pricing_for("claude-haiku-5-5", 100_000);
        assert!((base.input - 0.10).abs() < 0.001);
        let high = claude_pricing_for("claude-haiku-5-5", 100_001);
        assert!((high.input - 0.50).abs() < 0.001, "input must be $0.50/MTok over 100k, got ${}", high.input);
        assert!((high.output - 2.50).abs() < 0.001);
        assert!((high.cache_read - 0.05).abs() < 0.0001);
        assert!((high.cache_write_5m - 0.625).abs() < 0.0001);
        assert!((high.cache_write_1h - 1.00).abs() < 0.0001);
        // Models without a tier are unaffected by prompt size.
        let opus = claude_pricing_for("claude-opus-5-5", 900_000);
        assert!((opus.input - 4.0).abs() < 0.001);
    }

    #[test]
    fn opencode_haiku_5_5_long_prompt_tier() {
        let p = get_opencode_pricing("anthropic/claude-haiku-5-5");
        assert_eq!(p.tier_for(100_000), (0.10, 0.50, 0.01, 0.125));
        assert_eq!(p.tier_for(100_001), (0.50, 2.50, 0.05, 0.625));
    }

    #[test]
    fn opencode_sonnet_5_not_billed_as_sonnet_4x() {
        let cfg: PricingConfig = serde_json::from_str(EMBEDDED_PRICING).unwrap();
        let oc = cfg.opencode.as_ref().expect("opencode config present");
        let entry = find_pricing(oc, "anthropic/claude-sonnet-5");
        let intro = entry.resolve_for("2026-07-01");
        assert!((intro.input - 2.0).abs() < 0.001, "Opencode Sonnet 5 intro input must be $2/MTok, got ${}", intro.input);
        assert!((intro.output - 10.0).abs() < 0.001);
        // The scheduled 9/1 increase was cancelled — $2/$10 stays after that date.
        let standard = entry.resolve_for("2026-09-01");
        assert!((standard.input - 2.0).abs() < 0.001, "Opencode Sonnet 5 input must stay $2/MTok, got ${}", standard.input);
        assert!((standard.output - 10.0).abs() < 0.001);
    }

    #[test]
    fn claude_haiku_pricing() {
        let p = get_claude_pricing("claude-haiku-4-5-20251001");
        assert!((p.input - 1.0).abs() < 0.001);
        assert!((p.output - 5.0).abs() < 0.001);
        assert!((p.cache_write_5m - 1.25).abs() < 0.001);
        assert!((p.cache_write_1h - 2.0).abs() < 0.001);
    }

    #[test]
    fn claude_unknown_defaults_to_sonnet() {
        let p = get_claude_pricing("claude-unknown-model");
        assert!((p.input - 3.0).abs() < 0.001);
    }

    // --- Proxy/gateway model id normalization ---

    #[test]
    fn canonical_model_folds_case_dots_and_underscores() {
        assert_eq!(canonical_model("claude-opus-4.8"), "claude-opus-4-8");
        assert_eq!(canonical_model("CLAUDE5_SONNET"), "claude5-sonnet");
        assert_eq!(canonical_model("claude-opus-4-8"), "claude-opus-4-8");
        // Vendor prefixes survive canonicalization: patterns match as
        // substrings, so `kiro/claude-opus-5` still contains `opus-5`.
        // Stripping the prefix is normalize_model_id's job, not this one's.
        assert_eq!(canonical_model("kiro/claude-opus-5"), "kiro/claude-opus-5");
    }

    // Regression guard: omniroute reports Opus 4.8 as `claude-opus-4.8` (dots).
    // Before canonical matching, `"claude-opus-4.8".contains("opus-4-8")` was
    // false, so it fell through to the broader `opus-4` entry and billed at Opus
    // 4.1 rates ($15/$75) — a 3x overcharge on every such message.
    #[test]
    fn claude_dotted_opus_48_not_billed_as_41() {
        let dotted = get_claude_pricing("claude-opus-4.8");
        assert!((dotted.input - 5.0).abs() < 0.001, "dotted Opus 4.8 input must be $5/MTok, got ${}", dotted.input);
        assert!((dotted.output - 25.0).abs() < 0.001, "dotted Opus 4.8 output must be $25/MTok, got ${}", dotted.output);

        // Both spellings must price identically.
        let hyphenated = get_claude_pricing("claude-opus-4-8");
        assert!((dotted.input - hyphenated.input).abs() < 0.001);
        assert!((dotted.output - hyphenated.output).abs() < 0.001);
        assert!((dotted.cache_read - hyphenated.cache_read).abs() < 0.001);
        assert!((dotted.cache_write_5m - hyphenated.cache_write_5m).abs() < 0.001);
        assert!((dotted.cache_write_1h - hyphenated.cache_write_1h).abs() < 0.001);
    }

    // Dotted spellings must not shadow neighbouring versions: `claude-opus-4.1`
    // still has to reach the Opus 4.1 entry, not the 4.8 one.
    #[test]
    fn claude_dotted_opus_41_still_resolves_to_41() {
        let cfg: PricingConfig = serde_json::from_str(EMBEDDED_PRICING).unwrap();
        let entry = find_pricing(&cfg.claude, "claude-opus-4.1");
        assert_eq!(entry.label, "Opus 4.1/4");
        let p = get_claude_pricing("claude-opus-4.1");
        assert!((p.input - 15.0).abs() < 0.001, "Opus 4.1 input must stay $15/MTok, got ${}", p.input);
    }

    // Upper snake case ids (`CLAUDE5_SONNET`) matched nothing at all before
    // canonicalization and fell to the default. Now they reach the Sonnet entry.
    #[test]
    fn claude_upper_snake_case_id_matches_sonnet() {
        let cfg: PricingConfig = serde_json::from_str(EMBEDDED_PRICING).unwrap();
        let entry = find_pricing(&cfg.claude, "CLAUDE5_SONNET");
        assert_eq!(entry.label, "Sonnet 4.x");
    }

    // Canonicalization must not disturb any existing resolution. Every pattern,
    // used as a model id, has to land on the entry it did before.
    #[test]
    fn canonical_matching_preserves_existing_resolutions() {
        let cfg: PricingConfig = serde_json::from_str(EMBEDDED_PRICING).unwrap();
        let tables: Vec<(&str, &ProviderConfig)> = vec![
            ("claude", &cfg.claude),
            ("codex", &cfg.codex),
            ("opencode", cfg.opencode.as_ref().unwrap()),
            ("kimi", cfg.kimi.as_ref().unwrap()),
            ("glm", cfg.glm.as_ref().unwrap()),
            ("grok", cfg.grok.as_ref().unwrap()),
        ];
        for (name, provider) in tables {
            // No two patterns may collapse to the same canonical form — that
            // would let one silently shadow the other.
            let mut seen = std::collections::HashSet::new();
            for e in &provider.models {
                assert!(
                    seen.insert(canonical_model(&e.match_pattern)),
                    "[{}] pattern {:?} collides with another after canonicalization",
                    name, e.match_pattern
                );
            }
            // Each pattern, treated as a model id, still resolves to itself
            // (first match wins, so the first pattern containing it may differ —
            // assert against raw matching, which is the pre-change behaviour).
            for e in &provider.models {
                let raw = provider
                    .models
                    .iter()
                    .find(|c| e.match_pattern.contains(&c.match_pattern))
                    .map(|c| c.match_pattern.as_str());
                let canon = find_pricing_in(provider, name, &e.match_pattern).match_pattern.as_str();
                assert_eq!(
                    raw, Some(canon),
                    "[{}] {:?} resolves differently under canonical matching",
                    name, e.match_pattern
                );
            }
        }
    }

    // --- Aggregation-key normalization ---

    // The point of normalization: spellings a gateway emits for one model must
    // collapse to one key, or the breakdown shows the same model twice.
    #[test]
    fn normalize_model_id_collapses_gateway_spellings() {
        // Dotted vs hyphenated.
        assert_eq!(normalize_model_id("claude-opus-4.8"), normalize_model_id("claude-opus-4-8"));
        // Vendor path segment.
        assert_eq!(normalize_model_id("kiro/claude-opus-5"), normalize_model_id("claude-opus-5"));
        assert_eq!(normalize_model_id("claude/claude-opus-5"), normalize_model_id("claude-opus-5"));
        // Contradicting vendor token on a foreign model.
        assert_eq!(normalize_model_id("anthropic-gpt-5.6-sol"), normalize_model_id("gpt-5.6-sol"));
        // Case and underscores.
        assert_eq!(normalize_model_id("CLAUDE-OPUS-5"), normalize_model_id("claude-opus-5"));
    }

    // Distinct models must stay distinct — normalization must not over-merge.
    #[test]
    fn normalize_model_id_keeps_distinct_models_apart() {
        let ids = [
            "claude-opus-5", "claude-opus-4-8", "claude-opus-4-1", "claude-sonnet-5",
            "claude-sonnet-4-6", "claude-haiku-4-5-20251001", "claude-fable-5",
            "claude-mythos-5", "gpt-5.6-sol", "gpt-5.6-terra", "gpt-5-codex", "grok-4.5", "grok-4.6",
        ];
        let mut seen = std::collections::HashMap::new();
        for id in ids {
            let key = normalize_model_id(id);
            if let Some(prev) = seen.insert(key.clone(), id) {
                panic!("{id:?} and {prev:?} both normalize to {key:?}");
            }
        }
    }

    // The Anthropic-family guard: `claude-` is in VENDOR_PREFIXES via `kiro`-style
    // handling, but stripping a family token would turn `claude-opus-5` into
    // `opus-5` and split it from ids that keep the prefix.
    #[test]
    fn normalize_model_id_preserves_anthropic_family_tokens() {
        assert_eq!(normalize_model_id("claude-opus-5"), "claude-opus-5");
        assert_eq!(normalize_model_id("claude-sonnet-5"), "claude-sonnet-5");
        // A vendor prefix in front of an Anthropic model is dropped, but the
        // Anthropic id underneath is left whole.
        assert_eq!(normalize_model_id("bedrock/claude-opus-5"), "claude-opus-5");
    }

    // `moonshot` is both a vendor name and a real model-id prefix
    // (`moonshot-v1-8k`). Stripping it there would destroy the id, so the strip
    // only fires when what remains still names a family.
    #[test]
    fn normalize_model_id_keeps_vendor_names_that_are_part_of_the_id() {
        assert_eq!(normalize_model_id("moonshot-v1-8k"), "moonshot-v1-8k");
        // With a family after it, the prefix is routing metadata and goes.
        assert_eq!(normalize_model_id("moonshot-kimi-k2"), "kimi-k2");
    }

    // Normalized ids must still price correctly — normalization feeds the same
    // lookup, so a normalized key must not lose its pricing entry.
    #[test]
    fn normalized_ids_still_resolve_to_the_same_price() {
        for id in [
            "claude-opus-4.8", "kiro/claude-opus-5", "anthropic-gpt-5.6-sol",
            "CLAUDE-OPUS-5", "claude-sonnet-5", "grok-4.5",
        ] {
            let raw = get_claude_pricing(id);
            let normalized = get_claude_pricing(&normalize_model_id(id));
            assert!(
                (raw.input - normalized.input).abs() < 0.001
                    && (raw.output - normalized.output).abs() < 0.001,
                "{id:?} prices differently after normalization: ${}/${} vs ${}/${}",
                raw.input, raw.output, normalized.input, normalized.output
            );
        }
    }

    // Normalization is idempotent — re-normalizing a stored key is a no-op, so a
    // cache written with normalized keys stays stable across versions.
    #[test]
    fn normalize_model_id_is_idempotent() {
        for id in [
            "claude-opus-4.8", "kiro/claude-opus-5", "anthropic-gpt-5.6-sol",
            "moonshot-v1-8k", "CLAUDE5_SONNET", "gpt-5.6-sol",
        ] {
            let once = normalize_model_id(id);
            assert_eq!(normalize_model_id(&once), once, "{id:?} is not idempotent");
        }
    }

    // --- Foreign models in Claude Code's log ---

    // Regression guard: omniroute routes Claude Code at OpenAI models and logs
    // them as `anthropic-gpt-5.6-sol` — an OpenAI model wearing an Anthropic
    // prefix. Billing it from the claude table meant no pattern matched and it
    // fell to the Sonnet default ($3/$15) instead of GPT-5.6 Sol's $5/$30.
    // OpenAI's long-context rate applies to the whole request only when input
    // is strictly over 272K; models without a long tier stay flat.
    #[test]
    fn codex_tier_for_switches_above_threshold() {
        let p = get_codex_pricing("gpt-6.1-sol");
        assert_eq!(p.high_threshold_tokens, 272_000);
        let short = p.tier_for(272_000);
        assert!((short.input - 2.00).abs() < 0.001 && (short.output - 10.00).abs() < 0.001);
        let long = p.tier_for(272_001);
        assert!((long.input - 4.00).abs() < 0.001, "long input must be $4/MTok, got ${}", long.input);
        assert!((long.output - 15.00).abs() < 0.001);
        assert!((long.cached_input - 0.20).abs() < 0.001);

        let flat = get_codex_pricing("gpt-4o");
        assert_eq!(flat.high_threshold_tokens, 0);
        assert!((flat.tier_for(1_000_000).input - 2.50).abs() < 0.001, "gpt-4o has no long tier");
    }

    // --- Fast / Ultrafast service tiers ---

    #[test]
    fn service_tier_from_codex_values() {
        assert_eq!(ServiceTier::from_codex(Some("priority")), ServiceTier::Fast);
        assert_eq!(ServiceTier::from_codex(Some("ultrafast")), ServiceTier::Ultrafast);
        for v in [Some("default"), Some("unset"), Some("flex"), None] {
            assert_eq!(ServiceTier::from_codex(v), ServiceTier::Standard, "{v:?}");
        }
    }

    // Spot-check against OpenAI's published Fast column (input / cached / output,
    // and the >272K long tier where one exists).
    #[test]
    fn fast_rates_match_openai_table() {
        let cases: &[(&str, [f64; 3], Option<[f64; 3]>)] = &[
            ("gpt-6.3-astra", [16.00, 0.80, 80.00], Some([32.00, 1.60, 120.00])),
            ("gpt-6-luna",    [0.20, 0.02, 1.00],   Some([0.40, 0.04, 1.50])),
            ("gpt-6.1-terra", [2.00, 0.10, 10.00],  Some([4.00, 0.20, 15.00])),
            ("gpt-5.5",       [12.50, 1.25, 75.00], None),
            ("gpt-5.4",       [5.00, 0.50, 30.00],  None),
            ("gpt-4o",        [4.25, 2.125, 17.00], None),
            ("gpt-4o-mini",   [0.25, 0.125, 1.00],  None),
        ];
        // gpt-4o-mini's 5/3 factor isn't exact in decimal; cents-level is enough.
        let close = |g: f64, w: f64| (g - w).abs() < 1e-5;
        for (model, short, long) in cases {
            let (p, m) = get_codex_pricing_with_tier(model, ServiceTier::Fast);
            let got = [p.input * m, p.cached_input * m, p.output * m];
            for (g, w) in got.iter().zip(short) {
                assert!(close(*g, *w), "{model} short fast: got {got:?}, want {short:?}");
            }
            if let Some(long) = long {
                let got = [p.high_input * m, p.high_cached_input * m, p.high_output * m];
                for (g, w) in got.iter().zip(long) {
                    assert!(close(*g, *w), "{model} long fast: got {got:?}, want {long:?}");
                }
            }
        }
    }

    // No published Fast price → bill Standard rather than guess.
    #[test]
    fn model_without_fast_price_stays_standard() {
        for model in ["gpt-5.5-pro", "gpt-6-cyber", "gpt-5-codex"] {
            let (_, m) = get_codex_pricing_with_tier(model, ServiceTier::Fast);
            assert_eq!(m, 1.0, "{model}");
        }
    }

    // Ultrafast without its own multiplier falls back to Fast; gpt-6.2's 3x
    // promotional Ultrafast ends after 2027-02-28 and becomes 6x.
    #[test]
    fn ultrafast_multiplier_fallback_and_schedule() {
        let (_, luna) = get_codex_pricing_with_tier("gpt-6-luna", ServiceTier::Ultrafast);
        assert_eq!(luna, 2.0, "no ultrafast price → Fast 2x");

        let cfg: PricingConfig = serde_json::from_str(EMBEDDED_PRICING).unwrap();
        let astra = find_pricing_in(&cfg.codex, "codex", "gpt-6.2-astra");
        let promo = astra.resolve_for("2027-02-28");
        let after = astra.resolve_for("2027-03-01");
        assert_eq!(promo.tier_multiplier(ServiceTier::Ultrafast), 3.0);
        assert_eq!(after.tier_multiplier(ServiceTier::Ultrafast), 6.0);
        assert_eq!(after.tier_multiplier(ServiceTier::Fast), 2.0, "schedule must not reset Fast");
        assert_eq!(after.input, 8.00, "multiplier-only schedule keeps base prices");
    }

    // A later multiplier-only schedule must not undo an earlier price change:
    // schedules apply cumulatively, each overriding only the fields it sets.
    #[test]
    fn later_multiplier_schedule_keeps_earlier_price_change() {
        let entry: PricingEntry = serde_json::from_str(
            r#"{ "match": "m", "input": 1.0, "output": 2.0, "fast_multiplier": 2.0,
                 "scheduled": [
                   { "from": "2027-01-01", "input": 3.0, "output": 6.0 },
                   { "from": "2027-02-01", "ultrafast_multiplier": 6.0 } ] }"#,
        )
        .unwrap();
        let p = entry.resolve_for("2027-02-15");
        assert_eq!((p.input, p.output), (3.0, 6.0), "price change survives");
        assert_eq!(p.tier_multiplier(ServiceTier::Ultrafast), 6.0);
        assert_eq!(p.tier_multiplier(ServiceTier::Fast), 2.0);
        let before = entry.resolve_for("2026-12-31");
        assert_eq!(before.input, 1.0);
    }

    // GPT models routed through a Claude-shaped log get the same long tier.
    #[test]
    fn claude_log_gpt_model_uses_codex_long_context_tier() {
        for id in ["gpt-5.4", "anthropic-gpt-5.4"] {
            let short = claude_pricing_for(id, 100_000);
            assert!((short.input - 2.50).abs() < 0.001, "{id} short input must be $2.50/MTok, got ${}", short.input);
            let long = claude_pricing_for(id, 300_000);
            assert!((long.input - 5.00).abs() < 0.001, "{id} long input must be $5/MTok, got ${}", long.input);
            assert!((long.output - 22.50).abs() < 0.001, "{id}");
            assert!((long.cache_read - 0.50).abs() < 0.001, "{id}");
            assert!(long.cache_write_5m.abs() < 0.001, "{id} must have no cache-write rate");
        }
    }

    #[test]
    fn claude_log_gpt56_sol_billed_from_codex_table() {
        let codex = get_codex_pricing("gpt-5.6-sol");
        for id in ["gpt-5.6-sol", "anthropic-gpt-5.6-sol"] {
            let p = get_claude_pricing(id);
            assert!((p.input - codex.input).abs() < 0.001, "{id} input must be ${}, got ${}", codex.input, p.input);
            assert!((p.output - codex.output).abs() < 0.001, "{id} output must be ${}, got ${}", codex.output, p.output);
            // OpenAI quotes one discounted cached-input rate, mapped onto cache_read.
            assert!((p.cache_read - codex.cached_input).abs() < 0.001);
            assert!(p.cache_write_5m.abs() < 0.001, "{id} must have no cache-write rate");
        }
    }

    #[test]
    fn claude_log_foreign_families_route_to_their_tables() {
        let grok = get_claude_pricing("grok-4.6");
        let grok_ref = get_grok_pricing("grok-4.6");
        assert!((grok.input - grok_ref.input).abs() < 0.001);
        assert!((grok.output - grok_ref.output).abs() < 0.001);
        assert!((grok.cache_read - grok_ref.cached_input).abs() < 0.001);

        let grok_high = claude_pricing_for("grok-4.6", 200_000);
        assert!((grok_high.input - grok_ref.high_input).abs() < 0.001);
        assert!((grok_high.cache_read - grok_ref.high_cached_input).abs() < 0.001);
        let grok_low = claude_pricing_for("grok-4.6", 199_999);
        assert!((grok_low.cache_read - grok_ref.cached_input).abs() < 0.001);

        let kimi = get_claude_pricing("kimi-k2");
        let kimi_ref = get_kimi_pricing("kimi-k2");
        assert!((kimi.input - kimi_ref.input).abs() < 0.001);
        assert!((kimi.output - kimi_ref.output).abs() < 0.001);

        let codex = get_claude_pricing("gpt-5-codex");
        assert!((codex.input - 1.25).abs() < 0.001, "gpt-5-codex must bill at $1.25, got ${}", codex.input);
    }

    // Anthropic ids must never be routed away, and unknown ids must stay on the
    // claude table so the default fallback (and its warning) still applies.
    #[test]
    fn anthropic_and_unknown_ids_stay_on_claude_table() {
        for id in [
            "claude-opus-5", "claude-sonnet-5", "claude-fable-5", "claude-mythos-5",
            "claude-haiku-4-5-20251001", "opus", "sonnet", "haiku", "fable",
            "kiro/claude-opus-5", "claude/claude-opus-5",
        ] {
            assert!(
                foreign_table(&canonical_model(id)).is_none(),
                "{id} must stay on the claude table"
            );
        }
        assert_eq!(foreign_table(&canonical_model("some-unknown-model")), None);

        // Vendor-prefixed foreign ids still route by family, not by prefix.
        assert_eq!(foreign_table(&canonical_model("anthropic-gpt-5.6-sol")), Some("codex"));
        assert_eq!(foreign_table(&canonical_model("openai/gpt-5.6-terra")), Some("codex"));
    }

    // A Claude id whose spelling comes from a proxy must still price as Anthropic.
    #[test]
    fn claude_pricing_unchanged_for_known_anthropic_ids() {
        let opus5 = get_claude_pricing("claude-opus-5");
        assert!((opus5.input - 5.0).abs() < 0.001);
        assert!((opus5.output - 25.0).abs() < 0.001);
        // Vendor-prefixed Claude ids price identically to the bare id.
        let prefixed = get_claude_pricing("kiro/claude-opus-5");
        assert!((prefixed.input - opus5.input).abs() < 0.001);
        assert!((prefixed.output - opus5.output).abs() < 0.001);
    }

    #[test]
    fn codex_o4_mini_pricing() {
        let p = get_codex_pricing("o4-mini-2025-04-16");
        assert!((p.input - 1.10).abs() < 0.001);
    }

    #[test]
    fn codex_gpt52_pricing() {
        // Official standard rate for base gpt-5.2 is $1.75/$14 — the same as the
        // gpt-5.2-codex variant. The earlier $1.25/$10 was the Batch/Flex rate.
        let p = get_codex_pricing("gpt-5.2");
        assert!((p.input - 1.75).abs() < 0.001, "gpt-5.2 input must be $1.75, got ${}", p.input);
        assert!((p.output - 14.00).abs() < 0.001);
        assert!((p.cached_input - 0.175).abs() < 0.001);
    }

    // Regression guard: these rows had Batch/Flex rates (half the standard
    // price) recorded as standard — under-billing 2x (o3 5x). Values below are
    // the Standard tier from the official pricing page (2026-09-30).
    #[test]
    fn codex_legacy_models_use_standard_tier_rates() {
        for (id, input, output, cached) in [
            ("gpt-5-mini", 0.25, 2.00, 0.025),
            ("o3-2025-04-16", 2.00, 8.00, 0.50),
            ("o4-mini-2025-04-16", 1.10, 4.40, 0.275),
            ("o3-mini", 1.10, 4.40, 0.55),
            ("o3-pro", 20.00, 80.00, 0.0),
            ("gpt-5.2-pro", 21.00, 168.00, 0.0),
            ("gpt-5-pro", 15.00, 120.00, 0.0),
            ("gpt-4.1-nano", 0.10, 0.40, 0.025),
        ] {
            let p = get_codex_pricing(id);
            assert!((p.input - input).abs() < 0.001, "{id} input must be ${input}, got ${}", p.input);
            assert!((p.output - output).abs() < 0.001, "{id} output must be ${output}, got ${}", p.output);
            assert!((p.cached_input - cached).abs() < 0.001, "{id} cached must be ${cached}, got ${}", p.cached_input);
        }
    }

    // Every codex/claude/gemini row must have an opencode twin at the same
    // price. Missing twins silently fell through to a broader pattern (e.g.
    // openai/gpt-5.4-mini billed at gpt-5.4's $2.50) or the Sonnet default.
    #[test]
    fn opencode_mirrors_every_provider_row() {
        let cfg: PricingConfig = serde_json::from_str(EMBEDDED_PRICING).unwrap();
        let oc = cfg.opencode.as_ref().expect("opencode config present");
        let mut tables = vec![("claude", &cfg.claude), ("codex", &cfg.codex)];
        if let Some(g) = cfg.gemini.as_ref() {
            tables.push(("gemini", g));
        }
        for (name, table) in tables {
            for e in &table.models {
                let twin = oc.models.iter().find(|o| o.match_pattern == e.match_pattern);
                let twin = twin.unwrap_or_else(|| panic!("opencode is missing {name} row {:?}", e.match_pattern));
                assert!((twin.input - e.input).abs() < 1e-9, "{name} {:?} input differs", e.match_pattern);
                assert!((twin.output - e.output).abs() < 1e-9, "{name} {:?} output differs", e.match_pattern);
                // Long-context tiers and dated price changes must follow the
                // row into opencode, or OpenCode/agy usage of the same model
                // is billed at the short or pre-change rate.
                assert_same_tier(name, &e.match_pattern, e.high_context, twin.high_context);
                // Multiplier-only schedules (Codex Ultrafast) don't apply to
                // OpenCode, whose logs carry no service tier.
                let own: Vec<_> = e.scheduled.iter().filter(|s| s.changes_prices()).collect();
                let theirs: Vec<_> = twin.scheduled.iter().filter(|s| s.changes_prices()).collect();
                assert_eq!(theirs.len(), own.len(), "{name} {:?} schedule differs", e.match_pattern);
                for (s, t) in own.into_iter().zip(theirs) {
                    assert_eq!(s.from, t.from, "{name} {:?} schedule date differs", e.match_pattern);
                    assert!((s.input - t.input).abs() < 1e-9, "{name} {:?} scheduled input differs", e.match_pattern);
                    assert!((s.output - t.output).abs() < 1e-9, "{name} {:?} scheduled output differs", e.match_pattern);
                    assert_same_tier(name, &e.match_pattern, s.high_context, t.high_context);
                }
            }
        }
    }

    fn assert_same_tier(name: &str, pattern: &str, a: Option<HighContextTier>, b: Option<HighContextTier>) {
        match (a, b) {
            (None, None) => {}
            (Some(a), Some(b)) => {
                assert_eq!(a.threshold_tokens, b.threshold_tokens, "{name} {pattern:?} long threshold differs");
                assert!((a.input - b.input).abs() < 1e-9, "{name} {pattern:?} long input differs");
                assert!((a.output - b.output).abs() < 1e-9, "{name} {pattern:?} long output differs");
                assert!((a.cached_input - b.cached_input).abs() < 1e-9, "{name} {pattern:?} long cached input differs");
            }
            _ => panic!("{name} {pattern:?} long-context tier present on only one side"),
        }
    }

    #[test]
    fn codex_unknown_defaults_to_gpt54() {
        let p = get_codex_pricing("some-future-model");
        assert!((p.input - 2.50).abs() < 0.001);
    }

    // Regression guard: the GPT-5.6 tiers (Sol/Terra/Luna, GA 2026-07-09) must
    // each match their own entry instead of falling through the substring chain
    // to bare "gpt-5" ($1.25/$10) — Sol would be under-billed 4x, Luna
    // over-billed on input.
    //
    // Sol's $4/$20 is a promotion that ends 2026-11-30 (official model page:
    // "a 20% reduction in input pricing and a 33% reduction in output
    // pricing"), so from 2026-12-01 it returns to $5/$30 (cached $0.50,
    // >272K $10/$45/$1). Pinned to dates so the test doesn't flip on Dec 1.
    #[test]
    fn codex_gpt56_sol_pricing() {
        let cfg: PricingConfig = serde_json::from_str(EMBEDDED_PRICING).unwrap();
        for id in ["gpt-5.6-sol", "gpt-5.6"] {
            let entry = find_pricing(&cfg.codex, id);
            let promo = entry.resolve_for("2026-11-30");
            assert!((promo.input - 4.00).abs() < 0.001, "{id} promo input must be $4/MTok, got ${}", promo.input);
            assert!((promo.output - 20.00).abs() < 0.001, "{id} promo output must be $20/MTok, got ${}", promo.output);
            assert!((promo.cached_input - 0.40).abs() < 0.001, "{id}");
            let promo_hc = promo.high_context.expect("promo long-context tier");
            assert!((promo_hc.input - 8.00).abs() < 0.001, "{id}");
            assert!((promo_hc.output - 30.00).abs() < 0.001, "{id}");

            let standard = entry.resolve_for("2026-12-01");
            assert!((standard.input - 5.00).abs() < 0.001, "{id} input must be $5/MTok from Dec 1, got ${}", standard.input);
            assert!((standard.output - 30.00).abs() < 0.001, "{id} output must be $30/MTok from Dec 1, got ${}", standard.output);
            assert!((standard.cached_input - 0.50).abs() < 0.001, "{id}");
            let hc = standard.high_context.expect("standard long-context tier");
            assert_eq!(hc.threshold_tokens, 272000);
            assert!((hc.input - 10.00).abs() < 0.001, "{id} long input must be $10/MTok from Dec 1, got ${}", hc.input);
            assert!((hc.output - 45.00).abs() < 0.001, "{id}");
            assert!((hc.cached_input - 1.00).abs() < 0.001, "{id}");
        }
        for id in ["gpt-5.6-sol", "gpt-5.6"] {
            let entry = find_pricing(cfg.opencode.as_ref().expect("opencode table"), id);
            let promo = entry.resolve_for("2026-11-30");
            assert!((promo.input - 4.00).abs() < 0.001, "opencode {id}");
            assert!((promo.cache_write - 5.00).abs() < 0.001, "opencode {id}");
            let standard = entry.resolve_for("2026-12-01");
            assert!((standard.input - 5.00).abs() < 0.001, "opencode {id} input must be $5/MTok from Dec 1, got ${}", standard.input);
            assert!((standard.output - 30.00).abs() < 0.001, "opencode {id}");
            assert!((standard.cache_read - 0.50).abs() < 0.001, "opencode {id}");
            assert!((standard.cache_write - 6.25).abs() < 0.001, "opencode {id}");
        }
    }

    #[test]
    fn codex_gpt56_terra_pricing() {
        let p = get_codex_pricing("gpt-5.6-terra");
        assert!((p.input - 2.00).abs() < 0.001, "gpt-5.6-terra input must be $2/MTok, got ${}", p.input);
        assert!((p.output - 12.00).abs() < 0.001);
        assert!((p.cached_input - 0.20).abs() < 0.001);
    }

    #[test]
    fn codex_gpt56_luna_pricing() {
        let p = get_codex_pricing("gpt-5.6-luna");
        assert!((p.input - 0.20).abs() < 0.001, "gpt-5.6-luna input must be $0.20/MTok, got ${}", p.input);
        assert!((p.output - 1.20).abs() < 0.001);
        assert!((p.cached_input - 0.02).abs() < 0.001);
    }

    // Bare "gpt-5.6" (no tier suffix) is priced at the flagship Sol rate and
    // must not fall through to the bare "gpt-5" entry.
    #[test]
    fn codex_gpt56_bare_not_billed_as_gpt5() {
        let cfg: PricingConfig = serde_json::from_str(EMBEDDED_PRICING).unwrap();
        assert_eq!(find_pricing(&cfg.codex, "gpt-5.6").label, "gpt-5.6");
        let p = get_codex_pricing("gpt-5.6");
        assert!(p.input >= 4.00, "gpt-5.6 must not fall to gpt-5 ($1.25/MTok), got ${}", p.input);
    }

    // Regression guard: "gpt-6-astra" (flagship, released 2026-09-03) must match
    // its own entry ($10/$50, cached $1), not fall through to the gpt-5.4
    // default ($2.50/$15) and get under-billed 4x.
    #[test]
    fn codex_gpt6_astra_not_billed_as_default() {
        let p = get_codex_pricing("gpt-6-astra");
        assert!((p.input - 10.00).abs() < 0.001, "gpt-6-astra input must be $10/MTok, got ${}", p.input);
        assert!((p.output - 50.00).abs() < 0.001, "gpt-6-astra output must be $50/MTok, got ${}", p.output);
        assert!((p.cached_input - 1.00).abs() < 0.001, "gpt-6-astra cached must be $1/MTok, got ${}", p.cached_input);
    }

    // Bare "gpt-6" falls to the Astra rate (only GPT-6 model published), and the
    // "gpt-6" pattern must not shadow gpt-5.6 entries ("gpt-5.6" does not contain
    // the substring "gpt-6", but guard it explicitly).
    #[test]
    fn codex_gpt6_ordering_is_safe() {
        let bare = get_codex_pricing("gpt-6");
        assert!((bare.input - 10.00).abs() < 0.001, "bare gpt-6 input must be $10/MTok, got ${}", bare.input);
        // Compare labels, not prices: Sol's promo rate changes on 2026-12-01.
        let cfg: PricingConfig = serde_json::from_str(EMBEDDED_PRICING).unwrap();
        assert_eq!(find_pricing(&cfg.codex, "gpt-5.6-sol").label, "gpt-5.6-sol", "gpt-5.6-sol must keep its own row");
    }

    // Regression guard: GPT-6 Sol/Luna (released 2026-09-22) must match their
    // own entries. Without them the bare "gpt-6" fallback bills them at the
    // Astra rate — Sol over-billed 5x, Luna 100x. There is no GPT-6 Terra.
    #[test]
    fn codex_gpt6_sol_luna_not_billed_as_astra() {
        let sol = get_codex_pricing("gpt-6-sol");
        assert!((sol.input - 2.00).abs() < 0.001, "gpt-6-sol input must be $2/MTok, got ${}", sol.input);
        assert!((sol.output - 10.00).abs() < 0.001, "gpt-6-sol output must be $10/MTok, got ${}", sol.output);
        assert!((sol.cached_input - 0.20).abs() < 0.001);
        let luna = get_codex_pricing("gpt-6-luna");
        assert!((luna.input - 0.10).abs() < 0.001, "gpt-6-luna input must be $0.10/MTok, got ${}", luna.input);
        assert!((luna.output - 0.50).abs() < 0.001, "gpt-6-luna output must be $0.50/MTok, got ${}", luna.output);
        assert!((luna.cached_input - 0.01).abs() < 0.001);
    }

    // Regression guard: GPT-6.1 Sol (released 2026-09-29) canonicalizes to
    // "gpt-6-1-sol", which does not contain "gpt-6-sol" — without its own entry
    // it falls to the bare "gpt-6" Astra rate and is over-billed 5x. Only its
    // cached input differs from GPT-6 Sol ($0.10 vs $0.20).
    #[test]
    fn codex_gpt6_1_sol_not_billed_as_astra() {
        for id in ["gpt-6.1-sol", "gpt-6.1", "openai/gpt-6.1-sol"] {
            let p = get_codex_pricing(id);
            assert!((p.input - 2.00).abs() < 0.001, "{id} input must be $2/MTok, got ${}", p.input);
            assert!((p.output - 10.00).abs() < 0.001, "{id} output must be $10/MTok, got ${}", p.output);
            assert!((p.cached_input - 0.10).abs() < 0.001, "{id} cached input must be $0.10/MTok, got ${}", p.cached_input);
        }
        let sol = get_codex_pricing("gpt-6-sol");
        assert!((sol.cached_input - 0.20).abs() < 0.001, "gpt-6-sol must keep its $0.20 cached rate");
    }

    #[test]
    fn opencode_gpt6_1_sol_not_billed_as_astra() {
        let p = get_opencode_pricing("openai/gpt-6.1-sol");
        assert!((p.input - 2.00).abs() < 0.001, "opencode gpt-6.1-sol input must be $2/MTok, got ${}", p.input);
        assert!((p.output - 10.00).abs() < 0.001);
        assert!((p.cache_read - 0.10).abs() < 0.001);
        assert!((p.cache_write - 2.50).abs() < 0.001);
    }

    // Regression guard: GPT-6.1 Terra (listed 2026-10-27) contains "gpt-6-1"
    // after canonicalization, so without its own entry it lands on the bare
    // "gpt-6.1" Sol row and is over-billed 2x ($2/$10 vs $1/$5).
    #[test]
    fn codex_gpt6_1_terra_not_billed_as_sol() {
        for id in ["gpt-6.1-terra", "openai/gpt-6.1-terra"] {
            let p = get_codex_pricing(id);
            assert!((p.input - 1.00).abs() < 0.001, "{id} input must be $1/MTok, got ${}", p.input);
            assert!((p.output - 5.00).abs() < 0.001, "{id} output must be $5/MTok, got ${}", p.output);
            assert!((p.cached_input - 0.05).abs() < 0.001, "{id} cached input must be $0.05/MTok, got ${}", p.cached_input);
        }
        let cfg: PricingConfig = serde_json::from_str(EMBEDDED_PRICING).unwrap();
        let hc = find_pricing(&cfg.codex, "gpt-6.1-terra").high_context.expect("gpt-6.1-terra long-context tier present");
        assert_eq!(hc.threshold_tokens, 272000);
        assert!((hc.input - 2.00).abs() < 0.001);
        assert!((hc.output - 7.50).abs() < 0.001);
        assert!((hc.cached_input - 0.10).abs() < 0.001);
    }

    #[test]
    fn opencode_gpt6_1_terra_not_billed_as_sol() {
        let p = get_opencode_pricing("openai/gpt-6.1-terra");
        assert!((p.input - 1.00).abs() < 0.001, "opencode gpt-6.1-terra input must be $1/MTok, got ${}", p.input);
        assert!((p.output - 5.00).abs() < 0.001);
        assert!((p.cache_read - 0.05).abs() < 0.001);
        assert!((p.cache_write - 1.25).abs() < 0.001);
    }

    // Regression guard: the Daybreak cyber models contain "gpt-5-6" / "gpt-5-5"
    // after canonicalization, so without their own entries they land on the
    // base tier ($4/$20, $5/$30) — under-billed against $12.50/$75.
    #[test]
    fn codex_cyber_models_not_billed_as_base_tier() {
        for id in ["gpt-5.6-cyber", "gpt-5.5-cyber"] {
            let p = get_codex_pricing(id);
            assert!((p.input - 12.50).abs() < 0.001, "{id} input must be $12.50/MTok, got ${}", p.input);
            assert!((p.output - 75.00).abs() < 0.001, "{id} output must be $75/MTok, got ${}", p.output);
            assert!((p.cached_input - 1.25).abs() < 0.001);
        }
        let oc = get_opencode_pricing("openai/gpt-5.6-cyber");
        assert!((oc.input - 12.50).abs() < 0.001);
        assert!((oc.cache_write - 15.625).abs() < 0.001);
    }

    // GPT-Rosalind (life sciences, billed from 2026-10-05) matches no gpt-5/6
    // pattern and would otherwise bill at the gpt-5.4 default ($2.50/$15).
    // Regression guard: GPT-6 Cyber (2026-11-05) and GPT-6 Rosalind (2026-10-30)
    // canonicalize to "gpt-6-cyber" / "gpt-6-rosalind", which contain the bare
    // "gpt-6" Astra pattern ($10/$50). Without their own rows Cyber is
    // under-billed 2x and Rosalind 1.5x. ("gpt-rosalind" does not match them.)
    #[test]
    fn codex_gpt6_cyber_rosalind_not_billed_as_astra() {
        let cfg: PricingConfig = serde_json::from_str(EMBEDDED_PRICING).unwrap();
        for (id, input, output, cached, hc_in, hc_out, hc_cached) in [
            ("gpt-6-cyber", 20.00, 100.00, 2.00, 40.00, 150.00, 4.00),
            ("gpt-6-rosalind", 10.00, 50.00, 1.00, 20.00, 75.00, 2.00),
        ] {
            for model in [id.to_string(), format!("openai/{id}")] {
                let p = get_codex_pricing(&model);
                assert!((p.input - input).abs() < 0.001, "{model} input must be ${input}/MTok, got ${}", p.input);
                assert!((p.output - output).abs() < 0.001, "{model}");
                assert!((p.cached_input - cached).abs() < 0.001, "{model}");
            }
            let hc = find_pricing(&cfg.codex, id).high_context.expect("long-context tier present");
            assert_eq!(hc.threshold_tokens, 272000);
            assert!((hc.input - hc_in).abs() < 0.001, "{id}");
            assert!((hc.output - hc_out).abs() < 0.001, "{id}");
            assert!((hc.cached_input - hc_cached).abs() < 0.001, "{id}");
        }
        let oc = get_opencode_pricing("openai/gpt-6-cyber");
        assert!((oc.input - 20.00).abs() < 0.001);
        assert!((oc.cache_write - 25.00).abs() < 0.001);
        let oc = get_opencode_pricing("openai/gpt-6-rosalind");
        assert!((oc.input - 10.00).abs() < 0.001);
        assert!((oc.cache_write - 12.50).abs() < 0.001);
    }

    // Regression guard: GPT-6.2 Astra/Sol (2026-11-17) canonicalize to
    // "gpt-6-2-astra" / "gpt-6-2-sol", which miss the "gpt-6-astra"/"gpt-6-sol"
    // rows and fall to the bare "gpt-6" Astra row ($10/$50) — Astra over-billed
    // 1.25x and Sol 5x. Bare/unknown "gpt-6.2-*" ids bill as 6.2 Astra.
    #[test]
    fn codex_gpt6_2_and_6_3_not_billed_as_gpt6_astra() {
        let cfg: PricingConfig = serde_json::from_str(EMBEDDED_PRICING).unwrap();
        for (id, label, input, output, cached, hc_in, hc_out, hc_cached) in [
            ("gpt-6.3-astra", "gpt-6.3-astra", 8.00, 40.00, 0.40, 16.00, 60.00, 0.80),
            ("gpt-6-3-astra", "gpt-6.3-astra", 8.00, 40.00, 0.40, 16.00, 60.00, 0.80),
            ("gpt-6.3", "gpt-6.3-astra", 8.00, 40.00, 0.40, 16.00, 60.00, 0.80),
            ("gpt-6.2-astra", "gpt-6.2-astra", 8.00, 40.00, 0.40, 16.00, 60.00, 0.80),
            ("gpt-6.2-sol", "gpt-6.2-sol", 2.00, 10.00, 0.10, 4.00, 15.00, 0.20),
            ("gpt-6.2-astra-law", "gpt-6.2-astra", 8.00, 40.00, 0.40, 16.00, 60.00, 0.80),
            ("gpt-6.2", "gpt-6.2-astra", 8.00, 40.00, 0.40, 16.00, 60.00, 0.80),
        ] {
            for model in [id.to_string(), format!("openai/{id}")] {
                let p = get_codex_pricing(&model);
                assert!((p.input - input).abs() < 0.001, "{model} input must be ${input}/MTok, got ${}", p.input);
                assert!((p.output - output).abs() < 0.001, "{model}");
                assert!((p.cached_input - cached).abs() < 0.001, "{model}");
            }
            let entry = find_pricing(&cfg.codex, &canonical_model(id));
            assert_eq!(entry.label, label, "{id}");
            let hc = entry.high_context.as_ref().expect("long-context tier present");
            assert_eq!(hc.threshold_tokens, 272000);
            assert!((hc.input - hc_in).abs() < 0.001, "{id}");
            assert!((hc.output - hc_out).abs() < 0.001, "{id}");
            assert!((hc.cached_input - hc_cached).abs() < 0.001, "{id}");
        }
    }

    #[test]
    fn opencode_gpt6_2_and_6_3_not_billed_as_gpt6_astra() {
        let p = get_opencode_pricing("openai/gpt-6.3-astra");
        assert_eq!(p.tier_for(272_000), (8.0, 40.0, 0.4, 10.0));
        assert_eq!(p.tier_for(272_001), (16.0, 60.0, 0.8, 20.0));
        let p = get_opencode_pricing("openai/gpt-6.2-astra");
        assert_eq!(p.tier_for(272_000), (8.0, 40.0, 0.4, 10.0));
        assert_eq!(p.tier_for(300_000), (16.0, 60.0, 0.8, 20.0));
        let p = get_opencode_pricing("openai/gpt-6.2-sol");
        assert_eq!(p.tier_for(272_000), (2.0, 10.0, 0.1, 2.5));
        assert_eq!(p.tier_for(300_000), (4.0, 15.0, 0.2, 5.0));
    }

    // GPT-5.5 / 5.4 (and their -pro variants) bill >272K-input requests at 2x
    // input and 1.5x output; without a high_context tier long prompts were
    // under-billed.
    #[test]
    fn codex_gpt55_gpt54_long_context_tiers() {
        let cfg: PricingConfig = serde_json::from_str(EMBEDDED_PRICING).unwrap();
        for (id, hc_in, hc_out, hc_cached) in [
            ("gpt-5.5", 10.00, 45.00, 1.00),
            ("gpt-5.5-pro", 60.00, 270.00, 0.0),
            ("gpt-5.4", 5.00, 22.50, 0.50),
            ("gpt-5.4-pro", 60.00, 270.00, 0.0),
        ] {
            let hc = find_pricing(&cfg.codex, id).high_context.expect("long-context tier present");
            assert_eq!(hc.threshold_tokens, 272000, "{id}");
            assert!((hc.input - hc_in).abs() < 0.001, "{id} long input must be ${hc_in}/MTok, got ${}", hc.input);
            assert!((hc.output - hc_out).abs() < 0.001, "{id}");
            assert!((hc.cached_input - hc_cached).abs() < 0.001, "{id}");
        }
    }

    // gpt-4o / gpt-4o-mini had opencode rows but no codex rows, so Codex logs
    // fell back to the gpt-5.4 default ($2.50/$15) — mini over-billed ~17x.
    #[test]
    fn codex_gpt4o_not_billed_as_default() {
        let p = get_codex_pricing("gpt-4o-mini");
        assert!((p.input - 0.15).abs() < 0.001, "gpt-4o-mini input must be $0.15/MTok, got ${}", p.input);
        assert!((p.output - 0.60).abs() < 0.001);
        assert!((p.cached_input - 0.075).abs() < 0.001);
        let p = get_codex_pricing("gpt-4o-2024-08-06");
        assert!((p.input - 2.50).abs() < 0.001, "gpt-4o input must be $2.50/MTok, got ${}", p.input);
        assert!((p.output - 10.00).abs() < 0.001);
        assert!((p.cached_input - 1.25).abs() < 0.001);
    }

    #[test]
    fn codex_gpt_rosalind_not_billed_as_default() {
        for id in ["gpt-rosalind-research", "gpt-rosalind-discovery"] {
            let p = get_codex_pricing(id);
            assert!((p.input - 5.00).abs() < 0.001, "{id} input must be $5/MTok, got ${}", p.input);
            assert!((p.output - 25.00).abs() < 0.001, "{id}");
            assert!((p.cached_input - 0.50).abs() < 0.001, "{id}");
            let oc = get_opencode_pricing(&format!("openai/{id}"));
            assert!((oc.input - 5.00).abs() < 0.001, "opencode {id}");
            assert_eq!(oc.cache_write, 0.0, "opencode {id}");
        }
    }

    #[test]
    fn opencode_gpt6_sol_luna_pricing() {
        let sol = get_opencode_pricing("openai/gpt-6-sol");
        assert!((sol.input - 2.00).abs() < 0.001, "opencode gpt-6-sol input must be $2/MTok, got ${}", sol.input);
        assert!((sol.cache_write - 2.50).abs() < 0.001);
        let luna = get_opencode_pricing("openai/gpt-6-luna");
        assert!((luna.input - 0.10).abs() < 0.001, "opencode gpt-6-luna input must be $0.10/MTok, got ${}", luna.input);
        assert!((luna.output - 0.50).abs() < 0.001);
    }

    // The entry carries the long-context (>272K) rate card as data. The codex
    // provider does not yet pick tiers per request (grok does) — this pins the
    // rates so a future tier-picker starts from correct numbers.
    #[test]
    fn codex_gpt6_astra_high_context_rates_recorded() {
        let cfg: PricingConfig = serde_json::from_str(EMBEDDED_PRICING).unwrap();
        let entry = find_pricing(&cfg.codex, "gpt-6-astra");
        let hc = entry.high_context.expect("gpt-6-astra long-context tier present");
        assert_eq!(hc.threshold_tokens, 272000);
        assert!((hc.input - 20.00).abs() < 0.001);
        assert!((hc.output - 75.00).abs() < 0.001);
        assert!((hc.cached_input - 2.00).abs() < 0.001);
    }

    #[test]
    fn opencode_gpt6_astra_not_billed_as_sonnet() {
        let p = get_opencode_pricing("openai/gpt-6-astra");
        assert!((p.input - 10.00).abs() < 0.001, "opencode gpt-6-astra input must be $10/MTok, got ${}", p.input);
        assert!((p.output - 50.00).abs() < 0.001);
    }

    #[test]
    fn opencode_gpt56_terra_pricing() {
        let p = get_opencode_pricing("openai/gpt-5.6-terra");
        assert!((p.input - 2.00).abs() < 0.001, "opencode gpt-5.6-terra input must be $2/MTok, got ${}", p.input);
        assert!((p.output - 12.00).abs() < 0.001);
    }

    // Regression guard: "gpt-5-codex" (the default Codex CLI model) must match
    // its own entry, not fall through to the gpt-5.4 default and get billed at
    // $2.50/$15 instead of the correct $1.25/$10 (~1.9x overcharge). Reporter saw
    // Codex daily cost inflated vs. their reference tool.
    #[test]
    fn codex_gpt5_codex_not_billed_as_gpt54() {
        let p = get_codex_pricing("gpt-5-codex");
        assert!((p.input - 1.25).abs() < 0.001, "gpt-5-codex input must be $1.25/MTok, got ${}", p.input);
        assert!((p.output - 10.00).abs() < 0.001, "gpt-5-codex output must be $10/MTok, got ${}", p.output);
        assert!((p.cached_input - 0.125).abs() < 0.001, "gpt-5-codex cached must be $0.125/MTok, got ${}", p.cached_input);
    }

    // contains() ordering guard: "gpt-5.3-codex" must still match its own entry,
    // not the broader gpt-5-codex one.
    #[test]
    fn codex_gpt53_codex_unaffected_by_gpt5_codex_entry() {
        let p = get_codex_pricing("gpt-5.3-codex");
        assert!((p.input - 1.75).abs() < 0.001, "gpt-5.3-codex input must be $1.75/MTok, got ${}", p.input);
        assert!((p.output - 14.00).abs() < 0.001);
    }

    // Regression guard: "gpt-5.2-codex" was previously mis-registered at the
    // gpt-5.2 base rate ($1.25/$10); the codex variant is actually $1.75/$14.
    #[test]
    fn codex_gpt52_codex_uses_codex_rate() {
        let p = get_codex_pricing("gpt-5.2-codex");
        assert!((p.input - 1.75).abs() < 0.001, "gpt-5.2-codex input must be $1.75/MTok, got ${}", p.input);
        assert!((p.output - 14.00).abs() < 0.001, "gpt-5.2-codex output must be $14/MTok, got ${}", p.output);
        assert!((p.cached_input - 0.175).abs() < 0.001);
    }

    // "gpt-5.1-codex-max" / "gpt-5.1-codex-mini" must match their own specific
    // entries before the broader "gpt-5.1-codex" / "gpt-5.1" patterns.
    #[test]
    fn codex_gpt51_codex_variants_resolve_specifically() {
        let max = get_codex_pricing("gpt-5.1-codex-max");
        assert!((max.input - 1.25).abs() < 0.001, "gpt-5.1-codex-max input must be $1.25, got ${}", max.input);
        assert!((max.output - 10.00).abs() < 0.001);
        let mini = get_codex_pricing("gpt-5.1-codex-mini");
        assert!((mini.input - 0.25).abs() < 0.001, "gpt-5.1-codex-mini input must be $0.25, got ${}", mini.input);
        assert!((mini.output - 2.00).abs() < 0.001);
        let base = get_codex_pricing("gpt-5.1");
        assert!((base.input - 1.25).abs() < 0.001, "gpt-5.1 input must be $1.25, got ${}", base.input);
        assert!((base.output - 10.00).abs() < 0.001);
    }

    // "gpt-5" base must resolve to its own entry, not be shadowed by a gpt-5.x
    // pattern (it is placed last, after all gpt-5.x entries).
    #[test]
    fn codex_gpt5_base_resolves_after_dotted_variants() {
        let p = get_codex_pricing("gpt-5");
        assert!((p.input - 1.25).abs() < 0.001, "gpt-5 input must be $1.25, got ${}", p.input);
        assert!((p.output - 10.00).abs() < 0.001);
        // gpt-5.4 must NOT be captured by the gpt-5 base entry
        let dotted = get_codex_pricing("gpt-5.4");
        assert!((dotted.input - 2.50).abs() < 0.001, "gpt-5.4 must stay $2.50, got ${}", dotted.input);
    }

    // Dated snapshot of gpt-5-codex (e.g. gpt-5-codex-2025-09-15) must still
    // resolve to the gpt-5-codex entry.
    #[test]
    fn codex_gpt5_codex_dated_snapshot_resolves() {
        let p = get_codex_pricing("gpt-5-codex-2025-09-15");
        assert!((p.input - 1.25).abs() < 0.001, "dated gpt-5-codex must be $1.25, got ${}", p.input);
        assert!((p.output - 10.00).abs() < 0.001);
    }

    // Opencode "openai/gpt-5-codex" must match the opencode codex entry, not
    // fall through to the opencode default ("sonnet" = $3/$15).
    #[test]
    fn opencode_gpt5_codex_not_billed_as_sonnet() {
        let p = get_opencode_pricing("openai/gpt-5-codex");
        assert!((p.input - 1.25).abs() < 0.001, "opencode gpt-5-codex input must be $1.25, got ${}", p.input);
        assert!((p.output - 10.00).abs() < 0.001, "opencode gpt-5-codex output must be $10, got ${}", p.output);
    }

    // Regression guard: "gpt-5.5" must match its own entry, not fall through
    // to the default ("gpt-5.4") and get billed at GPT-5.4 rates ($2.50/$15).
    #[test]
    fn codex_gpt55_not_billed_as_gpt54() {
        let p = get_codex_pricing("gpt-5.5");
        assert!((p.input - 5.00).abs() < 0.001, "GPT-5.5 input must be $5/MTok, got ${}", p.input);
        assert!((p.output - 30.00).abs() < 0.001, "GPT-5.5 output must be $30/MTok, got ${}", p.output);
        assert!((p.cached_input - 0.50).abs() < 0.001);
    }

    #[test]
    fn codex_gpt55_pro_not_billed_as_gpt54() {
        let p = get_codex_pricing("gpt-5.5-pro");
        assert!((p.input - 30.00).abs() < 0.001, "GPT-5.5 Pro input must be $30/MTok, got ${}", p.input);
        assert!((p.output - 180.00).abs() < 0.001, "GPT-5.5 Pro output must be $180/MTok, got ${}", p.output);
    }

    #[test]
    fn opencode_gpt55_not_billed_as_gpt54() {
        let p = get_opencode_pricing("openai/gpt-5.5");
        assert!((p.input - 5.00).abs() < 0.001, "Opencode GPT-5.5 input must be $5/MTok, got ${}", p.input);
        assert!((p.output - 30.00).abs() < 0.001);
    }

    // Regression guard: dated snapshot IDs (e.g. gpt-5.5-2026-04-23) must
    // resolve to the gpt-5.5 entry, not the gpt-5.4 default fallback.
    #[test]
    fn codex_gpt55_dated_snapshot_resolves_correctly() {
        let p = get_codex_pricing("gpt-5.5-2026-04-23");
        assert!((p.input - 5.00).abs() < 0.001, "GPT-5.5 dated snapshot must match gpt-5.5, got input ${}", p.input);
        assert!((p.output - 30.00).abs() < 0.001);
    }

    // gemini-2.5-pro is shut down on 2026-12-01 and its requests are routed to
    // Gemini 3.8 Flash and "billed at Gemini 3.8 Flash rates" (AI Studio
    // deprecations page), which double on 2027-01-01. 3.8 Flash has no >200K
    // tier, so the old long-context surcharge must disappear with the switch.
    // Pinned to dates so the test doesn't flip on Dec 1.
    #[test]
    fn gemini_25_pro_pricing() {
        let cfg: PricingConfig = serde_json::from_str(EMBEDDED_PRICING).unwrap();
        let tables = [cfg.gemini.as_ref().expect("gemini table"), cfg.opencode.as_ref().expect("opencode table")];
        for model in ["gemini-2.5-pro", "gemini-2.5-pro-preview"] {
            for table in tables {
                let entry = find_pricing(table, &canonical_model(model));
                assert_eq!(entry.label, "Gemini 2.5 Pro", "{model}");
                let before = entry.resolve_for("2026-11-30");
                assert!((before.input - 1.25).abs() < 0.001, "{model}");
                assert!((before.output - 10.0).abs() < 0.001, "{model}");
                assert!((before.cache_read - 0.125).abs() < 0.001, "{model}");
                assert!((before.high_context.expect("2.5 Pro long tier").input - 2.50).abs() < 0.001, "{model}");

                let routed = entry.resolve_for("2026-12-01");
                assert!((routed.input - 0.75).abs() < 0.001, "{model} must bill at 3.8 Flash $0.75 from Dec 1, got ${}", routed.input);
                assert!((routed.output - 3.75).abs() < 0.001, "{model}");
                assert!((routed.cache_read - 0.075).abs() < 0.001, "{model}");
                let hc = routed.high_context.expect("neutralized long tier");
                assert!((hc.input - routed.input).abs() < 0.001 && (hc.output - routed.output).abs() < 0.001,
                    "{model} must have no long-context surcharge after routing");

                let standard = entry.resolve_for("2027-01-01");
                assert!((standard.input - 1.50).abs() < 0.001, "{model} must follow 3.8 Flash to $1.50 on 2027-01-01, got ${}", standard.input);
                assert!((standard.output - 7.50).abs() < 0.001, "{model}");
                assert!((standard.cache_read - 0.15).abs() < 0.001, "{model}");
            }
        }
    }

    // OpenCode/agy bill GPT models from the opencode table, which had no
    // long-context tiers — >272K requests were billed at short rates. Long
    // cache writes follow OpenAI's 1.25x-of-input rule.
    #[test]
    fn opencode_gpt_long_context_tier() {
        let p = get_opencode_pricing("openai/gpt-6-astra");
        assert_eq!(p.tier_for(272_000), (10.00, 50.0, 1.00, 12.5));
        assert_eq!(p.tier_for(272_001), (20.0, 75.0, 2.0, 25.0));
        let p = get_opencode_pricing("openai/gpt-5.4");
        assert_eq!(p.tier_for(300_000), (5.0, 22.5, 0.5, 0.0));
        // Cyber's long cache write is unlisted, so it keeps the base write rate.
        let p = get_opencode_pricing("openai/gpt-6-cyber");
        assert_eq!(p.tier_for(300_000), (40.0, 150.0, 4.0, 25.0));

        let cfg: PricingConfig = serde_json::from_str(EMBEDDED_PRICING).unwrap();
        let sol = find_pricing(cfg.opencode.as_ref().expect("opencode table"), "gpt-5.6-sol");
        let promo = sol.resolve_for("2026-11-30").high_context.expect("promo long tier");
        assert_eq!((promo.input, promo.output, promo.cache_write), (8.0, 30.0, 10.0));
        let standard = sol.resolve_for("2026-12-01").high_context.expect("standard long tier");
        assert_eq!((standard.input, standard.output, standard.cached_input, standard.cache_write), (10.0, 45.0, 1.0, 12.5));
    }

    // Gemini 4 Carbon (11-10) shares Argon's price and Dec 1 increase; Hydrogen
    // (11-12) is cheaper. Both contain "gemini-4", so without their own rows
    // they show as "Gemini 4 Argon" and Hydrogen is over-billed 1.33x.
    #[test]
    fn gemini_4_carbon_hydrogen_have_own_rows() {
        let cfg: PricingConfig = serde_json::from_str(EMBEDDED_PRICING).unwrap();
        let tables = [cfg.gemini.as_ref().expect("gemini table"), cfg.opencode.as_ref().expect("opencode table")];
        for table in tables {
            let carbon = find_pricing(table, &canonical_model("gemini-4-carbon"));
            assert_eq!(carbon.label, "Gemini 4 Carbon");
            assert!((carbon.resolve_for("2026-11-30").input - 2.00).abs() < 0.001);
            let carbon_dec = carbon.resolve_for("2026-12-01");
            assert!((carbon_dec.input - 4.00).abs() < 0.001 && (carbon_dec.output - 20.00).abs() < 0.001);
            assert!((carbon_dec.cache_read - 0.20).abs() < 0.001);

            let hydrogen = find_pricing(table, &canonical_model("google/gemini-4-hydrogen"));
            assert_eq!(hydrogen.label, "Gemini 4 Hydrogen");
            let h = hydrogen.resolve_for("2026-12-01");
            assert!((h.input - 1.50).abs() < 0.001, "hydrogen input must be $1.50/MTok, got ${}", h.input);
            assert!((h.output - 7.50).abs() < 0.001);
            assert!((h.cache_read - 0.075).abs() < 0.001);
        }
    }

    // Gemini 4 Neon (2026-11-18, $3/$15, flat, no promo) contains "gemini-4";
    // without its own row it bills as Argon — 1.5x under now, 1.33x over from
    // Argon's 2026-12-01 increase.
    #[test]
    fn gemini_4_neon_not_billed_as_argon() {
        let cfg: PricingConfig = serde_json::from_str(EMBEDDED_PRICING).unwrap();
        let tables = [cfg.gemini.as_ref().expect("gemini table"), cfg.opencode.as_ref().expect("opencode table")];
        for table in tables {
            for id in ["gemini-4-neon", "google/gemini-4-neon"] {
                let neon = find_pricing(table, &canonical_model(id));
                assert_eq!(neon.label, "Gemini 4 Neon");
                for day in ["2026-11-20", "2026-12-01", "2027-01-01"] {
                    let n = neon.resolve_for(day);
                    assert!((n.input - 3.00).abs() < 0.001, "{id} {day} input: {}", n.input);
                    assert!((n.output - 15.00).abs() < 0.001, "{id} {day}");
                    assert!((n.cache_read - 0.15).abs() < 0.001, "{id} {day}");
                }
            }
        }
    }

    // gemini-3.5-flash has routed to gemini-3.6-flash since 2026-10-08 and is
    // billed at 3.6 Flash rates (incl. its 2027-01-01 increase); the old
    // $1.50/$9 row over-billed it 2x.
    #[test]
    fn gemini_35_flash_billed_as_36_flash() {
        let cfg: PricingConfig = serde_json::from_str(EMBEDDED_PRICING).unwrap();
        let tables = [cfg.gemini.as_ref().expect("gemini table"), cfg.opencode.as_ref().expect("opencode table")];
        for table in tables {
            let old = find_pricing(table, &canonical_model("gemini-3.5-flash"));
            let new = find_pricing(table, &canonical_model("gemini-3.6-flash"));
            assert_eq!(old.label, "Gemini 3.5 Flash");
            for day in ["2026-11-20", "2026-12-31", "2027-01-01"] {
                let (o, n) = (old.resolve_for(day), new.resolve_for(day));
                assert_eq!((o.input, o.output, o.cache_read), (n.input, n.output, n.cache_read), "{day}");
            }
            assert!((old.resolve_for("2026-12-31").input - 0.75).abs() < 0.001);
            assert!((old.resolve_for("2027-01-01").input - 1.50).abs() < 0.001);
        }
    }

    #[test]
    fn gemini_25_flash_pricing() {
        let p = get_gemini_pricing("gemini-2.5-flash");
        assert!((p.input - 0.30).abs() < 0.001);
        assert!((p.output - 2.50).abs() < 0.001);
    }

    // Current 3.x models must hit their own rows, not the "gemini-3" catch-all:
    // 3.5 Flash-Lite vs 3.5 Flash, and dotted ids folded to hyphens.
    #[test]
    fn gemini_3x_models_resolve_to_own_rows() {
        let cases = [
            ("gemini-3.5-flash-lite", 0.30, 2.50),
            ("gemini-3.1-flash-lite-preview", 0.25, 1.50),
            ("gemini-3.1-pro-preview", 2.00, 12.00),
        ];
        for (model, input, output) in cases {
            let p = get_gemini_pricing(&normalize_model_id(model));
            assert!((p.input - input).abs() < 0.001, "{model} input: got ${}", p.input);
            assert!((p.output - output).abs() < 0.001, "{model} output: got ${}", p.output);
        }
    }

    // OpenCode routes Gemini too; its table must carry the same current rates
    // instead of falling through to stale rows or the "gemini-3" catch-all.
    #[test]
    fn opencode_gemini_rows_match_the_gemini_table() {
        for (model, input, output, cache) in [
            ("gemini-3.5-flash-lite", 0.30, 2.50, 0.03),
            ("gemini-3.1-pro-preview", 2.00, 12.00, 0.20),
            ("gemini-2.5-flash", 0.30, 2.50, 0.03),
            // gemini-2.5-pro changes price on 2026-12-01; its opencode row is
            // checked date-pinned in gemini_25_pro_pricing.
        ] {
            let p = get_opencode_pricing(&normalize_model_id(model));
            assert!((p.input - input).abs() < 1e-9, "{model} input: {}", p.input);
            assert!((p.output - output).abs() < 1e-9, "{model} output: {}", p.output);
            assert!((p.cache_read - cache).abs() < 1e-9, "{model} cache: {}", p.cache_read);
        }
    }

    // OpenCode requests to Gemini Pro above 200k bill at the long-context tier.
    #[test]
    fn opencode_gemini_pro_long_context_tier() {
        let p = get_opencode_pricing(&normalize_model_id("google/gemini-3.1-pro-preview"));
        assert_eq!(p.tier_for(200_000), (2.00, 12.00, 0.2, 0.0));
        assert_eq!(p.tier_for(300_000), (4.00, 18.00, 0.4, 0.0));
        let flash = get_opencode_pricing(&normalize_model_id("gemini-3.5-flash-lite"));
        assert_eq!(flash.tier_for(900_000), (0.30, 2.50, 0.03, 0.0));
    }

    // Pro models bill the whole request at long-context rates above 200k.
    #[test]
    fn gemini_pro_long_context_tier() {
        // (gemini-2.5-pro's tier is checked date-pinned in gemini_25_pro_pricing,
        // since it is routed to 3.8 Flash and loses the tier on 2026-12-01.)
        let p = get_gemini_pricing(&normalize_model_id("gemini-3.1-pro-preview"));
        assert_eq!(p.tier_for(200_000), (2.0, 12.0, 0.2));
        assert_eq!(p.tier_for(200_001), (4.0, 18.0, 0.4));
        // Flash has no long-context tier.
        let p = get_gemini_pricing(&normalize_model_id("gemini-3.5-flash-lite"));
        assert_eq!(p.tier_for(900_000), (0.30, 2.50, 0.03));
    }

    // 3.6–3.8 Flash promo pricing ends 2026-12-31; the scheduled row doubles it.
    #[test]
    fn gemini_38_flash_price_doubles_in_2027() {
        let g = config().gemini.as_ref().expect("gemini table");
        let entry = find_pricing(g, "gemini-3-8-flash");
        let before = entry.resolve_for("2026-12-31");
        let after = entry.resolve_for("2027-01-01");
        assert!((before.input - 0.75).abs() < 0.001 && (before.output - 3.75).abs() < 0.001);
        assert!((after.input - 1.50).abs() < 0.001 && (after.output - 7.50).abs() < 0.001);
    }

    // Gemini 4 Argon (GA 2026-10-13 as `gemini-4-argon`) must not fall
    // through to the bare "gemini" catch-all and bill at 2.5 Pro rates. Its
    // intro price ($2/$10, cache $0.10) runs through 2026-11-30, then doubles.
    #[test]
    fn gemini_4_not_billed_as_25_pro() {
        let cfg: PricingConfig = serde_json::from_str(EMBEDDED_PRICING).unwrap();
        let tables = [cfg.gemini.as_ref().expect("gemini table"), cfg.opencode.as_ref().expect("opencode table")];
        for model in ["gemini-4-argon", "gemini-4-argon-preview", "google/gemini-4"] {
            let id = normalize_model_id(model);
            for table in tables {
                let entry = find_pricing(table, &canonical_model(&id));
                assert_eq!(entry.label, "Gemini 4 Argon", "{model}");
                let intro = entry.resolve_for("2026-11-30");
                assert!((intro.input - 2.00).abs() < 0.001, "{model} input must be $2/MTok, got ${}", intro.input);
                assert!((intro.output - 10.00).abs() < 0.001, "{model}");
                assert!((intro.cache_read - 0.10).abs() < 0.001, "{model}");
                let standard = entry.resolve_for("2026-12-01");
                assert!((standard.input - 4.00).abs() < 0.001, "{model} input must be $4/MTok from Dec 1, got ${}", standard.input);
                assert!((standard.output - 20.00).abs() < 0.001, "{model}");
                assert!((standard.cache_read - 0.20).abs() < 0.001, "{model}");
            }
        }
    }

    // Gemini 3 Flash and 2.5 Flash-Lite must match their own entries instead of
    // falling through the substring chain to "gemini-3" (Pro) / "gemini-2.5-flash".
    #[test]
    fn gemini_3_flash_not_billed_as_3_pro() {
        let p = get_gemini_pricing("gemini-3-flash-preview");
        assert!((p.input - 0.50).abs() < 0.001, "gemini-3-flash input must be $0.50/MTok, got ${}", p.input);
        assert!((p.output - 3.00).abs() < 0.001);
    }

    // Gemma 4 is a valid Gemini CLI model but has no paid tier; it must not
    // fall through to the 2.5 Pro default.
    #[test]
    fn gemma_is_free_not_billed_as_default() {
        for model in ["gemma-4-31b-it", "gemma-4-26b-a4b-it"] {
            let p = get_gemini_pricing(&normalize_model_id(model));
            assert_eq!((p.input, p.output, p.cache_read), (0.0, 0.0, 0.0), "{model}");
        }
    }

    #[test]
    fn gemini_25_flash_lite_not_billed_as_flash() {
        // Normalized ids (dots folded to hyphens) must land on the same entry.
        let p = get_gemini_pricing(&normalize_model_id("gemini-2.5-flash-lite"));
        assert!((p.input - 0.10).abs() < 0.001, "gemini-2.5-flash-lite input must be $0.10/MTok, got ${}", p.input);
        assert!((p.output - 0.40).abs() < 0.001);
    }

    // GLM-5.4 (API 2026-12-02, same $1.40/$4.40/$0.26 as GLM-5.3) canonicalizes
    // to "glm-5-4", missing every 5.x row and landing on the bare "glm-5" row
    // ($1.00/$3.20) — ~1.4x under-billed and mislabeled.
    #[test]
    fn glm_5_4_not_billed_as_glm_5() {
        for id in ["glm-5.4", "glm-5-4", "zai/glm-5.4"] {
            let p = get_glm_pricing(&normalize_model_id(id));
            assert_eq!((p.input, p.output, p.cache_read), (1.40, 4.40, 0.26), "{id}");
        }
    }

    // Image models: one output rate per row, so the image-output rate is used
    // (the dominant output). gemini-nano-banana-3 (2026-12-08) fell to the
    // bare "gemini" default ($1.25/$10) and gemini-3.1-flash-image to the
    // "gemini-3" Pro row ($2/$12); gpt-image-2 matched nothing in codex and
    // the Sonnet default in opencode.
    #[test]
    fn image_models_billed_at_their_own_rates() {
        let cfg: PricingConfig = serde_json::from_str(EMBEDDED_PRICING).unwrap();
        let tables = [cfg.gemini.as_ref().expect("gemini table"), cfg.opencode.as_ref().expect("opencode table")];
        for table in tables {
            for (id, label, input, output) in [
                ("gemini-nano-banana-3", "Gemini Nano Banana 3", 1.50, 30.0),
                ("google/gemini-nano-banana-3", "Gemini Nano Banana 3", 1.50, 30.0),
                ("gemini-3.1-flash-image", "Gemini 3.1 Flash Image", 0.50, 60.0),
            ] {
                let entry = find_pricing(table, &canonical_model(id));
                assert_eq!(entry.label, label, "{id}");
                let e = entry.resolve_for("2026-12-16");
                assert!((e.input - input).abs() < 0.001, "{id} input: {}", e.input);
                assert!((e.output - output).abs() < 0.001, "{id} output: {}", e.output);
            }
        }
        for model in ["gpt-image-2", "openai/gpt-image-2"] {
            let p = get_codex_pricing(model);
            assert_eq!((p.input, p.output, p.cached_input), (5.0, 30.0, 1.25), "{model}");
            let o = get_opencode_pricing(model);
            assert_eq!(o.tier_for(1_000), (5.0, 30.0, 1.25, 0.0), "{model}");
        }
    }

    // OpenAI healthcare variants (2026-11-24 / 12-11) share their base model's
    // Standard rates; the base rows must keep catching them by substring.
    #[test]
    fn codex_healthcare_variants_bill_as_base_model() {
        for (id, input, output, cached) in [
            ("gpt-6.3-astra-healthcare", 8.00, 40.00, 0.40),
            ("gpt-6.2-astra-healthcare", 8.00, 40.00, 0.40),
            ("gpt-6.2-sol-healthcare", 2.00, 10.00, 0.10),
            ("gpt-6.1-sol-healthcare", 2.00, 10.00, 0.10),
            ("gpt-6.1-terra-healthcare", 1.00, 5.00, 0.05),
            ("gpt-6-astra-healthcare", 10.00, 50.00, 1.00),
            ("gpt-6-luna-healthcare", 0.10, 0.50, 0.01),
        ] {
            let p = get_codex_pricing(id);
            assert!((p.input - input).abs() < 0.001, "{id} input: {}", p.input);
            assert!((p.output - output).abs() < 0.001, "{id}");
            assert!((p.cached_input - cached).abs() < 0.001, "{id}");
        }
    }
}
