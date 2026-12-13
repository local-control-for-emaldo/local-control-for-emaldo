// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Johannes Wilm
//
// Phase-2 policy engine. Owns the app-level control state (mode, reserve,
// limits, override slots — the state the vendor kept in leveldb) and
// translates it into battery power setpoints, which it sends to the
// control queue. The engine only COMPUTES; every actual bus write goes
// through control.rs and its gates (writes_enabled=false by default).
//
// Setpoint semantics:
//   mode auto      -> no policy writes (hardware left alone)
//   mode idle      -> battery power 0
//   mode charge    -> +charge_limit_w (until override_high SOC)
//   mode discharge -> -discharge_limit_w (until reserve_percent SOC)
//   override slot  -> e2e semantics (PROTOCOL.md §8): 0x80 no override,
//                     0 idle, 1..100 charge-to-N%, 129..255 discharge-to-
//                     (256-N)%; 96 slots x 15 min, local time. Local
//                     extension: 101 = cover the house (grid net toward 0).
//   reserve        -> discharge clamped to 0 at/below reserve_percent
//   absolute min   -> at/below absolute_min_percent the battery is defended
//                     under all circumstances: discharge clamps to 0 and any
//                     non-charging setpoint becomes a hold (+bleed) so the
//                     housekeeping drain stops too (mode auto excepted)
//   grid_limit     -> basic anti-reflux: discharge reduced by export excess
//   watchdog       -> telemetry stale while non-auto: setpoint 0 + alarm

use crate::control::Actuator;
use crate::telemetry::Store as TelemStore;
use std::sync::Arc;
use std::time::Duration;

/// A per-phase split is rewritten when a phase moved at least this far, W.
const SPLIT_STEP_W: i32 = 25;

/// The two config sections the policy loop reads, so both roles can run the
/// same engine: the driver takes them from its TOML store, the bridge role from
/// the `policy` / `control` sections of its `config.json`.
pub trait PolicySource: Send + Sync {
    /// Limits no policy may exceed. The bridge role has none.
    fn hard_limits(&self) -> Option<&crate::hardlimits::LimitStore> {
        None
    }
    /// The manual "charge now" timer. The bridge role has none.
    fn boost(&self) -> Option<&crate::boost::BoostStore> {
        None
    }
    fn policy(&self) -> crate::config::PolicyConfig;
    fn control(&self) -> crate::config::ControlConfig;
    /// Clear a one-shot override table whose 24 h deadline has passed.
    /// Returns true when a table was actually cleared. Sources without a
    /// writable override keep the default.
    fn expire_override(&self, now: u64) -> bool {
        let _ = now;
        false
    }
    /// Persist the end of a balancing (full-charge) window. Sources without
    /// a writable optimizer section keep the default.
    fn mark_full_charge(&self, now: u64) -> bool {
        let _ = now;
        false
    }
    /// Directory holding `history.jsonl`, for the learned load forecast.
    /// Sources without a history directory return None (no forecast).
    fn history_dir(&self) -> Option<std::path::PathBuf> {
        None
    }
    /// Location and PV strings for external planners. Sources without a
    /// solar section return None.
    fn site(&self) -> Option<lce_planner_api::Site> {
        None
    }
}

/// What external planners get beyond the policy and telemetry: the history
/// directory (for `history` and their `state_dir`) and the site.
#[derive(Clone, Debug, Default)]
pub struct PlannerContext {
    pub history_dir: Option<std::path::PathBuf>,
    pub site: Option<lce_planner_api::Site>,
}

/// Site for external planners, from the solar section (None while PV is off).
pub fn site_of(s: &crate::config::SolarConfig) -> Option<lce_planner_api::Site> {
    if !s.enabled {
        return None;
    }
    Some(lce_planner_api::Site {
        latitude: s.latitude,
        longitude: s.longitude,
        pv_strings: s
            .strings
            .iter()
            .filter(|x| x.kwp() > 0.0)
            .map(|x| lce_planner_api::PvString {
                kwp: x.kwp(),
                tilt_deg: x.tilt_deg,
                azimuth_deg: x.azimuth_deg,
            })
            .collect(),
    })
}

/// Recorded history in the contract's shape.
fn planner_history(dir: &std::path::Path) -> Vec<lce_planner_api::Sample> {
    crate::history::load(dir)
        .into_iter()
        .map(|s| lce_planner_api::Sample {
            t: s.t,
            soc: s.soc,
            bat: s.bat,
            grid: s.grid,
            pv: s.pv,
            load: s.load,
            price: s.price,
        })
        .collect()
}

/// `<history dir>/planners/<id>/`, created on first use. Characters outside
/// [A-Za-z0-9_-] in the id (a sidecar URL) become `_`.
fn planner_state_dir(dir: &std::path::Path, id: &str) -> Option<String> {
    let safe: String = id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    let p = dir.join("planners").join(safe);
    std::fs::create_dir_all(&p).ok()?;
    Some(p.to_string_lossy().into_owned())
}

pub struct Engine {
    src: Arc<dyn PolicySource>,
    telem: Arc<TelemStore>,
    act: Arc<dyn Actuator>,
    sleep: Option<Arc<crate::sleep::SleepController>>,
}

impl Engine {
    pub fn new(
        src: Arc<dyn PolicySource>,
        telem: Arc<TelemStore>,
        act: Arc<dyn Actuator>,
        sleep: Option<Arc<crate::sleep::SleepController>>,
    ) -> Arc<Engine> {
        let e = Arc::new(Engine { src, telem, act, sleep });
        let e2 = e.clone();
        std::thread::Builder::new()
            .name("policy".into())
            .spawn(move || e2.run())
            .expect("spawn policy thread");
        e
    }

