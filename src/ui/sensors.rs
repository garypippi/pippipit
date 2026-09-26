//! The system panel: load bars for CPU, memory, GPU and VRAM, a trend row for the
//! temperatures that asked for one, and the rest of the temperatures packed into rows.
//!
//! How many sensors exist depends on the system and its kernel config. The count is
//! never assumed; whatever is found flows into the rows.
//!
//! A reading named in `[sensors] sparkline` gets a row of its own, and the trend takes
//! what is left of it. Beside the value it would get eight columns, forty seconds of a
//! five minute history - too narrow to read a shape in.

use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};

use crate::config::SensorsConfig;
use crate::sources::load::Usage;
use crate::sources::sensors::Reading;
use crate::store::{LoadStore, SensorStore};
use crate::ui::meter;
use crate::ui::slot::{DrawCtx, Measure, Rendered, Slot, priority};
use crate::ui::theme::{Part, Theme};
use crate::util::sparkline::Scale;
use crate::util::text::width as text_width;

/// The trend is read as a shape, so the scale is linear and the floor is five degrees:
/// without it a half-degree wobble would swing across the full height.
const TREND: Scale = Scale::Linear { min_range: 5.0 };

/// The pane's left margin, shared with everything else on screen.
const INDENT: usize = 2;
/// Columns the group heading gets.
const GROUP_WIDTH: usize = 5;
/// Columns the reading gets, right-aligned. `100°C` is five.
const VALUE_WIDTH: usize = 5;

/// Below this fraction of `warn`, a sensor is cool enough not to be worth looking at.
///
/// The thresholds were only ever used as a switch, so 35°C and 74°C drew identically
/// and nothing said how much headroom was left until the moment it ran out. This is
/// the cheapest thing that fixes it: one more step, no extra columns, and the palette
/// stays the four named colours (interpolating between them would need RGB).
const COOL: f32 = 0.6;

/// Columns the label field of the trend rows gets: the longest of their labels and a
/// space, or nothing when every one of them is empty. With no labels the reading sits
/// straight after the group, its digits under the load bars' readings.
fn label_width(readings: &[&Reading]) -> usize {
    match readings.iter().map(|r| text_width(&r.label)).max() {
        None | Some(0) => 0,
        Some(longest) => longest + 1,
    }
}

/// The sparkline's width on a trend row, given the panel and the label field.
///
/// Derived rather than fixed, the same way the network one is: a narrower pane has to
/// shrink, and there is no point asking for more samples than the ring keeps.
fn trend_width(width: u16, label_width: usize, history_len: usize) -> usize {
    let prefix = INDENT + GROUP_WIDTH + label_width + VALUE_WIDTH + 2;
    (width as usize)
        .saturating_sub(prefix + INDENT)
        .min(history_len)
}

/// Which readings get a row of their own.
///
/// `first_in_group` is worked out over the **whole** list, because that is what the
/// `sparkline` setting means by a group name - the row that carries the heading.
fn wants_trend(config: &SensorsConfig, readings: &[Reading]) -> Vec<bool> {
    let mut prev: Option<&str> = None;
    readings
        .iter()
        .map(|r| {
            let first = prev != Some(r.group.as_str());
            prev = Some(&r.group);
            config.wants_sparkline(&r.group, &r.key, first)
        })
        .collect()
}

/// The colour of a reading, by how close it is to its own limit.
fn value_color(reading: &Reading, theme: &Theme) -> ratatui::style::Color {
    if reading.is_crit() {
        theme.crit
    } else if reading.is_warn() {
        theme.warn
    } else if reading.celsius < reading.warn * COOL {
        // Cool enough to skip over. Many sensors have no threshold in sysfs (six of ten
        // on the reference machine) and fall back to the configured 75/90, so this step
        // is as much of a guess as the switch it extends - but no more of one.
        theme.dim
    } else {
        theme.text
    }
}

