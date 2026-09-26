//! A horizontal bar with its reading written inside it, shared by the volume rows and
//! the load bars.

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;

pub const FILLED: char = '█';
pub const PARTIAL: char = '▍';
pub const EMPTY: char = '░';

/// The bar as characters, before the reading is laid over it.
///
/// 100% is full and anything above stays full (PipeWire goes up to 150%).
fn glyphs(percent: u16, width: usize) -> Vec<char> {
    if width == 0 {
        return Vec::new();
    }
    let ratio = (percent.min(100) as f32) / 100.0;
    let exact = ratio * width as f32;
    let full = exact.floor() as usize;
    let has_partial = full < width && (exact - full as f32) >= 0.5;

    let mut out: Vec<char> = Vec::with_capacity(width);
    out.extend(std::iter::repeat_n(FILLED, full.min(width)));
    if has_partial {
        out.push(PARTIAL);
    }
    out.extend(std::iter::repeat_n(EMPTY, width - out.len()));
    out
}

/// The bar with `label` centred **inside** it, exactly `columns` wide. An empty label
/// draws the bar alone.
///
/// Left of the bar the number would cost six columns and read as a separate field.
/// Over the bar it costs nothing, but the boundary between the
/// filled and empty parts can fall in the middle of the text - so the style is
/// decided per cell and equal runs are merged into spans afterwards, the same way
/// the workspace mini-map colours its rows.
pub fn spans<'a>(percent: u16, label: &str, colour: Color, columns: usize) -> Vec<Span<'a>> {
    let mut cells = glyphs(percent, columns);
    if cells.is_empty() {
        return Vec::new();
    }
    // Padded, so the reading does not run straight into the blocks either side of it.
    // Over the filled part the padding is knocked out with the rest and reads as more
    // fill; over the empty part it reads as breathing room.
    // An empty label is a bare bar, not two spaces of padding punched into it.
    let label: Vec<char> = if label.is_empty() {
        Vec::new()
    } else {
        format!(" {label} ").chars().collect()
    };
    // Where the filled part ends, so a cell can tell which side of it the text is on.
    let filled = cells
        .iter()
        .take_while(|c| **c == FILLED || **c == PARTIAL)
        .count();

    let start = columns.saturating_sub(label.len()) / 2;
    let mut over_fill = vec![false; columns];
    for (i, ch) in label.iter().enumerate() {
        let Some(cell) = cells.get_mut(start + i) else {
            break;
        };
        *cell = *ch;
        over_fill[start + i] = start + i < filled;
    }

    let plain = Style::default().fg(colour);
    // Text on top of the filled part is knocked out of it rather than drawn over it,
    // which needs no background colour of its own.
    let knockout = plain.add_modifier(Modifier::REVERSED);

    let mut spans: Vec<Span> = Vec::new();
    let mut run = String::new();
    let mut run_style = None;
    for (i, ch) in cells.into_iter().enumerate() {
        let style = if over_fill[i] { knockout } else { plain };
        if run_style != Some(style) {
            if let Some(previous) = run_style {
                spans.push(Span::styled(std::mem::take(&mut run), previous));
            }
            run_style = Some(style);
        }
        run.push(ch);
    }
    if let Some(style) = run_style {
        spans.push(Span::styled(run, style));
    }
    spans
}

#[cfg(test)]
mod tests {
    use super::*;

    const WIDTH: usize = 26;

    /// The bar's glyphs as a string, which is all the shape tests need.
    fn bar(percent: u16, width: usize) -> String {
        glyphs(percent, width).into_iter().collect()
    }

    fn drawn(percent: u16, label: &str, columns: usize) -> Vec<Span<'static>> {
        spans(percent, label, Color::Reset, columns)
    }

    #[test]
    fn bar_is_always_exactly_width() {
        for v in [0u16, 1, 35, 50, 99, 100, 150] {
            assert_eq!(bar(v, WIDTH).chars().count(), WIDTH, "percent {v}");
        }
    }

    #[test]
    fn zero_is_empty_and_hundred_is_full() {
        assert_eq!(bar(0, 8), "░░░░░░░░");
        assert_eq!(bar(100, 8), "████████");
    }

    /// PipeWire can exceed 100%; the bar saturates.
    #[test]
    fn above_hundred_saturates() {
        assert_eq!(bar(150, 8), bar(100, 8));
    }

    #[test]
    fn partial_block_appears_mid_step() {
        // At 8 columns, 50% is exactly 4 cells with no remainder.
        assert_eq!(bar(50, 8), "████░░░░");
        // At 8 columns, 56% is 4.48 cells; the 0.48 remainder is dropped.
        assert_eq!(bar(56, 8), "████░░░░");
        // At 8 columns, 57% is 4.56 cells; the remainder passes half, so ▍ appears.
        assert_eq!(bar(57, 8), "████▍░░░");
    }

    #[test]
    fn zero_width_does_not_panic() {
        assert_eq!(bar(50, 0), "");
        assert!(drawn(50, "50%", 0).is_empty());
    }

    /// Any label, however long, leaves the bar exactly its width.
    #[test]
    fn the_label_never_changes_the_width() {
        for label in [
            "",
            "7%",
            "9.1/16G",
            "a label far longer than the bar itself",
        ] {
            let text: String = drawn(40, label, 12)
                .iter()
                .map(|s| s.content.as_ref())
                .collect();
            assert_eq!(text.chars().count(), 12, "{label:?}");
        }
    }

    /// The text has to be legible on both sides of the boundary, which means the run
    /// that overlaps the filled part is knocked out of it and the rest is not.
    #[test]
    fn the_reading_is_knocked_out_of_the_filled_part_only() {
        // At 50% of 26 columns the fill ends at column 13, and ` 50% ` starts at 10 -
        // so the text straddles the boundary.
        let spans = drawn(50, "50%", WIDTH);
        let knocked: String = spans
            .iter()
            .filter(|s| s.style.add_modifier.contains(Modifier::REVERSED))
            .map(|s| s.content.as_ref())
            .collect();
        assert_eq!(knocked, " 50", "the part over the fill, padding included");
        let plain: String = spans
            .iter()
            .filter(|s| !s.style.add_modifier.contains(Modifier::REVERSED))
            .map(|s| s.content.as_ref())
            .collect();
        assert!(plain.contains('%'), "{plain:?} keeps the rest as it is");
    }

    #[test]
    fn an_empty_label_draws_the_bar_alone() {
        let text: String = drawn(50, "", 8)
            .iter()
            .map(|s| s.content.as_ref())
            .collect();
        assert_eq!(text, "████░░░░");
    }

    /// A reading entirely on the empty side is never knocked out.
    #[test]
    fn a_quiet_bar_keeps_the_reading_plain() {
        assert!(
            drawn(0, "0%", WIDTH)
                .iter()
                .all(|s| !s.style.add_modifier.contains(Modifier::REVERSED))
        );
    }
}
