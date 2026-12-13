// SPDX-License-Identifier: Apache-2.0
//! Fingers on a touchscreen as a mouse, which every RDP server understands:
//!
//! - a tap is a click, and a second one in the same place a double click;
//! - holding a finger still is a right click;
//! - dragging one finger drags with the left button;
//! - dragging two scrolls.

use crate::engine::MouseButton;

/// How far a finger may move, in logical pixels, and still be tapping.
const SLOP: f64 = 10.0;
/// A tap this near the last one, this soon after it, is in the same place: a double
/// click has to be.
const SAME_PLACE: f64 = 24.0;
const SAME_TAP_MS: u32 = 500;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Phase {
    Down,
    Move,
    Up,
    /// The system took the finger for a gesture of its own.
    Cancel,
}

/// What to do on the remote computer. Positions are in the widget, as they came.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TouchOut {
    Button {
        button: MouseButton,
        down: bool,
        at: (f64, f64),
    },
    Move((f64, f64)),
    /// The fingers moved the content this far.
    Scroll {
        dx: f64,
        dy: f64,
    },
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
enum State {
    /// No finger down.
    #[default]
    Idle,
    /// One finger, which hasn't moved from here.
    Tap((f64, f64)),
    /// One finger, holding the left button; where it is.
    Drag((f64, f64)),
    /// Two fingers; their middle.
    Scroll((f64, f64)),
    /// Nothing more until every finger is up.
    Done,
}

#[derive(Debug, Default)]
pub struct Touch {
    /// The fingers down, by the toolkit's identifier.
    fingers: Vec<(usize, (f64, f64))>,
    state: State,
    /// Where the last tap clicked, and its time in milliseconds.
    last_tap: Option<((f64, f64), u32)>,
}

fn distance(a: (f64, f64), b: (f64, f64)) -> f64 {
    (a.0 - b.0).hypot(a.1 - b.1)
}

fn left(down: bool, at: (f64, f64)) -> TouchOut {
    TouchOut::Button {
        button: MouseButton::Left,
        down,
        at,
    }
}

impl Touch {
    /// A finger's event. `time` is the event's, in milliseconds.
    pub fn event(
        &mut self,
        finger: usize,
        phase: Phase,
        at: (f64, f64),
        time: u32,
    ) -> Vec<TouchOut> {
        let known = self.fingers.iter().position(|f| f.0 == finger);
        match (phase, known) {
            (Phase::Down, None) => self.fingers.push((finger, at)),
            (Phase::Move, Some(i)) => self.fingers[i].1 = at,
            (Phase::Up | Phase::Cancel, Some(i)) => {
                self.fingers.remove(i);
            }
            _ => return Vec::new(),
        }
        let middle = match self.fingers[..] {
            [(_, a), (_, b)] => Some(((a.0 + b.0) / 2.0, (a.1 + b.1) / 2.0)),
            _ => None,
        };
        let (next, out) = match (self.state, phase) {
            (State::Idle, Phase::Down) => (State::Tap(at), vec![]),
            // The wheel turns where the pointer is.
            (State::Tap(_), Phase::Down) => match middle {
                Some(m) => (State::Scroll(m), vec![TouchOut::Move(m)]),
                None => (State::Done, vec![]),
            },
            (State::Tap(start), Phase::Move) if distance(start, at) > SLOP => {
                (State::Drag(at), vec![left(true, start), TouchOut::Move(at)])
            }
            (State::Tap(start), Phase::Up) => {
                let at = self
                    .last_tap
                    .filter(|&(last, then)| {
                        distance(last, start) <= SAME_PLACE
                            && time.wrapping_sub(then) <= SAME_TAP_MS
                    })
                    .map_or(start, |(last, _)| last);
                self.last_tap = Some((at, time));
                (State::Done, vec![left(true, at), left(false, at)])
            }
            (State::Drag(_), Phase::Move) => (State::Drag(at), vec![TouchOut::Move(at)]),
            // A second finger: let go where the first one is.
            (State::Drag(last), Phase::Down) => (State::Done, vec![left(false, last)]),
            (State::Drag(_), _) => (State::Done, vec![left(false, at)]),
            (State::Scroll(last), Phase::Move) => {
                let now = middle.unwrap_or(last);
                let (dx, dy) = (now.0 - last.0, now.1 - last.1);
                (State::Scroll(now), vec![TouchOut::Scroll { dx, dy }])
            }
            (State::Tap(_), Phase::Cancel) | (State::Scroll(_), _) => (State::Done, vec![]),
            (state, _) => (state, vec![]),
        };
        self.state = if self.fingers.is_empty() {
            State::Idle
        } else {
            next
        };
        out
    }

    /// Forget the fingers, whose ends won't come: the view went away under them, or lost
    /// focus. Lets go of a drag's button.
    pub fn reset(&mut self) -> Vec<TouchOut> {
        let held = match self.state {
            State::Drag(last) => vec![left(false, last)],
            _ => vec![],
        };
        *self = Touch::default();
        held
    }

    /// Whether a finger is down that could still become a [`Touch::long_press`].
    pub fn pressing(&self) -> bool {
        matches!(self.state, State::Tap(_))
    }

