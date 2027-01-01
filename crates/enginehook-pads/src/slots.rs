//! The four slots: which pad sits in which, reading them all, and writing
//! to the pad of a slot through whatever reads it.

#[cfg(windows)]
use crate::battery::Battery;
#[cfg(any(windows, test))]
use crate::motors::Motors;
#[cfg(windows)]
use crate::orders::Orders;
#[cfg(any(windows, test))]
use crate::trigger::Side;
#[cfg(windows)]
use crate::trigger::Trigger;
#[cfg(windows)]
use crate::Can;
use crate::settings::{self, Mode};
use crate::{PADS, PadState};
#[cfg(windows)]
use crate::{generic, playstation, stadia, xinput};

/// The pads of the PC in four slots. XInput keeps its own slot numbers; the
/// other pads take the free ones and keep theirs while they stay.
#[cfg(windows)]
#[derive(Default)]
pub struct Pads {
    xinput: xinput::Slots,
    pads: [Option<PadState>; PADS],
    hid_slots: [Option<u64>; PADS],
    /// The HID pads' states, refilled every read; kept for its capacity.
    hid: Vec<(u64, PadState)>,
    /// The orders each slot's pad last got, and which pad that was.
    carried: [(Option<u64>, Orders); PADS],
    /// The slots XInput answered at the last read.
    xinput_there: [bool; PADS],
    /// The motors last asked of each slot's pad.
    asked: [Motors; PADS],
    /// The newest trigger effects ordered for each slot's pad.
    effects: [[Trigger; 2]; PADS],
    /// Last combined `[left, right]` trigger motor levels pushed per slot.
    pushed_triggers: [[u16; 2]; PADS],
    /// Whether XInput motor writes are permitted by the caller (`!sony_only`).
    xinput_allowed: bool,
}

#[cfg(windows)]
impl Pads {
    /// Reads every pad into its slot. `sony_only`: XInput is left alone.
    pub fn read(&mut self, sony_only: bool) -> &[Option<PadState>; PADS] {
        let xinput = if sony_only { [None; PADS] } else { std::array::from_fn(|slot| self.xinput.read(slot)) };
        let sony = if sony_only {
            Mode::Both
        } else {
            settings::sony()
        };
        let generic = settings::generic();
        let hid_mode = if sony == Mode::Off && generic {
            Mode::Auto
        } else {
            sony
        };
        self.xinput_there = xinput.map(|pad| pad.is_some());
        self.xinput_allowed = !sony_only;
        let active = (0..PADS).find_map(|slot| {
            (self.xinput_there[slot] && !self.xinput.through_shim(slot))
                .then_some(xinput[slot])
                .flatten()
        });
        crate::impulse::set_pad(active.filter(|_| settings::trigger_motors()));
        let hid = &mut self.hid;
        self.pads = slots(hid_mode, xinput, &mut self.hid_slots, || {
            hid.clear();
            if sony != Mode::Off {
                playstation::pads_into(hid);
            }
            if generic {
                generic::pads_into(hid);
            }
            hid
        });
        if let Some(stadia) = stadia::latest()
            && let Some(free) = self.pads.iter_mut().find(|p| p.is_none())
        {
            *free = Some(stadia);
        }
        // Keep Xbox trigger motors continuously synced at poll cadence (~60-120 Hz)
        // for both ImpulseTriggersVI vehicle physics and pull-aware DualSense effects,
        // even between the title's own `SetRumble` calls.
        if self.xinput_allowed && settings::trigger_motors() {
            self.sync_xinput_triggers();
        }
        &self.pads
    }

    fn desired_triggers(&self, slot: usize) -> [u16; 2] {
        let Some(pad) = self.pads[slot] else {
            return [0; 2];
        };
        let driving = crate::impulse::in_vehicle();
        let orders = [
            self.effects[slot][0].xbox_shake_at(pad.left_trigger, driving),
            self.effects[slot][1].xbox_shake_at(pad.right_trigger, driving),
        ];
        let vehicle = crate::impulse::output();
        [orders[0].max(vehicle[0]), orders[1].max(vehicle[1])]
    }