    fn run(&self) {
        let mut last_sent: Option<i32> = None;
        let mut ticks_since_send: u32 = u32::MAX;
        // Measured housekeeping bleed (W the battery loses at setpoint 0),
        // EMA over ~20 ticks. Fed to the optimizer for hold decisions.
        let mut bleed_ema: f64 = 0.0;
        let mut fuse_guard = crate::fuse::FuseGuard::default();
        let mut charge_room = crate::fuse::ChargeRoom::default();
        // Replan cache: the plan is recomputed only when its inputs move
        // (slot boundary, new prices/forecast, SOC drift, config change),
        // not on every 5 s tick — the per-tick recompute used to rewrite a
        // slightly different setpoint every 30 s.
        let mut plan_cache: Option<(PlanKey, crate::optimizer::Plan)> = None;
        // Last tick's balancing-window state, for the open/close events.
        let mut bal_prev = false;
        let mut pv_wake = PvWake::default();
        // Latched so a recharge runs to its target instead of stopping as
        // soon as the SoC is back above the minimum.
        let mut recharging = false;
        let mut boosting = false;
        let mut reserve_recharge = crate::reserve::ReserveRecharge::default();
        // Per-phase split of the setpoint (phasebal.rs) and the split last
        // written.
        let mut phases = crate::phasebal::PhaseBalancer::default();
        let mut last_split: Option<[i32; 3]> = None;
        loop {
            std::thread::sleep(Duration::from_secs(5));
            ticks_since_send = ticks_since_send.saturating_add(1);
            let mut cfg = self.src.policy();
            let control = self.src.control();
            let limits = self.src.hard_limits();
            if let Some(limits) = limits {
                limits.current().apply_to_policy(&mut cfg);
            }
            let st = self.telem.current();
            let now = crate::telemetry::now_unix();
            charge_room.note(now, crate::fuse::headroom_w(&cfg.fuse_guard, &st, now));
            // A setpoint stays latched in the inverters, so this runs even
            // when the policy is off, asleep or hands-off.
            if limits.is_some_and(|l| l.current().breached(&st, now)) {
                self.act.apply_safety(0, "hard limit: battery level limit reached");
                last_sent = None;
            }
            let boost_until = self
                .src
                .boost()
                .and_then(|b| b.active_until(now))
                .filter(|_| cfg.enabled);
            // The charge setpoint stays latched in the inverters, and the
            // normal path may not write (auto mode, sleep, policy off).
            if boosting && boost_until.is_none() {
                self.act.apply_safety(0, "manual charge ended");
                last_sent = None;
            }
            boosting = boost_until.is_some();
            self.telem.update(|s| s.policy.boost_until = boost_until.unwrap_or(0));
            if !cfg.enabled {
                recharging = false;
                if crate::fuse::overloaded(&cfg.fuse_guard, &st, now) && st.battery.power_w > 100.0 {
                    self.act.apply_safety(0, "fuse guard: main fuse limit exceeded");
                }
                continue;
            }

            // One-shot schedule override: past its 24 h deadline every
            // slot has run exactly once — clear the table. schedule_slot
            // already ignores it, so this tick computes correctly either
            // way; the clear just keeps the stored config honest.
            if !cfg.override_slots.is_empty()
                && !cfg.override_repeat
                && cfg.override_until != 0
                && now >= cfg.override_until
                && self.src.expire_override(now)
            {
                self.telem.add_event(
                    "info",
                    "policy",
                    "one-shot schedule override expired after 24 h — cleared",
                );
                // In auto mode an empty table writes nothing, so the last
                // slot's setpoint would keep running — but only when the
                // effective default is idle (0x80). If override_default is an
                // active action (e.g. 101 cover-the-house), the next tick
                // simply drives that instead, so no stop is needed.
                if cfg.mode == "auto" && cfg.override_default == 0x80 {
                    self.act.apply(0, "one-shot override expired: stop setpoint");
                    last_sent = None;
                }
            }

            // Balancing charge bookkeeping: compute_optimized reads the same
            // window; the persisted stamp is written here.
            let (bal_active, bal_mark) = full_charge_window(
                cfg.optimizer.full_charge_interval_days,
                cfg.optimizer.full_charge_last,
                now as i64,
                st.battery.soc_percent,
            );
            if bal_mark && self.src.mark_full_charge(now) {
                self.telem.add_event(
                    "info",
                    "policy",
                    format!(
                        "balancing (full-charge) bookkeeping stamped; next window in {} day(s)",
                        cfg.optimizer.full_charge_interval_days
                    ),
                );
                plan_cache = None;
            }
            if bal_active && !bal_prev {
                self.telem.add_event(
                    "info",
                    "policy",
                    "balancing charge window open: charge cap 100% for up to 24 h",
                );
            }
            bal_prev = bal_active;

            // Watchdog: stale telemetry with an active policy is unsafe.
            let stale = now.saturating_sub(st.updated_at) > control.watchdog_secs;
            if stale && (cfg.mode != "auto" || boosting) {
                self.telem.add_event("error", "policy", format!(
                    "watchdog: telemetry stale {}s with mode={} — setpoint 0",
                    now.saturating_sub(st.updated_at), cfg.mode));
                if last_sent != Some(0) {
                    last_sent = Some(0);
                    ticks_since_send = 0;
                    self.act.apply(0, "watchdog: stale telemetry");
                }
                self.update_policy_state("watchdog", 0);
                plan_cache = None;
                continue;
            }

            // Bleed measurement. Two sampling windows, both skipped while
            // sleeping (a powered-down inverter loses nothing, and 0-samples
            // would drag the EMA toward zero — that poisoning once left the
            // defence hold at 50 W against a ~200 W bleed):
            //   * setpoint 0: whatever the battery loses is the bleed;
            //   * hold-range setpoints (0 < h <= 600 W, i.e. the defence or
            //     optimizer hold): the setpoint that would zero the battery
            //     is h - power_w, which self-corrects the EMA when the hold
            //     is undersized (low-power conversion losses make the true
            //     zero-crossing higher than the setpoint-0 bleed).
            // Upward corrections weigh more so an undersized hold heals fast.
            let sleeping = self.sleep.as_ref().map(|s| s.sleeping()).unwrap_or(false);
            if !sleeping && st.battery.modules > 0 {
                let sample = match last_sent {
                    Some(0) => Some(-st.battery.power_w),
                    Some(h) if h > 0 && h <= 600 => Some(h as f64 - st.battery.power_w),
                    _ => None,
                };
                if let Some(bleed) = sample {
                    if (0.0..1500.0).contains(&bleed) {
                        bleed_ema = if bleed_ema <= 0.0 {
                            bleed
                        } else if bleed > bleed_ema {
                            bleed_ema * 0.7 + bleed * 0.3
                        } else {
                            bleed_ema * 0.95 + bleed * 0.05
                        };
                    }
                }
            }

            let setpoint_w;
            let reason;
            // For the plain-language summary in optimize mode: the current
            // slot's intent and price (the reason string alone doesn't say).
            let mut opt_now: Option<(crate::optimizer::Intent, f64)> = None;
            // Sleep mode: the plan's sleep slots switch the inverters off.
            // Whether this tick follows the house, and the within-slot
            // balancing offset in its setpoint.
            let mut balance;
            let mut want_sleep = false;
            if cfg.mode == "optimize" {
                // Don't act until we have a real SOC (CAN/battery present);
                // otherwise the optimizer sees 0% and only wants to charge.
                if st.battery.modules == 0 && st.battery.capacity_wh == 0.0 {
                    self.update_policy_state("warming up: no battery data yet", 0);
                    last_sent = None;
                    plan_cache = None;
                    continue;
                }
                let key = PlanKey::new(&cfg, &st, now);
                let plan = match &plan_cache {
                    Some((k, p)) if *k == key => p.clone(),
                    _ => {
                        // Learned load profile and PV calibration for the DP
                        // planner, rebuilt only when the plan itself recomputes
                        // (not per tick).
                        let forecast = self
                            .src
                            .history_dir()
                            .map(|d| crate::loadforecast::from_dir_with(&d, &cfg.optimizer.load_temp));
                        if let Some(f) = &forecast {
                            let info = crate::loadforecast::summarize(
                                f,
                                now as i64,
                                planning_load_w(&st),
                                1.0 + cfg.optimizer.load_margin_percent.max(0.0) / 100.0,
                            );
                            self.telem.update(|s| s.policy.load_forecast = info);
                        }
                        let solar_cal = self
                            .src
                            .history_dir()
                            .map(|d| crate::solarcal::learn_dir(&d));
                        let ctx = PlannerContext {
                            history_dir: self.src.history_dir(),
                            site: self.src.site(),
                        };
                        let (_, _, p) = compute_optimized_with_load(
                            &cfg,
                            &st,
                            forecast.as_ref(),
                            solar_cal.as_ref(),
                            &ctx,
                        );
                        plan_cache = Some((key, p.clone()));
                        p
                    }
                };
                let (w, r, b) = current_action(&plan, &cfg, &st, now);
                balance = b;
                let now_i = now as i64;
                opt_now = plan
                    .slots
                    .iter()
                    .find(|s| s.start <= now_i && s.start + 900 > now_i)
                    .map(|s| (s.intent, s.price))
                    .or(Some((plan.now_intent, 0.0)));
                // A schedule override is a hard constraint: the active
                // slot's action beats the optimizer's plan.
                let override_active = schedule_slot(&cfg, now as i64).is_some();
                let (w, r) = match schedule_slot(&cfg, now as i64)
                    .and_then(|s| override_setpoint(&cfg, &st, s))
                {
                    Some((ow, or)) => {
                        balance = Balance::default();
                        (ow, or)
                    }
                    None => (w, r),
                };
                // Sleep: only the plan's sleep slots qualify. An active
                // schedule override keeps the unit awake, as does the
                // pre-wake window before the next non-sleep slot (the
                // inverters need ~25 s to boot and answer Modbus again).
                // The absolute-min floor deliberately does NOT block
                // sleep: a sleeping battery loses nothing at all, which
                // is a better defence than the grid-paid hold — the hold
                // only runs in awake slots.
                if self.sleep.is_some() && cfg.sleep.enabled {
                    let have_battery = st.battery.modules > 0 || st.battery.capacity_wh > 0.0;
                    let cur = plan.slots.iter().find(|s| s.start <= now_i && s.start + 900 > now_i);
                    let mut prewake = false;
                    if let Some(c) = cur {
                        let end = c.start + 900;
                        if end - now_i <= cfg.sleep.prewake_secs as i64 {
                            prewake = plan
                                .slots
                                .iter()
                                .find(|s| s.start >= end)
                                .map(|n| n.intent != crate::optimizer::Intent::Sleep)
                                .unwrap_or(false);
                        }
                    }
                    want_sleep = cur
                        .map(|c| c.intent == crate::optimizer::Intent::Sleep)
                        .unwrap_or(false)
                        && !override_active
                        && have_battery
                        && !prewake;
                }
                let sun_up = self
                    .src
                    .site()
                    .map(|s| crate::solar::sun_position(now as i64, s.latitude, s.longitude).0 < 85.0)
                    .unwrap_or(false);
                let (w, r) = match pv_wake.decide(&cfg.sleep, want_sleep, sun_up, now, st.pv.power_w) {
                    Some(why) => {
                        want_sleep = false;
                        (wake_setpoint(&cfg, &st), why)
                    }
                    None => (w, r),
                };
                setpoint_w = w;
                reason = r;
                self.telem.update(|s| s.policy.plan = plan);
            } else {
                plan_cache = None;
                let (w, r, b) = compute_setpoint_balanced(&cfg, &st, now);
                balance = b;
                setpoint_w = w;
                reason = r;
            }
            let followed_w = setpoint_w;
            // Absolute-minimum defence, applied to whatever the mode/plan
            // produced. Mode "auto" is hands-off (no writes at all); the
            // watchdog above still wins with setpoint 0.
            recharging = cfg.mode != "auto" && recharge_wanted(recharging, &cfg, &st);
            let (setpoint_w, reason) = if cfg.mode == "auto" {
                (setpoint_w, reason)
            } else if recharging {
                emergency_recharge(&cfg, &st, bleed_ema, setpoint_w, reason)
            } else {
                defend_absolute_min(&cfg, &st, bleed_ema, setpoint_w, reason)
            };
            // Let the battery sink a little below the reserve, then bring it back
            // in the cheapest quarter-hours (or at once) instead of trickling.
            let reserve_prices: Vec<(u64, f64)> =
                st.prices.next_slots.iter().map(|s| (s.start, s.eur_kwh)).collect();
            let reserve_charge = if cfg.mode == "auto" {
                None
            } else {
                reserve_recharge.step(
                    &cfg.reserve_recharge,
                    &crate::reserve::Inputs {
                        reserve_percent: cfg.reserve_percent,
                        charge_limit_w: cfg.charge_limit_w,
                        soc_percent: st.battery.soc_percent,
                        capacity_wh: st.battery.capacity_wh,
                        prices: &reserve_prices,
                        now,
                    },
                )
            };
            let reserving = reserve_charge.is_some();
            let (setpoint_w, reason) = match reserve_charge {
                // A larger charge that the plan already asks for is kept.
                Some(d) if setpoint_w < d.power_w => (d.power_w, d.reason),
                _ => (setpoint_w, reason),
            };
            // A manual charge beats everything the mode, plan or schedule say.
            let (setpoint_w, reason) = if boosting {
                crate::boost::setpoint(&cfg, &st, &reason)
            } else {
                (setpoint_w, reason)
            };
            // Both kinds of forced charge need the inverters, so they beat sleep.
            let want_sleep = want_sleep && !recharging && !boosting && !reserving;
            // Sleeping replaces whatever the defence produced: a sleeping
            // battery loses nothing, so it needs no grid-paid hold — sleep
            // IS the absolute-min defence while it lasts.
            let (setpoint_w, reason) = if want_sleep {
                (0, "sleep: planned slot, inverters off".to_string())
            } else {
                (setpoint_w, reason)
            };
            if let Some(sc) = &self.sleep {
                sc.set_desired(want_sleep, &reason);
            }
            let hands_off = !boosting
                && cfg.mode == "auto"
                && cfg.override_slots.is_empty()
                && cfg.override_default == 0x80;
            // Last word on the setpoint: the main fuses.
            let wanted_w = setpoint_w;
            let (setpoint_w, mut fuse) = fuse_guard.limit(&cfg.fuse_guard, &st, wanted_w, now);
            fuse.planning_charge_w = charge_room.planning_w();
            let reason = if setpoint_w < wanted_w {
                // Amps per phase (3 x 230 V), the unit of the fuses and of the web UI.
                format!(
                    "fuse guard: {:.1} A held to {:.1} A per phase; {reason}",
                    f64::from(wanted_w) / 690.0,
                    f64::from(setpoint_w) / 690.0
                )
            } else {
                reason
            };
            // Hard limits, after everything that can ask for power.
            let (setpoint_w, reason) = match limits {
                Some(limits) => {
                    let soc = crate::hardlimits::usable_soc(&st, now);
                    match limits.gate(setpoint_w, soc) {
                        (w, Some(why)) => (w, format!("hard limit ({why}): {setpoint_w} W held to {w} W; {reason}")),
                        (w, None) => (w, reason),
                    }
                }
                None => (setpoint_w, reason),
            };
            let cs = self.act.status();
            let summary = plain_summary(&cfg, &st, setpoint_w, &reason, opt_now);
            // Anything that replaced the followed setpoint (forced charge,
            // sleep, fuse or hard limit) ends the zero aim for this tick.
            if recharging || boosting || reserving || want_sleep || setpoint_w != followed_w {
                balance = Balance::default();
            }
            self.telem.update(|s| {
                s.policy.zero_aim = balance.aim;
                s.policy.slot_balance_w = balance.offset_w;
                s.policy.mode = cfg.mode.clone();
                s.policy.planner = cfg.optimizer.planner.clone();
                s.policy.setpoint_w = setpoint_w;
                s.policy.reason = reason.clone();
                s.policy.summary = summary;
                s.policy.self_consumption_w = bleed_ema;
                s.policy.fuse = fuse;
                s.control.writes_enabled = cs.writes_enabled;
                s.control.write_count = cs.write_count;
                s.control.last_result = cs.last_result.clone();
                s.control.last_plain = cs.last_plain.clone();
                s.control.snapshot_taken = cs.snapshot_taken;
            });
            if hands_off {
                // A setpoint stays latched in the inverters, so even here an
                // overload while charging has to be answered.
                if st.battery.power_w > 100.0
                    && crate::fuse::overloaded(&cfg.fuse_guard, &st, now)
                {
                    self.act.apply_safety(0, "fuse guard: main fuse limit exceeded");
                }
                last_sent = None; // hands off; next non-auto tick writes fresh
                continue;
            }
            if want_sleep {
                // No setpoint writes against powered-down inverters; the
                // cleared last_sent makes the first awake tick re-send.
                last_sent = None;
                continue;
            }
            let reg = setpoint_w;
            // Protection derating: temperature/cell-voltage/SOC limits are
            // applied to every setpoint that would actually be written.
            // Sleep and auto write nothing and skip this block.
            let verdict = crate::derate::apply(
                &cfg.derate,
                reg,
                st.battery.soc_percent,
                st.battery.temp_min_c,
                st.battery.temp_max_c,
                st.battery.cell_min_mv,
                st.battery.charge_blocked,
                &crate::derate::DerateSource::Policy,
            );
            let applied = verdict.watts;
            self.telem.update(|s| {
                s.derate.enabled = cfg.derate.enabled;
                s.derate.level = verdict.level_percent();
                s.derate.charge_percent = (verdict.charge_factor * 100.0).round().clamp(0.0, 100.0) as i32;
                s.derate.discharge_percent = (verdict.discharge_factor * 100.0).round().clamp(0.0, 100.0) as i32;
                s.derate.charge_blocked = verdict.charge_blocked;
                s.derate.discharge_blocked = verdict.discharge_blocked;
                s.derate.requested_w = reg;
                s.derate.applied_w = applied;
                s.derate.limit = verdict.summary();
            });
            if verdict.clamped {
                self.telem.add_event(
                    "warn",
                    "derate",
                    format!(
                        "setpoint derated {} -> {} W: {}",
                        reg,
                        applied,
                        verdict.summary()
                    ),
                );
            }
            let reg = applied;
            // The decision itself is the liveness signal: a steady setpoint
            // sends no writes, but the caller is alive and the dead-man
            // must not zero it (keepalive_secs can exceed deadman_secs).
            self.act.poke();
            // Send on change; refresh every keepalive_secs as a keepalive;
            // and retry every ~10 s while writes are enabled but the last
            // attempt has not been verified (rate-limited, bus reconnect,
            // or externally changed hardware).
            let verified = cs.confirmed_w == Some(reg);
            let retry = control.writes_enabled && !verified && ticks_since_send >= 2;
            let keepalive_ticks = (control.keepalive_secs / 5).max(1) as u32;
            // How the total is shared over the phases; None = equal thirds.
            // The map is configured in hardware.inverter_ports order; re-key
            // it onto the bus's attach order first — a port re-attached by
            // the re-probe lands last, and an unre-keyed map would drive the
            // phases apart until a restart.
            let mut split_cfg = cfg.phase_balance;
            split_cfg.inverter_phases = self.act.resolve_phase_map(&cfg.phase_balance.inverter_phases);
            let split = phases.step(&split_cfg, &st.meter, reg, now);
            let split_moved = match (split, last_split) {
                (Some(a), Some(b)) => (0..3).any(|i| (a[i] - b[i]).abs() >= SPLIT_STEP_W),
                (None, None) => false,
                _ => true,
            };
            self.telem.update(|s| {
                s.policy.phase_setpoints_w = match split {
                    Some(o) => o.iter().map(|o| reg / 3 + o).collect(),
                    None => Vec::new(),
                };
            });
            if last_sent != Some(reg) || ticks_since_send >= keepalive_ticks || retry || split_moved {
                last_sent = Some(reg);
                ticks_since_send = 0;
                // Only a reduction is urgent; the ramp back up is not. An
                // urgent write goes out at the equal split (the safety path
                // does not carry offsets), and the split follows on the next tick.
                if reg.abs() < wanted_w.abs() && cs.confirmed_w.is_none_or(|current| reg.abs() < current.abs()) {
                    last_split = None;
                    self.act.apply_safety(reg, &reason);
                } else {
                    last_split = split;
                    match split {
                        Some(offsets) => {
                            self.act.apply_split(reg, offsets, &reason);
                            // Only a changed share needs time to show at the
                            // meter: a new total moves all phases alike, which
                            // the balancer does not look at.
                            if split_moved {
                                phases.wrote(now);
                            }
                        }
                        None => self.act.apply(reg, &reason),
                    }
                }
            }
        }
    }

    fn update_policy_state(&self, mode: &str, setpoint: i32) {
        self.telem.update(|s| {
            s.policy.mode = mode.into();
            s.policy.setpoint_w = setpoint;
        });
    }
}

/// Cache key for the optimizer plan: replan only when an input that can
/// change the plan has moved. SOC is bucketed to 2 % so normal drift inside
/// a slot does not churn the setpoint; the per-tick reserve clamp in
/// `current_action` still protects the floor between replans.
#[derive(Clone, Copy, PartialEq)]
struct PlanKey {
    slot: i64,
    prices_at: u64,
    solar_at: u64,
    soc_bucket: i32,
    charge_limit_w: i32,
    discharge_limit_w: i32,
    reserve_milli: i32,
    sleep_min: u32,
    balancing: bool,
    /// The planner and its settings, so that changing them takes effect now.
    choices: u64,
    /// Outdoor-temperature term of the load forecast: its settings and the
    /// age of the temperature forecast.
    load_temp: (bool, i64, i64, u64),
}

