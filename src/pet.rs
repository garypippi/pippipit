//! The pet: a slime that hops about in the rows above the workspaces.
//!
//! It is a state machine driven by time alone. Each step says when the next one is
//! due, and nothing wakes the event loop in between: a slime standing still for four
//! seconds costs one timer, not twenty frames. The choices it makes come from a
//! seeded generator, so a given seed replays the same walk.
//!
//! Music is the one outside input: a kick makes it bounce where it stands, a snare makes
//! it step a column to one side. When the music stops it goes back to idling.

use std::time::{Duration, Instant};

/// The shape the slime is drawn in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pose {
    Normal,
    /// Pressed flat, about to jump.
    Squash,
    /// In the air.
    Stretch,
    /// Melted into a puddle: dozing or asleep.
    Melt,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Facing {
    Left,
    Right,
}

/// How the slime looks right now: everything drawing needs besides its position.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Look {
    pub pose: Pose,
    pub facing: Facing,
    pub eyes_closed: bool,
    /// Asleep for the night, as opposed to a doze.
    pub asleep: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Act {
    /// Standing still. `rests` more blinks come before it moves on; `blink` is the
    /// short step with the eyes shut.
    Stand { rests: u8, blink: bool },
    /// Hopping one column at a time towards `target`. A hop is four frames: squash,
    /// two in the air (one column each), and the landing.
    Hop { target: u16, frame: u8 },
    /// A short doze in the day.
    Doze,
    /// Asleep until the night is over.
    Sleep,
    /// Bouncing to a kick: squashed, then on a strong kick in the air.
    Bounce { strong: bool, frame: u8 },
    /// Standing between hits, eyes open, until the music has gone quiet a while.
    Groove,
}

/// How long one hop frame stays on screen.
const HOP_FRAME: Duration = Duration::from_millis(200);
/// How long the eyes stay shut in a blink.
const BLINK: Duration = Duration::from_millis(150);
/// How often a sleeping slime checks whether the night is over.
const SLEEP_CHECK: Duration = Duration::from_secs(60);
/// How long a pet that is not on screen waits before it is looked at again.
const HIDDEN_WAIT: Duration = Duration::from_secs(5);
/// How long a bounce stays squashed, and how long it is in the air. Both together stay
/// under the shortest gap between beats, so each beat is seen whole.
const BOUNCE_SQUASH: Duration = Duration::from_millis(90);
const BOUNCE_AIR: Duration = Duration::from_millis(140);
/// How long without a hit before it stops dancing.
const GROOVE: Duration = Duration::from_secs(3);

pub struct Pet {
    rng: Rng,
    /// Columns from the left end of the room.
    x: u16,
    facing: Facing,
    act: Act,
    next: Instant,
}

impl Pet {
    pub fn new(seed: u64, now: Instant) -> Self {
        Self {
            rng: Rng::new(seed),
            x: 0,
            facing: Facing::Right,
            act: Act::Stand {
                rests: 1,
                blink: false,
            },
            next: now + Duration::from_secs(1),
        }
    }

    /// When the next step is due.
    pub fn next(&self) -> Instant {
        self.next
    }

    /// Columns from the left end of the room, never past `room`.
    pub fn x(&self, room: u16) -> u16 {
        self.x.min(room)
    }

    pub fn look(&self) -> Look {
        let (pose, eyes_closed) = match self.act {
            Act::Stand { blink, .. } => (Pose::Normal, blink),
            Act::Hop { frame: 0, .. } => (Pose::Squash, false),
            Act::Hop { frame: 1 | 2, .. } => (Pose::Stretch, false),
            Act::Hop { .. } => (Pose::Normal, false),
            Act::Doze | Act::Sleep => (Pose::Melt, true),
            Act::Bounce { frame: 0, .. } => (Pose::Squash, false),
            Act::Bounce { .. } => (Pose::Stretch, false),
            Act::Groove => (Pose::Normal, false),
        };
        Look {
            pose,
            facing: self.facing,
            eyes_closed,
            asleep: self.act == Act::Sleep,
        }
    }

    /// Put the next step off while the pet is not on screen, so a hidden pet does not
    /// wake the event loop five times a second.
    pub fn hold(&mut self, now: Instant) {
        self.next = now + HIDDEN_WAIT;
    }

