//! The pads while the F10 menu is open: they steer the menu, and the title
//! sees them at rest. What is held as the menu closes stays hidden until it
//! is let go, so the press that closes it does nothing in the title.

use enginehook_settings::{hub, input::Pad};

use super::*;

/// How far a stick or a trigger must go to count as a press.
const PUSHED: f32 = 0.5;
/// Gamepad chord that toggles the F10 settings menu: LB + RB + D-Pad Up.
const MENU_CHORD: u32 = LEFT_SHOULDER | RIGHT_SHOULDER | UP;

/// Per pad, what must be let go before the title sees it again, plus edge
/// tracking for the gamepad F10 menu chord (`LB + RB + D-Pad Up`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct MenuPads {
    held: [Held; PADS],
    /// Whether `MENU_CHORD` was held on the previous poll (rising-edge latch).
    chord_down: bool,
    /// Suppresses `LB`/`RB`/`UP` inside the menu until all three chord buttons
    /// are released so a staggered release never switches tabs or moves rows.
    chord_release: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Held {
    buttons: u32,
    left_trigger: bool,
    right_trigger: bool,
}

impl MenuPads {
    /// Hands the pads to the open menu, handles the `LB + RB + D-Pad Up`
    /// menu toggle chord, and leaves in `pads` what the title may see.
    pub(super) fn step(&mut self, pads: &mut [Option<PadState>; PADS]) {
        let chord = pads.iter().flatten().any(|pad| pad.buttons & MENU_CHORD == MENU_CHORD);
        let any_chord_button = pads.iter().flatten().any(|pad| pad.buttons & MENU_CHORD != 0);
        let toggled = chord && !self.chord_down;
        self.chord_down = chord;
        if !any_chord_button {
            self.chord_release = false;
        }
        if toggled {
            self.chord_release = true;
            let was_open = hub::menu_open();
            let now_open = hub::toggle_menu_by_pad();
            if now_open != was_open {
                if !now_open {
                    self.hide(pads);
                }
                #[cfg(windows)]
                notify_window_cursor(GAME_HWND.load(Ordering::Relaxed) as _);
                if !now_open {
                    return;
                }
            }
        }
        let muted = self.chord_release;
        if hub::pad(|| if muted { Pad::default() } else { read(pads) }, now() / 1000) {
            self.hide(pads);
            #[cfg(windows)]
            if !hub::menu_open() {
                // The window's thread takes the mouse back.
                notify_window_cursor(GAME_HWND.load(Ordering::Relaxed) as _);
            }
        } else if self.held != [Held::default(); PADS] {
            self.let_go(pads);
        }
    }

    /// The menu is open.
    fn hide(&mut self, pads: &mut [Option<PadState>; PADS]) {
        for (held, pad) in self.held.iter_mut().zip(pads) {
            let Some(pad) = pad else {
                *held = Held::default();
                continue;
            };
            *held = Held {
                buttons: pad.buttons,
                left_trigger: pad.left_trigger > 0.0,
                right_trigger: pad.right_trigger > 0.0,
            };
            *pad = PadState::default();
        }
    }

    /// The menu is closed again.
    fn let_go(&mut self, pads: &mut [Option<PadState>; PADS]) {
        for (held, pad) in self.held.iter_mut().zip(pads) {
            let Some(pad) = pad else {
                *held = Held::default();
                continue;
            };
            held.buttons &= pad.buttons;
            held.left_trigger &= pad.left_trigger > 0.0;
            held.right_trigger &= pad.right_trigger > 0.0;
            pad.buttons &= !held.buttons;
            if held.left_trigger {
                pad.left_trigger = 0.0;
            }
            if held.right_trigger {
                pad.right_trigger = 0.0;
            }
        }
    }
}