    /// The finger has been down for a while.
    pub fn long_press(&mut self) -> Vec<TouchOut> {
        let State::Tap(at) = self.state else {
            return Vec::new();
        };
        self.state = State::Done;
        [true, false]
            .map(|down| TouchOut::Button {
                button: MouseButton::Right,
                down,
                at,
            })
            .into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Phase::{Cancel, Down, Move, Up};

    fn tap(t: &mut Touch, finger: usize, at: (f64, f64), time: u32) -> Vec<TouchOut> {
        t.event(finger, Down, at, time);
        t.event(finger, Up, at, time + 80)
    }

    #[test]
    fn taps_click_and_double_click_in_one_place() {
        let mut t = Touch::default();
        assert_eq!(t.event(1, Down, (50.0, 50.0), 1000), []);
        assert!(t.pressing());
        assert_eq!(t.event(1, Move, (54.0, 53.0), 1040), []); // a finger is never quite still
        let click = [left(true, (50.0, 50.0)), left(false, (50.0, 50.0))];
        assert_eq!(t.event(1, Up, (54.0, 53.0), 1080), click);
        // Windows wants a double click within 4 pixels; fingers don't manage that.
        assert_eq!(tap(&mut t, 2, (60.0, 45.0), 1300), click);
        assert_eq!(
            tap(&mut t, 3, (90.0, 90.0), 1500)[0],
            left(true, (90.0, 90.0))
        );
    }

    #[test]
    fn a_later_tap_nearby_clicks_where_it_is() {
        // A menu item just below the tap that opened the menu.
        let mut t = Touch::default();
        tap(&mut t, 1, (50.0, 50.0), 1000);
        let item = [left(true, (50.0, 70.0)), left(false, (50.0, 70.0))];
        assert_eq!(tap(&mut t, 2, (50.0, 70.0), 2000), item);
        // The clock wraps after 49 days.
        tap(&mut t, 3, (5.0, 5.0), u32::MAX - 100);
        assert_eq!(tap(&mut t, 4, (9.0, 5.0), 100)[0], left(true, (5.0, 5.0)));
    }

    #[test]
    fn holding_still_is_a_right_click() {
        let mut t = Touch::default();
        t.event(1, Down, (5.0, 5.0), 0);
        let button = MouseButton::Right;
        let at = (5.0, 5.0);
        assert_eq!(
            t.long_press(),
            [true, false].map(|down| TouchOut::Button { button, down, at })
        );
        assert!(!t.pressing());
        // That was all this finger does.
        assert_eq!(t.event(1, Move, (80.0, 5.0), 0), []);
        assert_eq!(t.event(1, Up, (80.0, 5.0), 0), []);
        assert_eq!(t.long_press(), []);
    }

    #[test]
    fn one_finger_drags_from_where_it_landed() {
        let mut t = Touch::default();
        t.event(1, Down, (10.0, 10.0), 0);
        assert_eq!(
            t.event(1, Move, (30.0, 10.0), 0),
            [left(true, (10.0, 10.0)), TouchOut::Move((30.0, 10.0))]
        );
        assert_eq!(t.long_press(), []);
        assert_eq!(
            t.event(1, Move, (40.0, 20.0), 0),
            [TouchOut::Move((40.0, 20.0))]
        );
        assert_eq!(t.event(1, Up, (41.0, 20.0), 0), [left(false, (41.0, 20.0))]);
        assert_eq!(t.event(1, Down, (0.0, 0.0), 0), []); // and starts again
        assert!(t.pressing());
    }

    #[test]
    fn a_drag_always_lets_go_of_the_button() {
        for (finger, phase, at) in [
            (1, Cancel, (60.0, 0.0)),
            (2, Down, (50.0, 0.0)), // where the first finger is, not the second
        ] {
            let mut t = Touch::default();
            t.event(1, Down, (0.0, 0.0), 0);
            t.event(1, Move, (50.0, 0.0), 0);
            assert_eq!(t.event(finger, phase, (60.0, 0.0), 0), [left(false, at)]);
            assert_eq!(t.event(1, Move, (90.0, 0.0), 0), []);
        }
    }

    #[test]
    fn fingers_whose_end_never_comes_are_forgotten() {
        let mut t = Touch::default();
        t.event(1, Down, (0.0, 0.0), 0);
        t.event(1, Move, (50.0, 0.0), 0);
        assert_eq!(t.reset(), [left(false, (50.0, 0.0))]);
        assert_eq!(t.event(1, Up, (50.0, 0.0), 0), []);
        t.event(2, Down, (5.0, 5.0), 0);
        assert!(t.pressing());
        assert_eq!(t.reset(), []);
        assert!(!t.pressing());
    }

    #[test]
    fn two_fingers_scroll_and_never_click() {
        let mut t = Touch::default();
        t.event(1, Down, (0.0, 0.0), 0);
        // The pointer goes between them, where the wheel turns.
        assert_eq!(
            t.event(2, Down, (100.0, 0.0), 0),
            [TouchOut::Move((50.0, 0.0))]
        );
        assert!(!t.pressing());
        assert_eq!(
            t.event(1, Move, (0.0, 40.0), 0),
            [TouchOut::Scroll { dx: 0.0, dy: 20.0 }]
        );
        assert_eq!(
            t.event(2, Move, (100.0, 40.0), 0),
            [TouchOut::Scroll { dx: 0.0, dy: 20.0 }]
        );
        assert_eq!(t.event(1, Up, (0.0, 40.0), 0), []);
        assert_eq!(t.event(2, Move, (200.0, 40.0), 0), []);
        assert_eq!(t.event(2, Up, (200.0, 40.0), 0), []);
        // Three fingers do nothing.
        for finger in 1..=3 {
            t.event(finger, Down, (0.0, 0.0), 0);
        }
        assert_eq!(t.event(1, Move, (0.0, 50.0), 0), []);
    }

    #[test]
    fn a_cancelled_tap_does_nothing() {
        let mut t = Touch::default();
        t.event(1, Down, (0.0, 0.0), 0);
        assert_eq!(t.event(1, Cancel, (0.0, 0.0), 0), []);
        // Events of fingers that were never down here.
        assert_eq!(t.event(7, Move, (0.0, 0.0), 0), []);
        assert_eq!(t.event(7, Up, (0.0, 0.0), 0), []);
    }
}
