//! `server/prices.ts`: the operator's own sell prices per million tokens (never a vendor rate card)
//! and what a turn costs at them (`priceFor`, `billableFor`).
//!
//! The money is computed in doubles in the original's order,
//! `(fresh × input + cached × cachedRate + output × outputRate) / 1,000,000`, so that a sum the
//! original rounds one way is rounded the same way here; nothing is made "more correct".
//!
//! Who calls it (not wired here): `server/usage-ledger.ts` (the billable column of the usage
//! summary and of the CSV export, under the `billing` entitlement) and `server/model-prices.ts`
//! (`ledgerCost`: a turn's estimated cost at a list or operator price).

use std::collections::HashMap;

/// `ModelPrice`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ModelPrice {
    pub input_per_million: f64,
    pub output_per_million: f64,
    pub cached_input_per_million: Option<f64>,
}

/// `PriceList`: keyed by `driver/model`, by model id, or `default`.
pub type PriceList = HashMap<String, ModelPrice>;

/// `PricedTurn`: the tokens of one turn. `cached_input` is `None` where the original's value is not
/// a number at all; a count that is not finite or below zero counts as none, as there.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PricedTurn<'a> {
    pub driver_kind: &'a str,
    pub model: &'a str,
    pub input: f64,
    pub output: f64,
    pub cached_input: Option<f64>,
}

/// `priceFor`: the price of `driver/model`, else of the model, else `default`.
pub fn price_for<'p>(
    driver_kind: &str,
    model: &str,
    prices: &'p PriceList,
) -> Option<&'p ModelPrice> {
    prices
        .get(&format!("{driver_kind}/{model}"))
        .or_else(|| prices.get(model))
        .or_else(|| prices.get("default"))
}

/// `clean`: a count as a number of tokens, `Math.max(0, value)` of a finite number and 0 otherwise.
fn clean(value: Option<f64>) -> f64 {
    match value {
        Some(n) if n.is_finite() && n > 0.0 => n,
        _ => 0.0,
    }
}

/// `billableFor`: what the turn costs at the operator's prices, in dollars; `None` without a price.
pub fn billable_for(turn: &PricedTurn<'_>, prices: &PriceList) -> Option<f64> {
    let price = price_for(turn.driver_kind, turn.model, prices)?;
    let input = clean(Some(turn.input));
    let cached = clean(turn.cached_input);
    let cached = if cached < input { cached } else { input };
    let fresh = input - cached;
    let cached_rate = price
        .cached_input_per_million
        .unwrap_or(price.input_per_million);
    Some(
        (fresh * price.input_per_million
            + cached * cached_rate
            + clean(Some(turn.output)) * price.output_per_million)
            / 1_000_000.0,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_turn_costs_what_the_original_says() {
        let mut prices = PriceList::new();
        prices.insert(
            "claude/claude-sonnet-5".to_owned(),
            ModelPrice {
                input_per_million: 3.0,
                output_per_million: 15.0,
                cached_input_per_million: Some(0.3),
            },
        );
        let turn = PricedTurn {
            driver_kind: "claude",
            model: "claude-sonnet-5",
            input: 1000.0,
            output: 100.0,
            cached_input: Some(400.0),
        };
        // (600 × 3 + 400 × 0.3 + 100 × 15) / 1e6 in doubles.
        assert_eq!(billable_for(&turn, &prices), Some(0.00342));
        let other = PricedTurn {
            driver_kind: "codex",
            ..turn
        };
        assert_eq!(billable_for(&other, &prices), None);
    }
}