impl PlanKey {
    fn new(cfg: &crate::config::PolicyConfig, st: &crate::telemetry::State, now: u64) -> PlanKey {
        PlanKey {
            slot: now as i64 / 900,
            prices_at: st.prices.updated_at,
            solar_at: st.solar.updated_at,
            soc_bucket: (st.battery.soc_percent / 2.0) as i32,
            // Replan when the room under the fuses changes, too.
            charge_limit_w: planning_charge_limit_w(cfg, st),
            discharge_limit_w: cfg.discharge_limit_w,
            reserve_milli: (cfg.reserve_percent * 1000.0) as i32,
            sleep_min: if cfg.sleep.enabled { cfg.sleep.min_slots } else { 0 },
            choices: planner_choices(cfg),
            balancing: full_charge_window(
                cfg.optimizer.full_charge_interval_days,
                cfg.optimizer.full_charge_last,
                now as i64,
                st.battery.soc_percent,
            )
            .0,
            load_temp: {
                let t = &cfg.optimizer.load_temp;
                (
                    t.enabled,
                    (t.w_per_degree * 10.0) as i64,
                    (t.below_c * 10.0) as i64,
                    if t.enabled { crate::outtemp::updated_at() } else { 0 },
                )
            },
        }
    }
}

/// A fingerprint of everything the user chooses about planning.
fn planner_choices(cfg: &crate::config::PolicyConfig) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    serde_json::to_string(&cfg.optimizer).unwrap_or_default().hash(&mut hasher);
    cfg.absolute_min_percent.to_bits().hash(&mut hasher);
    hasher.finish()
}

/// The SOC floor no discharge may cross: the user reserve, but never
/// below the absolute minimum.
fn discharge_floor(p: &crate::config::PolicyConfig) -> f64 {
    p.reserve_percent.max(p.absolute_min_percent)
}

/// Local quarter-hour index (0..95) of a unix timestamp. The schedule
/// table is local time and repeats daily.
fn local_quarter_index(t: i64) -> usize {
    unsafe {
        let tt = t as libc::time_t;
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&tt, &mut tm);
        ((tm.tm_hour * 60 + tm.tm_min) / 15) as usize
    }
}

/// Balancing-charge window (the vendor's `full_charge_interval`): every
/// `interval_days` a 24 h window opens in which the optimizer's charge cap
/// rises to 100%, so the BMS can balance near the top of the pack — under a
/// permanent 95% cap balancing would never run. The raw SOC stalling just
/// below 100% (charge taper) ends the window early via the soc target.
/// Returns (active, mark): `mark` asks the caller to persist `last = now` —
/// on the first-ever tick (start counting), when the target is reached, or
/// when the window has run its 24 h.
fn full_charge_window(interval_days: u32, last: i64, now: i64, soc: f64) -> (bool, bool) {
    if interval_days == 0 {
        return (false, false);
    }
    if last == 0 {
        return (false, true);
    }
    let start = last + interval_days as i64 * 86_400;
    if now < start {
        return (false, false);
    }
    if now >= start + 86_400 || soc >= 99.0 {
        return (false, true);
    }
    (true, false)
}

/// The schedule override active at `t`, if any (0x80 = no override;
/// empty table = no schedule). A one-shot table (`!override_repeat`)
/// only applies before its `override_until` deadline.
fn schedule_slot(p: &crate::config::PolicyConfig, t: i64) -> Option<u8> {
    if p.override_slots.is_empty() {
        return None;
    }
    if !p.override_repeat && p.override_until != 0 && t >= p.override_until as i64 {
        return None;
    }
    let v = *p.override_slots.get(local_quarter_index(t))?;
    if v == 0x80 {
        None
    } else {
        Some(v)
    }
}

/// Setpoint for an override slot (e2e semantics, PROTOCOL.md §8):
/// 0 = idle, 1..=100 = charge to N%, 129..=255 = discharge to (256-N)%.
/// None for the invalid 101..=127 range (the caller keeps its own
/// action). The discharge side honours the same floor as every other
/// discharge; the absolute-min defence wraps the result afterwards.
fn override_setpoint(
    p: &crate::config::PolicyConfig,
    st: &crate::telemetry::State,
    slot: u8,
) -> Option<(i32, String)> {
    let soc = st.battery.soc_percent;
    match slot {
        0x00 => Some((0, "schedule override: idle".into())),
        1..=100 => {
            let n = slot as f64;
            if soc < n {
                Some((p.charge_limit_w.max(0), format!("schedule override: charge to {n:.0}% (soc {soc:.0}%)")))
            } else {
                Some((0, format!("schedule override: charge target {n:.0}% reached (soc {soc:.0}%)")))
            }
        }
        101..=127 => None,
        _ => {
            let target = (256 - slot as u32) as f64;
            if soc > target && soc > discharge_floor(p) {
                Some((
                    -p.discharge_limit_w.max(0),
                    format!("schedule override: discharge to {target:.0}% (soc {soc:.0}%)"),
                ))
            } else {
                Some((0, format!("schedule override: discharge target {target:.0}% (soc {soc:.0}%)")))
            }
        }
    }
}

/// Absolute-minimum defence: at/below `absolute_min_percent` the battery
/// must not lose another watt, whatever the mode or plan produced. The
/// bleed is not register-controllable, so the only way to stop the drain
/// is a hold setpoint that buys it from the grid — any non-charging
/// setpoint is therefore raised to +bleed (measured EMA, config override,
/// or a conservative 200 W while unmeasured). Called for every mode
/// except "auto" (hands off); the watchdog wins before this is reached.
fn defend_absolute_min(
    p: &crate::config::PolicyConfig,
    st: &crate::telemetry::State,
    bleed_ema: f64,
    w: i32,
    reason: String,
) -> (i32, String) {
    let floor = p.absolute_min_percent;
    let have_battery = st.battery.modules > 0 || st.battery.capacity_wh > 0.0;
    if floor <= 0.0 || !have_battery || st.battery.soc_percent > floor || w > 0 {
        return (w, reason);
    }
    let hold = hold_power_w(p, bleed_ema);
    (
        hold,
        format!(
            "absolute-min defence: soc={:.1}% <= {floor:.0}%, hold +{hold}W (was: {reason})",
            st.battery.soc_percent
        ),
    )
}

/// Charge power that only offsets the housekeeping bleed.
fn hold_power_w(p: &crate::config::PolicyConfig, bleed_ema: f64) -> i32 {
    let bleed = if p.optimizer.self_consumption_w > 0.0 {
        p.optimizer.self_consumption_w
    } else {
        bleed_ema
    };
    (if bleed > 0.0 { bleed.ceil() as i32 } else { 200 }).max(50)
}

/// SoC an emergency recharge runs up to.
fn recharge_target_percent(p: &crate::config::PolicyConfig) -> f64 {
    (p.absolute_min_percent + p.emergency_charge_margin_percent.max(0.0))
        .min(p.optimizer.max_soc_percent)
}

/// Whether the opt-in emergency recharge runs on this tick: it starts at or
/// below the absolute minimum and, once `active`, lasts until the target.
fn recharge_wanted(
    active: bool,
    p: &crate::config::PolicyConfig,
    st: &crate::telemetry::State,
) -> bool {
    let floor = p.absolute_min_percent;
    let soc = st.battery.soc_percent;
    p.emergency_charge_enabled
        && floor > 0.0
        && st.battery.capacity_wh > 0.0
        && soc < recharge_target_percent(p)
        && (active || soc <= floor)
}

/// Charge towards the target at any price. A larger charge that the mode or
/// plan already asks for is kept.
fn emergency_recharge(
    p: &crate::config::PolicyConfig,
    st: &crate::telemetry::State,
    bleed_ema: f64,
    w: i32,
    reason: String,
) -> (i32, String) {
    let soc = st.battery.soc_percent;
    let target = recharge_target_percent(p);
    let need_wh = (target - soc).max(0.0) / 100.0 * st.battery.capacity_wh;
    let cap_w = if p.charge_limit_w > 0 { p.charge_limit_w } else { 3000 };
    // Close the gap within one 0.25 h slot, on top of the bleed: without it
    // the last steps would be smaller than the drain and never arrive.
    let step_w = ((need_wh * 4.0).ceil() as i32)
        .saturating_add(hold_power_w(p, bleed_ema))
        .min(cap_w);
    if w >= step_w {
        return (w, reason);
    }
    (
        step_w,
        format!(
            "absolute-min emergency recharge: soc={soc:.1}%, charging +{step_w}W to {target:.1}% (was: {reason})"
        ),
    )
}

/// One-sentence, plain-language explanation of what the battery is doing and
/// why. The web UI shows this; the technical `reason` string stays available
/// for the logs, MQTT and the UI's advanced view. `opt_now` is the optimize
/// plan's current-slot intent and price (None in the other modes).
fn plain_summary(
    cfg: &crate::config::PolicyConfig,
    st: &crate::telemetry::State,
    setpoint_w: i32,
    reason: &str,
    opt_now: Option<(crate::optimizer::Intent, f64)>,
) -> String {
    use crate::optimizer::Intent;
    let soc = st.battery.soc_percent;
    let power = |w: i32| {
        let a = (w.abs() as f64) / 1000.0;
        if w.abs() >= 1000 {
            format!("{a:.1} kW")
        } else {
            format!("{} W", w.abs())
        }
    };
    let price_note = |p: f64| {
        if p > 0.0 {
            format!(" ({p:.2} EUR/kWh)")
        } else {
            String::new()
        }
    };

    if reason.starts_with("fuse guard") {
        return if setpoint_w > 0 {
            format!("Protecting the main fuses: charging is limited to {}.", power(setpoint_w))
        } else {
            "Protecting the main fuses: the battery is not charged right now (a phase has no room, or there is no fresh grid meter data).".into()
        };
    }
    if reason.starts_with("manual charge") {
        return if setpoint_w > 0 {
            format!("Emergency charge: charging at {} until the time is up, then back to normal.", power(setpoint_w))
        } else {
            "Emergency charge: the battery is not taking more right now; it rests until the time is up.".into()
        };
    }
    if reason.starts_with("watchdog") {
        return "Safety stop: no fresh data from the battery, so its power is held at 0.".into();
    }
    if reason.starts_with("sleep:") {
        return "Sleeping: the inverters are switched off, so the battery loses no energy at all. It wakes for the next planned slot.".into();
    }
    if reason.starts_with("wake: hourly") {
        return "The plan sleeps here, but the sun is up: the inverters are awake for a moment to check the PV.".into();
    }
    if reason.starts_with("wake: sun up") {
        return "The plan sleeps here, but the sun is up, so the inverters stay on to store any PV.".into();
    }
    if reason.starts_with("wake: PV") {
        return format!(
            "The plan expected no sun, but the PV is producing: the inverters stay on and store the surplus ({}).",
            power(setpoint_w)
        );
    }
    if reason.starts_with("absolute-min emergency recharge") {
        return format!(
            "The battery fell to its protected minimum (now {soc:.0}%): charging at {}, whatever the price, up to {:.0}%.",
            power(setpoint_w),
            recharge_target_percent(cfg)
        );
    }
    if reason.starts_with("absolute-min defence") {
        return format!(
            "The battery is at its protected minimum ({soc:.0}%). It is held there with {} from the grid so it cannot drain any further.",
            power(setpoint_w)
        );
    }
    if let Some(rest) = reason.strip_prefix("schedule override: ") {
        if rest == "idle" {
            return "Your schedule says: keep the battery idle in this quarter-hour.".into();
        }
        if let Some(n) = rest.strip_prefix("charge to ").and_then(|r| r.split('%').next()) {
            return if setpoint_w > 0 {
                format!("Your schedule says: charge the battery to {n}% (now at {soc:.0}%), charging at {}.", power(setpoint_w))
            } else {
                format!("Your schedule's charge target ({n}%) is already reached — the battery rests.")
            };
        }
        if let Some(n) = rest.strip_prefix("discharge to ").and_then(|r| r.split('%').next()) {
            return if setpoint_w < 0 {
                format!("Your schedule says: use stored energy until the battery reaches {n}% (now at {soc:.0}%).")
            } else {
                format!("Your schedule's discharge target ({n}%) is already reached — the battery rests.")
            };
        }
        if rest.starts_with("charge target") || rest.starts_with("discharge target") {
            return "Your schedule's target for this quarter-hour is already reached — the battery rests.".into();
        }
    }
    match cfg.mode.as_str() {
        "auto" => "Auto mode: this software is not steering the battery; it follows its own built-in behaviour.".into(),
        "idle" => "Idle: the battery is held at 0 W — neither charging nor discharging.".into(),
        "charge" => {
            if setpoint_w > 0 {
                format!("Charging at {} (manual mode) until the battery reaches {}%.", power(setpoint_w), cfg.override_high)
            } else {
                format!("Charge target ({}%) reached — the battery rests.", cfg.override_high)
            }
        }
        "discharge" => {
            if setpoint_w < 0 {
                format!("Discharging at {} (manual mode) down to the {}% reserve.", power(setpoint_w), cfg.reserve_percent)
            } else {
                format!("The battery is at its {}% reserve — discharging is paused.", cfg.reserve_percent.max(cfg.absolute_min_percent))
            }
        }
        "optimize" => match opt_now {
            Some((Intent::Charge, p)) => {
                if setpoint_w > 0 {
                    format!("Cost optimizer: charging at {} — electricity is cheap right now{}.", power(setpoint_w), price_note(p))
                } else {
                    "Cost optimizer: the battery is full enough for now — resting this quarter-hour.".into()
                }
            }
            Some((Intent::Discharge, p)) => {
                if setpoint_w < 0 {
                    format!("Cost optimizer: powering the home from the battery — electricity is expensive right now{}.", price_note(p))
                } else {
                    format!("Cost optimizer: discharging is planned, but paused — the battery is at its {}% floor.", cfg.reserve_percent.max(cfg.absolute_min_percent))
                }
            }
            Some((Intent::Hold, _)) => {
                "Cost optimizer: buying the battery's small standby drain from the grid — cheaper than letting it drain and recharging later.".into()
            }
            Some((Intent::SelfUse, _)) => {
                "Cost optimizer: no slot worth charging or discharging in right now; the battery rests.".into()
            }
            _ => "Cost optimizer: the battery rests this quarter-hour; charging and discharging are planned for when prices are better.".into(),
        },
        _ => reason.to_string(),
    }
}


