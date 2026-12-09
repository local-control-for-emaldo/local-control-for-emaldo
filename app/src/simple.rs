// SPDX-License-Identifier: GPL-3.0-only
//
// "Simple" planner: charge whenever the price is low, use the battery only when
// the price is high enough above that, and otherwise keep what is stored. It is
// for those who want the battery charged, for example as backup power, more
// than they want the last cent of arbitrage.
//
//   low      = price of the dearest of the cheapest quarter-hours needed to
//              fill the battery, within a day (never above the cheapest 30 %)
//   use from = (low + wear) / round-trip efficiency + wear + minimum spread
//
// Charging does not depend on a profitable use being in sight. The floor, the
// fuse guard and the hard limits apply as for every planner.

use lce_planner_api as api;
use lce_planner_api::{Intent, Plan, PlanSlot};

const DAY_SECS: i64 = 24 * 3600;
/// Below this a slot is treated as no action.
const MIN_ACTION_W: f64 = 100.0;
/// "Low" never means more than this share of the day. Slow charging would
/// otherwise call ordinary prices low, and then nothing is high enough to use.
const LOW_SHARE_PERCENT: usize = 30;

/// A battery that is not full keeps charging a little above "low": up to this
/// share of the gap between "low" and "use from", scaled by how empty it is
/// (full: none). A stored kWh is worth more than a few öre, and an empty
/// battery is the worst outcome for someone who wants backup power.
const CHARGE_TOLERANCE_SHARE: f64 = 0.5;

pub struct SimplePlanner;

#[derive(Clone, Copy)]
struct Levels {
    /// Charge at or below this buying price.
    low: f64,
    /// Discharge at or above this buying price.
    high: f64,
}

/// The price levels for one day's `prices`, with `slots_to_fill` quarter-hours
/// needed to charge from the floor to full.
fn levels(prices: &[f64], slots_to_fill: usize, input: &api::PlannerInput) -> Levels {
    let mut sorted = prices.to_vec();
    sorted.sort_by(f64::total_cmp);
    let last = sorted.len() - 1;
    let cheap_share = sorted[last * LOW_SHARE_PERCENT / 100];
    let low = sorted[slots_to_fill.clamp(1, sorted.len()) - 1].min(cheap_share);
    let wear = input.wear_eur_per_kwh.max(0.0);
    let efficiency = input.round_trip_eff.clamp(0.5, 1.0);
    let high = (low + wear) / efficiency + wear + input.min_spread.max(0.0);
    Levels { low, high }
}

/// Highest buying price at which to charge with `stored` Wh in the battery.
fn charge_ceiling(level: Levels, stored: f64, floor_wh: f64, full_wh: f64) -> f64 {
    let span = (full_wh - floor_wh).max(1.0);
    let emptiness = 1.0 - ((stored - floor_wh) / span).clamp(0.0, 1.0);
    level.low + CHARGE_TOLERANCE_SHARE * emptiness * (level.high - level.low)
}

/// The sample covering `t`, else `default`.
fn value_at(series: &[(i64, f64)], t: i64, default: f64) -> f64 {
    series
        .iter()
        .rfind(|(start, _)| *start <= t && t - *start < 3600)
        .map_or(default, |(_, v)| *v)
}

/// Long quiet runs become sleep, as the user's sleep setting asks.
fn mark_sleep(slots: &mut [PlanSlot], min_slots: usize) {
    if min_slots == 0 {
        return;
    }
    let quiet = |s: &PlanSlot| s.intent == Intent::Idle && s.pv_w < 50.0;
    for run in slots.chunk_by_mut(|a, b| quiet(a) == quiet(b)) {
        if run.len() >= min_slots && quiet(&run[0]) {
            run.iter_mut().for_each(|s| s.intent = Intent::Sleep);
        }
    }
}

