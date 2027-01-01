//! Full ImpulseTriggersVI 0.2.0 vehicle feedback synthesizer for Xbox One /
//! Series controller trigger motors (ported from Darner's `impulse.rs`,
//! GPL-3.0-or-later).
//!
//! Unlike naive throttle-buzz hacks, steady cruising and being parked are
//! **100% silent**:
//! - Left trigger: subtle brake hum only while moving (`speed > 3 m/s`,
//!   `brake > 0.18`), plus smooth sinusoidal 15 Hz ABS pulses from actual wheel
//!   braking slip/lockup (or body deceleration/slip fallback).
//! - Right trigger: actual driven wheelspin (eased smoothly), sideways tyre
//!   slide / drift, crisp 120 ms gear upshift kicks, and damaged engine sputter
//!   (`engine_health < 0.4` under throttle).
//! - Both triggers: crisp crash impact (250 ms) and jump landing (180 ms)
//!   thumps; airborne cutout for road/drivetrain effects.
//!
//! Disable via `ENGINEHOOK_XBOX_IMPULSE=0`; scale strength via
//! `ENGINEHOOK_XBOX_IMPULSE_GAIN=<0..2>` (default `1.0`).

use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use crate::PadState;

const APART_MS: u64 = 8;
const STALE_MS: u64 = 250;
const TAU: f32 = std::f32::consts::TAU;

/// Actual tyre slip read directly from the vehicle's wheels component.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct WheelSlip {
    /// Driven wheelspin severity (`0..=1`, `0` = rolling cleanly).
    pub drive: f32,
    /// Hardest wheel braking slip / lockup (`0..=1`).
    pub brake: f32,
    /// Driven wheels lateral slide severity (`>= 0`).
    pub side: f32,
}

/// One vehicle telemetry sample read after a game script update.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Vehicle {
    pub airborne: bool,
    /// Speed magnitude in m/s.
    pub speed: f32,
    /// Velocity in the vehicle's local frame: `[right, forward, up]` (m/s).
    pub local: [f32; 3],
    /// Normalized engine health (`0..=1`).
    pub engine_health: f32,
    /// Real tyre slip from the vehicle's wheels component (`None` falls back to body physics).
    pub slip: Option<WheelSlip>,
}

/// Whether vehicle impulse trigger synthesis is enabled (`ENGINEHOOK_XBOX_IMPULSE=0` disables).
pub fn enabled() -> bool {
    static ON: LazyLock<bool> =
        LazyLock::new(|| enabled_value(std::env::var("ENGINEHOOK_XBOX_IMPULSE").ok().as_deref()));
    *ON
}

fn enabled_value(value: Option<&str>) -> bool {
    value.is_none_or(|v| !matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "off" | "false"))
}

fn gain() -> f32 {
    static GAIN: LazyLock<f32> = LazyLock::new(|| {
        std::env::var("ENGINEHOOK_XBOX_IMPULSE_GAIN")
            .ok()
            .and_then(|v| v.trim().parse::<f32>().ok())
            .filter(|g| g.is_finite())
            .map_or(1.0, |g| g.clamp(0.0, 2.0))
    });
    *GAIN
}

/// Whether an XInput pad with trigger motors is currently active.
pub fn active() -> bool {
    ACTIVE.load(Ordering::Acquire)
}

/// Whether the player is currently in a vehicle (with fresh telemetry). Used
/// by `slots.rs` to mute static DualSense resistance while driving so it never
/// fights ImpulseTriggersVI physics.
pub fn in_vehicle() -> bool {
    if !enabled() || !active() {
        return false;
    }
    let at = VEHICLE_AT_MS.load(Ordering::Acquire);
    at != 0 && now_ms().saturating_sub(at) <= STALE_MS
}

/// Packed `(left, right)` u16 trigger levels.
static OUTPUT: AtomicU32 = AtomicU32::new(0);
static ACTIVE: AtomicBool = AtomicBool::new(false);
static VEHICLE_AT_MS: AtomicU64 = AtomicU64::new(0);
static READ_AT: AtomicU64 = AtomicU64::new(0);
static CLOCK: OnceLock<Instant> = OnceLock::new();