/// What the menu reads of all pads together.
fn read(pads: &[Option<PadState>; PADS]) -> Pad {
    pads.iter().flatten().fold(Pad::default(), |all, pad| {
        let on = |button: u32| pad.buttons & button != 0;
        Pad {
            up: all.up || on(UP) || pad.left_y > PUSHED,
            down: all.down || on(DOWN) || pad.left_y < -PUSHED,
            left: all.left || on(LEFT) || pad.left_x < -PUSHED,
            right: all.right || on(RIGHT) || pad.left_x > PUSHED,
            accept: all.accept || on(A),
            back: all.back || on(B),
            reset: all.reset || on(X),
            previous_tab: all.previous_tab || on(LEFT_SHOULDER),
            next_tab: all.next_tab || on(RIGHT_SHOULDER),
            previous_group: all.previous_group || pad.left_trigger > PUSHED,
            next_group: all.next_group || pad.right_trigger > PUSHED,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one(pad: PadState) -> [Option<PadState>; PADS] {
        std::array::from_fn(|slot| (slot == 0).then_some(pad))
    }

    #[test]
    fn the_menu_reads_buttons_stick_and_triggers() {
        assert_eq!(read(&one(PadState::default())), Pad::default());
        assert_eq!(read(&one(PadState { buttons: A | X, ..Default::default() })), Pad { accept: true, reset: true, ..Default::default() });
        assert_eq!(read(&one(PadState { left_y: 0.9, left_x: -0.9, ..Default::default() })), Pad { up: true, left: true, ..Default::default() });
        assert_eq!(read(&one(PadState { left_y: 0.2, left_trigger: 0.2, ..Default::default() })), Pad::default(), "a resting stick");
        assert_eq!(read(&one(PadState { right_trigger: 1.0, ..Default::default() })), Pad { next_group: true, ..Default::default() });
    }

    #[test]
    fn the_title_sees_pads_at_rest_and_not_the_closing_press() {
        let mut menu = MenuPads::default();
        let held = PadState { buttons: B, right_trigger: 1.0, left_x: 1.0, ..Default::default() };
        let mut pads = one(held);
        menu.hide(&mut pads);
        assert_eq!(pads, one(PadState::default()));

        // Closed, B and the trigger still down: hidden. A is new.
        let mut pads = one(PadState { buttons: A | B, ..held });
        menu.let_go(&mut pads);
        assert_eq!(pads, one(PadState { buttons: A, right_trigger: 0.0, ..held }));

        let mut pads = one(PadState::default());
        menu.let_go(&mut pads);
        assert_eq!(menu, MenuPads::default(), "all let go");
        let mut pads = one(held);
        menu.step(&mut pads);
        assert_eq!(pads, one(held), "the next press is the title's");
    }

    #[test]
    fn a_pad_that_went_away_holds_nothing() {
        let mut menu = MenuPads::default();
        menu.hide(&mut one(PadState { buttons: B, ..Default::default() }));
        menu.let_go(&mut [None; PADS]);
        assert_eq!(menu, MenuPads::default());
    }

    #[test]
    fn lb_rb_dpad_up_chord_toggles_f10_menu_without_leaking_or_jumping_tabs() {
        let _ = hub::init(std::env::temp_dir().join("eh_menu_pad_chord_test_nonexistent.ini"));
        if hub::menu_open() {
            hub::toggle_menu_by_pad();
        }
        assert!(!hub::menu_open());

        let mut menu = MenuPads::default();

        // LB + RB + Left Stick Up must NOT trigger the chord (requires digital D-Pad Up).
        let stick_up = PadState { buttons: LEFT_SHOULDER | RIGHT_SHOULDER, left_y: 1.0, ..Default::default() };
        let mut pads = one(stick_up);
        menu.step(&mut pads);
        assert!(!hub::menu_open(), "left stick up must not open menu");
        assert_eq!(pads, one(stick_up), "title still receives normal stick input");

        // Pressing LB + RB + D-Pad Up opens the F10 menu and hides all buttons from the game.
        let chord = PadState { buttons: MENU_CHORD, ..Default::default() };
        let mut pads = one(chord);
        menu.step(&mut pads);
        assert!(hub::menu_open(), "chord opened the F10 menu");
        assert_eq!(pads, one(PadState::default()), "game never sees LB/RB/UP on open");
        assert!(menu.chord_release);

        // Holding the chord on the next poll does NOT flicker it closed.
        let mut pads = one(chord);
        menu.step(&mut pads);
        assert!(hub::menu_open(), "holding chord stays open");

        // Staggered release (LB up, RB+UP still held, then only UP held) stays muted until all three are up.
        let mut pads = one(PadState { buttons: RIGHT_SHOULDER | UP, ..Default::default() });
        menu.step(&mut pads);
        assert!(hub::menu_open() && menu.chord_release);
        let mut pads = one(PadState { buttons: UP, ..Default::default() });
        menu.step(&mut pads);
        assert!(hub::menu_open() && menu.chord_release);

        // Releasing all three buttons clears the latch cleanly.
        let mut pads = one(PadState::default());
        menu.step(&mut pads);
        assert!(hub::menu_open() && !menu.chord_release);

        // Pressing the chord again closes the menu and hides LB/RB/UP from the game until let go.
        let mut pads = one(chord);
        menu.step(&mut pads);
        assert!(!hub::menu_open(), "second chord press closes the menu");
        assert_eq!(pads, one(PadState::default()), "closing chord hidden from game");

        // While UP is still held as the user releases LB+RB, the game must NOT see UP (no accidental phone!).
        let mut pads = one(PadState { buttons: UP | A, ..Default::default() });
        menu.step(&mut pads);
        assert_eq!(pads, one(PadState { buttons: A, ..Default::default() }), "held UP stays masked until released");

        // Full release clears held mask.
        let mut pads = one(PadState::default());
        menu.step(&mut pads);
        assert_eq!(menu, MenuPads::default());
    }
}
