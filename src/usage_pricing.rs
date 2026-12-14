//! Model-aware usage pricing registry.
//!
//! Token usage is accumulated into per-model buckets of
//! [`UsageTotals`](crate::state::UsageTotals). This module maps a bucket name to its
//! [`ModelPricing`] and prices usage maps without ever panicking: buckets without a
//! registry entry are reported as unpriced so the dashboard can render `N/A`.
//!
//! New models join the registry by adding a row to [`MODEL_RATES`]; no dashboard or
//! persistence change should be needed. Rates are OpenAI Standard text rates, short
//! context, uncached (USD per 1M tokens), verified 2026-12-06:
//! <https://developers.openai.com/api/docs/pricing>. The cost is an API-equivalent
//! estimate of the tool traffic, not an API bill.

use std::collections::BTreeMap;

use crate::state::UsageTotals;

/// Frozen bucket holding every turn recorded before per-model attribution existed.
/// New turns must never be written here; the entry only keeps historic totals priced.
pub const GPT_5_6_AND_EARLIER_USAGE_BUCKET: &str = "through-gpt-5.6";

/// Historic bucket of turns recorded before sessions reported their model. It stays
/// priced at the legacy rate (flagged [`ModelPricing::estimated`]) so existing
/// persisted usage keeps its estimate; new turns never land here.
pub const FALLBACK_USAGE_BUCKET: &str = "unattributed";

/// Bucket for new turns without a priced model: the session never reported one
/// through `catdesk_instruction`, or reported a model/variant without a listed rate.
/// It has no registry entry, so its tokens are counted but never priced.
pub const UNPRICED_USAGE_BUCKET: &str = "unpriced";

/// Registry bucket for turns attributed to GPT-6 Sol (see [`bucket_for_model`]).
#[cfg(test)]
pub const GPT_6_SOL_USAGE_BUCKET: &str = "model:gpt-6-sol";

/// Prefix of buckets written for a reported model.
const MODEL_BUCKET_PREFIX: &str = "model:";

const GPT_5_6_AND_EARLIER_INPUT_USD_PER_1M: f64 = 5.0;
const GPT_5_6_AND_EARLIER_OUTPUT_USD_PER_1M: f64 = 30.0;

/// Legacy history is real billed usage, not an estimate.
const GPT_5_6_AND_EARLIER_MODEL_PRICING: ModelPricing = ModelPricing {
    llm_input_usd_per_1m: GPT_5_6_AND_EARLIER_INPUT_USD_PER_1M,
    llm_output_usd_per_1m: GPT_5_6_AND_EARLIER_OUTPUT_USD_PER_1M,
    estimated: false,
};

/// Turns without model metadata reuse the legacy rate as an estimate.
pub const FALLBACK_MODEL_PRICING: ModelPricing = ModelPricing {
    llm_input_usd_per_1m: GPT_5_6_AND_EARLIER_INPUT_USD_PER_1M,
    llm_output_usd_per_1m: GPT_5_6_AND_EARLIER_OUTPUT_USD_PER_1M,
    estimated: true,
};

/// Price-list entry, not a legacy-rate estimate.
const fn list_price(llm_input_usd_per_1m: f64, llm_output_usd_per_1m: f64) -> ModelPricing {
    ModelPricing {
        llm_input_usd_per_1m,
        llm_output_usd_per_1m,
        estimated: false,
    }
}

/// Reported `{model_id}-{variant}` -> price-list rate.
const MODEL_RATES: [(&str, ModelPricing); 10] = [
    ("gpt-6.2-astra", list_price(8.0, 40.0)),
    ("gpt-6.2-sol", list_price(2.0, 10.0)),
    ("gpt-6.1-sol", list_price(2.0, 10.0)),
    ("gpt-6.1-terra", list_price(1.0, 5.0)),
    ("gpt-6-astra", list_price(10.0, 50.0)),
    ("gpt-6-sol", list_price(2.0, 10.0)),
    ("gpt-6-luna", list_price(0.10, 0.50)),
    ("gpt-5.6-sol", list_price(5.0, 30.0)),
    ("gpt-5.6-terra", list_price(2.0, 12.0)),
    ("gpt-5.6-luna", list_price(0.20, 1.20)),
];