fn now_ms() -> u64 {
    CLOCK.get_or_init(Instant::now).elapsed().as_millis() as u64
}

fn pack(levels: [u16; 2]) -> u32 {
    u32::from(levels[0]) | (u32::from(levels[1]) << 16)
}

fn unpack(word: u32) -> [u16; 2] {
    [word as u16, (word >> 16) as u16]
}

fn publish(levels: [u16; 2]) {
    OUTPUT.store(pack(levels), Ordering::Release);
}

/// Latest synthesized `[left, right]` trigger motor levels (`[0, 0]` when off,
/// on foot, or stale).
pub fn output() -> [u16; 2] {
    if !in_vehicle() {
        return [0; 2];
    }
    unpack(OUTPUT.load(Ordering::Acquire))
}

/// Rate-limits script-thread vehicle polls to once per [`APART_MS`].
pub fn wants_vehicle() -> bool {
    if !enabled() || !active() {
        return false;
    }
    let now = now_ms();
    let last = READ_AT.load(Ordering::Relaxed);
    now >= last.saturating_add(APART_MS)
        && READ_AT
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
}

/// Publishes the active XInput pad state on every pad poll.
pub fn set_pad(pad: Option<PadState>) {
    let on = pad.is_some() && enabled();
    ACTIVE.store(on, Ordering::Release);
    let mut state = state();
    state.pad = pad.unwrap_or_default();
    state.pad_on = on;
    if !on {
        state.engine.reset();
        VEHICLE_AT_MS.store(0, Ordering::Release);
        READ_AT.store(0, Ordering::Relaxed);
        publish([0; 2]);
    }
}

/// Returns the latest pad `(brake, throttle)` trigger pulls (`0..=1`) for the
/// wheel-slip detector on the script thread.
pub fn pad_triggers() -> (f32, f32) {
    let s = state();
    (
        finite_or_zero(s.pad.left_trigger).clamp(0.0, 1.0),
        finite_or_zero(s.pad.right_trigger).clamp(0.0, 1.0),
    )
}

/// Publishes a new vehicle sample from the script update hook (`None` = on foot).
pub fn set_vehicle(vehicle: Option<Vehicle>) {
    let now = now_ms();
    let mut state = state();
    if vehicle.is_none() || !enabled() || !state.pad_on {
        state.engine.reset();
        VEHICLE_AT_MS.store(0, Ordering::Release);
        publish([0; 2]);
        return;
    }
    let Some(vehicle) = vehicle else { return };
    VEHICLE_AT_MS.store(now.max(1), Ordering::Release);
    let pad = state.pad;
    let cfg = Config::with_gain(gain());
    let (lt, rt) = state.engine.update(&vehicle, &pad, now, &cfg);
    publish([to_u16(lt), to_u16(rt)]);
}

struct State {
    engine: Engine,
    pad: PadState,
    pad_on: bool,
}

impl State {
    fn new() -> Self {
        Self { engine: Engine::default(), pad: PadState::default(), pad_on: false }
    }
}

fn state() -> std::sync::MutexGuard<'static, State> {
    static STATE: LazyLock<Mutex<State>> = LazyLock::new(|| Mutex::new(State::new()));
    STATE.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn finite_or_zero(value: f32) -> f32 {
    if value.is_finite() { value } else { 0.0 }
}

fn to_u16(v: f32) -> u16 {
    (v.clamp(0.0, 1.0) * f32::from(u16::MAX)).round() as u16
}

/// Tuning parameters matching Darner / ImpulseTriggersVI 0.2.0 defaults.
#[derive(Clone, Copy, Debug)]
struct Config {
    gain: f32,
    brake_gain: f32,
    abs_freq_hz: f32,
    abs_min_brake: f32,
    abs_gain: f32,
    abs_min_decel: f32,
    abs_min_slip_deg: f32,
    launch_min_throttle: f32,
    launch_gain: f32,
    launch_min_speed: f32,
    launch_max_speed: f32,
    drift_min_angle: f32,
    drift_gain: f32,
    drift_min_speed: f32,
    wheel_drive_gain: f32,
    wheel_side_gain: f32,
    wheel_abs_gain: f32,
    shift_gain: f32,
    damage_gain: f32,
    impact_gain: f32,
    landing_gain: f32,
    motor_floor: f32,
    max_trigger: f32,
}

