//! The system panel: load bars, then a trend row for each temperature listed in
//! `trend`, then the `temps` packed into rows. Each part shows what `[system]` lists,
//! in the order it lists it, and nothing else.
//!
//! A trend gets a row of its own, and the sparkline takes what is left of it. Beside
//! the value it would get eight columns, forty seconds of a five minute history - too
//! narrow to read a shape in.

use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};

use crate::config::{BarKind, SystemConfig};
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
/// Columns the name of a bar or a trend gets at the least. `VRAM` is four; a longer
/// trend name widens the trend rows' field, and the bars keep theirs.
const NAME_WIDTH: usize = 5;
/// Columns a temperature gets, right-aligned. `100°C` is five.
const VALUE_WIDTH: usize = 5;
/// Columns the reading left of a bar gets, right-aligned: `100%`, `14.3`. One less
/// than a temperature's, so their digits line up.
const BAR_VALUE_WIDTH: usize = 4;
/// Columns the size right of a memory bar gets: `62G`, `128G`. A percentage bar leaves
/// it blank, so the bars above and below each other start and end in the same columns.
const BAR_TOTAL_WIDTH: usize = 4;
/// What a bar row spends besides the bar: margin, name, reading and a space, a space
/// and the size, and the margin on the right.
const BAR_CHROME: usize = INDENT + NAME_WIDTH + BAR_VALUE_WIDTH + 1 + 1 + BAR_TOTAL_WIDTH + INDENT;
/// The narrowest bar worth drawing side by side with another.
const MIN_BAR: usize = 8;
/// Columns between two temperatures on a packed row.
const CELL_GAP: usize = 3;

/// Below this fraction of `warn`, a sensor is cool enough not to be worth looking at.
///
/// The thresholds were only ever used as a switch, so 35°C and 74°C drew identically
/// and nothing said how much headroom was left until the moment it ran out. This is
/// the cheapest thing that fixes it: one more step, no extra columns, and the palette
/// stays the four named colours (interpolating between them would need RGB).
const COOL: f32 = 0.6;

/// The colour of a reading, by how close it is to its own limit.
fn value_color(reading: &Reading, theme: &Theme) -> ratatui::style::Color {
    if reading.is_crit() {
        theme.crit
    } else if reading.is_warn() {
        theme.warn
    } else if reading.celsius < reading.warn * COOL {
        // Cool enough to skip over. Many sensors have no threshold in sysfs and fall
        // back to the configured 75/90, so this step is as much of a guess as the
        // switch it extends - but no more of one.
        theme.dim
    } else {
        theme.text
    }
}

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
    fn of(kind: BarKind, load: &LoadStore) -> Self {
        match kind {
            BarKind::Cpu => Self::percent("CPU", load.cpu),
            BarKind::Mem => Self::usage("MEM", load.memory),
            BarKind::Gpu => Self::percent("GPU", load.gpu.and_then(|g| g.busy)),
            BarKind::Vram => Self::usage("VRAM", load.gpu.map(|g| g.vram)),
        }
    }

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
                format!("{}{:<NAME_WIDTH$}", " ".repeat(INDENT), self.name),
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

/// The bars, two to a row in the order listed, or one to a row when the panel is too
/// narrow for two.
fn bar_rows<'a>(bars: &[BarKind], load: &LoadStore, theme: &Theme, width: u16) -> Vec<Line<'a>> {
    let width = width as usize;
    let bars: Vec<Bar> = bars.iter().map(|kind| Bar::of(*kind, load)).collect();
    let half = width / 2;
    if half < BAR_CHROME + MIN_BAR {
        return bars
            .iter()
            .map(|bar| Line::from(bar.spans(theme, width)))
            .collect();
    }
    bars.chunks(2)
        .map(|pair| {
            let mut spans = pair[0].spans(theme, half);
            if let Some(bar) = pair.get(1) {
                spans.extend(bar.spans(theme, width - half));
            }
            Line::from(spans)
        })
        .collect()
}

/// Columns the trend rows' name field gets: the longest name and a space, and never
/// less than the bars' field, so the readings stay in one column down the panel.
fn name_width(trends: &[&Reading]) -> usize {
    trends
        .iter()
        .map(|r| text_width(&r.name) + 1)
        .max()
        .unwrap_or(0)
        .max(NAME_WIDTH)
}