    /// Bounce to a kick, whatever it was doing: music wakes it even at night.
    ///
    /// Returns whether the look changed, which is when a redraw is due.
    pub fn kick(&mut self, now: Instant, strong: bool, room: u16) -> bool {
        let before = (self.x, self.look());
        self.x = self.x.min(room);
        self.act = Act::Bounce { strong, frame: 0 };
        self.next = now + BOUNCE_SQUASH;
        before != (self.x, self.look())
    }

    /// Step to a snare. A bounce under way carries on from the new column; anything
    /// else gives way to standing in the groove.
    ///
    /// Returns whether the look or the position changed.
    pub fn snare(&mut self, now: Instant, room: u16) -> bool {
        let before = (self.x, self.look());
        self.x = self.x.min(room);
        self.sway(room);
        if !matches!(self.act, Act::Bounce { .. }) {
            self.act = Act::Groove;
            self.next = now + GROOVE;
        }
        before != (self.x, self.look())
    }

    /// Take the step that is due. `room` is how many columns the slime can move
    /// across (the area's width less its own), `night` whether it should be asleep.
    ///
    /// Returns whether the look or the position changed, which is when a redraw is due.
    pub fn step(&mut self, now: Instant, room: u16, night: bool) -> bool {
        let before = (self.x, self.look());
        self.x = self.x.min(room);
        let wait = match self.act {
            Act::Stand { rests, blink: true } => {
                self.act = Act::Stand {
                    rests,
                    blink: false,
                };
                self.rest()
            }
            Act::Stand {
                rests,
                blink: false,
            } if rests > 0 && !night => {
                self.act = Act::Stand {
                    rests: rests - 1,
                    blink: true,
                };
                BLINK
            }
            Act::Stand { .. } => self.decide(room, night),
            Act::Hop { target, frame } => {
                let target = target.min(room);
                match frame {
                    0 | 1 => {
                        self.x = self.toward(target);
                        self.act = Act::Hop {
                            target,
                            frame: frame + 1,
                        };
                    }
                    2 => self.act = Act::Hop { target, frame: 3 },
                    _ if self.x == target => return self.land(now, before),
                    _ => self.act = Act::Hop { target, frame: 0 },
                }
                HOP_FRAME
            }
            Act::Doze => {
                self.act = Act::Stand {
                    rests: 1,
                    blink: false,
                };
                self.rest()
            }
            Act::Bounce {
                strong: true,
                frame: 0,
            } => {
                self.act = Act::Bounce {
                    strong: true,
                    frame: 1,
                };
                BOUNCE_AIR
            }
            Act::Bounce { .. } => {
                self.act = Act::Groove;
                GROOVE
            }
            Act::Groove => {
                self.act = Act::Stand {
                    rests: 1,
                    blink: false,
                };
                self.rest()
            }
            Act::Sleep if night => SLEEP_CHECK,
            Act::Sleep => {
                self.act = Act::Stand {
                    rests: 1,
                    blink: false,
                };
                self.rest()
            }
        };
        self.next = now + wait;
        before != (self.x, self.look())
    }

    /// The landing that ends a walk: stand where it came down.
    fn land(&mut self, now: Instant, before: (u16, Look)) -> bool {
        self.act = Act::Stand {
            rests: self.rng.below(3) as u8,
            blink: false,
        };
        self.next = now + self.rest();
        before != (self.x, self.look())
    }

    /// What to do once the rests are over.
    fn decide(&mut self, room: u16, night: bool) -> Duration {
        if night {
            self.act = Act::Sleep;
            return SLEEP_CHECK;
        }
        if self.rng.below(4) == 0 {
            self.act = Act::Doze;
            return Duration::from_millis(5_000 + self.rng.below(15_000));
        }
        let target = self.rng.below(u64::from(room) + 1) as u16;
        if target == self.x {
            self.act = Act::Stand {
                rests: 1 + self.rng.below(2) as u8,
                blink: false,
            };
            return self.rest();
        }
        self.facing = if target > self.x {
            Facing::Right
        } else {
            Facing::Left
        };
        self.act = Act::Hop { target, frame: 0 };
        HOP_FRAME
    }