impl api::Planner for SimplePlanner {
    fn id(&self) -> &'static str {
        "simple"
    }

    fn label(&self) -> &'static str {
        "Simple"
    }

    fn plan(&self, input: &api::PlannerInput) -> Result<Plan, api::PlannerError> {
        let mut future: Vec<(i64, f64)> = input
            .prices
            .iter()
            .filter(|(start, _, _)| start + input.slot_secs > input.now)
            .map(|&(start, buy, _)| (start, buy))
            .collect();
        future.sort_by_key(|&(start, _)| start);
        let slot_h = input.slot_secs as f64 / 3600.0;
        if future.is_empty() || input.capacity_wh <= 0.0 || input.charge_limit_w <= 0.0 {
            return Err("simple: no prices, capacity or charge power".into());
        }

        let efficiency = input.round_trip_eff.clamp(0.5, 1.0);
        let one_way = efficiency.sqrt();
        let floor = crate::optimizer::planner_floor_percent(
            input.reserve_percent,
            input.reserve_margin_percent,
        );
        let floor_wh = input.capacity_wh * floor / 100.0;
        let full_wh = input.capacity_wh * input.max_soc_percent.clamp(floor, 100.0) / 100.0;
        let slots_to_fill =
            ((full_wh - floor_wh) / one_way / (input.charge_limit_w * slot_h)).ceil() as usize;

        // One set of levels per day ahead, so tomorrow is judged on its own.
        let first = future[0].0;
        let day_of = |start: i64| (start - first) / DAY_SECS;
        let mut by_day: Vec<Levels> = Vec::new();
        for day in future.chunk_by(|a, b| day_of(a.0) == day_of(b.0)) {
            let prices: Vec<f64> = day.iter().map(|&(_, p)| p).collect();
            // A few hours at the end of the horizon say nothing about "low".
            let short = day.len() < (DAY_SECS / input.slot_secs / 2) as usize;
            let level = match by_day.last() {
                Some(&previous) if short => previous,
                _ => levels(&prices, slots_to_fill, input),
            };
            by_day.resize(day_of(day[0].0) as usize + 1, level);
        }

        let mut stored = (input.capacity_wh * input.soc / 100.0).max(0.0);
        let mut slots = Vec::with_capacity(future.len());
        for &(start, price) in &future {
            let level = by_day[day_of(start) as usize];
            let pv = value_at(&input.pv, start, 0.0).max(0.0);
            let load = value_at(&input.load, start, input.load_now_w).max(0.0);
            stored = (stored - input.self_consumption_w.max(0.0) * slot_h).max(stored.min(floor_wh));
            let room_w = (full_wh - stored).max(0.0) / one_way / slot_h;
            let available_w = (stored - floor_wh).max(0.0) * one_way / slot_h;

            let mut intent = Intent::Idle;
            let mut power = 0.0;
            if input.forced_idle.contains(&start) {
                // The schedule pins this quarter-hour.
            } else if price <= charge_ceiling(level, stored, floor_wh, full_wh)
                && room_w >= MIN_ACTION_W
            {
                intent = Intent::Charge;
                power = input.charge_limit_w.min(room_w);
            } else if pv > load && room_w >= MIN_ACTION_W {
                intent = Intent::SelfUse;
                power = (pv - load).min(input.charge_limit_w).min(room_w);
            } else if price >= level.high && !input.ev_slots.contains(&start) {
                let wanted = if input.sell_from_battery {
                    input.discharge_limit_w
                } else {
                    (load - pv).max(0.0).min(input.discharge_limit_w)
                };
                let out = wanted.min(available_w);
                if out >= MIN_ACTION_W {
                    intent = Intent::Discharge;
                    power = -out;
                }
            }
            stored += if power > 0.0 {
                power * slot_h * one_way
            } else {
                power * slot_h / one_way
            };
            slots.push(PlanSlot {
                start,
                price,
                pv_w: pv,
                intent,
                power_w: power.trunc(),
                estimated: input.estimated_from.is_some_and(|from| start >= from),
            });
        }
        mark_sleep(&mut slots, input.sleep_min_slots as usize);

        let now = &slots[0];
        let today = by_day[0];
        Ok(Plan {
            now_power_w: now.power_w as i32,
            now_intent: now.intent,
            reason: format!(
                "simple: charge at or below {:.3} EUR/kWh, use from {:.3} EUR/kWh; now {:.3} EUR/kWh, soc={:.0}%",
                today.low, today.high, now.price, input.soc
            ),
            est_saving_eur: 0.0,
            slots,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use api::Planner;

    /// A day of quarter-hours: eight hours at each of three prices.
    fn input(prices: [f64; 3], soc: f64) -> api::PlannerInput {
        let mut input: api::PlannerInput = serde_json::from_value(serde_json::json!({
            "prices": [], "pv": [], "load": [], "load_now_w": 3000.0, "soc": soc,
            "capacity_wh": 15000.0, "reserve_percent": 15.0, "reserve_margin_percent": 0.0,
            "max_soc_percent": 95.0, "charge_limit_w": 2000.0, "discharge_limit_w": 4000.0,
            "round_trip_eff": 0.9, "min_spread": 0.03, "wear_eur_per_kwh": 0.013,
            "self_consumption_w": 0.0, "sell_from_battery": false, "forced_idle": [],
            "ev_slots": [], "now": 0, "slot_secs": 900, "sleep_min_slots": 0,
        }))
        .unwrap();
        input.prices = (0..96)
            .map(|k| {
                let price = prices[k as usize / 32];
                (k * 900, price, price)
            })
            .collect();
        input
    }

    fn intents(plan: &Plan, block: usize) -> Vec<Intent> {
        plan.slots[block * 32..(block + 1) * 32].iter().map(|s| s.intent).collect()
    }

    #[test]
    fn charges_when_low_holds_in_between_and_uses_the_top() {
        let plan = SimplePlanner.plan(&input([0.26, 0.31, 0.40], 15.0)).unwrap();
        assert_eq!(plan.now_intent, Intent::Charge);
        assert_eq!(plan.now_power_w, 2000);
        assert!(intents(&plan, 1).iter().all(|i| *i == Intent::Idle), "0.31 is neither low nor high");
        assert_eq!(intents(&plan, 2)[0], Intent::Discharge);
    }

    #[test]
    fn a_half_empty_battery_charges_a_little_above_low_a_full_one_does_not() {
        // low 0.26, use from about 0.346: tolerance reaches 0.26 + 0.5 x 0.086 x emptiness.
        let level = Levels { low: 0.26, high: 0.346 };
        let (floor, full) = (2250.0, 14250.0);
        assert!((charge_ceiling(level, floor, floor, full) - 0.303).abs() < 1e-9);
        let half = charge_ceiling(level, 8250.0, floor, full);
        assert!(half > 0.26 && half < 0.303, "{half}");
        assert_eq!(charge_ceiling(level, full, floor, full), 0.26);
        // Never reaches the use price, so charging never undoes a discharge.
        assert!(charge_ceiling(level, 0.0, floor, full) < level.high);
    }

    #[test]
    fn slow_charging_does_not_stretch_what_counts_as_low() {
        // At 500 W a full charge would take the whole day.
        let mut slow = input([0.26, 0.31, 0.40], 90.0);
        slow.charge_limit_w = 500.0;
        let plan = SimplePlanner.plan(&slow).unwrap();
        assert!(intents(&plan, 1).iter().all(|i| *i != Intent::Charge), "0.31 is not low");
        assert!(intents(&plan, 2).contains(&Intent::Discharge), "the top must still be used");
    }

    #[test]
    fn stays_charged_when_the_difference_is_too_small() {
        let plan = SimplePlanner.plan(&input([0.26, 0.28, 0.30], 15.0)).unwrap();
        assert_eq!(plan.now_intent, Intent::Charge, "low is charged whatever follows");
        assert!(plan.slots.iter().all(|s| s.intent != Intent::Discharge));
    }

    #[test]
    fn a_flat_day_fills_the_battery_and_leaves_it_full() {
        let plan = SimplePlanner.plan(&input([0.30, 0.30, 0.30], 15.0)).unwrap();
        let charged: f64 = plan.slots.iter().map(|s| s.power_w.max(0.0) * 0.25).sum();
        assert!(charged > 11_000.0, "{charged}");
        assert!(plan.slots.iter().all(|s| s.power_w >= 0.0));
    }

    #[test]
    fn never_discharges_below_the_floor_nor_overfills() {
        let plan = SimplePlanner.plan(&input([0.40, 0.26, 0.40], 50.0)).unwrap();
        let mut soc = 50.0;
        for s in &plan.slots {
            let wh = s.power_w * 0.25;
            soc += if wh > 0.0 { wh * 0.9_f64.sqrt() } else { wh / 0.9_f64.sqrt() } / 150.0;
            assert!((14.9..=95.1).contains(&soc), "{soc}");
        }
    }

    #[test]
    fn the_sleep_setting_and_the_schedule_are_followed() {
        let mut quiet = input([0.26, 0.31, 0.40], 15.0);
        quiet.sleep_min_slots = 4;
        quiet.forced_idle = vec![0];
        let plan = SimplePlanner.plan(&quiet).unwrap();
        assert_eq!(plan.slots[0].power_w, 0.0);
        assert!(intents(&plan, 1).iter().all(|i| *i == Intent::Sleep));
    }

    #[test]
    fn refuses_unusable_input() {
        let mut empty = input([0.3; 3], 50.0);
        empty.prices.clear();
        assert!(SimplePlanner.plan(&empty).is_err());
    }
}