/// The sparkline's width on a trend row, given the panel and the name field.
///
/// Derived rather than fixed, the same way the network one is: a narrower pane has to
/// shrink, and there is no point asking for more samples than the ring keeps.
fn trend_width(width: u16, name_width: usize, history_len: usize) -> usize {
    let prefix = INDENT + name_width + VALUE_WIDTH + 2;
    (width as usize)
        .saturating_sub(prefix + INDENT)
        .min(history_len)
}

/// One trend row: the reading, then its history across the rest of the panel.
fn trend_row<'a>(
    view: &SystemSlot,
    theme: &Theme,
    reading: &Reading,
    name_width: usize,
    width: u16,
) -> Line<'a> {
    let spark = trend_width(width, name_width, view.history_len);
    let drawn = view
        .sensors
        .history
        .get(&reading.key)
        .map(|r| r.render(spark, TREND))
        .unwrap_or_default();
    Line::from(vec![
        Span::styled(
            format!("{}{:<name_width$}", " ".repeat(INDENT), reading.name),
            Style::default().fg(theme.dim),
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

/// One temperature on a packed row: the name and the reading.
///
/// Two spans, not one: the name says what it is and the reading is the thing. Drawn
/// as a single span they would share a colour, and a sensor going over its limit would
/// turn its own name yellow along with the number.
fn cell_spans<'a>(theme: &Theme, reading: &Reading) -> Vec<Span<'a>> {
    vec![
        Span::styled(
            format!("{} ", reading.name),
            Style::default().fg(theme.text),
        ),
        Span::styled(
            format!("{:.0}°C", reading.celsius),
            Style::default().fg(value_color(reading, theme)),
        ),
    ]
}

/// The temperatures without a trend row, packed left to right and wrapped at the
/// panel's margin.
///
/// Packed rather than laid out in fixed columns: under the load bars and the trends
/// there is room for one row, and four readings side by side only fit at the width
/// they actually need.
fn packed_rows<'a>(theme: &Theme, readings: &[&Reading], width: u16) -> Vec<Line<'a>> {
    let room = (width as usize).saturating_sub(INDENT + INDENT);
    let mut rows: Vec<Line<'a>> = Vec::new();
    let mut row: Vec<Span<'a>> = Vec::new();
    let mut used = 0usize;
    for reading in readings {
        let cell = cell_spans(theme, reading);
        let cell_width: usize = cell.iter().map(|span| text_width(&span.content)).sum();
        if used > 0 && used + CELL_GAP + cell_width > room {
            rows.push(Line::from(std::mem::take(&mut row)));
            used = 0;
        }
        if used == 0 {
            row.push(Span::raw(" ".repeat(INDENT)));
        } else {
            row.push(Span::raw(" ".repeat(CELL_GAP)));
            used += CELL_GAP;
        }
        row.extend(cell);
        used += cell_width;
    }
    if !row.is_empty() {
        rows.push(Line::from(row));
    }
    rows
}

/// What the system panel reads.
pub struct SystemSlot<'a> {
    pub sensors: &'a SensorStore,
    pub load: &'a LoadStore,
    pub config: &'a SystemConfig,
    pub history_len: usize,
}

impl Slot for SystemSlot<'_> {
    fn part(&self) -> Part {
        Part::System
    }

    /// As many rows as what is listed takes at `width`.
    fn measure(&self, width: u16) -> Measure {
        let rows = self.lines(&Theme::default(), width).len() as u16;
        Measure {
            min: 1,
            preferred: rows,
            priority: priority::SYSTEM,
        }
    }

    fn render(&self, ctx: &DrawCtx, area: Rect) -> Rendered<'static> {
        Rendered::new(self.lines(ctx.theme, area.width))
    }
}