/// The cached plan's action for the current slot, with the reserve clamp
/// applied fresh every tick (SOC may have crossed the floor since the plan
/// was computed).
fn current_action(
    plan: &crate::optimizer::Plan,
    policy: &crate::config::PolicyConfig,
    st: &crate::telemetry::State,
    now: u64,
) -> (i32, String, Balance) {
    let now_i = now as i64;
    let cur = plan
        .slots
        .iter()
        .find(|s| s.start <= now_i && s.start + 900 > now_i);
    let (w, intent) = match cur {
        Some(s) => (s.power_w as i32, s.intent),
        None => (plan.now_power_w, plan.now_intent),
    };
    let range = zero_aim_range(intent, w, policy, st);
    let mut w = follow_house(intent, w, policy, st);
    // Within-slot balancing, only where the slot follows the house.
    let mut balance = Balance::default();
    if let Some((lo, hi)) = range {
        balance.aim = true;
        let corrected = (w + slot_balance_w(&policy.slot_balance, &st.meter, now)).clamp(lo, hi);
        balance.offset_w = corrected - w;
        w = corrected;
    }
    if w < 0 && st.battery.soc_percent <= discharge_floor(policy) {
        w = 0;
        balance = Balance::default();
    }
    (w, plan.reason.clone(), balance)
}

/// What the within-slot balancing did to a setpoint.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Balance {
    /// The setpoint follows the house (grid steered toward zero).
    pub aim: bool,
    /// Offset the balancing added, W (+ = charge more / discharge less).
    pub offset_w: i32,
}

/// Within-slot balancing (`SlotBalanceConfig`): the setpoint offset that
/// spreads the running slot's net grid energy over the time left in it.
/// A positive net (bought so far) gives a negative offset: discharge more, or store
/// less, so the slot sells the same amount back before it ends. 0 outside
/// the window, without a fresh meter, or when the table is not on this slot.
fn slot_balance_w(cfg: &crate::config::SlotBalanceConfig, meter: &crate::telemetry::MeterState, now: u64) -> i32 {
    if !cfg.enabled || !meter.available || now.saturating_sub(meter.updated_at) > 30 {
        return 0;
    }
    let start = crate::slotnet::slot_start(now as i64);
    if meter.slot_start != start {
        return 0;
    }
    let elapsed = now as i64 - start;
    let left = crate::slotnet::SLOT_SECS - elapsed;
    if elapsed < cfg.start_after_secs as i64 || left <= cfg.stop_before_secs as i64 || left <= 0 {
        return 0;
    }
    let max = cfg.max_correction_w as f64;
    let w = -meter.slot_net_wh * 3600.0 / left as f64;
    w.clamp(-max, max).round() as i32
}

/// The setpoint range the balancing may use in a slot that follows the house
/// (`follow_house`), or None where the slot's setpoint is not aimed at zero
/// grid: planned charging, selling, idle, hold.
fn zero_aim_range(
    intent: crate::optimizer::Intent,
    w: i32,
    policy: &crate::config::PolicyConfig,
    st: &crate::telemetry::State,
) -> Option<(i32, i32)> {
    use crate::optimizer::Intent;
    match intent {
        // Covering the house: more or less discharge, never charging.
        Intent::Discharge if w < 0 && !policy.optimizer.sell_from_battery => {
            if st.battery.soc_percent <= discharge_floor(policy) {
                return None;
            }
            Some((-policy.discharge_limit_w.max(0), 0))
        }
        Intent::SelfUse if w <= 0 && policy.optimizer.pv_routing => None,
        // Storing the surplus: more or less charging, never discharging.
        Intent::SelfUse => {
            if st.battery.soc_percent >= policy.optimizer.max_soc_percent {
                return None;
            }
            Some((0, policy.charge_limit_w.max(0)))
        }
        _ => None,
    }
}

/// Execute the current slot against what the house does now, not only the
/// forecast the plan was built on (house = grid.net_w - battery.power_w, as
/// in the `selfuse` override):
///   * Discharge with selling off: cover the house, up to the discharge
///     limit. A fixed setpoint exports when the house draws less than
///     forecast, which `sell_from_battery = false` forbids, and imports when
///     it draws more. Not capped at the planned power: capping delivers
///     min(actual, forecast), less than the plan on a spiky load, and the
///     next replan sees the real SOC anyway.
///   * SelfUse: store the measured PV surplus, up to the charge limit and
///     below `max_soc_percent`. Never discharges and never imports: when the
///     sun falls short of the forecast, the slot stores less than planned
///     rather than buying the rest (a planned grid top-up is a Charge). With
///     `pv_routing` on, a SelfUse slot planned at 0 W is a planned PV export
///     and keeps 0 W.
/// Other intents keep the planned setpoint.
#[allow(clippy::doc_lazy_continuation)]
fn follow_house(
    intent: crate::optimizer::Intent,
    w: i32,
    policy: &crate::config::PolicyConfig,
    st: &crate::telemetry::State,
) -> i32 {
    use crate::optimizer::Intent;
    let house = st.grid.net_w - st.battery.power_w;
    match intent {
        Intent::Discharge if w < 0 && !policy.optimizer.sell_from_battery => {
            -((house.max(0.0).round() as i32).min(policy.discharge_limit_w.max(0)))
        }
        Intent::SelfUse if w <= 0 && policy.optimizer.pv_routing => 0,
        Intent::SelfUse => {
            if st.battery.soc_percent >= policy.optimizer.max_soc_percent {
                return 0;
            }
            let surplus = (-house).max(0.0).round() as i32;
            surplus.min(policy.charge_limit_w.max(0))
        }
        _ => w,
    }
}

/// Daylight wake-up from a planned sleep (`policy.sleep.daylight`). Asleep,
/// the PV cannot be measured, so "probe" wakes the inverters for
/// `probe_secs` at the start of each hour while the sun is up; PV of at
/// least `wake_pv_w` keeps them awake until it falls below half of that.
#[derive(Debug, Default)]
struct PvWake {
    probe_hour: u64,
    probe_until: u64,
    on_pv: bool,
}

impl PvWake {
    /// `Some(reason)` when the inverters should stay awake through a
    /// planned sleep.
    fn decide(
        &mut self,
        cfg: &crate::config::SleepConfig,
        planned_sleep: bool,
        sun_up: bool,
        now: u64,
        pv_w: f64,
    ) -> Option<String> {
        if !planned_sleep || !sun_up || cfg.daylight == "sleep" {
            self.on_pv = false;
            return None;
        }
        if cfg.daylight == "awake" {
            return Some("wake: sun up, sleep only after dark".into());
        }
        if self.on_pv {
            if pv_w >= cfg.wake_pv_w / 2.0 {
                return Some(format!("wake: PV {pv_w:.0} W, storing the surplus"));
            }
            self.on_pv = false;
            return None;
        }
        if now / 3600 != self.probe_hour {
            self.probe_hour = now / 3600;
            self.probe_until = now + cfg.probe_secs;
        }
        if now < self.probe_until {
            if pv_w >= cfg.wake_pv_w {
                self.on_pv = true;
                return Some(format!("wake: PV {pv_w:.0} W, storing the surplus"));
            }
            return Some("wake: hourly PV probe".into());
        }
        None
    }
}

/// Awake through a planned sleep: store the measured PV surplus, up to the
/// charge limit and below `max_soc_percent`; never discharge.
fn wake_setpoint(policy: &crate::config::PolicyConfig, st: &crate::telemetry::State) -> i32 {
    if st.battery.soc_percent >= policy.optimizer.max_soc_percent {
        return 0;
    }
    let house = st.grid.net_w - st.battery.power_w;
    ((-house).max(0.0).round() as i32).min(policy.charge_limit_w.max(0))
}

/// Run the cost-aware optimizer and return (setpoint W, reason, plan).
pub fn compute_optimized(
    policy: &crate::config::PolicyConfig,
    st: &crate::telemetry::State,
) -> (i32, String, crate::optimizer::Plan) {
    compute_optimized_with_load(policy, st, None, None, &PlannerContext::default())
}

/// Like `compute_optimized` but with optional learned inputs for the DP
/// planner: a house-load forecast and a PV forecast calibration (greedy
/// ignores both — it uses the current load and the raw PV forecast).
pub fn compute_optimized_with_load(
    policy: &crate::config::PolicyConfig,
    st: &crate::telemetry::State,
    forecast: Option<&crate::loadforecast::LoadForecast>,
    solar_cal: Option<&crate::solarcal::SolarCalibration>,
    ctx: &PlannerContext,
) -> (i32, String, crate::optimizer::Plan) {
    compute_plan(policy, st, forecast, solar_cal, None, ctx)
}

/// Compute a plan for a specific planner ("greedy" | "dp"), ignoring the one in
/// config. Used by the Plan page preview so the user can see what each model
/// would do *before* applying it. Returns None when no plan can be built.
/// `forecast`/`solar_cal` are the learned inputs the live engine would use.
pub fn preview_plan_with_inputs(
    policy: &crate::config::PolicyConfig,
    st: &crate::telemetry::State,
    planner: &str,
    forecast: Option<&crate::loadforecast::LoadForecast>,
    solar_cal: Option<&crate::solarcal::SolarCalibration>,
    ctx: &PlannerContext,
) -> Option<crate::optimizer::Plan> {
    let (_, _reason, plan) = compute_plan(policy, st, forecast, solar_cal, Some(planner), ctx);
    if plan.slots.is_empty() {
        return None;
    }
    Some(plan)
}

/// The charge power a plan may count on: the configured limit, or less when the
/// main fuses have not been leaving that much room.
fn planning_charge_limit_w(policy: &crate::config::PolicyConfig, st: &crate::telemetry::State) -> i32 {
    let configured = if policy.charge_limit_w > 0 { policy.charge_limit_w } else { 3000 };
    match st.policy.fuse.planning_charge_w {
        Some(room) if policy.fuse_guard.enabled => configured.min(room),
        _ => configured,
    }
}

/// The house load right now, which planners hold flat until a profile has
/// been learned from the history.
fn planning_load_w(st: &crate::telemetry::State) -> f64 {
    if st.load.net_w > 0.0 {
        st.load.net_w
    } else if st.meter.available {
        st.meter.import_w
    } else {
        0.0
    }
}