/// Per-1M-token pricing for one usage bucket.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ModelPricing {
    /// USD per 1M tokens the LLM reads (prompt side — tool *results*, counted as
    /// `tool_output_tokens`).
    pub llm_input_usd_per_1m: f64,
    /// USD per 1M tokens the LLM writes (completion side — tool call *arguments*,
    /// counted as `tool_input_tokens`).
    pub llm_output_usd_per_1m: f64,
    /// True when the rate is a legacy-rate estimate rather than a model-specific
    /// price-list entry.
    pub estimated: bool,
}

/// Outcome of pricing a whole usage map.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CostEstimate {
    /// Sum over buckets that have a registry entry.
    pub priced_usd: f64,
    /// Total tokens sitting in buckets with no registry entry; never priced.
    pub unpriced_tokens: u64,
}

impl CostEstimate {
    /// True when nothing in the map could be priced but tokens were recorded.
    pub fn is_unpriced(&self) -> bool {
        self.priced_usd == 0.0 && self.unpriced_tokens > 0
    }

    /// Estimate for one tool call in `bucket`: priced when the registry knows the
    /// bucket, otherwise its tokens are counted as unpriced.
    pub fn for_tool_call(bucket: &str, tool_input_tokens: u64, tool_output_tokens: u64) -> Self {
        match pricing_for_bucket(bucket) {
            Some(pricing) => Self {
                priced_usd: (tool_input_tokens as f64 * pricing.llm_output_usd_per_1m
                    + tool_output_tokens as f64 * pricing.llm_input_usd_per_1m)
                    / 1_000_000.0,
                unpriced_tokens: 0,
            },
            None => Self {
                priced_usd: 0.0,
                unpriced_tokens: tool_input_tokens.saturating_add(tool_output_tokens),
            },
        }
    }

    pub fn merge(&mut self, other: Self) {
        self.priced_usd += other.priced_usd;
        self.unpriced_tokens = self.unpriced_tokens.saturating_add(other.unpriced_tokens);
    }
}

/// Registry lookup. `None` means "unknown bucket" — callers render it as unpriced
/// instead of guessing a rate.
pub fn pricing_for_bucket(bucket: &str) -> Option<ModelPricing> {
    match bucket {
        GPT_5_6_AND_EARLIER_USAGE_BUCKET => Some(GPT_5_6_AND_EARLIER_MODEL_PRICING),
        FALLBACK_USAGE_BUCKET => Some(FALLBACK_MODEL_PRICING),
        _ => rate_for_model(bucket.strip_prefix(MODEL_BUCKET_PREFIX).unwrap_or(bucket)),
    }
}

/// Price-list rate of a reported `{model_id}-{variant}` model.
pub fn rate_for_model(model: &str) -> Option<ModelPricing> {
    MODEL_RATES
        .iter()
        .find_map(|(id, pricing)| (*id == model).then_some(*pricing))
}

/// Usage bucket for turns produced by `model`. `None` (the session reported no
/// model) goes to [`UNPRICED_USAGE_BUCKET`].
pub fn bucket_for_model(model: Option<&str>) -> String {
    match model {
        Some(model) => format!("{MODEL_BUCKET_PREFIX}{model}"),
        None => UNPRICED_USAGE_BUCKET.to_string(),
    }
}

/// Price one bucket's totals.
///
/// The tool boundary is not the LLM I/O boundary, so the rates are deliberately
/// swapped: `tool_input_tokens` are tool call arguments — text the LLM *produced*
/// (charged at [`ModelPricing::llm_output_usd_per_1m`]) — while `tool_output_tokens`
/// are tool results — text the LLM *consumed* (charged at
/// [`ModelPricing::llm_input_usd_per_1m`]).
pub fn estimate_usage_cost_usd(usage: &UsageTotals, pricing: &ModelPricing) -> f64 {
    (usage.tool_input_tokens as f64 * pricing.llm_output_usd_per_1m
        + usage.tool_output_tokens as f64 * pricing.llm_input_usd_per_1m)
        / 1_000_000.0
}