impl SystemSlot<'_> {
    fn lines<'a>(&self, theme: &Theme, width: u16) -> Vec<Line<'a>> {
        let dim = Style::default().fg(theme.dim);
        if self.config.is_empty() {
            // Said on the panel itself, since an empty one is what the default is and
            // it would otherwise look broken.
            return vec![Line::styled(
                "  nothing listed in [system]: see pippipit --list-sensors",
                dim,
            )];
        }

        let mut out = bar_rows(&self.config.bars, self.load, theme, width);
        if self.config.keys().is_empty() {
            return out;
        }
        if let Some(err) = &self.sensors.error
            && self.sensors.latest.is_empty()
        {
            out.push(Line::styled(format!("  sensors unavailable: {err}"), dim));
            return out;
        }

        let find = |key: &String| self.sensors.latest.iter().find(|r| &r.key == key);
        let trends: Vec<&Reading> = self.config.trend.iter().filter_map(find).collect();
        let names = name_width(&trends);
        for reading in &trends {
            out.push(trend_row(self, theme, reading, names, width));
        }
        let rest: Vec<&Reading> = self
            .config
            .temps
            .iter()
            .filter(|key| !self.config.trend.contains(key))
            .filter_map(find)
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

    const GIB: u64 = 1 << 30;

    fn reading(key: &str, name: &str) -> Reading {
        Reading {
            key: key.to_string(),
            name: name.to_string(),
            celsius: 42.0,
            warn: 75.0,
            crit: 90.0,
        }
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

    /// Five readings, as the provider hands them over for [`config`].
    fn five() -> SensorStore {
        store_with(vec![
            reading("k10temp/Tctl", "CPU"),
            reading("amdgpu/junction", "GPU"),
            reading("nvme/Composite", "NVMe"),
            reading("asusec/VRM", "VRM"),
            reading("amdgpu/mem", "VRAM"),
        ])
    }

    fn config() -> SystemConfig {
        SystemConfig {
            bars: vec![BarKind::Cpu, BarKind::Gpu, BarKind::Mem, BarKind::Vram],
            trend: vec!["k10temp/Tctl".into(), "amdgpu/junction".into()],
            temps: vec![
                "nvme/Composite".into(),
                "asusec/VRM".into(),
                "amdgpu/mem".into(),
            ],
            ..SystemConfig::default()
        }
    }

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

    fn text(store: &SensorStore, config: &SystemConfig, width: u16) -> Vec<String> {
        let slot = SystemSlot {
            sensors: store,
            load: &busy(),
            config,
            history_len: 60,
        };
        slot.lines(&Theme::default(), width)
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    /// The layout the panel is built around: two bar rows, two trends, one packed row.
    #[test]
    fn the_panel_is_what_the_config_lists_in_its_order() {
        let rows = text(&five(), &config(), 70);
        assert_eq!(rows.len(), 5, "{rows:#?}");
        assert!(rows[0].starts_with("  CPU   23% █") && rows[0].contains("  GPU   45% █"));
        assert!(rows[1].starts_with("  MEM  12.0 █") && rows[1].contains("  VRAM  9.1 █"));
        assert!(rows[2].starts_with("  CPU   42°C  ▅"), "{:?}", rows[2]);
        assert!(rows[3].starts_with("  GPU   42°C  ▅"), "{:?}", rows[3]);
        assert_eq!(rows[4], "  NVMe 42°C   VRM 42°C   VRAM 42°C");
    }

    /// Nothing listed says so, rather than leaving a blank that looks broken.
    #[test]
    fn an_empty_config_says_where_to_look() {
        let rows = text(&five(), &SystemConfig::default(), 70);
        assert_eq!(rows.len(), 1);
        assert!(rows[0].contains("--list-sensors"), "{:?}", rows[0]);
    }

    /// A key listed with no sensor behind it is simply not drawn.
    #[test]
    fn a_listed_key_without_a_reading_is_skipped() {
        let mut config = config();
        config.temps.insert(0, "nvme/Sensor 9".into());
        let rows = text(&five(), &config, 70);
        assert_eq!(rows[4], "  NVMe 42°C   VRM 42°C   VRAM 42°C");
    }

    /// The reading is left of the bar and a memory bar's size right of it; every row is
    /// exactly the panel's width, and the bars start and end in the same columns.
    #[test]
    fn the_bars_line_up_and_fill_the_row() {
        let rows = text(&five(), &config(), 70);
        let (cpu, mem) = (&rows[0], &rows[1]);
        assert!(mem.contains("░ 31G ") && mem.contains("░ 16G "), "{mem:?}");
        for row in [cpu, mem] {
            assert_eq!(text_width(row), 70, "{row:?}");
        }
        let span = |row: &str| {
            let cells: Vec<char> = row.chars().collect();
            let bar = |c: &char| ['█', '▍', '░'].contains(c);
            (
                cells.iter().position(bar),
                cells[..35].iter().rposition(bar),
            )
        };
        assert_eq!(span(cpu), span(mem));
    }

    /// Too narrow for two bars side by side, they stack in the order listed.
    #[test]
    fn a_narrow_panel_stacks_the_bars() {
        let rows = text(&five(), &config(), 36);
        let names: Vec<&str> = rows[..4].iter().map(|r| r[2..6].trim()).collect();
        assert_eq!(names, ["CPU", "GPU", "MEM", "VRAM"]);
    }

    /// A bar whose source has nothing to give reads `-` over an empty bar, and keeps its
    /// place so the others do not move.
    #[test]
    fn a_bar_with_nothing_to_show_reads_a_dash() {
        let slot = SystemSlot {
            sensors: &five(),
            load: &LoadStore::default(),
            config: &config(),
            history_len: 60,
        };
        let row: String = slot.lines(&Theme::default(), 70)[0]
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect();
        assert!(
            row.starts_with("  CPU     - ░") && row.contains("  GPU     - ░"),
            "{row:?}"
        );
    }

    /// A long trend name widens the field for every trend row, not just its own.
    #[test]
    fn a_long_trend_name_widens_the_field() {
        let store = store_with(vec![
            reading("k10temp/Tctl", "CPU"),
            reading("amdgpu/edge", "GPU Edge"),
        ]);
        let config = SystemConfig {
            trend: vec!["k10temp/Tctl".into(), "amdgpu/edge".into()],
            ..SystemConfig::default()
        };
        let rows = text(&store, &config, 70);
        assert!(rows[0].starts_with("  CPU       42°C"), "{:?}", rows[0]);
        assert!(rows[1].starts_with("  GPU Edge  42°C"), "{:?}", rows[1]);
    }

    /// Every packed row stays inside the panel's margins.
    #[test]
    fn a_packed_row_wraps_inside_the_margin() {
        let store = store_with(vec![
            reading("a", "MB CPU"),
            reading("b", "Motherboard"),
            reading("c", "VRM"),
        ]);
        let config = SystemConfig {
            temps: vec!["a".into(), "b".into(), "c".into()],
            ..SystemConfig::default()
        };
        let rows = text(&store, &config, 36);
        assert_eq!(rows, ["  MB CPU 42°C   Motherboard 42°C", "  VRM 42°C"]);
    }

    /// The point of the trend row: on its own row the sparkline gets the panel rather
    /// than eight columns beside the value.
    #[test]
    fn a_trend_row_gives_the_sparkline_the_rest_of_the_panel() {
        assert_eq!(trend_width(70, 5, 60), 54);
        // Never more samples than the ring keeps.
        assert_eq!(trend_width(70, 5, 20), 20);
        // A narrow panel shrinks instead of overflowing.
        assert_eq!(trend_width(20, 5, 60), 4);
        assert_eq!(trend_width(10, 5, 60), 0);
    }

    /// The name says what it is; only the reading carries the heat.
    #[test]
    fn only_the_reading_carries_the_heat() {
        let theme = Theme::default();
        let mut hot = reading("amdgpu/junction", "GPU");
        hot.celsius = 80.0;
        let spans = cell_spans(&theme, &hot);
        assert_eq!(spans[0].style.fg, Some(theme.text));
        assert_eq!(spans[1].style.fg, Some(theme.warn));
    }

    /// Thirty-five degrees and seventy-four must not draw identically, or nothing says
    /// how much headroom is left until the moment it runs out.
    #[test]
    fn a_cool_sensor_sinks_and_a_warm_one_does_not() {
        let theme = Theme::default();
        let at = |celsius: f32| {
            let mut r = reading("k10temp/Tctl", "CPU");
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

    #[test]
    fn a_failed_read_says_why() {
        let broken = SensorStore {
            error: Some("no hwmon".into()),
            ..SensorStore::default()
        };
        let rows = text(&broken, &config(), 70);
        assert!(rows[2].contains("sensors unavailable"), "{rows:#?}");
    }
}