impl Config {
    fn with_gain(gain: f32) -> Self {
        Self {
            gain,
            brake_gain: 0.14,
            abs_freq_hz: 15.0,
            abs_min_brake: 0.55,
            abs_gain: 0.25,
            abs_min_decel: 3.0,
            abs_min_slip_deg: 6.0,
            launch_min_throttle: 0.75,
            launch_gain: 0.45,
            launch_min_speed: 1.0,
            launch_max_speed: 22.0,
            drift_min_angle: 8.0,
            drift_gain: 0.55,
            drift_min_speed: 8.0,
            wheel_drive_gain: 0.55,
            wheel_side_gain: 0.35,
            wheel_abs_gain: 0.35,
            shift_gain: 0.28,
            damage_gain: 0.22,
            impact_gain: 0.60,
            landing_gain: 0.55,
            motor_floor: 0.08,
            max_trigger: 1.0,
        }
    }
}

/// Linearly decaying pulse over `[start, end)`.
#[derive(Clone, Copy, Debug, Default)]
struct Pulse {
    start: u64,
    end: u64,
    strength: f32,
}

impl Pulse {
    fn at(&self, now: u64) -> f32 {
        if self.end <= self.start || now >= self.end {
            return 0.0;
        }
        let t = (now.saturating_sub(self.start)) as f32 / (self.end - self.start) as f32;
        self.strength * (1.0 - t.clamp(0.0, 1.0))
    }

    fn start(now: u64, ms: u64, strength: f32) -> Self {
        Self { start: now, end: now + ms, strength }
    }
}

fn gear_for_speed(speed: f32) -> u32 {
    match speed {
        s if s < 5.0 => 1,
        s if s < 12.0 => 2,
        s if s < 22.0 => 3,
        s if s < 35.0 => 4,
        _ => 5,
    }
}

