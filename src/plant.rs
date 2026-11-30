//! A small simulated process: a tank fed through a control valve and emptied by a pump,
//! with a heater. Pure and seeded, so the same seed gives the same trajectory.
//!
//! Faults are chosen so that several of them end in the same visible symptom
//! (level high), which is what makes "what is the root cause?" a real question.

use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;

/// Simulation step, in seconds.
pub const DT: f64 = 0.1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    None,
    PumpTrip,
    OutletBlockage,
    InletValveStuck,
    LevelSensorFrozen,
    HeaterRunaway,
}

impl Fault {
    pub const ALL: [Fault; 6] = [
        Fault::None,
        Fault::PumpTrip,
        Fault::OutletBlockage,
        Fault::InletValveStuck,
        Fault::LevelSensorFrozen,
        Fault::HeaterRunaway,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Fault::None => "none",
            Fault::PumpTrip => "pump_trip",
            Fault::OutletBlockage => "outlet_blockage",
            Fault::InletValveStuck => "inlet_valve_stuck",
            Fault::LevelSensorFrozen => "level_sensor_frozen",
            Fault::HeaterRunaway => "heater_runaway",
        }
    }

    pub fn parse(s: &str) -> Option<Fault> {
        Fault::ALL.into_iter().find(|f| f.id() == s)
    }
}

/// Signal quality as the server will report it in the OPC UA StatusCode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Quality {
    Good,
    Uncertain,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Outputs {
    pub t: f64,
    pub level: f64,
    pub level_quality: Quality,
    pub level_sp: f64,
    pub temp: f64,
    pub valve_cmd: f64,
    pub valve_pos: f64,
    pub inlet_flow: f64,
    pub outlet_flow: f64,
    pub pump_running: bool,
    pub pump_current: f64,
    pub discharge_pressure: f64,
    pub heater_power: f64,
    pub alarm_pump_fault: bool,
    pub alarm_flow_low: bool,
    pub alarm_level_high: bool,
    pub alarm_level_low: bool,
    pub alarm_pressure_high: bool,
    pub alarm_temp_high: bool,
    pub alarm_valve_deviation: bool,
    /// "none" until the fault starts, then the fault id.
    pub truth: &'static str,
}

/// An alarm that needs its condition to hold for `delay` seconds before it raises,
/// and clears as soon as the condition goes away.
#[derive(Clone, Copy, Default)]
struct OnDelay {
    held: f64,
    active: bool,
}

impl OnDelay {
    fn update(&mut self, condition: bool, delay: f64) -> bool {
        if condition {
            self.held += DT;
            if self.held >= delay {
                self.active = true;
            }
        } else {
            self.held = 0.0;
            self.active = false;
        }
        self.active
    }
}

pub struct Plant {
    rng: ChaCha8Rng,
    t: f64,
    fault: Fault,
    fault_at: f64,
    level: f64,
    level_frozen: Option<f64>,
    frozen_for: f64,
    temp: f64,
    valve_pos: f64,
    pump_running: bool,
    blockage: f64,
    a_flow_low: OnDelay,
    a_level_high: OnDelay,
    a_level_low: OnDelay,
    a_pressure_high: OnDelay,
    a_temp_high: OnDelay,
    a_valve_dev: OnDelay,
}

const LEVEL_SP: f64 = 50.0;
const TEMP_SP: f64 = 60.0;

impl Plant {
    pub fn new(seed: u64, fault: Fault, fault_at: f64) -> Plant {
        Plant {
            rng: ChaCha8Rng::seed_from_u64(seed),
            t: 0.0,
            fault,
            fault_at,
            level: LEVEL_SP,
            level_frozen: None,
            frozen_for: 0.0,
            temp: TEMP_SP,
            valve_pos: 50.0,
            pump_running: true,
            blockage: 0.0,
            a_flow_low: OnDelay::default(),
            a_level_high: OnDelay::default(),
            a_level_low: OnDelay::default(),
            a_pressure_high: OnDelay::default(),
            a_temp_high: OnDelay::default(),
            a_valve_dev: OnDelay::default(),
        }
    }

    /// Roughly gaussian noise with standard deviation `sigma`.
    fn noise(&mut self, sigma: f64) -> f64 {
        let s: f64 = (0..4).map(|_| self.rng.gen::<f64>()).sum::<f64>() - 2.0;
        s * sigma * 1.732
    }