/// One trend row: the reading, then its history across the rest of the panel.
fn trend_row<'a>(
    view: &SensorSlot,
    theme: &Theme,
    reading: &Reading,
    heading: bool,
    label_width: usize,
    width: u16,
) -> Line<'a> {
    let spark = trend_width(width, label_width, view.history_len);
    let drawn = view
        .sensors
        .history
        .get(&reading.key)
        .map(|r| r.render(spark, TREND))
        .unwrap_or_default();
    Line::from(vec![
        Span::styled(
            format!(
                "{}{:<GROUP_WIDTH$}",
                " ".repeat(INDENT),
                if heading { reading.group.as_str() } else { "" }
            ),
            Style::default().fg(theme.dim),
        ),
        Span::styled(
            format!("{:<label_width$}", reading.label),
            Style::default().fg(theme.text),
        ),
        Span::styled(
            format!("{:>VALUE_WIDTH$}", format!("{:.0}°C", reading.celsius)),
            Style::default().fg(value_color(reading, theme)),
        ),
        // Padding a short series out to the field is the caller's job: `render` gives
        // one character per sample, so the columns would shift as the ring filled.
        Span::styled(
            format!("  {drawn:<spark$}"),
            Style::default().fg(theme.sparkline),
        ),
    ])
}

/// Columns a load bar's name gets. `VRAM` is four.
const BAR_NAME_WIDTH: usize = 5;
/// Columns the reading left of a bar gets, right-aligned: `100%`, `14.3`.
const BAR_VALUE_WIDTH: usize = 4;
/// Columns the size right of a memory bar gets: `62G`, `128G`. A percentage bar leaves
/// it blank, so the bars above and below each other start and end in the same columns.
const BAR_TOTAL_WIDTH: usize = 4;
/// What a bar row spends besides the bar: margin, name, reading and a space, a space
/// and the size, and the margin on the right.
const BAR_CHROME: usize =
    INDENT + BAR_NAME_WIDTH + BAR_VALUE_WIDTH + 1 + 1 + BAR_TOTAL_WIDTH + INDENT;
/// The narrowest bar worth drawing side by side with another.
const MIN_BAR: usize = 8;
/// Columns between two temperatures on a packed row.
const CELL_GAP: usize = 3;

/// Bytes as gibibytes, one decimal below a hundred and none above: `9.1`, `124`.
fn gib(bytes: u64) -> String {
    let gib = bytes as f64 / (1u64 << 30) as f64;
    if gib < 100.0 {
        format!("{gib:.1}")
    } else {
        format!("{gib:.0}")
    }
}

/// What a bar says: how full it is, the reading left of it, and the size right of it.
struct Bar {
    name: &'static str,
    percent: u16,
    value: String,
    total: String,
}

impl Bar {
    /// A share in percent. `None` is a value the source could not give, read as `-`.
    fn percent(name: &'static str, percent: Option<u16>) -> Self {
        Self {
            name,
            percent: percent.unwrap_or(0),
            value: percent.map_or("-".into(), |p| format!("{p}%")),
            total: String::new(),
        }
    }

    /// Memory: gibibytes in use left of the bar, and the size with its unit right of it.
    fn usage(name: &'static str, usage: Option<Usage>) -> Self {
        let Some(usage) = usage else {
            return Self::percent(name, None);
        };
        Self {
            name,
            percent: usage.percent(),
            value: gib(usage.used),
            total: format!("{:.0}G", usage.total as f64 / (1u64 << 30) as f64),
        }
    }

    /// The bar in `width` columns, margins included.
    fn spans<'a>(&self, theme: &Theme, width: usize) -> Vec<Span<'a>> {
        let bar = width.saturating_sub(BAR_CHROME);
        let mut spans = vec![
            Span::styled(
                format!("{}{:<BAR_NAME_WIDTH$}", " ".repeat(INDENT), self.name),
                Style::default().fg(theme.dim),
            ),
            Span::styled(
                format!("{:>BAR_VALUE_WIDTH$} ", self.value),
                Style::default().fg(theme.text),
            ),
        ];
        spans.extend(meter::spans(self.percent, "", theme.accent, bar));
        spans.push(Span::styled(
            format!(" {:<BAR_TOTAL_WIDTH$}", self.total),
            Style::default().fg(theme.dim),
        ));
        spans.push(Span::raw(" ".repeat(INDENT)));
        spans
    }
}