    /// One column the way it faces, now and then turning first, and always at a wall.
    fn sway(&mut self, room: u16) {
        let at_wall = match self.facing {
            Facing::Left => self.x == 0,
            Facing::Right => self.x >= room,
        };
        if at_wall || self.rng.below(4) == 0 {
            self.facing = match self.facing {
                Facing::Left => Facing::Right,
                Facing::Right => Facing::Left,
            };
        }
        self.x = match self.facing {
            Facing::Left => self.x.saturating_sub(1),
            Facing::Right => (self.x + 1).min(room),
        };
    }

    /// One column towards `target`.
    fn toward(&self, target: u16) -> u16 {
        match self.x.cmp(&target) {
            std::cmp::Ordering::Less => self.x + 1,
            std::cmp::Ordering::Greater => self.x - 1,
            std::cmp::Ordering::Equal => self.x,
        }
    }

    /// How long it stands with its eyes open between blinks.
    fn rest(&mut self) -> Duration {
        Duration::from_millis(1_500 + self.rng.below(2_500))
    }
}

/// xorshift64: enough to make the pet's choices look unplanned, and small enough not to
/// be worth a dependency.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        // Zero is xorshift's one fixed point.
        Self(seed.max(1))
    }

    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    /// A number in `0..n`, `n` above zero.
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs the pet from `seed` for `steps` steps, recording where it is and how it
    /// looks after each.
    fn walk(seed: u64, steps: usize, room: u16, night: bool) -> Vec<(u16, Look, Duration)> {
        let start = Instant::now();
        let mut pet = Pet::new(seed, start);
        let mut out = Vec::new();
        for _ in 0..steps {
            let now = pet.next();
            pet.step(now, room, night);
            out.push((pet.x(room), pet.look(), pet.next() - now));
        }
        out
    }

    /// The same seed replays the same walk: the pet has no input but time.
    #[test]
    fn a_seed_replays_the_same_walk() {
        assert_eq!(walk(7, 500, 29, false), walk(7, 500, 29, false));
        assert_ne!(walk(7, 500, 29, false), walk(8, 500, 29, false));
    }

    /// It never leaves the room, and it moves at most one column a step.
    #[test]
    fn it_stays_in_the_room_and_moves_a_column_at_a_time() {
        let steps = walk(3, 2000, 29, false);
        let mut last = 0;
        for &(x, _, _) in &steps {
            assert!(x <= 29);
            assert!(x.abs_diff(last) <= 1, "{last} -> {x}");
            last = x;
        }
        assert!(steps.iter().any(|&(x, _, _)| x > 10), "it does get about");
    }

    /// Every step is due later than the one before, and a still slime waits long:
    /// only a hop or a blink comes round quickly.
    #[test]
    fn the_next_step_is_always_ahead_and_short_only_while_moving() {
        for (_, look, wait) in walk(5, 2000, 29, false) {
            assert!(wait > Duration::ZERO);
            if wait < Duration::from_secs(1) {
                assert!(
                    look.pose != Pose::Melt,
                    "a melted slime has nothing to animate: {look:?}"
                );
            }
        }
    }

    /// At night it falls asleep and then only checks the hour once a minute.
    #[test]
    fn at_night_it_sleeps_and_wakes_rarely() {
        let steps = walk(1, 50, 29, true);
        let tail = &steps[10..];
        assert!(tail.iter().all(|&(_, look, _)| look.asleep));
        assert!(tail.iter().all(|&(_, _, wait)| wait == SLEEP_CHECK));
    }

    /// When the night ends it gets up.
    #[test]
    fn it_wakes_when_the_night_is_over() {
        let start = Instant::now();
        let mut pet = Pet::new(1, start);
        for _ in 0..10 {
            pet.step(pet.next(), 29, true);
        }
        assert!(pet.look().asleep);
        pet.step(pet.next(), 29, false);
        assert!(!pet.look().asleep);
    }

    /// A room that shrinks under the slime pulls it back in rather than drawing it
    /// past the edge.
    #[test]
    fn a_shrunk_room_pulls_it_back() {
        let start = Instant::now();
        let mut pet = Pet::new(9, start);
        pet.x = 20;
        assert_eq!(pet.x(5), 5);
        pet.step(pet.next(), 5, false);
        assert!(pet.x(5) <= 5);
    }

    /// Hits a quarter of a second apart, kick and snare by turns as a backbeat would
    /// send them, then silence.
    fn dance(pet: &mut Pet, start: Instant, hits: u32, room: u16) -> Instant {
        let mut now = start;
        for i in 0..hits {
            let hit_at = start + Duration::from_millis(250 * u64::from(i));
            while pet.next() <= hit_at {
                now = pet.next();
                pet.step(now, room, false);
            }
            now = hit_at;
            match i % 4 {
                0 => pet.kick(now, true, room),
                2 => pet.kick(now, false, room),
                _ => pet.snare(now, room),
            };
        }
        now
    }

    /// A kick squashes it at once and a strong one then lifts it, all where it stands;
    /// between hits it stands with its eyes open.
    #[test]
    fn a_kick_bounces_it_in_place() {
        let start = Instant::now();
        let mut pet = Pet::new(2, start);
        pet.x = 10;
        assert!(pet.kick(start, true, 29));
        assert_eq!(pet.look().pose, Pose::Squash);
        assert_eq!(pet.next(), start + BOUNCE_SQUASH);

        pet.step(pet.next(), 29, false);
        assert_eq!(pet.look().pose, Pose::Stretch);

        pet.step(pet.next(), 29, false);
        assert_eq!(pet.look().pose, Pose::Normal);
        assert!(!pet.look().eyes_closed);
        assert_eq!(pet.x(29), 10);

        pet.kick(pet.next(), false, 29);
        pet.step(pet.next(), 29, false);
        assert_eq!(
            pet.look().pose,
            Pose::Normal,
            "a weak kick does not lift it"
        );
    }

    /// A snare moves it a column, whether it is standing or mid-bounce, and a bounce
    /// goes on from there.
    #[test]
    fn a_snare_steps_it_aside() {
        let start = Instant::now();
        let mut pet = Pet::new(2, start);
        pet.x = 10;
        assert!(pet.snare(start, 29));
        assert_eq!(pet.x(29).abs_diff(10), 1);
        assert_eq!(pet.look().pose, Pose::Normal);
        assert_eq!(pet.next(), start + GROOVE);

        let x = pet.x(29);
        pet.kick(start, true, 29);
        pet.snare(start, 29);
        assert_eq!(pet.x(29).abs_diff(x), 1);
        assert_eq!(pet.look().pose, Pose::Squash, "still bouncing");
    }

    /// Against a wall, a snare turns it round instead of pushing it out.
    #[test]
    fn a_snare_at_a_wall_turns_it_round() {
        let start = Instant::now();
        let mut pet = Pet::new(2, start);
        pet.x = 5;
        pet.facing = Facing::Right;
        pet.snare(start, 5);
        assert_eq!(pet.x(5), 4);
        assert_eq!(pet.look().facing, Facing::Left);
    }

    /// Dancing, it stays in the room, and some time after the last beat it idles again.
    #[test]
    fn it_dances_in_the_room_and_stops_when_the_music_does() {
        let start = Instant::now();
        let mut pet = Pet::new(6, start);
        let end = dance(&mut pet, start, 200, 5);
        assert!(pet.x(5) <= 5);
        let mut now = end;
        while now < end + GROOVE + Duration::from_secs(1) {
            now = pet.next();
            pet.step(now, 5, false);
            assert!(pet.x(5) <= 5);
        }
        assert!(matches!(
            pet.act,
            Act::Stand { .. } | Act::Hop { .. } | Act::Doze
        ));
    }

    /// Music wakes it at night; once the music stops it goes back to sleep.
    #[test]
    fn music_wakes_it_at_night() {
        let start = Instant::now();
        let mut pet = Pet::new(1, start);
        for _ in 0..10 {
            pet.step(pet.next(), 29, true);
        }
        assert!(pet.look().asleep);
        pet.kick(pet.next(), true, 29);
        assert!(!pet.look().asleep);
        for _ in 0..20 {
            pet.step(pet.next(), 29, true);
        }
        assert!(pet.look().asleep);
    }

    /// With no room it stays put and never tries to hop.
    #[test]
    fn with_no_room_it_never_hops() {
        for (x, look, _) in walk(4, 300, 0, false) {
            assert_eq!(x, 0);
            assert!(!matches!(look.pose, Pose::Squash | Pose::Stretch));
        }
    }
}