    pub fn step(&mut self) -> Outputs {
        self.t += DT;
        let active = self.fault != Fault::None && self.t >= self.fault_at;
        let fault = if active { self.fault } else { Fault::None };

        // Downstream demand breathes slowly. A frozen level sensor comes with a demand
        // step, otherwise nothing would ever reveal it.
        let mut demand = 10.0 + (self.t * std::f64::consts::TAU / 40.0).sin();
        if fault == Fault::LevelSensorFrozen {
            demand += 3.0;
        }

        // Pump and discharge line.
        if fault == Fault::PumpTrip {
            self.pump_running = false;
        }
        if fault == Fault::OutletBlockage {
            self.blockage = (self.blockage + 0.75 * DT / 5.0).min(0.75);
        }
        let outlet_true = if self.pump_running { demand * (1.0 - self.blockage) } else { 0.0 };

        // Level measurement.
        let level_noise = self.noise(0.03);
        let (level_meas, level_quality) = if fault == Fault::LevelSensorFrozen {
            let frozen = *self.level_frozen.get_or_insert(self.level);
            self.frozen_for += DT;
            // The transmitter's own diagnostics take a few seconds to notice.
            let q = if self.frozen_for >= 5.0 { Quality::Uncertain } else { Quality::Good };
            (frozen, q)
        } else {
            (self.level + level_noise, Quality::Good)
        };

        // Level controller (proportional) acting on the inlet valve.
        let valve_cmd = (50.0 + 1.5 * (LEVEL_SP - level_meas)).clamp(0.0, 100.0);
        let valve_target = if fault == Fault::InletValveStuck { 85.0 } else { valve_cmd };
        self.valve_pos += (valve_target - self.valve_pos) * DT / 1.0;
        let inlet_true = self.valve_pos / 100.0 * 20.0;

        self.level = (self.level + (inlet_true - outlet_true) * 0.15 * DT).clamp(0.0, 100.0);

        // Heater. Equilibrium at the setpoint needs 40 % power.
        let heater_power = if fault == Fault::HeaterRunaway {
            100.0
        } else {
            (40.0 + 8.0 * (TEMP_SP - self.temp)).clamp(0.0, 100.0)
        };
        self.temp += (0.01 * heater_power - 0.01 * (self.temp - 20.0)) * DT;

        // Centrifugal pump against a closing discharge: pressure climbs towards shut-off
        // head, absorbed power (and current) falls.
        let (current_true, pressure_true) = if self.pump_running {
            (12.0 - 5.0 * self.blockage / 0.75, 3.0 + 2.0 * self.blockage / 0.75)
        } else {
            (0.0, 0.3)
        };

        let inlet_flow = (inlet_true + self.noise(0.05)).max(0.0);
        let outlet_flow = (outlet_true + self.noise(0.05)).max(0.0);
        let pump_current = (current_true + self.noise(0.05)).max(0.0);
        let discharge_pressure = (pressure_true + self.noise(0.01)).max(0.0);
        let temp = self.temp + self.noise(0.02);

        let alarm_pump_fault = !self.pump_running;
        let alarm_flow_low = self.a_flow_low.update(outlet_flow < 4.0, 2.0);
        let alarm_level_high = self.a_level_high.update(level_meas > 70.0, 1.0);
        let alarm_level_low = self.a_level_low.update(level_meas < 30.0, 1.0);
        let alarm_pressure_high = self.a_pressure_high.update(discharge_pressure > 4.2, 1.0);
        let alarm_temp_high = self.a_temp_high.update(temp > 75.0, 1.0);
        let alarm_valve_deviation =
            self.a_valve_dev.update((valve_cmd - self.valve_pos).abs() > 15.0, 3.0);

        Outputs {
            t: self.t,
            level: level_meas,
            level_quality,
            level_sp: LEVEL_SP,
            temp,
            valve_cmd,
            valve_pos: self.valve_pos,
            inlet_flow,
            outlet_flow,
            pump_running: self.pump_running,
            pump_current,
            discharge_pressure,
            heater_power,
            alarm_pump_fault,
            alarm_flow_low,
            alarm_level_high,
            alarm_level_low,
            alarm_pressure_high,
            alarm_temp_high,
            alarm_valve_deviation,
            truth: fault.id(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(fault: Fault, seconds: f64) -> Vec<Outputs> {
        let mut p = Plant::new(1, fault, 10.0);
        (0..(seconds / DT) as usize).map(|_| p.step()).collect()
    }

    #[test]
    fn same_seed_same_trajectory() {
        assert_eq!(run(Fault::OutletBlockage, 30.0), run(Fault::OutletBlockage, 30.0));
    }

    #[test]
    fn nominal_stays_quiet() {
        let out = run(Fault::None, 120.0);
        assert!(out.iter().all(|o| !(o.alarm_level_high
            || o.alarm_level_low
            || o.alarm_flow_low
            || o.alarm_pressure_high
            || o.alarm_temp_high
            || o.alarm_valve_deviation
            || o.alarm_pump_fault)));
        let last = out.last().unwrap();
        assert!((last.level - 50.0).abs() < 3.0, "level {}", last.level);
        assert!((last.temp - 60.0).abs() < 1.0, "temp {}", last.temp);
    }

    #[test]
    fn three_faults_share_the_level_high_symptom() {
        for fault in [Fault::PumpTrip, Fault::OutletBlockage, Fault::InletValveStuck] {
            let out = run(fault, 60.0);
            assert!(out.iter().any(|o| o.alarm_level_high), "{fault:?} never raised level_high");
        }
    }

    #[test]
    fn pump_trip_alarms_arrive_in_causal_order() {
        let out = run(Fault::PumpTrip, 60.0);
        let first = |f: fn(&Outputs) -> bool| out.iter().position(f).unwrap();
        let fault = first(|o| o.alarm_pump_fault);
        let flow = first(|o| o.alarm_flow_low);
        let level = first(|o| o.alarm_level_high);
        assert!(fault < flow && flow < level);
    }

    #[test]
    fn frozen_sensor_is_silent_but_flagged() {
        let out = run(Fault::LevelSensorFrozen, 60.0);
        let last = out.last().unwrap();
        assert_eq!(last.level_quality, Quality::Uncertain);
        assert!(!last.alarm_level_low && !last.alarm_level_high);
        assert!(last.outlet_flow - last.inlet_flow > 1.5);
    }

    #[test]
    fn heater_runaway_raises_temp_high() {
        assert!(run(Fault::HeaterRunaway, 60.0).iter().any(|o| o.alarm_temp_high));
    }
}
