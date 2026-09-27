//! Drawing the pet: a slime in half blocks, three rows tall.
//!
//! Each row of cells carries two rows of pixels, `▀` and `▄` choosing which is lit.
//! The eyes are pixels left unlit, so they show the terminal's own background and
//! need no colour of their own. Without a Nerd Font the slime falls back to ASCII,
//! as every other glyph in the panel does.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Style;

use crate::pet::{Facing, Look, Pose};

use super::draw::set;
use super::theme::Theme;

/// Rows the slime takes, in either drawing.
pub const ROWS: u16 = 3;

/// Columns the slime takes. The room it hops about in is the area less this.
pub fn width(nerd_font: bool) -> u16 {
    if nerd_font { 10 } else { 6 }
}

// Six rows of pixels each, facing right. `g` is lit, `e` an eye (lit when the eyes
// are shut), `.` unlit.
const NORMAL: [&str; 6] = [
    "..........",
    "...gggg...",
    "..gggggg..",
    ".gggegegg.",
    ".gggggggg.",
    "gggggggggg",
];
const SQUASH: [&str; 6] = [
    "..........",
    "..........",
    "..gggggg..",
    ".ggggegegg",
    "gggggggggg",
    "gggggggggg",
];
const STRETCH: [&str; 6] = [
    "...gggg...",
    "..gggggg..",
    "..ggegeg..",
    "..gggggg..",
    "...gggg...",
    "..........",
];
const MELT: [&str; 6] = [
    "..........",
    "..........",
    "..........",
    "...gggg...",
    ".gggggggg.",
    "gggggggggg",
];

// The ASCII drawing, facing right, `o` an eye.
const ASCII_NORMAL: [&str; 3] = [" .--. ", "( o o)", "'----'"];
const ASCII_SQUASH: [&str; 3] = ["      ", " .--. ", "(_o_o)"];
const ASCII_STRETCH: [&str; 3] = [" .--. ", "( o o)", " '--' "];
const ASCII_MELT: [&str; 3] = ["      ", " .--. ", "(____)"];

/// Draw the slime `x` columns into `area`, its bottom row on the area's bottom row.
pub fn draw(buf: &mut Buffer, area: Rect, x: u16, look: Look, theme: &Theme) {
    let body = Style::default().fg(theme.accent);
    let left = area.x + x;
    let top = area.y + area.height.saturating_sub(ROWS);
    let rows = if theme.nerd_font {
        half_blocks(look)
    } else {
        ascii(look)
    };
    for (dy, row) in rows.iter().enumerate() {
        for (dx, symbol) in row.iter().enumerate() {
            if *symbol != " " {
                set(buf, left + dx as u16, top + dy as u16, symbol, body);
            }
        }
    }
    if look.asleep {
        let z = Style::default().fg(theme.dim);
        let zx = left + width(theme.nerd_font);
        if zx < area.right() {
            set(buf, zx, top, "z", z);
        }
    }
}

/// The slime as three rows of cells, one symbol each.
fn half_blocks(look: Look) -> Vec<Vec<&'static str>> {
    let pixels = match look.pose {
        Pose::Normal => NORMAL,
        Pose::Squash => SQUASH,
        Pose::Stretch => STRETCH,
        Pose::Melt => MELT,
    };
    let lit = |c: u8| c == b'g' || (c == b'e' && look.eyes_closed);
    pixels
        .chunks(2)
        .map(|pair| {
            let (upper, lower) = (pair[0].as_bytes(), pair[1].as_bytes());
            let mut row: Vec<_> = (0..upper.len())
                .map(|i| match (lit(upper[i]), lit(lower[i])) {
                    (true, true) => "█",
                    (true, false) => "▀",
                    (false, true) => "▄",
                    (false, false) => " ",
                })
                .collect();
            if look.facing == Facing::Left {
                row.reverse();
            }
            row
        })
        .collect()
}