/// The four load bars: CPU over memory on the left, GPU over VRAM on the right, or all
/// four stacked when the panel is too narrow for two. A machine without a GPU that
/// reports its load gets no GPU bars rather than two empty ones.
fn bar_rows<'a>(load: &LoadStore, theme: &Theme, width: u16) -> Vec<Line<'a>> {
    let width = width as usize;
    let mut bars = vec![
        Bar::percent("CPU", load.cpu),
        Bar::usage("MEM", load.memory),
    ];
    if let Some(gpu) = load.gpu {
        bars.push(Bar::percent("GPU", gpu.busy));
        bars.push(Bar::usage("VRAM", Some(gpu.vram)));
    }

    let half = width / 2;
    if half < BAR_CHROME + MIN_BAR {
        return bars
            .iter()
            .map(|bar| Line::from(bar.spans(theme, width)))
            .collect();
    }
    let (left, right) = bars.split_at(2);
    left.iter()
        .enumerate()
        .map(|(i, bar)| {
            let mut spans = bar.spans(theme, half);
            if let Some(bar) = right.get(i) {
                spans.extend(bar.spans(theme, width - half));
            }
            Line::from(spans)
        })
        .collect()
}

/// One temperature on a packed row: heading, label and reading, as spans.
///
/// Three of them, not one: the heading and the label name the thing and the reading is
/// the thing. Drawn as a single span they shared a colour, so a sensor going over its
/// limit turned its own name yellow along with the number.
fn cell_spans<'a>(theme: &Theme, reading: &Reading, heading: bool) -> Vec<Span<'a>> {
    let mut spans = Vec::new();
    // An empty group or label is left out along with its space.
    if heading && !reading.group.is_empty() {
        spans.push(Span::styled(
            format!("{} ", reading.group),
            Style::default().fg(theme.dim),
        ));
    }
    if !reading.label.is_empty() {
        spans.push(Span::styled(
            format!("{} ", reading.label),
            Style::default().fg(theme.text),
        ));
    }
    spans.push(Span::styled(
        format!("{:.0}°C", reading.celsius),
        Style::default().fg(value_color(reading, theme)),
    ));
    spans
}

fn cell_width(theme: &Theme, reading: &Reading, heading: bool) -> usize {
    cell_spans(theme, reading, heading)
        .iter()
        .map(|span| text_width(&span.content))
        .sum()
}

/// The temperatures that have no trend row, packed left to right and wrapped at the
/// panel's margin.
///
/// Packed rather than laid out in fixed columns: under the load bars and the trends
/// there is room for one row, and four readings side by side only fit at the width
/// they actually need. A group's name is written once, on the first of its readings in
/// a row - a row that starts in the middle of a group names it again.
fn packed_rows<'a>(theme: &Theme, readings: &[&Reading], width: u16) -> Vec<Line<'a>> {
    let room = (width as usize).saturating_sub(INDENT + INDENT);
    let mut rows: Vec<Line<'a>> = Vec::new();
    let mut row: Vec<Span<'a>> = Vec::new();
    let mut used = 0usize;
    let mut prev: Option<&str> = None;
    for reading in readings {
        let mut heading = prev != Some(reading.group.as_str());
        let mut cell = cell_width(theme, reading, heading);
        if used > 0 && used + CELL_GAP + cell > room {
            rows.push(Line::from(std::mem::take(&mut row)));
            used = 0;
            heading = true;
            cell = cell_width(theme, reading, heading);
        }
        if used == 0 {
            row.push(Span::raw(" ".repeat(INDENT)));
        } else {
            row.push(Span::raw(" ".repeat(CELL_GAP)));
            used += CELL_GAP;
        }
        row.extend(cell_spans(theme, reading, heading));
        used += cell;
        prev = Some(&reading.group);
    }
    if !row.is_empty() {
        rows.push(Line::from(row));
    }
    rows
}

/// What the system panel reads.
pub struct SensorSlot<'a> {
    pub sensors: &'a SensorStore,
    pub load: &'a LoadStore,
    pub config: &'a SensorsConfig,
    pub history_len: usize,
}

impl Slot for SensorSlot<'_> {
    fn part(&self) -> Part {
        Part::Sensors
    }

    /// Two bar rows, two trend rows and one packed row at the reference size, and
    /// whatever the readings need below that.
    fn measure(&self, width: u16) -> Measure {
        let rows = self.lines(&Theme::default(), width).len() as u16;
        Measure {
            min: 1,
            preferred: rows,
            priority: priority::SENSORS,
        }
    }

    fn render(&self, ctx: &DrawCtx, area: Rect) -> Rendered<'static> {
        Rendered::new(self.lines(ctx.theme, area.width))
    }
}