    fn sync_xinput_triggers(&mut self) {
        let xinput_slots = (0..PADS)
            .filter(|&s| self.pads[s].is_some() && self.hid_slots[s].is_none())
            .count();
        for slot in 0..PADS {
            if !self.xinput_there[slot] || self.hid_slots[slot].is_some() || self.xinput.through_shim(slot) {
                self.pushed_triggers[slot] = [0; 2];
                continue;
            }
            let desired = self.desired_triggers(slot);
            if desired != self.pushed_triggers[slot] || desired != [0, 0] {
                self.pushed_triggers[slot] = desired;
                self.xinput.write(
                    slot,
                    shaken(self.asked[slot], desired),
                    self.pads[slot].as_ref(),
                    xinput_slots,
                );
            }
        }
    }

    /// The pad of `slot` as last read.
    pub fn pad(&self, slot: usize) -> Option<PadState> {
        self.pads[slot]
    }

    /// What the pad in `slot` can do, as far as the last read knows it.
    pub fn can(&self, slot: usize) -> Can {
        match self.hid_slots[slot] {
            Some(id) if id & generic::ID == 0 => playstation::can(id),
            Some(_) => Can::default(),
            None => Can {
                trigger_motors: self.xinput_there[slot] && !self.xinput.through_shim(slot) && settings::trigger_motors(),
                ..Can::default()
            },
        }
    }

    /// Sets the motors of the pad in `slot`; `xinput`: an XInput pad may be
    /// written to.
    pub fn motors(&mut self, slot: usize, motors: Motors, xinput: bool) {
        self.asked[slot] = motors;
        if let Some(id) = self.hid_slots[slot] {
            if id & generic::ID == 0 {
                playstation::rumble(id, motors);
            }
            return;
        }
        if !xinput {
            return;
        }
        let slots = (0..PADS).filter(|&s| self.pads[s].is_some() && self.hid_slots[s].is_none()).count();
        let desired = if settings::trigger_motors() && !self.xinput.through_shim(slot) {
            self.desired_triggers(slot)
        } else {
            [0; 2]
        };
        self.pushed_triggers[slot] = desired;
        self.xinput.write(slot, shaken(motors, desired), self.pads[slot].as_ref(), slots);
    }

    /// Hands the pad in `slot` its orders. Asked at every poll: nothing is
    /// done while the orders and the pad are those of the last time. A pad
    /// does what it can of them: a light, trigger effects, or, with trigger
    /// motors alone, pull-aware trigger motor feedback (`xinput`: an XInput
    /// pad may be written to).
    pub fn carry(&mut self, slot: usize, orders: Orders, xinput: bool) {
        let seat = self.hid_slots[slot];
        if std::mem::replace(&mut self.carried[slot], (seat, orders)) == (seat, orders) {
            return;
        }
        let can = self.can(slot);
        if let Some(id) = seat.filter(|_| can.light || can.trigger_effects) {
            playstation::order(id, orders);
        }
        self.effects[slot] = if can.trigger_motors { orders.triggers } else { [Trigger::Off; 2] };
        if xinput && can.trigger_motors {
            self.motors(slot, self.asked[slot], xinput);
        }
    }

    /// The battery of the pad in `slot`, where the pad says one; `xinput`:
    /// an XInput pad may be asked.
    pub fn battery(&self, slot: usize, xinput: bool) -> Option<Battery> {
        if let Some(id) = self.hid_slots[slot] {
            return if id & generic::ID == 0 { playstation::battery(id) } else { None };
        }
        if self.xinput.through_shim(slot) || !xinput {
            return None;
        }
        xinput::battery::xinput(slot)
    }
}

/// `motors` with each trigger motor at least as hard as its order `shake`s it.
#[cfg(any(windows, test))]
fn shaken(motors: Motors, shake: [u16; 2]) -> Motors {
    Motors {
        left: motors.left.max(shake[Side::Left as usize]),
        right: motors.right.max(shake[Side::Right as usize]),
        ..motors
    }
}

/// Stops every pad's motors, on whichever API wrote them, and frees the
/// triggers an effect holds; `xinput`: the motors of XInput too. `true`: a pad was told by a report that is still on its way.
#[cfg(windows)]
pub fn stop_motors(xinput: bool) -> bool {
    xinput::stop(xinput);
    playstation::stop()
}