fn ascii(look: Look) -> Vec<Vec<&'static str>> {
    let rows = match look.pose {
        Pose::Normal => ASCII_NORMAL,
        Pose::Squash => ASCII_SQUASH,
        Pose::Stretch => ASCII_STRETCH,
        Pose::Melt => ASCII_MELT,
    };
    rows.iter()
        .map(|row| {
            let mut cells: Vec<&'static str> = row
                .char_indices()
                .map(|(i, c)| match c {
                    'o' if look.eyes_closed => "-",
                    _ => &row[i..i + c.len_utf8()],
                })
                .collect();
            if look.facing == Facing::Left {
                cells.reverse();
                for cell in &mut cells {
                    *cell = match *cell {
                        "(" => ")",
                        ")" => "(",
                        other => other,
                    };
                }
            }
            cells
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn look(pose: Pose, facing: Facing, eyes_closed: bool) -> Look {
        Look {
            pose,
            facing,
            eyes_closed,
            asleep: false,
        }
    }

    fn text(rows: &[Vec<&str>]) -> Vec<String> {
        rows.iter().map(|r| r.concat()).collect()
    }

    /// The eyes are holes in the body, and a blink fills them in.
    #[test]
    fn the_eyes_are_holes_that_a_blink_fills() {
        let open = text(&half_blocks(look(Pose::Normal, Facing::Right, false)));
        let shut = text(&half_blocks(look(Pose::Normal, Facing::Right, true)));
        assert_eq!(open[1], " ▄██▀█▀█▄ ");
        assert_eq!(shut[1], " ▄██████▄ ");
        assert_eq!(open[0], shut[0]);
    }

    /// Facing left is the mirror image.
    #[test]
    fn facing_left_mirrors_it() {
        let right = text(&half_blocks(look(Pose::Squash, Facing::Right, false)));
        let left = text(&half_blocks(look(Pose::Squash, Facing::Left, false)));
        for (r, l) in right.iter().zip(&left) {
            assert_eq!(*r, l.chars().rev().collect::<String>());
        }
    }

    /// Every drawing is as wide as `width` says, in both glyph sets.
    #[test]
    fn every_pose_is_as_wide_as_width_says() {
        for pose in [Pose::Normal, Pose::Squash, Pose::Stretch, Pose::Melt] {
            for rows in [
                half_blocks(look(pose, Facing::Left, false)),
                ascii(look(pose, Facing::Left, false)),
            ] {
                assert_eq!(rows.len(), ROWS as usize);
                let w = rows[0].len();
                assert!(w == 10 || w == 6);
                assert!(rows.iter().all(|r| r.len() == w));
            }
        }
    }

    /// In the two-pane layout it stands on the workspace strip, right of the clock, in
    /// the three rows above the pills; the plain clock leaves it no room.
    #[test]
    fn it_stands_on_the_strip_beside_the_block_clock() {
        use crate::config::ClockStyle;
        use crate::ui::hit::HitMap;
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let mut state = crate::ui::tests::sample_state();
        state.pet = Some(crate::pet::Pet::new(1, std::time::Instant::now()));
        let mut hits = HitMap::default();
        let mut terminal = Terminal::new(TestBackend::new(145, 18)).unwrap();
        terminal
            .draw(|f| crate::ui::draw(f, &state, &mut hits))
            .unwrap();
        let area = hits.pet.expect("the pet has room in two panes");
        // Under the top border: the blank row and the clock's first two.
        assert_eq!((area.y, area.height), (1, ROWS));
        let b = terminal.backend().buffer();
        let slime: Vec<String> = (area.y..area.bottom())
            .map(|y| {
                (area.x..area.x + width(true))
                    .map(|x| b[(x, y)].symbol())
                    .collect()
            })
            .collect();
        assert_eq!(
            slime,
            text(&half_blocks(state.pet.as_ref().unwrap().look()))
        );
        // Nothing outside its rows changes: the pills below stay as they were.
        let with_pet = b.clone();
        let pet = state.pet.take();
        terminal
            .draw(|f| crate::ui::draw(f, &state, &mut hits))
            .unwrap();
        let without = terminal.backend().buffer();
        for y in 0..18 {
            for x in 0..145 {
                if !area.contains((x, y).into()) {
                    assert_eq!(with_pet[(x, y)], without[(x, y)], "({x}, {y})");
                }
            }
        }
        assert_eq!(hits.pet, None, "no pet, no room kept for it");

        state.pet = pet;
        state.config.clock.style = ClockStyle::Plain;
        terminal
            .draw(|f| crate::ui::draw(f, &state, &mut hits))
            .unwrap();
        assert_eq!(hits.pet, None);
    }

    /// The ASCII slime turns round with its brackets the right way out.
    #[test]
    fn the_ascii_slime_turns_round() {
        let right = text(&ascii(look(Pose::Normal, Facing::Right, false)));
        let left = text(&ascii(look(Pose::Normal, Facing::Left, true)));
        assert_eq!(right[1], "( o o)");
        assert_eq!(left[1], "(- - )");
    }
}