impl SensorSlot<'_> {
    fn lines<'a>(&self, theme: &Theme, width: u16) -> Vec<Line<'a>> {
        let mut out = bar_rows(self.load, theme, width);

        if let Some(err) = &self.sensors.error
            && self.sensors.latest.is_empty()
        {
            out.push(Line::styled(
                format!("  sensors unavailable: {err}"),
                Style::default().fg(theme.dim),
            ));
            return out;
        }
        if self.sensors.latest.is_empty() {
            out.push(Line::styled(
                "  no temperature sensors found",
                Style::default().fg(theme.dim),
            ));
            return out;
        }

        let trended = wants_trend(self.config, &self.sensors.latest);
        let trends: Vec<&Reading> = self
            .sensors
            .latest
            .iter()
            .zip(&trended)
            .filter(|(_, trend)| **trend)
            .map(|(reading, _)| reading)
            .collect();
        let labels = label_width(&trends);
        let mut prev: Option<&str> = None;
        for (reading, trend) in self.sensors.latest.iter().zip(&trended) {
            if !trend {
                continue;
            }
            let heading = prev != Some(reading.group.as_str());
            prev = Some(&reading.group);
            out.push(trend_row(self, theme, reading, heading, labels, width));
        }

        // The packed rows work out their headings again over what is left: with
        // `GPU Edge` promoted to a trend, `Hotspot` is the first `GPU` they see and
        // has to carry the name.
        let rest: Vec<&Reading> = self
            .sensors
            .latest
            .iter()
            .zip(&trended)
            .filter(|(_, trend)| !**trend)
            .map(|(reading, _)| reading)
            .collect();
        out.extend(packed_rows(theme, &rest, width));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sources::load::{CpuTimes, Gpu, Load};
    use crate::util::sparkline::Ring;

    fn reading(group: &str, label: &str) -> Reading {
        Reading {
            key: format!("{group}/{label}"),
            group: group.to_string(),
            label: label.to_string(),
            celsius: 42.0,
            warn: 75.0,
            crit: 90.0,
        }
    }

    /// Nine sensors, in the order the source reports them.
    fn nine() -> Vec<Reading> {
        vec![
            reading("CPU", "Package"),
            reading("GPU", "Edge"),
            reading("GPU", "Hotspot"),
            reading("GPU", "VRAM"),
            reading("WiFi", "Adapter"),
            reading("NVMe", "Drive"),
            reading("MB", "CPU"),
            reading("MB", "Motherboard"),
            reading("MB", "VRM"),
        ]
    }

    fn store_with(readings: Vec<Reading>) -> SensorStore {
        let mut store = SensorStore::default();
        for r in &readings {
            let ring = store
                .history
                .entry(r.key.clone())
                .or_insert_with(|| Ring::new(60));
            for _ in 0..60 {
                ring.push(r.celsius);
            }
        }
        store.latest = readings;
        store
    }

    const GIB: u64 = 1 << 30;

    /// A machine at work: some CPU, some memory, and an amdgpu card.
    fn busy() -> LoadStore {
        let mut load = LoadStore::default();
        load.apply(Load {
            cpu: Some(CpuTimes { busy: 0, total: 0 }),
            ..Load::default()
        });
        load.apply(Load {
            cpu: Some(CpuTimes {
                busy: 23,
                total: 100,
            }),
            memory: Some(Usage {
                used: 12 * GIB,
                total: 31 * GIB,
            }),
            gpu: Some(Gpu {
                busy: Some(45),
                vram: Usage {
                    used: 9 * GIB + GIB / 10,
                    total: 16 * GIB,
                },
            }),
        });
        load
    }

    fn lines_of(lines: &[Line<'_>]) -> Vec<String> {
        lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    fn text_with(
        store: &SensorStore,
        load: &LoadStore,
        config: &SensorsConfig,
        width: u16,
    ) -> Vec<String> {
        let slot = SensorSlot {
            sensors: store,
            load,
            config,
            history_len: 60,
        };
        lines_of(&slot.lines(&Theme::default(), width))
    }

    /// The temperatures only. With no GPU there are two bar rows at any width, CPU
    /// and memory, side by side or stacked.
    fn text(store: &SensorStore, config: &SensorsConfig, width: u16) -> Vec<String> {
        let mut rows = text_with(store, &LoadStore::default(), config, width);
        rows.drain(..2);
        rows
    }

    /// The point of the change: the trend was eight columns, which is forty seconds of
    /// a five minute history at the default tick. On its own row it gets the panel.
    #[test]
    fn a_trend_row_gives_the_sparkline_the_rest_of_the_panel() {
        assert_eq!(trend_width(70, 11, 60), 43);
        // Never more samples than the ring keeps.
        assert_eq!(trend_width(70, 11, 20), 20);
        // A narrow panel shrinks instead of overflowing.
        assert_eq!(trend_width(30, 11, 60), 3);
        assert_eq!(trend_width(20, 11, 60), 0);
    }

    /// Only the readings `[sensors] sparkline` names get a row; the rest are packed
    /// below. The default names the two group headings, `CPU` and `GPU`.
    #[test]
    fn only_the_named_readings_get_a_row_of_their_own() {
        let rows = text(&store_with(nine()), &SensorsConfig::default(), 70);
        assert!(rows[0].starts_with("  CPU  Package"), "{:?}", rows[0]);
        assert!(rows[1].starts_with("  GPU  Edge"), "{:?}", rows[1]);
        for row in &rows[..2] {
            assert!(row.contains('▄') || row.contains('▅'), "a trend: {row:?}");
        }
        // Two trend rows, and seven readings packed into two more.
        assert_eq!(rows.len(), 4, "{rows:#?}");
    }

    /// With `GPU Edge` promoted to a row, `Hotspot` is the first `GPU` the packed rows
    /// see and has to carry the heading - otherwise the group loses its name entirely.
    #[test]
    fn the_packed_rows_work_out_their_own_headings() {
        let rows = text(&store_with(nine()), &SensorsConfig::default(), 70);
        assert!(
            rows[2].starts_with("  GPU Hotspot 42°C   VRAM 42°C   WiFi Adapter"),
            "{:?}",
            rows[2]
        );
    }

    /// Every packed row stays inside the panel's margins, and a row that starts in
    /// the middle of a group names the group again.
    #[test]
    fn a_packed_row_wraps_inside_the_margin_and_names_its_group() {
        let config = SensorsConfig {
            sparkline: Vec::new(),
            ..SensorsConfig::default()
        };
        let readings = vec![
            reading("MB", "CPU"),
            reading("MB", "Motherboard"),
            reading("MB", "VRM"),
        ];
        let rows = text(&store_with(readings), &config, 36);
        assert_eq!(rows, ["  MB CPU 42°C   Motherboard 42°C", "  MB VRM 42°C"]);
    }

    /// A group nobody asked for gets no row, and asking for none leaves only the
    /// packed rows.
    #[test]
    fn a_panel_can_have_no_trends_at_all() {
        let config = SensorsConfig {
            sparkline: Vec::new(),
            ..SensorsConfig::default()
        };
        let rows = text(&store_with(nine()), &config, 70);
        assert_eq!(rows.len(), 3, "nine readings packed: {rows:#?}");
        assert!(rows[0].starts_with("  CPU Package"), "{:?}", rows[0]);
        assert!(!rows[0].contains('▄'), "no trend anywhere: {:?}", rows[0]);
    }

    /// CPU over memory, GPU over VRAM. The reading is left of the bar and a memory
    /// bar's size right of it, and every row is exactly the panel's width.
    #[test]
    fn the_load_bars_sit_two_by_two() {
        let rows = text_with(&store_with(nine()), &busy(), &SensorsConfig::default(), 70);
        let (cpu, mem) = (&rows[0], &rows[1]);
        assert!(cpu.starts_with("  CPU   23% █"), "{cpu:?}");
        assert!(cpu.contains("  GPU   45% █"), "{cpu:?}");
        assert!(mem.starts_with("  MEM  12.0 █"), "{mem:?}");
        assert!(mem.contains("░ 31G "), "{mem:?}");
        assert!(
            mem.contains("  VRAM  9.1 █") && mem.contains("░ 16G "),
            "{mem:?}"
        );
        for row in &rows[..2] {
            assert_eq!(text_width(row), 70, "{row:?}");
            assert!(
                !row.contains('%') || row.matches('%').count() == 2,
                "{row:?}"
            );
        }
        // The bars start and end in the same columns on both rows.
        let span = |row: &str| {
            let cells: Vec<char> = row.chars().collect();
            let first = cells.iter().position(|c| ['█', '▍', '░'].contains(c));
            let last = cells[..35]
                .iter()
                .rposition(|c| ['█', '▍', '░'].contains(c));
            (first, last)
        };
        assert_eq!(span(cpu), span(mem));
    }

    /// An empty label takes no room: the trend rows' readings move up to the column the
    /// bars' readings start in, and a packed cell is just its group and reading.
    #[test]
    fn an_empty_label_takes_no_room() {
        let bare = |group: &str, key: &str| Reading {
            key: key.to_string(),
            label: String::new(),
            ..reading(group, "x")
        };
        let readings = vec![
            bare("CPU", "k10temp/Tctl"),
            bare("NVMe", "nvme/Composite"),
            Reading {
                group: String::new(),
                ..reading("GPU", "VRAM")
            },
        ];
        let rows = text(&store_with(readings), &SensorsConfig::default(), 70);
        // Right-aligned, so the digits sit under the load bars' `23%`.
        assert!(rows[0].starts_with("  CPU   42°C  ▅"), "{:?}", rows[0]);
        assert_eq!(rows[1], "  NVMe 42°C   VRAM 42°C");
    }

    /// Too narrow for two bars side by side, the four stack.
    #[test]
    fn a_narrow_panel_stacks_the_bars() {
        let rows = text_with(&store_with(nine()), &busy(), &SensorsConfig::default(), 36);
        let names: Vec<&str> = rows[..4].iter().map(|r| r[2..6].trim()).collect();
        assert_eq!(names, ["CPU", "MEM", "GPU", "VRAM"]);
    }

    /// Without a GPU that reports its load there is nothing to put in its bars, so
    /// they are not drawn; a CPU share not worked out yet reads as `-`.
    #[test]
    fn no_gpu_means_no_gpu_bars() {
        let rows = text_with(
            &store_with(nine()),
            &LoadStore::default(),
            &SensorsConfig::default(),
            70,
        );
        assert!(!rows[0].contains("GPU") && !rows[1].contains("VRAM"));
        assert!(rows[0].contains(" - "), "{:?}", rows[0]);
    }

    /// The heading and the label name the thing; the reading is the thing. Drawn as one
    /// span they shared a colour, so a sensor over its limit turned its own name yellow.
    #[test]
    fn only_the_reading_carries_the_heat() {
        let theme = Theme::default();
        let mut hot = reading("GPU", "Hotspot");
        hot.celsius = 80.0;
        let spans = cell_spans(&theme, &hot, true);
        let colored: Vec<_> = spans.iter().map(|s| s.style.fg).collect();
        assert_eq!(colored[0], Some(theme.dim), "the heading stays furniture");
        assert_eq!(colored[1], Some(theme.text), "and so does the label");
        assert_eq!(colored[2], Some(theme.warn), "only the reading warns");
    }

    /// Thirty-five degrees and seventy-four must not draw identically, or nothing says
    /// how much headroom is left until the moment it runs out.
    #[test]
    fn a_cool_sensor_sinks_and_a_warm_one_does_not() {
        let theme = Theme::default();
        let at = |celsius: f32| {
            let mut r = reading("CPU", "Package");
            r.celsius = celsius;
            value_color(&r, &theme)
        };
        assert_eq!(at(35.0), theme.dim, "cool");
        assert_eq!(at(44.0), theme.dim, "still under warn * COOL");
        assert_eq!(at(46.0), theme.text, "warming");
        assert_eq!(at(74.0), theme.text, "warm but under the limit");
        assert_eq!(at(80.0), theme.warn);
        assert_eq!(at(95.0), theme.crit);
    }

    /// Nothing to draw must still say so rather than leaving the panel blank.
    #[test]
    fn an_empty_panel_says_why() {
        let config = SensorsConfig::default();
        let empty = SensorStore::default();
        assert!(text(&empty, &config, 70)[0].contains("no temperature sensors"));

        let broken = SensorStore {
            error: Some("no hwmon".into()),
            ..SensorStore::default()
        };
        assert!(text(&broken, &config, 70)[0].contains("sensors unavailable"));
    }
}