/// Price a usage map, splitting priced dollars from unpriced tokens instead of
/// panicking on unknown buckets.
pub fn estimate_usage_by_model_cost(
    usage_by_model: &BTreeMap<String, UsageTotals>,
) -> CostEstimate {
    let mut estimate = CostEstimate::default();
    for (bucket, usage) in usage_by_model {
        match pricing_for_bucket(bucket) {
            Some(pricing) => estimate.priced_usd += estimate_usage_cost_usd(usage, &pricing),
            None => {
                estimate.unpriced_tokens =
                    estimate.unpriced_tokens.saturating_add(usage.total_tokens);
            }
        }
    }
    estimate
}

#[cfg(test)]
mod tests {
    use super::*;

    fn totals(tool_input_tokens: u64, tool_output_tokens: u64) -> UsageTotals {
        let mut usage = UsageTotals::default();
        usage.accumulate(tool_input_tokens, tool_output_tokens, 1);
        usage
    }

    #[test]
    fn pricing_for_bucket_covers_legacy_fallback_and_gpt_6_sol() {
        let legacy = pricing_for_bucket(GPT_5_6_AND_EARLIER_USAGE_BUCKET)
            .expect("legacy bucket must stay priced");
        assert_eq!(legacy.llm_input_usd_per_1m, 5.0);
        assert_eq!(legacy.llm_output_usd_per_1m, 30.0);
        assert!(!legacy.estimated, "legacy history is real billed usage");

        let fallback =
            pricing_for_bucket(FALLBACK_USAGE_BUCKET).expect("fallback bucket must stay priced");
        assert_eq!(fallback.llm_input_usd_per_1m, 5.0);
        assert_eq!(fallback.llm_output_usd_per_1m, 30.0);
        assert!(
            fallback.estimated,
            "fallback turns are estimated, not billed"
        );

        let gpt_6_sol =
            pricing_for_bucket(GPT_6_SOL_USAGE_BUCKET).expect("gpt-6-sol bucket must stay priced");
        assert_eq!(gpt_6_sol.llm_input_usd_per_1m, 2.0);
        assert_eq!(gpt_6_sol.llm_output_usd_per_1m, 10.0);
        assert!(
            !gpt_6_sol.estimated,
            "gpt-6-sol is a price-list entry, not a legacy-rate estimate"
        );

        assert_eq!(pricing_for_bucket("model:gpt-5.7"), None);
        assert_eq!(pricing_for_bucket(""), None);
    }

    #[test]
    fn bucket_for_model_falls_back_without_model_metadata() {
        assert_eq!(bucket_for_model(None), UNPRICED_USAGE_BUCKET);
        assert_ne!(
            bucket_for_model(None),
            FALLBACK_USAGE_BUCKET,
            "new unreported usage must not reuse the historic estimated bucket"
        );
        assert_eq!(bucket_for_model(Some("gpt-5.7")), "model:gpt-5.7");
        assert_eq!(
            bucket_for_model(Some("gpt-6-sol")),
            GPT_6_SOL_USAGE_BUCKET,
            "the registry bucket must match what bucket_for_model generates"
        );
    }

    #[test]
    fn model_rates_price_reported_models_and_leave_the_rest_unpriced() {
        let astra = pricing_for_bucket("model:gpt-6.2-astra").expect("astra rate");
        assert_eq!(astra.llm_input_usd_per_1m, 8.0);
        assert_eq!(astra.llm_output_usd_per_1m, 40.0);
        assert!(!astra.estimated);
        let luna = rate_for_model("gpt-6-luna").expect("luna rate");
        assert_eq!(
            (luna.llm_input_usd_per_1m, luna.llm_output_usd_per_1m),
            (0.10, 0.50)
        );
        // Bare model ids are accepted as buckets too.
        assert_eq!(pricing_for_bucket("gpt-6.2-astra"), Some(astra));
        for unpriced in [
            UNPRICED_USAGE_BUCKET,
            "model:gpt-6.2",
            "model:gpt-6.2-luna",
            "model:vendor/model-1",
            "model:",
        ] {
            assert_eq!(pricing_for_bucket(unpriced), None, "{unpriced}");
        }
    }