/// Prints the pads there are, then what the generic ones send for `seconds`.
#[cfg(windows)]
pub fn monitor(seconds: u64) {
    let xinput: Vec<String> =
        (0..PADS).filter(|&slot| xinput::now(slot).is_some()).map(|slot| slot.to_string()).collect();
    if xinput.is_empty() {
        println!("XInput pads: none.");
    } else {
        println!("XInput pads (read first) in slots {}.", xinput.join(", "));
    }
    if !settings::generic() {
        println!("Generic HID pads: off (ENGINEHOOK_GENERIC_PADS=0).");
        return;
    }
    generic::monitor(seconds);
}

fn slots<P>(
    mode: Mode,
    mut xinput: [Option<PadState>; PADS],
    assigned: &mut [Option<u64>; PADS],
    hid: impl FnOnce() -> P,
) -> [Option<PadState>; PADS]
where
    P: AsRef<[(u64, PadState)]>,
{
    if mode == Mode::Off || mode == Mode::Auto && xinput.iter().any(Option::is_some) {
        assigned.fill(None);
        return xinput;
    }
    let pads = hid();
    let pads = pads.as_ref();
    for (slot, owner) in xinput.iter_mut().zip(assigned.iter_mut()) {
        if slot.is_none()
            && let Some((_, state)) = pads.iter().find(|(id, _)| Some(*id) == *owner)
        {
            *slot = Some(*state);
        } else {
            *owner = None;
        }
    }
    for &(id, state) in pads {
        if assigned.contains(&Some(id)) {
            continue;
        }
        let Some(slot) = xinput.iter().position(Option::is_none) else {
            break;
        };
        xinput[slot] = Some(state);
        assigned[slot] = Some(id);
    }
    xinput
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{A, B, X, Y};

    #[test]
    fn automatic_input_prefers_the_remapper_in_any_slot_and_falls_back_to_hid() {
        let physical = PadState {
            buttons: A,
            ..PadState::default()
        };
        let remapped = PadState {
            buttons: Y,
            ..PadState::default()
        };
        let mut assigned = [None; PADS];
        let none = [None; PADS];
        let xinput = [None, None, Some(remapped), None];

        assert_eq!(
            slots(Mode::Auto, none, &mut assigned, || vec![(1, physical)])[0],
            Some(physical)
        );
        assert_eq!(
            slots(Mode::Auto, xinput, &mut assigned, || -> Vec<_> {
                panic!("HID not needed")
            }),
            xinput
        );
        assert_eq!(
            slots(Mode::Off, none, &mut assigned, || -> Vec<_> {
                panic!("HID disabled")
            }),
            none
        );
        assert_eq!(
            slots(Mode::Auto, none, &mut assigned, || vec![(2, physical)])[0],
            Some(physical)
        );
    }

    #[test]
    fn a_vibration_order_shakes_a_trigger_motor_no_less_than_asked() {
        let asked = Motors { low: 7, high: 8, left: 100, right: 0 };
        assert_eq!(shaken(asked, [0, 0]), asked);
        assert_eq!(shaken(asked, [50, 900]), Motors { left: 100, right: 900, ..asked });
    }

    #[test]
    fn a_surviving_hid_pad_keeps_its_slot_through_disconnect_and_reconnect() {
        let a = PadState {
            buttons: A,
            ..PadState::default()
        };
        let b = PadState {
            buttons: B,
            ..PadState::default()
        };
        let x = PadState {
            buttons: X,
            ..PadState::default()
        };
        let xinput = [None, Some(x), None, None];
        let mut assigned = [None; PADS];
        assert_eq!(
            slots(Mode::Both, xinput, &mut assigned, || vec![(7, a), (8, b)]),
            [Some(a), Some(x), Some(b), None]
        );
        assert_eq!(
            slots(Mode::Both, xinput, &mut assigned, || vec![(8, b)]),
            [None, Some(x), Some(b), None]
        );
        assert_eq!(
            slots(Mode::Both, xinput, &mut assigned, || vec![(8, b), (9, a)]),
            [Some(a), Some(x), Some(b), None]
        );
    }
}