fn compute_plan(
    policy: &crate::config::PolicyConfig,
    st: &crate::telemetry::State,
    forecast: Option<&crate::loadforecast::LoadForecast>,
    solar_cal: Option<&crate::solarcal::SolarCalibration>,
    planner_override: Option<&str>,
    ctx: &PlannerContext,
) -> (i32, String, crate::optimizer::Plan) {
    let o = &policy.optimizer;
    let planner = planner_override.unwrap_or(o.planner.as_str());
    let now = crate::telemetry::now_unix() as i64;
    // A balancing window raises the cap to 100% so the BMS balances at the
    // top; the phantom-charge fix keeps the unreachable last percent from
    // gluing a token charge onto the current slot.
    let (balancing, _) =
        full_charge_window(o.full_charge_interval_days, o.full_charge_last, now, st.battery.soc_percent);
    // The planner reasons over the price the house actually pays to import a
    // kWh (spot + tariff + VAT) when the tariff model is enabled; otherwise
    // this is the raw spot. Export pricing is handled where sales are planned.
    // An hourly grid tariff (e.g. from Energi Data Service) applies by local
    // hour when configured.
    let prices: Vec<(i64, f64)> = st
        .prices
        .next_slots
        .iter()
        .map(|s| (s.start as i64, o.tariff.import_price_at(s.eur_kwh, Some(local_hour(s.start as i64)))))
        .collect();
    // Import/export triples for the DP planner.
    let price_triples: Vec<(i64, f64, f64)> = st
        .prices
        .next_slots
        .iter()
        .map(|s| {
            (
                s.start as i64,
                o.tariff.import_price_at(s.eur_kwh, Some(local_hour(s.start as i64))),
                o.tariff.export_price(s.eur_kwh),
            )
        })
        .collect();
    let pv_raw: Vec<(i64, f64)> = st
        .solar
        .next_hours
        .iter()
        .map(|s| {
            let demo = std::env::var("REMALDO_DEV_PV_AT").ok().and_then(|v| v.parse::<i64>().ok());
            let w = match demo {
                Some(t) if (s.start as i64 - t).abs() < 450 => 6000.0,
                Some(_) => 0.0,
                None => s.power_w,
            };
            (s.start as i64, w)
        })
        .collect();
    // Learned correction of the raw physics forecast, when available.
    let pv: Vec<(i64, f64)> = pv_raw
        .iter()
        .map(|&(t, w)| (t, solar_cal.map(|c| c.apply(t, w)).unwrap_or(w)))
        .collect();
    let load_w = planning_load_w(st);
    // Plan for more load than forecast (`load_margin_percent`).
    let load_scale = 1.0 + o.load_margin_percent.max(0.0) / 100.0;
    let capacity_wh = if o.capacity_wh > 0.0 {
        o.capacity_wh
    } else if st.battery.capacity_wh > 0.0 {
        st.battery.capacity_wh
    } else {
        15000.0
    };
    let forced_idle: Vec<i64> = prices
        .iter()
        .map(|(s, _)| *s)
        .filter(|s| schedule_slot(policy, *s) == Some(0x00))
        .collect();
    let floor_percent = policy
        .reserve_percent
        .max(policy.absolute_min_percent - o.reserve_margin_percent);
    let max_soc_percent = if balancing { 100.0 } else { o.max_soc_percent };
    let charge_limit_w = f64::from(planning_charge_limit_w(policy, st));
    let discharge_limit_w = if policy.discharge_limit_w > 0 {
        policy.discharge_limit_w as f64
    } else {
        3000.0
    };
    let self_consumption_w = if o.self_consumption_w > 0.0 {
        o.self_consumption_w
    } else {
        st.policy.self_consumption_w
    };
    let estimated_from = st
        .prices
        .next_slots
        .iter()
        .find(|s| s.estimated)
        .map(|s| s.start as i64);

    // Only trust a forecast that actually learned something from the
    // history; otherwise both planners fall back to the current load.
    let load_series: Vec<(i64, f64)> = match forecast {
        Some(f) if f.learned => prices.iter().map(|(s, _)| (*s, f.at(*s) * load_scale)).collect(),
        _ => Vec::new(),
    };

    // DP planner when selected; any failure falls back to greedy, which is
    // always safe to run.
    //
    // External planners (third-party models registered behind a cargo feature,
    // see `planners.rs` and docs/PLANNER_PLUGINS.md): if the configured id is
    // registered but not one of the built-ins, dispatch through the contract.
    // The built-ins keep their inline paths below so behaviour is unchanged.
    if !planner.eq_ignore_ascii_case("greedy")
        && !planner.eq_ignore_ascii_case("dp")
        && (crate::planners::is_registered(planner) || crate::planners::is_sidecar(planner))
    {
        let load_series: Vec<(i64, f64)> = match forecast {
            Some(f) if f.learned => prices.iter().map(|(s, _)| (*s, f.at(*s) * load_scale)).collect(),
            _ => Vec::new(),
        };
        let ev_slots: Vec<i64> = if o.ev_no_discharge && st.vehicle_w > 500.0 {
            vec![now - now.rem_euclid(900)]
        } else {
            Vec::new()
        };
        let pin = lce_planner_api::PlannerInput {
            prices: price_triples.clone(),
            pv: pv.clone(),
            load: load_series,
            // Scaled like the forecast and like the built-ins' load_w, so
            // a plugin gets the load margin on the current load too.
            load_now_w: load_w * load_scale,
            soc: st.battery.soc_percent,
            capacity_wh,
            reserve_percent: floor_percent,
            reserve_margin_percent: o.reserve_margin_percent,
            max_soc_percent,
            charge_limit_w,
            discharge_limit_w,
            round_trip_eff: o.round_trip_eff,
            min_spread: o.min_spread_eur_kwh,
            wear_eur_per_kwh: o.wear_eur_per_kwh,
            self_consumption_w,
            sell_from_battery: o.sell_from_battery,
            // Filled from policy.optimizer.pv_routing once the host has the
            // switch (follow-house change); until then PV surplus is stored.
            pv_routing: false,
            forced_idle: forced_idle.clone(),
            ev_slots,
            now,
            slot_secs: 900,
            sleep_min_slots: if policy.sleep.enabled { policy.sleep.min_slots } else { 0 },
            history: ctx.history_dir.as_deref().map(planner_history).unwrap_or_default(),
            estimated_from,
            pv_raw: pv_raw.clone(),
            site: ctx.site.clone(),
            state_dir: ctx.history_dir.as_deref().and_then(|d| planner_state_dir(d, planner)),
            settings: lce_planner_api::resolve_settings(
                &crate::planners::settings_for(planner),
                o.planner_settings.get(planner),
            ),
        };
        let (plan, used) = crate::planners::run(planner, &pin);
        if !plan.slots.is_empty() {
            let mut w = plan.now_power_w;
            if w < 0 && st.battery.soc_percent <= discharge_floor(policy) {
                w = 0;
            }
            let reason = format!("[{}] {}", used, plan.reason);
            return (w, reason, plan);
        }
        // Empty result → fall through to greedy below.
    }
    if planner.eq_ignore_ascii_case("dp") {
        // The car's charge draw is only known live, so only the current slot
        // is marked when it is drawing a meaningful EV load.
        let ev_slots: Vec<i64> = if o.ev_no_discharge && st.vehicle_w > 500.0 {
            vec![now - now.rem_euclid(900)]
        } else {
            Vec::new()
        };
        let dp_in = crate::dp::Inputs {
            prices: &price_triples,
            pv: &pv,
            load: &load_series,
            load_w: load_w * load_scale,
            soc: st.battery.soc_percent,
            capacity_wh,
            reserve_percent: floor_percent,
            reserve_margin_percent: o.reserve_margin_percent,
            max_soc_percent,
            charge_limit_w,
            discharge_limit_w,
            round_trip_eff: o.round_trip_eff,
            min_spread: o.min_spread_eur_kwh,
            wear_eur_per_kwh: o.wear_eur_per_kwh,
            self_consumption_w,
            forced_idle: &forced_idle,
            ev_slots: &ev_slots,
            sell_from_battery: o.sell_from_battery,
            estimated_from,
            now,
            slot_secs: 900,
            sleep_min_slots: if policy.sleep.enabled { policy.sleep.min_slots } else { 0 },
        };
        if let Some(plan) = crate::dp::plan(&dp_in) {
            let mut w = plan.now_power_w;
            if w < 0 && st.battery.soc_percent <= discharge_floor(policy) {
                w = 0;
            }
            return (w, plan.reason.clone(), plan);
        }
    }

    let inputs = crate::optimizer::Inputs {
        prices: &prices,
        pv: &pv,
        load: &load_series,
        load_w: load_w * load_scale,
        soc: st.battery.soc_percent,
        capacity_wh,        // The planner's floor (reserve + margin) must never sit below the
        // defended absolute minimum, or the plan would schedule discharges
        // the per-tick defence then refuses.
        reserve_percent: policy
            .reserve_percent
            .max(policy.absolute_min_percent - o.reserve_margin_percent),
        reserve_margin_percent: o.reserve_margin_percent,
        max_soc_percent: if balancing { 100.0 } else { o.max_soc_percent },
        charge_limit_w,
        discharge_limit_w: if policy.discharge_limit_w > 0 {
            policy.discharge_limit_w as f64
        } else {
            3000.0
        },
        round_trip_eff: o.round_trip_eff,
        min_spread: o.min_spread_eur_kwh,
        self_consumption_w: if o.self_consumption_w > 0.0 {
            o.self_consumption_w
        } else {
            st.policy.self_consumption_w
        },
        // Schedule slots forced to idle are hard constraints: the planner
        // must not spend energy there (charge-to/discharge-to overrides
        // are enforced live per tick instead — they depend on the SOC at
        // the time, which the plan cannot know).
        forced_idle: &forced_idle,
        estimated_from: st
            .prices
            .next_slots
            .iter()
            .find(|s| s.estimated)
            .map(|s| s.start as i64),
        sell_from_battery: o.sell_from_battery,
        sleep_min_slots: if policy.sleep.enabled { policy.sleep.min_slots } else { 0 },
        now,
        slot_secs: 900,
    };
    let plan = crate::optimizer::plan(&inputs);
    let mut w = plan.now_power_w;
    // Reserve clamp always wins.
    if w < 0 && st.battery.soc_percent <= discharge_floor(policy) {
        w = 0;
    }
    (w, plan.reason.clone(), plan)
}

/// Map an override slot code to the action string for `compute_setpoint`.
/// Shared by the table lookup and the `override_default` fallback so both
/// interpret 0x00 / 1..=100 / 101 / 129..=255 identically.
fn action_for_slot(p: &crate::config::PolicyConfig, slot: u8, soc: f64) -> String {
    match slot {
        0x80 => p.mode.clone(), // no override: keep the static mode
        0x00 => "idle".into(),
        1..=100 => if soc < slot as f64 { "charge" } else { "idle" }.into(),
        101 => "selfuse".into(),
        102..=127 => p.mode.clone(), // invalid per spec
        _ => {
            let target = 256 - slot as u32;
            if soc > target as f64 { "discharge" } else { "idle" }.into()
        }
    }
}

/// Compute the desired battery power setpoint in watts (+ = charge).
/// Returns (setpoint, human-readable reason).
#[cfg(test)]
pub fn compute_setpoint(p: &crate::config::PolicyConfig, st: &crate::telemetry::State) -> (i32, String) {
    let (w, reason, _) = compute_setpoint_balanced(p, st, 0);
    (w, reason)
}

/// `compute_setpoint` with the within-slot balancing applied to the
/// cover-the-house action. `now = 0` leaves the balancing out.
fn compute_setpoint_balanced(
    p: &crate::config::PolicyConfig,
    st: &crate::telemetry::State,
    now: u64,
) -> (i32, String, Balance) {
    let soc = st.battery.soc_percent;
    let mut balance = Balance::default();

    // Resolve the effective action: override slot beats the static mode.
    let mut action = p.mode.clone();
    let mut slot_note = String::new();
    if !p.override_slots.is_empty() {
        let (h, m) = local_hour_min();
        let idx = ((h * 60 + m) / 15) as usize;
        if idx < p.override_slots.len() {
            let slot = p.override_slots[idx];
            slot_note = format!(" slot[{idx}]={slot:#04x};");
            match slot {
                // 0x80 = "no override". In auto mode this falls back to the
                // configured override_default (idle or cover-the-house);
                // otherwise the static mode decides.
                0x80 => {
                    if p.mode == "auto" && p.override_default != 0x80 {
                        action = action_for_slot(p, p.override_default, soc);
                    }
                }
                0x00 => action = "idle".into(),
                1..=100 => {
                    action = if soc < slot as f64 { "charge".into() } else { "idle".into() };
                }
                // 101 = "cover the house" (local extension, outside the
                // vendor's 1..=100/129..=255 space): discharge what the
                // house imports, store a PV export — grid net toward 0.
                101 => action = "selfuse".into(),
                102..=127 => {} // invalid per spec: keep mode
                _ => {
                    let target = 256 - slot as u32;
                    action = if soc > target as f64 { "discharge".into() } else { "idle".into() };
                }
            }
        }
    } else if p.mode == "auto" && p.override_default != 0x80 {
        // Empty table in auto: the configured default (e.g. cover the house)
        // instead of idling. This is what lets a controller hand back to
        // "cover the house" without a daily 96-slot table.
        action = action_for_slot(p, p.override_default, soc);
    }

    let mut w: i32 = match action.as_str() {
        "charge" => {
            if soc >= p.override_high as f64 {
                0
            } else {
                p.charge_limit_w.max(0)
            }
        }
        "discharge" => {
            if soc <= discharge_floor(p) {
                0
            } else {
                -p.discharge_limit_w.max(0)
            }
        }
        "selfuse" => {
            // Cover only the house's own demand. grid.net_w already includes
            // the battery's current power, so subtracting battery.power_w
            // gives the house load independent of what the battery is doing —
            // otherwise the setpoint feeds back on itself and oscillates
            // (swinging between −limit and 0, or sitting near half).
            //   house = grid.net_w − battery.power_w   (+ = import)
            // To reach 0 W at the grid the battery must supply `house`:
            //   battery_power = −house = battery.power_w − grid.net_w
            let house = st.grid.net_w - st.battery.power_w;
            let want = -house.round() as i32;
            let (lo, hi) = (-p.discharge_limit_w.max(0), p.charge_limit_w.max(0));
            let plain = want.clamp(lo, hi);
            let offset = if now > 0 { slot_balance_w(&p.slot_balance, &st.meter, now) } else { 0 };
            let w = (plain + offset).clamp(lo, hi);
            balance = Balance { aim: true, offset_w: w - plain };
            w
        }
        "idle" => 0,
        _ => 0, // auto handled by caller
    };

    let before_clamps = w;
    // Reserve clamp applies to any discharge.
    if w < 0 && soc <= discharge_floor(p) {
        w = 0;
    }
    // The high-SOC clamp applies to any charging action.
    if w > 0 && soc >= p.override_high as f64 {
        w = 0;
    }
    // Basic anti-reflux: exporting more than grid_limit while discharging
    // -> reduce discharge by the excess.
    if w < 0 && p.grid_limit_w > 0 {
        let export = st.grid.export_w;
        if export > p.grid_limit_w as f64 {
            let excess = (export - p.grid_limit_w as f64) as i32;
            w = (w + excess).min(0);
        }
    }
    if w != before_clamps {
        balance = Balance::default();
    }
    (w, format!("mode={action};{slot_note} soc={soc:.1}%"), balance)
}

fn local_hour_min() -> (u32, u32) {
    unsafe {
        let t = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        (tm.tm_hour as u32, tm.tm_min as u32)
    }
}