    #[test]
    fn tool_call_cost_charges_arguments_at_the_output_rate_or_stays_unpriced() {
        let cost = CostEstimate::for_tool_call("model:gpt-6.2-astra", 100_000, 10_000);
        assert!((cost.priced_usd - 4.08).abs() < 1e-12, "{cost:?}");
        assert_eq!(cost.unpriced_tokens, 0);

        let cost = CostEstimate::for_tool_call(UNPRICED_USAGE_BUCKET, 100_000, 10_000);
        assert_eq!(cost.priced_usd, 0.0);
        assert_eq!(cost.unpriced_tokens, 110_000);
        assert!(cost.is_unpriced());

        // The historic bucket keeps its legacy-rate estimate.
        let legacy = CostEstimate::for_tool_call(GPT_5_6_AND_EARLIER_USAGE_BUCKET, 100, 20);
        assert!((legacy.priced_usd - 0.0031).abs() < 1e-12);
        let fallback = CostEstimate::for_tool_call(FALLBACK_USAGE_BUCKET, 100, 20);
        assert_eq!(fallback.priced_usd, legacy.priced_usd);

        let mut merged = CostEstimate::for_tool_call("model:gpt-6-sol", 0, 1_000_000);
        merged.merge(CostEstimate::for_tool_call(UNPRICED_USAGE_BUCKET, 3, 4));
        assert_eq!(merged.priced_usd, 2.0);
        assert_eq!(merged.unpriced_tokens, 7);
        assert!(!merged.is_unpriced(), "mixed totals are partially priced");
    }

    #[test]
    fn estimate_usage_cost_usd_charges_arguments_at_the_output_rate() {
        // 1M tokens of generated tool arguments -> 1M LLM output tokens -> $30.
        let arguments = estimate_usage_cost_usd(&totals(1_000_000, 0), &FALLBACK_MODEL_PRICING);
        assert_eq!(arguments, 30.0);
        // 1M tokens of tool results read back -> 1M LLM input tokens -> $5.
        let results = estimate_usage_cost_usd(&totals(0, 1_000_000), &FALLBACK_MODEL_PRICING);
        assert_eq!(results, 5.0);
    }

    #[test]
    fn estimate_usage_by_model_cost_splits_priced_from_unpriced() {
        let mut usage_by_model = BTreeMap::new();
        usage_by_model.insert(
            GPT_5_6_AND_EARLIER_USAGE_BUCKET.to_string(),
            totals(2_000_000, 1_000_000),
        );
        usage_by_model.insert(FALLBACK_USAGE_BUCKET.to_string(), totals(1_000_000, 0));
        usage_by_model.insert(
            "model:gpt-9-future".to_string(),
            totals(2_000_000, 3_000_000),
        );

        let estimate = estimate_usage_by_model_cost(&usage_by_model);
        // Legacy 2M out-rate + 1M in-rate = $65, fallback 1M out-rate = $30.
        assert!((estimate.priced_usd - 95.0).abs() < 1e-9, "{estimate:?}");
        assert_eq!(estimate.unpriced_tokens, 5_000_000);
        assert!(!estimate.is_unpriced());
    }

    #[test]
    fn estimate_usage_by_model_cost_reports_all_unpriced_maps() {
        let mut usage_by_model = BTreeMap::new();
        usage_by_model.insert(
            "model:gpt-9-future".to_string(),
            totals(1_000_000, 1_000_000),
        );

        let estimate = estimate_usage_by_model_cost(&usage_by_model);
        assert_eq!(estimate.priced_usd, 0.0);
        assert_eq!(estimate.unpriced_tokens, 2_000_000);
        assert!(estimate.is_unpriced());
    }

    #[test]
    fn estimate_usage_by_model_cost_handles_empty_maps() {
        assert_eq!(
            estimate_usage_by_model_cost(&BTreeMap::new()),
            CostEstimate::default()
        );
    }
}