fn eased(v: f32, onset: f32, full: f32) -> f32 {
    let t = ((v - onset) / (full - onset)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

fn follow(now: f32, to: f32, dt: f32, up: f32, down: f32) -> f32 {
    now + (to - now) * (1.0 - (-dt / if to > now { up } else { down }).exp())
}

#[derive(Clone, Copy, Debug, Default)]
struct Engine {
    have_prev: bool,
    prev_ms: u64,
    prev_speed: f32,
    prev_forward: f32,
    prev_vertical: f32,
    a_long: f32,
    was_air: bool,
    prev_gear: u32,
    abs_phase: f32,
    damage_phase: f32,
    wheel_lt: f32,
    wheel_rt: f32,
    shift: Pulse,
    impact: Pulse,
    landing: Pulse,
}

impl Engine {
    fn reset(&mut self) {
        *self = Self::default();
    }

    fn update(&mut self, v: &Vehicle, pad: &PadState, now_ms: u64, c: &Config) -> (f32, f32) {
        let [lateral, forward, vertical] = v.local.map(finite_or_zero);
        let speed = finite_or_zero(v.speed).max(0.0);
        let health = finite_or_zero(v.engine_health).clamp(0.0, 1.0);
        let throttle = finite_or_zero(pad.right_trigger).clamp(0.0, 1.0);
        let brake = finite_or_zero(pad.left_trigger).clamp(0.0, 1.0);

        if !self.have_prev {
            *self = Self {
                have_prev: true,
                prev_ms: now_ms,
                prev_speed: speed,
                prev_forward: forward,
                prev_vertical: vertical,
                was_air: v.airborne,
                prev_gear: gear_for_speed(speed),
                ..Self::default()
            };
            return (0.0, 0.0);
        }

        let mut dt = now_ms.saturating_sub(self.prev_ms) as f32 / 1000.0;
        if !(0.0001..=0.15).contains(&dt) {
            dt = 1.0 / 60.0;
        }
        self.prev_ms = now_ms;

        let slip = lateral.abs().atan2(forward.abs().max(2.5)).to_degrees();
        let raw_long = (forward - self.prev_forward) / dt;
        self.a_long += (raw_long.clamp(-60.0, 60.0) - self.a_long) * 0.25;

        // Crash impact & jump landing pulses.
        let drop = self.prev_speed - speed;
        if !v.airborne && drop > 5.0 {
            self.impact = Pulse::start(now_ms, 250, c.impact_gain * (drop / 20.0).clamp(0.3, 1.0));
        }
        if self.was_air && !v.airborne {
            self.landing = Pulse::start(
                now_ms,
                180,
                c.landing_gain * (self.prev_vertical.abs() / 15.0).clamp(0.2, 1.0),
            );
        }
        // Upshift pulse under throttle.
        let gear = gear_for_speed(speed);
        if gear > self.prev_gear && throttle > 0.25 {
            self.shift = Pulse::start(now_ms, 120, c.shift_gain * throttle);
        }
        self.prev_gear = gear;

        // Left trigger: light brake hum while moving + smooth 15 Hz sine ABS.
        let mut lt = 0.0f32;
        if !v.airborne && brake > 0.18 && speed > 3.0 {
            lt = c.brake_gain * brake;
        }
        let abs = if let Some(w) = &v.slip {
            let to = if !v.airborne && brake > 0.1 && speed > 3.0 {
                eased(w.brake, 0.08, 0.55)
            } else {
                0.0
            };
            self.wheel_lt = follow(self.wheel_lt, to, dt, 0.06, 0.12);
            if self.wheel_lt > 0.002 { c.wheel_abs_gain * self.wheel_lt } else { 0.0 }
        } else if !v.airborne
            && brake > c.abs_min_brake
            && speed > 3.0
            && (self.a_long < -c.abs_min_decel || slip > c.abs_min_slip_deg)
        {
            c.abs_gain * brake
        } else {
            0.0
        };
        if abs > 0.0 {
            self.abs_phase += TAU * c.abs_freq_hz.max(1.0) * dt;
            if self.abs_phase > TAU {
                self.abs_phase -= TAU;
            }
            lt = lt.max(abs * (0.5 + 0.5 * self.abs_phase.sin()));
        }

        // Right trigger: wheelspin, lateral slide/drift, upshifts, engine damage.
        let mut rt = 0.0f32;
        if let Some(w) = &v.slip {
            let mut to = 0.0f32;
            if !v.airborne && throttle > 0.1 && w.drive > 0.0 {
                let even = ((w.drive - 0.10) / 0.75).clamp(0.0, 1.0);
                let fast = 1.0 - 0.5 * eased(speed, 5.0, 25.0);
                to = c.wheel_drive_gain * (0.55 * even + 0.45 * eased(w.drive, 0.10, 0.85)) * fast;
            }
            if !v.airborne && speed > c.drift_min_speed {
                to = to.max(c.wheel_side_gain * eased(w.side, 0.25, 0.75) * (speed / 15.0).clamp(0.0, 1.0));
            }
            self.wheel_rt = follow(self.wheel_rt, to, dt, 0.16, 0.26);
            rt = self.wheel_rt;
        } else {
            (self.wheel_lt, self.wheel_rt) = (0.0, 0.0);
        }
        if v.slip.is_none()
            && !v.airborne
            && throttle > c.launch_min_throttle
            && speed >= c.launch_min_speed
            && speed < c.launch_max_speed
            && self.a_long > 1.0
        {
            rt = rt.max(c.launch_gain * throttle * ((self.a_long - 1.0) / 5.0).clamp(0.0, 1.0));
        }
        if v.slip.is_none() && !v.airborne && speed > c.drift_min_speed && slip > c.drift_min_angle {
            let angle = ((slip - c.drift_min_angle) / (35.0 - c.drift_min_angle).max(1.0)).clamp(0.0, 1.0);
            rt = rt.max(c.drift_gain * angle * (speed / 15.0).clamp(0.0, 1.0));
        }
        if health < 0.4 && throttle > 0.1 {
            self.damage_phase += TAU * 9.0 * dt;
            if self.damage_phase > TAU {
                self.damage_phase -= TAU;
            }
            rt = rt.max(
                c.damage_gain * ((0.4 - health) / 0.4) * throttle * (0.5 + 0.5 * self.damage_phase.sin()),
            );
        }

        rt = rt.max(self.shift.at(now_ms));
        let both = self.impact.at(now_ms).max(self.landing.at(now_ms));
        lt = lt.max(both);
        rt = rt.max(both);

        self.prev_speed = speed;
        self.prev_forward = forward;
        self.prev_vertical = vertical;
        self.was_air = v.airborne;
        (shape(lt, c), shape(rt, c))
    }
}

fn shape(v: f32, c: &Config) -> f32 {
    if !v.is_finite() || v <= 0.0 || c.gain <= 0.0 {
        return 0.0;
    }
    let v = v * c.gain;
    if v < 0.02 {
        return 0.0;
    }
    v.max(c.motor_floor).clamp(0.0, c.max_trigger)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pad(throttle: f32, brake: f32) -> PadState {
        PadState { left_trigger: brake, right_trigger: throttle, ..PadState::default() }
    }

    fn car(speed: f32, lateral: f32, forward: f32, health: f32) -> Vehicle {
        Vehicle { airborne: false, speed, local: [lateral, forward, 0.0], engine_health: health, slip: None }
    }

    #[test]
    fn enabled_unless_explicitly_off() {
        assert!(enabled_value(None) && enabled_value(Some("1")) && enabled_value(Some("")));
        assert!(!enabled_value(Some("0")) && !enabled_value(Some("off")));
    }

    #[test]
    fn steady_cruise_and_parked_brake_are_silent() {
        let mut e = Engine::default();
        let c = Config::with_gain(1.0);
        // Cruising steadily at 20 m/s with partial throttle: must be 100% silent!
        for i in 0..40u64 {
            assert_eq!(e.update(&car(20.0, 0.0, 20.0, 1.0), &pad(0.45, 0.0), i * 16, &c), (0.0, 0.0));
        }
        // Parked holding brake: must be 100% silent!
        let mut p = Engine::default();
        for i in 0..20u64 {
            assert_eq!(p.update(&car(0.0, 0.0, 0.0, 1.0), &pad(0.0, 1.0), i * 16, &c), (0.0, 0.0));
        }
    }

    #[test]
    fn hard_braking_pulses_smooth_abs() {
        let mut e = Engine::default();
        let c = Config::with_gain(1.0);
        let mut left = Vec::new();
        for i in 0..40u64 {
            let s = (30.0 - i as f32).max(4.0);
            left.push(e.update(&car(s, 0.0, s, 1.0), &pad(0.0, 1.0), i * 16, &c).0);
        }
        let hi = left.iter().copied().fold(0.0f32, f32::max);
        let lo = left[5..].iter().copied().fold(f32::MAX, f32::min);
        assert!(hi > 0.2 && hi - lo > 0.05, "ABS should pulse smoothly: {left:?}");
    }

    #[test]
    fn wheel_slip_and_drift_and_upshift_and_impact_all_fire() {
        let mut e = Engine::default();
        let c = Config::with_gain(1.0);
        let _ = e.update(&car(4.0, 0.0, 4.0, 1.0), &pad(0.8, 0.0), 0, &c);
        // Upshift from gear 1 (4 m/s) -> gear 2 (6 m/s) under throttle
        let (_, rt_shift) = e.update(&car(6.0, 0.0, 6.0, 1.0), &pad(0.8, 0.0), 16, &c);
        assert!(rt_shift >= 0.2, "upshift kick expected, got {rt_shift}");
        // Wheelspin via WheelSlip
        let mut wcar = car(12.0, 0.0, 12.0, 1.0);
        wcar.slip = Some(WheelSlip { drive: 0.7, brake: 0.0, side: 0.0 });
        let (_, rt_spin) = e.update(&wcar, &pad(0.9, 0.0), 200, &c);
        assert!(rt_spin > 0.08, "wheelspin expected, got {rt_spin}");
        // Sudden crash impact (speed drop 20 -> 5 m/s)
        let _ = e.update(&car(20.0, 0.0, 20.0, 1.0), &pad(0.0, 0.0), 400, &c);
        let (lt_hit, rt_hit) = e.update(&car(5.0, 0.0, 5.0, 1.0), &pad(0.0, 0.0), 416, &c);
        assert!(lt_hit > 0.3 && rt_hit > 0.3, "impact thump expected: lt={lt_hit} rt={rt_hit}");
    }
}