/// Local hour (0..23) of a UNIX timestamp, for hourly grid tariffs.
pub(crate) fn local_hour(ts: i64) -> usize {
    unsafe {
        let t = ts as libc::time_t;
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&t, &mut tm);
        tm.tm_hour.clamp(0, 23) as usize
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::PolicyConfig;
    use crate::telemetry::State;

    fn cfg_with(mode: &str) -> PolicyConfig {
        PolicyConfig {
            mode: mode.into(),
            charge_limit_w: 2000,
            discharge_limit_w: 1500,
            reserve_percent: 20.0,
            ..Default::default()
        }
    }

    fn state_with_soc(soc: f64) -> State {
        let mut s = State::default();
        s.battery.soc_percent = soc;
        s
    }

    #[test]
    fn planner_history_and_state_dir_come_from_the_history_dir() {
        let dir = std::env::temp_dir().join(format!("lce-planner-ctx-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let now = crate::telemetry::now_unix() as i64;
        let t = now - now.rem_euclid(300);
        std::fs::write(
            dir.join("history.jsonl"),
            format!(
                "{{\"t\":{},\"soc\":55.0,\"bat\":-300.0,\"grid\":100.0,\"pv\":0.0,\"load\":400.0,\"price\":0.2}}\n",
                t
            ),
        )
        .unwrap();
        let h = planner_history(&dir);
        assert_eq!(h.len(), 1);
        assert_eq!(h[0].load, 400.0);
        let sd = planner_state_dir(&dir, "http://127.0.0.1:8099").unwrap();
        assert!(sd.ends_with("http___127_0_0_1_8099"), "{sd}");
        assert!(std::path::Path::new(&sd).is_dir());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn site_is_only_offered_with_pv_configured() {
        let mut s = crate::config::SolarConfig { enabled: false, ..Default::default() };
        assert!(site_of(&s).is_none());
        s.enabled = true;
        let site = site_of(&s).unwrap();
        assert_eq!(site.latitude, s.latitude);
        assert_eq!(site.pv_strings.len(), s.strings.iter().filter(|x| x.kwp() > 0.0).count());
    }

    #[test]
    fn plain_summary_translates_the_reason() {
        use crate::optimizer::Intent;
        let mut c = cfg_with("optimize");
        let s = state_with_battery(50.0);
        // optimize intents
        let sum = plain_summary(&c, &s, 2000, "optimize: soc=50% ...", Some((Intent::Charge, 0.05)));
        assert!(sum.contains("charging") && sum.contains("cheap") && sum.contains("0.05"), "{sum}");
        let sum = plain_summary(&c, &s, -1500, "optimize: ...", Some((Intent::Discharge, 0.42)));
        assert!(sum.contains("expensive") && sum.contains("0.42"), "{sum}");
        let sum = plain_summary(&c, &s, 200, "optimize: ...", Some((Intent::Hold, 0.10)));
        assert!(sum.contains("standby drain"), "{sum}");
        // discharge planned but clamped at the floor
        let sum = plain_summary(&c, &s, 0, "optimize: ...", Some((Intent::Discharge, 0.42)));
        assert!(sum.contains("paused"), "{sum}");
        // schedule override beats the mode
        let sum = plain_summary(&c, &s, 2000, "schedule override: charge to 80% (soc 50%)", None);
        assert!(sum.contains("schedule") && sum.contains("80%"), "{sum}");
        let sum = plain_summary(&c, &s, 0, "schedule override: idle", None);
        assert!(sum.contains("idle"), "{sum}");
        // absolute-min defence and watchdog
        let sum = plain_summary(&c, &s, 200, "absolute-min defence: soc=19.0% <= 20%, hold +200W (was: idle)", None);
        assert!(sum.contains("protected minimum"), "{sum}");
        let sum = plain_summary(&c, &s, 0, "watchdog: stale telemetry", None);
        assert!(sum.contains("Safety stop"), "{sum}");
        // plain modes
        c.mode = "auto".into();
        assert!(plain_summary(&c, &s, 0, "mode=auto; soc=50.0%", None).contains("not steering"));
        c.mode = "idle".into();
        assert!(plain_summary(&c, &s, 0, "mode=idle; soc=50.0%", None).contains("neither charging nor discharging"));
        c.mode = "charge".into();
        assert!(plain_summary(&c, &s, 2000, "mode=charge; soc=50.0%", None).contains("72%"));
    }

    #[test]
    fn modes() {
        assert_eq!(compute_setpoint(&cfg_with("idle"), &state_with_soc(50.0)).0, 0);
        assert_eq!(compute_setpoint(&cfg_with("charge"), &state_with_soc(50.0)).0, 2000);
        assert_eq!(compute_setpoint(&cfg_with("discharge"), &state_with_soc(50.0)).0, -1500);
    }

    #[test]
    fn reserve_and_high_clamps() {
        assert_eq!(compute_setpoint(&cfg_with("discharge"), &state_with_soc(15.0)).0, 0);
        assert_eq!(compute_setpoint(&cfg_with("charge"), &state_with_soc(80.0)).0, 0); // high=72
    }

    #[test]
    fn override_slots() {
        let mut c = cfg_with("auto");
        c.override_slots = vec![0x80; 96];
        // force slot 0 by testing the slot logic via a full-day table:
        c.override_slots[0] = 60; // charge when soc < 60
        // slot index depends on local time; test all slots instead:
        c.override_slots = vec![60; 96];
        assert_eq!(compute_setpoint(&c, &state_with_soc(50.0)).0, 2000);
        assert_eq!(compute_setpoint(&c, &state_with_soc(70.0)).0, 0);
        c.override_slots = vec![(256u16 - 30) as u8; 96]; // discharge when soc > 30
        assert_eq!(compute_setpoint(&c, &state_with_soc(50.0)).0, -1500);
        assert_eq!(compute_setpoint(&c, &state_with_soc(25.0)).0, 0);
        c.override_slots = vec![0x00; 96]; // idle
        assert_eq!(compute_setpoint(&c, &state_with_soc(50.0)).0, 0);
    }

    #[test]
    fn anti_reflux() {
        let mut c = cfg_with("discharge");
        c.grid_limit_w = 500;
        let mut s = state_with_soc(50.0);
        s.grid.export_w = 1200.0;
        // excess 700 reduces discharge 1500 -> 800
        assert_eq!(compute_setpoint(&c, &s).0, -800);
        s.grid.export_w = 200.0;
        assert_eq!(compute_setpoint(&c, &s).0, -1500);
    }

    fn balance_cfg() -> crate::config::SlotBalanceConfig {
        crate::config::SlotBalanceConfig {
            enabled: true,
            ..Default::default()
        }
    }

    /// Meter state `elapsed` seconds into a slot with `net_wh` so far.
    fn meter_in_slot(elapsed: u64, net_wh: f64) -> (crate::telemetry::MeterState, u64) {
        // A quarter-hour boundary (divisible by 900).
        let start = 1_800_000_000u64;
        let now = start + elapsed;
        let m = crate::telemetry::MeterState {
            available: true,
            updated_at: now,
            slot_start: start as i64,
            slot_net_wh: net_wh,
            ..Default::default()
        };
        (m, now)
    }

    #[test]
    fn slot_balance_spreads_the_net_over_the_time_left() {
        let c = balance_cfg();
        // 50 Wh bought, 7.5 min left: 400 W more discharge.
        let (m, now) = meter_in_slot(450, 50.0);
        assert_eq!(slot_balance_w(&c, &m, now), -400);
        // 20 Wh sold, 10 min left: 120 W less discharge.
        let (m, now) = meter_in_slot(300, -20.0);
        assert_eq!(slot_balance_w(&c, &m, now), 120);
        // Capped.
        let (m, now) = meter_in_slot(840, 50.0);
        assert_eq!(slot_balance_w(&c, &m, now), -1000);
        let (m, now) = meter_in_slot(840, -50.0);
        assert_eq!(slot_balance_w(&c, &m, now), 1000);
    }

    #[test]
    fn slot_balance_keeps_to_its_window_and_needs_fresh_data() {
        let c = balance_cfg();
        // Before 5 min into the slot, and in the last 30 s: nothing.
        let (m, now) = meter_in_slot(299, 50.0);
        assert_eq!(slot_balance_w(&c, &m, now), 0);
        let (m, now) = meter_in_slot(870, 50.0);
        assert_eq!(slot_balance_w(&c, &m, now), 0);
        let (m, now) = meter_in_slot(869, 50.0);
        assert_ne!(slot_balance_w(&c, &m, now), 0);
        // Off, stale meter, or a table still on the previous slot.
        let (m, now) = meter_in_slot(450, 50.0);
        assert_eq!(slot_balance_w(&crate::config::SlotBalanceConfig::default(), &m, now), 0);
        let mut stale = m.clone();
        stale.updated_at = now - 31;
        assert_eq!(slot_balance_w(&c, &stale, now), 0);
        let mut old = m.clone();
        old.slot_start -= 900;
        assert_eq!(slot_balance_w(&c, &old, now), 0);
        let mut gone = m.clone();
        gone.available = false;
        assert_eq!(slot_balance_w(&c, &gone, now), 0);
    }

    #[test]
    fn zero_aim_only_where_the_slot_follows_the_house() {
        use crate::optimizer::Intent;
        let mut c = cfg_with("optimize");
        c.discharge_limit_w = 3000;
        c.charge_limit_w = 2000;
        let s = state_with_battery(50.0);
        assert_eq!(zero_aim_range(Intent::Discharge, -1200, &c, &s), Some((-3000, 0)));
        assert_eq!(zero_aim_range(Intent::SelfUse, 0, &c, &s), Some((0, 2000)));
        assert_eq!(zero_aim_range(Intent::Charge, 2000, &c, &s), None);
        assert_eq!(zero_aim_range(Intent::Idle, 0, &c, &s), None);
        // Selling keeps the planned power; at the floor nothing discharges.
        let mut sell = c.clone();
        sell.optimizer.sell_from_battery = true;
        assert_eq!(zero_aim_range(Intent::Discharge, -1200, &sell, &s), None);
        let low = state_with_battery(discharge_floor(&c));
        assert_eq!(zero_aim_range(Intent::Discharge, -1200, &c, &low), None);
        let mut routing = c.clone();
        routing.optimizer.pv_routing = true;
        assert_eq!(zero_aim_range(Intent::SelfUse, 0, &routing, &s), None);
    }

    #[test]
    fn cover_the_house_mode_gets_the_slot_offset() {
        let mut c = cfg_with("selfuse");
        c.discharge_limit_w = 3000;
        c.charge_limit_w = 2000;
        c.slot_balance = balance_cfg();
        let mut s = state_with_battery(50.0);
        let (m, now) = meter_in_slot(450, 50.0);
        s.meter = m;
        s.grid.net_w = 800.0; // house 800 W, battery idle
        let (w, _, b) = compute_setpoint_balanced(&c, &s, now);
        assert_eq!(w, -1200);
        assert_eq!(b, Balance { aim: true, offset_w: -400 });
        // The discharge limit still holds.
        s.grid.net_w = 2900.0;
        let (w, _, b) = compute_setpoint_balanced(&c, &s, now);
        assert_eq!(w, -3000);
        assert_eq!(b.offset_w, -100);
        // Without a time the plain setpoint comes back.
        assert_eq!(compute_setpoint(&c, &s).0, -2900);
    }

    fn state_with_battery(soc: f64) -> State {
        let mut s = state_with_soc(soc);
        s.battery.modules = 3;
        s.battery.capacity_wh = 15000.0;
        s
    }

    #[test]
    fn absolute_min_defends_with_hold() {
        let c = cfg_with("idle"); // absolute_min defaults to 10
        // Below the floor an idle setpoint becomes a hold at the measured bleed.
        let (w, r) = defend_absolute_min(&c, &state_with_battery(8.0), 170.0, 0, "idle".into());
        assert_eq!(w, 170);
        assert!(r.contains("absolute-min defence"), "{r}");
        // A discharge setpoint is raised too (clamp zeroes it, defence holds).
        let (w, _) = defend_absolute_min(&c, &state_with_battery(8.0), 170.0, -1500, "discharge".into());
        assert_eq!(w, 170);
        // Between absolute min (10) and the reserve (15) only the reserve
        // applies: no defence hold.
        assert_eq!(defend_absolute_min(&c, &state_with_battery(12.0), 170.0, 0, "idle".into()).0, 0);
        // Bleed not yet measured: conservative fallback.
        assert_eq!(defend_absolute_min(&c, &state_with_battery(8.0), 0.0, 0, "idle".into()).0, 200);
        // Config override beats the EMA.
        let mut c2 = cfg_with("idle");
        c2.optimizer.self_consumption_w = 250.0;
        assert_eq!(defend_absolute_min(&c2, &state_with_battery(8.0), 170.0, 0, "idle".into()).0, 250);
    }

    /// absolute_min 10, margin 1, charge cap 2000, 15 kWh.
    fn recharge_cfg() -> PolicyConfig {
        PolicyConfig { emergency_charge_enabled: true, ..cfg_with("idle") }
    }

    #[test]
    fn emergency_recharge_starts_at_the_floor_and_runs_to_the_target() {
        let c = recharge_cfg();
        assert!(!recharge_wanted(false, &c, &state_with_battery(10.5)));
        assert!(recharge_wanted(false, &c, &state_with_battery(10.0)));
        assert!(recharge_wanted(true, &c, &state_with_battery(10.5)));
        assert!(!recharge_wanted(true, &c, &state_with_battery(11.0)));
    }

    #[test]
    fn emergency_recharge_is_opt_in_and_needs_battery_data() {
        let off = cfg_with("idle");
        assert!(!recharge_wanted(true, &off, &state_with_battery(6.0)));
        assert!(!recharge_wanted(false, &recharge_cfg(), &state_with_soc(0.0)));
        let no_floor = PolicyConfig { absolute_min_percent: 0.0, ..recharge_cfg() };
        assert!(!recharge_wanted(false, &no_floor, &state_with_battery(0.0)));
    }

    #[test]
    fn emergency_recharge_raises_small_setpoints_and_keeps_larger_ones() {
        let c = recharge_cfg();
        let low = state_with_battery(6.0);
        for wanted in [-1500, 0, 900] {
            let (w, r) = emergency_recharge(&c, &low, 170.0, wanted, "plan".into());
            assert_eq!(w, c.charge_limit_w);
            assert!(r.starts_with("absolute-min emergency recharge"), "{r}");
        }
        let (w, r) = emergency_recharge(&c, &low, 170.0, 3500, "charge".into());
        assert_eq!((w, r.as_str()), (3500, "charge"));
    }

    #[test]
    fn emergency_recharge_step_always_exceeds_the_bleed() {
        // 0.1 % of 15 kWh = 15 Wh = 60 W over a slot, plus the 170 W bleed.
        let (w, _) = emergency_recharge(&recharge_cfg(), &state_with_battery(10.9), 170.0, 0, "idle".into());
        assert!((230..=231).contains(&w), "w={w}");
    }

    #[test]
    fn absolute_min_leaves_charge_and_above_floor_alone() {
        let c = cfg_with("idle");
        // Charging setpoints pass through untouched.
        let (w, r) = defend_absolute_min(&c, &state_with_battery(8.0), 170.0, 3000, "charge".into());
        assert_eq!((w, r.as_str()), (3000, "charge"));
        // Above the floor nothing changes.
        let (w, r) = defend_absolute_min(&c, &state_with_battery(50.0), 170.0, 0, "idle".into());
        assert_eq!((w, r.as_str()), (0, "idle"));
        // No battery data: never invent a hold.
        let (w, _) = defend_absolute_min(&c, &state_with_soc(0.0), 170.0, 0, "idle".into());
        assert_eq!(w, 0);
        // Floor 0 disables the defence.
        let mut c3 = cfg_with("idle");
        c3.absolute_min_percent = 0.0;
        assert_eq!(defend_absolute_min(&c3, &state_with_battery(0.0), 170.0, 0, "idle".into()).0, 0);
    }

    #[test]
    fn discharge_floor_is_the_higher_of_reserve_and_absolute_min() {
        let mut c = cfg_with("discharge");
        c.reserve_percent = 5.0; // absolute_min stays 10 -> floor 10
        assert_eq!(compute_setpoint(&c, &state_with_soc(8.0)).0, 0);
        assert_eq!(compute_setpoint(&c, &state_with_soc(15.0)).0, -1500);
        c.reserve_percent = 20.0; // reserve above absolute_min still wins
        assert_eq!(compute_setpoint(&c, &state_with_soc(15.0)).0, 0);
    }

    #[test]
    fn schedule_slot_lookup() {
        let p = |slots: Vec<u8>| {
            let mut c = cfg_with("optimize");
            c.override_slots = slots;
            c
        };
        assert_eq!(schedule_slot(&p(vec![]), 1_000_000), None);
        assert_eq!(schedule_slot(&p(vec![0x80; 96]), 1_000_000), None);
        // All-idle table matches at any time of day.
        assert_eq!(schedule_slot(&p(vec![0x00; 96]), 1_000_000), Some(0x00));
        assert_eq!(schedule_slot(&p(vec![60u8; 96]), 1_000_000), Some(60));
    }

    #[test]
    fn one_shot_override_expires() {
        let mut c = cfg_with("optimize");
        c.override_slots = vec![60u8; 96];
        c.override_until = 2_000_000;
        // Before the deadline the table applies ...
        assert_eq!(schedule_slot(&c, 1_999_999), Some(60));
        // ... at and after it the table is inert ...
        assert_eq!(schedule_slot(&c, 2_000_000), None);
        assert_eq!(schedule_slot(&c, 3_000_000), None);
        // ... unless it is marked repeating, which ignores the deadline.
        c.override_repeat = true;
        assert_eq!(schedule_slot(&c, 3_000_000), Some(60));
    }

    #[test]
    fn full_charge_window_cycle() {
        let day = 86_400i64;
        // Disabled: never active, never stamps.
        assert_eq!(full_charge_window(0, 0, 1_000_000, 50.0), (false, false));
        // First ever tick: stamp "now" so counting starts, no balancing yet.
        assert_eq!(full_charge_window(14, 0, 1_000_000, 50.0), (false, true));
        let last = 1_000_000;
        // Before the interval is over: idle.
        assert_eq!(full_charge_window(14, last, last + 13 * day, 50.0), (false, false));
        // Window open: active, no stamp.
        assert_eq!(full_charge_window(14, last, last + 14 * day, 96.0), (true, false));
        assert_eq!(full_charge_window(14, last, last + 14 * day + day - 1, 96.0), (true, false));
        // Target reached inside the window: close and stamp.
        assert_eq!(full_charge_window(14, last, last + 14 * day + 3600, 99.0), (false, true));
        // 24 h over without reaching the target: close and stamp anyway.
        assert_eq!(full_charge_window(14, last, last + 15 * day, 97.5), (false, true));
        // After the stamp the cycle restarts from the new last.
        assert_eq!(full_charge_window(14, last + 15 * day, last + 15 * day + day, 96.0), (false, false));
    }

    #[test]
    fn selfuse_slot_covers_the_house() {
        let mut c = cfg_with("auto");
        c.override_slots = vec![101u8; 96];
        let mut s = state_with_soc(50.0);
        // Importing: discharge what the house draws.
        s.grid.net_w = 800.0;
        assert_eq!(compute_setpoint(&c, &s).0, -800);
        // Exporting (PV surplus): store it.
        s.grid.net_w = -600.0;
        assert_eq!(compute_setpoint(&c, &s).0, 600);
        // Clamped by the discharge limit ...
        s.grid.net_w = 5000.0;
        assert_eq!(compute_setpoint(&c, &s).0, -1500);
        // ... by the reserve ...
        let mut low = state_with_soc(15.0);
        low.grid.net_w = 800.0;
        assert_eq!(compute_setpoint(&c, &low).0, 0);
        // ... and by the high-SOC clamp (default override_high = 72).
        let mut full = state_with_soc(80.0);
        full.grid.net_w = -600.0;
        assert_eq!(compute_setpoint(&c, &full).0, 0);
        // 102 stays invalid per spec: the mode (auto) is kept, w = 0 here.
        c.override_slots = vec![102u8; 96];
        let mut s2 = state_with_soc(50.0);
        s2.grid.net_w = 800.0;
        assert_eq!(compute_setpoint(&c, &s2).0, 0);
    }

    #[test]
    fn follow_house_discharge_covers_the_house_only() {
        use crate::optimizer::Intent;
        let c = cfg_with("optimize"); // selling off by default
        let mut s = state_with_soc(60.0);
        // Planned -1200 W, the house draws 400 W (battery idle): cover 400.
        s.grid.net_w = 400.0;
        assert_eq!(follow_house(Intent::Discharge, -1200, &c, &s), -400);
        // Already discharging 400 W, grid at 0: stays at -400 (no feedback).
        s.grid.net_w = 0.0;
        s.battery.power_w = -400.0;
        assert_eq!(follow_house(Intent::Discharge, -1200, &c, &s), -400);
        // The house draws more than planned: covered, up to the limit (1500).
        s.grid.net_w = 1400.0;
        s.battery.power_w = 0.0;
        assert_eq!(follow_house(Intent::Discharge, -1200, &c, &s), -1400);
        s.grid.net_w = 2500.0;
        assert_eq!(follow_house(Intent::Discharge, -1200, &c, &s), -1500);
        // PV covers the house: nothing to discharge.
        s.grid.net_w = -300.0;
        assert_eq!(follow_house(Intent::Discharge, -1200, &c, &s), 0);
        // Selling on: the planned setpoint stands.
        let mut sell = cfg_with("optimize");
        sell.optimizer.sell_from_battery = true;
        s.grid.net_w = 400.0;
        assert_eq!(follow_house(Intent::Discharge, -1200, &sell, &s), -1200);
    }

    #[test]
    fn pv_wake_probes_hourly_in_daylight_and_stays_on_pv() {
        let cfg = crate::config::SleepConfig::default(); // probe, 300 W, 120 s
        let mut wk = PvWake::default();
        let t = 1_780_000_000 - 1_780_000_000 % 3600; // top of an hour
        // Night, or no planned sleep: never.
        assert!(wk.decide(&cfg, true, false, t, 0.0).is_none());
        assert!(wk.decide(&cfg, false, true, t, 0.0).is_none());
        // Daylight sleep: the hour's probe wakes for probe_secs, then sleeps.
        assert!(wk.decide(&cfg, true, true, t, 0.0).unwrap().contains("probe"));
        assert!(wk.decide(&cfg, true, true, t + 60, 100.0).is_some());
        assert!(wk.decide(&cfg, true, true, t + 125, 0.0).is_none());
        assert!(wk.decide(&cfg, true, true, t + 1800, 0.0).is_none());
        // Next hour: PV found during the probe keeps it awake past the probe.
        let t2 = t + 3600;
        assert!(wk.decide(&cfg, true, true, t2, 0.0).is_some());
        assert!(wk.decide(&cfg, true, true, t2 + 30, 800.0).unwrap().contains("PV 800 W"));
        assert!(wk.decide(&cfg, true, true, t2 + 900, 200.0).is_some());
        // Below half the threshold: back to sleep until the next hour.
        assert!(wk.decide(&cfg, true, true, t2 + 1200, 100.0).is_none());
        assert!(wk.decide(&cfg, true, true, t2 + 1300, 0.0).is_none());
    }

    #[test]
    fn pv_wake_modes_awake_and_sleep() {
        let mut cfg = crate::config::SleepConfig::default();
        let mut wk = PvWake::default();
        let t = 1_780_000_000;
        cfg.daylight = "awake".into();
        assert!(wk.decide(&cfg, true, true, t + 1800, 0.0).is_some());
        assert!(wk.decide(&cfg, true, false, t + 1800, 0.0).is_none());
        cfg.daylight = "sleep".into();
        assert!(wk.decide(&cfg, true, true, t, 5000.0).is_none());
    }

    #[test]
    fn wake_setpoint_stores_the_measured_surplus_only() {
        let c = cfg_with("optimize"); // charge limit 2000
        let mut s = state_with_soc(60.0);
        s.grid.net_w = -900.0;
        assert_eq!(wake_setpoint(&c, &s), 900);
        s.grid.net_w = 400.0;
        assert_eq!(wake_setpoint(&c, &s), 0);
        s.grid.net_w = -5000.0;
        assert_eq!(wake_setpoint(&c, &s), 2000);
        let mut full = state_with_soc(c.optimizer.max_soc_percent);
        full.grid.net_w = -900.0;
        assert_eq!(wake_setpoint(&c, &full), 0);
    }

    #[test]
    fn follow_house_selfuse_stores_the_measured_surplus() {
        use crate::optimizer::Intent;
        let c = cfg_with("optimize"); // charge limit 2000
        let mut s = state_with_soc(60.0);
        // Exporting 900 W with the battery idle: store it, even at 0 W planned.
        s.grid.net_w = -900.0;
        assert_eq!(follow_house(Intent::SelfUse, 0, &c, &s), 900);
        // Already storing 900 W, grid at 0: stays (no feedback).
        s.grid.net_w = 0.0;
        s.battery.power_w = 900.0;
        assert_eq!(follow_house(Intent::SelfUse, 0, &c, &s), 900);
        // Less sun than planned: store what there is, never import the rest.
        assert_eq!(follow_house(Intent::SelfUse, 1500, &c, &s), 900);
        // More sun than the charge limit: capped.
        s.grid.net_w = -3000.0;
        s.battery.power_w = 0.0;
        assert_eq!(follow_house(Intent::SelfUse, 0, &c, &s), 2000);
        // Importing: SelfUse never discharges.
        s.grid.net_w = 700.0;
        assert_eq!(follow_house(Intent::SelfUse, 0, &c, &s), 0);
        // At the SOC cap: nothing.
        let mut full = state_with_soc(c.optimizer.max_soc_percent);
        full.grid.net_w = -900.0;
        assert_eq!(follow_house(Intent::SelfUse, 0, &c, &full), 0);
        assert_eq!(follow_house(Intent::SelfUse, 800, &c, &full), 0);
        // Other intents are untouched.
        assert_eq!(follow_house(Intent::Charge, 2000, &c, &s), 2000);
        assert_eq!(follow_house(Intent::Idle, 0, &c, &s), 0);
    }

    #[test]
    fn follow_house_pv_routing_exports_where_the_plan_stores_nothing() {
        use crate::optimizer::Intent;
        let mut c = cfg_with("optimize");
        c.optimizer.pv_routing = true;
        let mut s = state_with_soc(60.0);
        s.grid.net_w = -900.0;
        // Planned 0 W: the plan keeps the room for later PV; export now.
        assert_eq!(follow_house(Intent::SelfUse, 0, &c, &s), 0);
        // Planned to store: follow the measured surplus as before.
        assert_eq!(follow_house(Intent::SelfUse, 500, &c, &s), 900);
        // Discharge still covers the house.
        s.grid.net_w = 400.0;
        assert_eq!(follow_house(Intent::Discharge, -1200, &c, &s), -400);
    }

    #[test]
    fn selfuse_uses_house_load_not_raw_grid() {
        // The setpoint must target the house demand, excluding the battery's
        // own contribution — otherwise it oscillates. House = grid − battery.
        // Here the battery is already discharging 800 W and the house draws
        // 1000 W, so the grid reads 200 W import: the target is still −1000
        // (the house), not −200 (which would starve the house), and it is
        // stable if fed back (grid → 0 with battery at −1000).
        let mut c = cfg_with("auto");
        c.override_slots = vec![101u8; 96];
        let mut s = state_with_soc(60.0);
        s.grid.net_w = 200.0;
        s.battery.power_w = -800.0;
        assert_eq!(compute_setpoint(&c, &s).0, -1000);
        // Feeding the result back (battery −1000, house 1000) yields grid 0,
        // and the target stays −1000 — no oscillation.
        s.grid.net_w = 0.0;
        s.battery.power_w = -1000.0;
        assert_eq!(compute_setpoint(&c, &s).0, -1000);
    }

    #[test]
    fn override_default_cover_house_in_auto() {
        // Empty table + auto + override_default=101 → cover the house, not idle.
        let mut c = cfg_with("auto");
        c.override_default = 101;
        let mut s = state_with_soc(60.0);
        s.grid.net_w = 700.0;
        assert_eq!(compute_setpoint(&c, &s).0, -700);
        // 0x80 slot in auto also falls back to the default.
        c.override_slots = vec![0x80u8; 96];
        assert_eq!(compute_setpoint(&c, &s).0, -700);
        // Default 0x80 keeps the old hands-off (idle) behaviour: w = 0.
        c.override_default = 0x80;
        c.override_slots.clear();
        assert_eq!(compute_setpoint(&c, &s).0, 0);
    }

    #[test]
    fn override_setpoint_semantics() {
        let c = cfg_with("optimize"); // charge 2000, discharge 1500, reserve 20
        let s = |soc| state_with_soc(soc);
        // idle
        assert_eq!(override_setpoint(&c, &s(50.0), 0x00).unwrap().0, 0);
        // charge to 80%
        assert_eq!(override_setpoint(&c, &s(50.0), 80).unwrap().0, 2000);
        assert_eq!(override_setpoint(&c, &s(85.0), 80).unwrap().0, 0);
        // discharge to 30% (256-30 = 226)
        assert_eq!(override_setpoint(&c, &s(50.0), 226).unwrap().0, -1500);
        assert_eq!(override_setpoint(&c, &s(25.0), 226).unwrap().0, 0);
        // ... and never through the reserve/absolute-min floor
        assert_eq!(override_setpoint(&c, &s(19.0), 226).unwrap().0, 0);
        // invalid range keeps the caller's action
        assert!(override_setpoint(&c, &s(50.0), 110).is_none());
    }
}

#[cfg(test)]
mod opt_tests {
    use super::*;
    use crate::config::PolicyConfig;
    use crate::telemetry::{PriceSlot, State};

    fn st_with(soc: f64) -> State {
        let mut s = State::default();
        s.battery.soc_percent = soc;
        s.battery.capacity_wh = 15000.0;
        s.load.net_w = 500.0;
        let now = crate::telemetry::now_unix() as i64;
        // 96 slots: cheap first 8h, expensive next 8h.
        s.prices.next_slots = (0..96)
            .map(|i| PriceSlot {
                start: (now + i * 900) as u64,
                local_hhmm: String::new(),
                eur_kwh: if i < 32 { 0.10 } else if i < 64 { 0.35 } else { 0.12 },
                estimated: false,
            })
            .collect();
        s
    }

    fn cfg_opt() -> PolicyConfig {
        PolicyConfig {
            enabled: true,
            mode: "optimize".into(),
            reserve_percent: 20.0,
            charge_limit_w: 3000,
            discharge_limit_w: 3000,
            ..Default::default()
        }
    }

    #[test]
    fn changing_the_planner_or_its_settings_replans_at_once() {
        let (st, mut c) = (st_with(50.0), cfg_opt());
        let before = PlanKey::new(&c, &st, 1000);
        assert!(PlanKey::new(&c, &st, 1000) == before);
        c.optimizer.planner = "simple".into();
        let simple = PlanKey::new(&c, &st, 1000);
        assert!(simple != before);
        c.optimizer.min_spread_eur_kwh += 0.01;
        assert!(PlanKey::new(&c, &st, 1000) != simple);
    }

    #[test]
    fn tomorrows_prices_replan_at_once() {
        // The day-ahead prices appear around 13:00; a new price fetch must
        // change the key so the plan is rebuilt with them, not at the next slot.
        let (mut st, c) = (st_with(50.0), cfg_opt());
        let before = PlanKey::new(&c, &st, 1000);
        st.prices.updated_at += 1;
        assert!(PlanKey::new(&c, &st, 1000) != before);
    }

    #[test]
    fn a_plan_counts_on_no_more_than_the_fuses_leave() {
        let ctx = PlannerContext::default();
        let mut c = cfg_opt();
        c.fuse_guard.enabled = true;
        let charging = |st: &State| -> (usize, f64) {
            let plan = preview_plan_with_inputs(&c, st, "dp", None, None, &ctx).expect("plan");
            let slots: Vec<f64> =
                plan.slots.iter().map(|s| f64::from(s.power_w as i32)).filter(|w| *w > 0.0).collect();
            (slots.len(), slots.iter().copied().fold(0.0, f64::max))
        };
        let mut st = st_with(20.0);
        let (free_slots, free_max) = charging(&st);
        assert!(free_max > 2000.0, "{free_max}");
        st.policy.fuse.planning_charge_w = Some(1500);
        let (slots, max) = charging(&st);
        assert!(max <= 1500.0, "{max}");
        assert!(slots > free_slots, "slower charging needs more quarter-hours: {slots} vs {free_slots}");
    }

    #[test]
    fn a_planner_gets_its_stored_settings_checked() {
        let s = st_with(50.0);
        let ctx = PlannerContext::default();
        let mut c = cfg_opt();
        let plan = preview_plan_with_inputs(&c, &s, "test-settings", None, None, &ctx).expect("plan");
        assert_eq!(plan.reason, "terminal_value=Some(Number(1.0))", "default when nothing is stored");
        let stored: lce_planner_api::Settings = serde_json::from_str(r#"{"terminal_value": 5}"#).unwrap();
        c.optimizer.planner_settings.insert("test-settings".into(), stored);
        let plan = preview_plan_with_inputs(&c, &s, "test-settings", None, None, &ctx).expect("plan");
        assert_eq!(plan.reason, "terminal_value=Some(Number(2.0))", "clamped to the declared max");
    }

    #[test]
    fn sidecar_receives_history_estimates_raw_pv_site_and_state_dir() {
        use std::io::{BufRead, Read, Write};
        let dir = std::env::temp_dir().join(format!("lce-sidecar-input-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let now = crate::telemetry::now_unix() as i64;
        let t = now - now.rem_euclid(300);
        std::fs::write(
            dir.join("history.jsonl"),
            format!("{{\"t\":{t},\"soc\":55.0,\"bat\":-300.0,\"grid\":100.0,\"pv\":0.0,\"load\":400.0,\"price\":0.2}}
"),
        )
        .unwrap();
        let mut s = st_with(50.0);
        for p in s.prices.next_slots.iter_mut().skip(48) {
            p.estimated = true;
        }
        let est = s.prices.next_slots[48].start as i64;
        let pv_t = s.prices.next_slots[0].start;
        s.solar.next_hours =
            vec![crate::telemetry::SolarSlot { start: pv_t, local_hhmm: String::new(), power_w: 2000.0 }];
        let site = lce_planner_api::Site {
            latitude: 55.3,
            longitude: 10.3,
            pv_strings: vec![lce_planner_api::PvString { kwp: 8.75, tilt_deg: 27.0, azimuth_deg: 173.0 }],
        };

        // A stub sidecar: capture the request body, answer 500 so the host
        // falls back to greedy.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/plan", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (c, _) = listener.accept().unwrap();
            let _ = c.set_read_timeout(Some(std::time::Duration::from_secs(20)));
            let mut r = std::io::BufReader::new(c);
            let mut len = 0usize;
            loop {
                let mut line = String::new();
                r.read_line(&mut line).unwrap();
                if line.trim().is_empty() {
                    break;
                }
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap();
                }
            }
            let mut body = vec![0u8; len];
            r.read_exact(&mut body).unwrap();
            let _ = r.get_mut().write_all(b"HTTP/1.1 500 stub
Content-Length: 0
Connection: close

");
            String::from_utf8(body).unwrap()
        });
        let ctx = PlannerContext { history_dir: Some(dir.clone()), site: Some(site.clone()) };
        let plan = preview_plan_with_inputs(&cfg_opt(), &s, &url, None, None, &ctx);
        assert!(plan.is_some(), "the greedy fallback still plans");
        let body = server.join().unwrap();
        let pin: lce_planner_api::PlannerInput = serde_json::from_str(&body).expect("PlannerInput json");
        assert_eq!(pin.history.len(), 1);
        assert_eq!(pin.history[0].load, 400.0);
        assert_eq!(pin.estimated_from, Some(est));
        assert_eq!(pin.pv_raw, vec![(pv_t as i64, 2000.0)]);
        assert_eq!(pin.site, Some(site));
        let sd = pin.state_dir.expect("state_dir");
        assert!(std::path::Path::new(&sd).is_dir() && sd.contains("planners"), "{sd}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn optimizer_emits_nonzero_setpoint_when_price_spread() {
        // At 50% with cheap/expensive slots we expect a plan; the current
        // slot may be charge/discharge/idle depending on time, but the plan
        // must contain both a charge and a discharge and a nonzero magnitude.
        let c = cfg_opt();
        let s = st_with(50.0);
        let (w, reason, plan) = compute_optimized(&c, &s);
        assert!(!plan.slots.is_empty(), "plan empty: {reason}");
        let has_charge = plan.slots.iter().any(|x| x.intent == crate::optimizer::Intent::Charge);
        let has_discharge = plan.slots.iter().any(|x| x.intent == crate::optimizer::Intent::Discharge);
        assert!(has_charge && has_discharge, "charge={has_charge} discharge={has_discharge}");
        // reason mentions optimize
        assert!(reason.contains("optimize"));
        let _ = w;
    }

    #[test]
    fn optimizer_never_plans_through_the_reserve() {
        let c = cfg_opt();
        // Floor = max(reserve 20, absolute_min 10 − margin 0) = 20%. Start
        // midway between the floor and 100% so there is room to sell down to
        // it; discharges are power-clamped per slot and stop at the floor.
        let floor = 0.20;
        let s = st_with(floor * 100.0 + 45.0);
        let (_w, _r, plan) = compute_optimized(&c, &s);
        let mut wh = 15000.0 * s.battery.soc_percent / 100.0;
        for slot in &plan.slots {
            wh += slot.power_w * 0.25;
            assert!(wh >= 15000.0 * floor - 1.0, "floor crossed at {:?}", slot);
        }
    }

    /// Invariant under both planners: whenever the pack is below the
    /// optimizer cap and there are cheap non-solar slots inside the sale
    /// blocks' window, the plan must CHARGE — not just sleep. Sleep is for
    /// slots that need no energy flow; waking up to buy a cheap night block
    /// is the whole point of the cost optimizer.
    #[test]
    fn both_planners_charge_on_cheap_non_solar_slots() {
        let mut c = cfg_opt();
        c.sleep.enabled = true;    // default on: sleep is allowed in the test
        let mut s = st_with(40.0); // room below the 95% cap
        s.pv.power_w = 0.0;        // no solar in the forecast
        for planner in ["greedy", "dp"] {
            let plan = preview_plan_with_inputs(&c, &s, planner, None, None, &PlannerContext::default())
                .unwrap_or_else(|| panic!("{planner}: no plan"));
            let charge: f64 = plan
                .slots
                .iter()
                .filter(|x| matches!(x.intent, crate::optimizer::Intent::Charge | crate::optimizer::Intent::SelfUse))
                .map(|x| x.power_w.max(0.0) * 0.25)
                .sum();
            assert!(charge > 100.0, "{planner}: only {charge:.0} Wh planned to charge; slots={:?}", plan.slots.iter().map(|x| (x.price, x.intent)).take(40).collect::<Vec<_>>());
            // And charging is not swallowed by the sleep pass: the plan must
            // contain a charge slot, not only idle/hold/sleep (what a user
            // reads as "it never charges, it only sleeps").
            let kinds: Vec<&str> = plan.slots.iter().map(|x| match x.intent {
                crate::optimizer::Intent::Charge => "charge",
                crate::optimizer::Intent::SelfUse => "selfuse",
                crate::optimizer::Intent::Discharge => "discharge",
                crate::optimizer::Intent::Hold => "hold",
                crate::optimizer::Intent::Sleep => "sleep",
                crate::optimizer::Intent::Idle => "idle",
            }).collect();
            assert!(
                kinds.iter().any(|k| *k == "charge" || *k == "selfuse"),
                "{planner}: plan has no charge slot at all ({:?})",
                kinds.iter().take(96).collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn preview_returns_a_plan_for_greedy_and_dp() {
        // The Plan-page preview must produce a plan for both models without
        // applying anything (config is untouched).
        let c = cfg_opt();
        let s = st_with(50.0);
        let g = preview_plan_with_inputs(&c, &s, "greedy", None, None, &PlannerContext::default()).expect("greedy plan");
        let d = preview_plan_with_inputs(&c, &s, "dp", None, None, &PlannerContext::default()).expect("dp plan");
        assert!(!g.slots.is_empty() && !d.slots.is_empty());
        assert!(g.reason.contains("optimize"), "greedy reason: {}", g.reason);
        assert!(d.reason.starts_with("dp"), "dp reason: {}", d.reason);
    }

    #[test]
    fn preview_greedy_and_dp_differ_on_a_spread() {
        // The whole point of the Plan-page model switch: the two models must
        // produce different schedules on the same input. Use a day with two
        // peaks and a cheap night so the DP's global optimum differs from the
        // greedy bars.
        let now = crate::telemetry::now_unix() as i64;
        let mut s = State::default();
        s.battery.soc_percent = 60.0;
        s.battery.capacity_wh = 15000.0;
        s.load.net_w = 500.0;
        s.prices.next_slots = (0..192)
            .map(|i| {
                let p = match i {
                    0..=23 => 0.08,    // cheap night
                    24..=39 => 0.55,   // morning peak
                    40..=151 => 0.20,  // flat day
                    152..=167 => 0.70, // evening peak (best)
                    _ => 0.30,
                };
                PriceSlot { start: (now + i * 900) as u64, local_hhmm: String::new(), eur_kwh: p, estimated: false }
            })
            .collect();
        let c = cfg_opt();
        let g = preview_plan_with_inputs(&c, &s, "greedy", None, None, &PlannerContext::default()).expect("greedy");
        let d = preview_plan_with_inputs(&c, &s, "dp", None, None, &PlannerContext::default()).expect("dp");
        let sig = |p: &crate::optimizer::Plan| -> Vec<(i64, i32)> {
            p.slots.iter().map(|s| (s.start, s.power_w as i32)).collect()
        };
        assert_ne!(sig(&g), sig(&d), "greedy and dp produced identical plans");
    }

    #[test]
    fn load_margin_plans_for_more_house_load() {
        // With selling off a DP discharge is sized to the house, so a 50 %
        // load margin must show as 50 % larger discharges in the peak.
        let now = crate::telemetry::now_unix() as i64;
        let mut s = State::default();
        s.battery.soc_percent = 80.0;
        s.battery.capacity_wh = 15000.0;
        s.load.net_w = 500.0;
        s.prices.next_slots = (0..96)
            .map(|i| {
                let p = if (40..56).contains(&i) { 0.60 } else { 0.10 };
                PriceSlot { start: (now + i * 900) as u64, local_hhmm: String::new(), eur_kwh: p, estimated: false }
            })
            .collect();
        let max_dis = |margin: f64| -> f64 {
            let mut c = cfg_opt();
            c.optimizer.load_margin_percent = margin;
            let p = preview_plan_with_inputs(&c, &s, "dp", None, None, &PlannerContext::default()).expect("dp");
            p.slots.iter().map(|s| -s.power_w).fold(0.0, f64::max)
        };
        let (base, more) = (max_dis(0.0), max_dis(50.0));
        assert!(base > 400.0 && base < 600.0, "base discharge {base}");
        assert!(more > base * 1.35, "margin did not raise the discharge: {base} -> {more}");
    }
}
