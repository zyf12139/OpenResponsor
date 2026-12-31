use openresponsor_core::{Pricing, TokenUsage};

/// Compute cost in micros of `pricing.currency`.
///
/// Prices are expressed in currency units per one million tokens, therefore
/// `tokens * price_per_million` is already the cost in micros
/// (e.g. 1000 tokens at 2.5 USD / 1M = 2500 micros = USD 0.0025).
pub fn compute_cost(pricing: Option<&Pricing>, usage: &TokenUsage) -> Option<(i64, String)> {
    let pricing = pricing?;
    let cached = usage
        .cached_input_tokens
        .clamp(0, usage.input_tokens.max(0));
    let uncached = (usage.input_tokens.max(0) - cached) as f64;
    let output = usage.output_tokens.max(0) as f64;
    let cached_rate = pricing
        .cached_input_per_million
        .unwrap_or(pricing.input_per_million);
    let micros = uncached * pricing.input_per_million
        + cached as f64 * cached_rate
        + output * pricing.output_per_million;
    if !micros.is_finite() {
        return None;
    }
    Some((micros.round() as i64, pricing.currency.clone()))
}

pub fn format_cost(cost_micros: i64, currency: &str) -> String {
    format!("{:.6} {}", cost_micros as f64 / 1_000_000.0, currency)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pricing() -> Pricing {
        Pricing {
            currency: "USD".to_string(),
            input_per_million: 2.5,
            output_per_million: 10.0,
            cached_input_per_million: Some(0.5),
        }
    }

    #[test]
    fn computes_cost_for_uncached_tokens() {
        let usage = TokenUsage {
            input_tokens: 1000,
            output_tokens: 200,
            ..Default::default()
        };
        let (micros, currency) = compute_cost(Some(&pricing()), &usage).expect("cost");
        // 1000 * 2.5 + 200 * 10.0 = 4500 micros
        assert_eq!(micros, 4500);
        assert_eq!(currency, "USD");
    }

    #[test]
    fn cached_tokens_use_cached_rate() {
        let usage = TokenUsage {
            input_tokens: 1000,
            output_tokens: 0,
            cached_input_tokens: 400,
            ..Default::default()
        };
        let (micros, _) = compute_cost(Some(&pricing()), &usage).expect("cost");
        // 600 * 2.5 + 400 * 0.5 = 1700 micros
        assert_eq!(micros, 1700);
    }

    #[test]
    fn missing_pricing_is_unknown_not_free() {
        let usage = TokenUsage {
            input_tokens: 5,
            output_tokens: 5,
            ..Default::default()
        };
        assert!(compute_cost(None, &usage).is_none());
    }

    #[test]
    fn formats_cost_micros() {
        assert_eq!(format_cost(2_500_000, "USD"), "2.500000 USD");
    }
}
