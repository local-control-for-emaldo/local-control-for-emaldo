// SPDX-License-Identifier: GPL-3.0-only
//
// Prices for a time span, past days included, for the Plan graph.

use crate::config::Config;
use std::path::Path;

/// `spot` is the market price; `import` is what the planner assumes a bought
/// kWh costs (tariff and VAT applied when that model is on). Both per kWh in
/// the configured price currency.
pub fn range_json(
    cfg: &Config,
    dir: &Path,
    span: (i64, i64),
    fetcher: impl FnMut(&str) -> Result<String, String>,
) -> serde_json::Value {
    let prices = &cfg.prices;
    let tariff = &cfg.policy.optimizer.tariff;
    let (slots, missing) = if prices.enabled {
        crate::prices::range(dir, &prices.area, &prices.currency, prices.tz_offset_secs, span, fetcher)
    } else {
        Default::default()
    };
    let slots: Vec<_> = slots
        .iter()
        .map(|s| {
            let spot = s.eur_kwh();
            let hour = crate::policy::local_hour(s.start);
            serde_json::json!({
                "start": s.start,
                "spot": spot,
                "import": tariff.import_price_at(spot, Some(hour)),
            })
        })
        .collect();
    serde_json::json!({ "currency": prices.currency, "slots": slots, "missing": missing })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_prices_fetch_nothing() {
        let mut cfg = Config::default();
        cfg.prices.enabled = false;
        let reply = range_json(&cfg, Path::new("/nonexistent"), (0, 86_400), |_| unreachable!());
        assert_eq!(reply["slots"].as_array().map(Vec::len), Some(0));
    }
}
