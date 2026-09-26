//! Temperature sensors, from a scan of `/sys/class/hwmon`.
//!
//! **The hwmon numbers change from boot to boot** (a complete reshuffle was observed).
//! Paths never go into the config; everything resolves through `name` and `tempN_label`.
//!
//! A sysfs read looks free but is not always: depending on the driver it can send a
//! command to the hardware or wake it from power saving, and it cannot be given a
//! timeout. So the scan runs on a thread of its own, a chip in [`COSTLY`] is never
//! opened unless the config opts in to it, and the thresholds are read once rather than
//! on every tick.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::config::SensorsConfig;
use crate::sources::provider::{
    COALESCE_WINDOW, Coalesce, Fold, ProviderHandle, Shutdown, wait_for_commands,
};

const HWMON_DIR: &str = "/sys/class/hwmon";

/// Chips left unread unless `opt_in` names them, because every read does real work in
/// the hardware. A trailing `*` matches by prefix.
///
/// - `mt7921*`: wakes the Wi-Fi radio out of power saving, holds the driver-wide mutex,
///   and can wait up to 3 s for the radio.
/// - `iwlwifi*`: sends a command to the firmware and waits for its answer.
pub const COSTLY: &[&str] = &["mt7921*", "iwlwifi*"];

/// The order used for an automatic scan, from `SensorsConfig::group_order`.
///
/// Because the hwmon numbers change from boot to boot,
/// emitting the scan order verbatim would **reorder the display every boot**. Sorting by group keeps it stable.
fn group_rank(config: &SensorsConfig, group: &str) -> usize {
    config
        .group_order
        .iter()
        .position(|g| g == group)
        .unwrap_or(config.group_order.len())
}

/// One sensor's reading from a single scan.
#[derive(Debug, Clone, PartialEq)]
pub struct Reading {
    /// `<hwmon name>/<temp label>`, or just `<hwmon name>` when there is no label.
    pub key: String,
    /// How it is grouped on screen (`CPU`, `GPU`, `MB`, …).
    pub group: String,
    /// The label as displayed.
    pub label: String,
    pub celsius: f32,
    pub warn: f32,
    pub crit: f32,
}

impl Reading {
    pub fn is_crit(&self) -> bool {
        self.celsius >= self.crit
    }

    pub fn is_warn(&self) -> bool {
        !self.is_crit() && self.celsius >= self.warn
    }
}

/// Turn an hwmon chip name into a human-facing heading.
///
/// Resolution order: the config's `group_map`, then the built-in table, then the chip name as-is.
/// An unknown name passes through unchanged, so an unfamiliar system never breaks it.
fn friendly_group(config: &SensorsConfig, hwmon_name: &str) -> String {
    if let Some(group) = lookup_pattern(&config.group_map, hwmon_name) {
        return group;
    }
    builtin_group(hwmon_name)
}

/// Look a name up in one of the config's override tables: exact match first, then a
/// trailing-`*` prefix match.
///
/// When two prefixes both match, the longer (more specific) pattern wins.
fn lookup_pattern(table: &BTreeMap<String, String>, name: &str) -> Option<String> {
    if let Some(value) = table.get(name) {
        return Some(value.clone());
    }
    table
        .iter()
        .filter_map(|(pattern, value)| {
            let prefix = pattern.strip_suffix('*')?;
            name.starts_with(prefix).then_some((prefix.len(), value))
        })
        .max_by_key(|(len, _)| *len)
        .map(|(_, value)| value.clone())
}

/// The built-in chip-name-to-group table.
fn builtin_group(hwmon_name: &str) -> String {
    match hwmon_name {
        "k10temp" | "coretemp" | "zenpower" => "CPU",
        "amdgpu" | "nouveau" | "i915" => "GPU",
        "nvme" => "NVMe",
        "asusec" | "asus_ec_sensors" | "nct6775" => "MB",
        other if other.starts_with("mt7921") || other.starts_with("iwlwifi") => "WiFi",
        other => other,
    }
    .to_string()
}

/// Turn a raw sysfs temperature label into something readable.
///
/// `Tctl`, `junction` and `Composite` are the kernel's names, not anybody's: they say
/// what the driver calls the sensor rather than what it measures. Resolution order is
/// the config's `label_map`, then the built-in table, then the raw label unchanged -
/// an unfamiliar chip keeps whatever it reports rather than losing its name.
///
/// **Only the display name changes.** The key stays raw, so `[[sensors.entry]]`,
/// `sparkline` and `label_map` are all still written against the same identifier.
fn friendly_label(config: &SensorsConfig, key: &str, raw: String) -> String {
    if let Some(label) = lookup_pattern(&config.label_map, key) {
        return label;
    }
    builtin_label(key).map(str::to_string).unwrap_or(raw)
}

/// The built-in key-to-label table.
///
/// Deliberately short. A guess that renames a sensor into something it is not is worse
/// than the raw name, so this covers the ones whose meaning is unambiguous and leaves
/// everything else alone.
fn builtin_label(key: &str) -> Option<&'static str> {
    Some(match key {
        // AMD's control temperature: the die reading the firmware acts on.
        "k10temp/Tctl" => "Package",
        "amdgpu/edge" => "Edge",
        // The hottest spot on the die. AMD's own tooling calls it the hotspot.
        "amdgpu/junction" => "Hotspot",
        "amdgpu/mem" => "VRAM",
        // The drive-wide composite of every NVMe sensor.
        "nvme/Composite" => "Drive",
        other if other.starts_with("k10temp/Tccd") => "Die",
        other if other.starts_with("coretemp/Package") => "Package",
        // These chips report no label at all, so the key is the bare chip name.
        other if other.starts_with("mt7921") || other.starts_with("iwlwifi") => "Adapter",
        _ => return None,
    })
}

/// What sysfs says a sensor's thresholds are. `None` where the driver has no such file.
#[derive(Debug, Clone, Copy, PartialEq)]
struct SysfsThresholds {
    crit: Option<f32>,
    max: Option<f32>,
}

/// Scans hwmon, remembering what does not change between scans.
///
/// The thresholds are read the first time a key is seen and kept from then on, since on
/// some drivers each read is a command to the device (nvme answers `temp1_max` with a
/// Get Features admin command). [`Scanner::forget_thresholds`] makes the next scan
/// read them again.
pub struct Scanner {
    root: PathBuf,
    thresholds: HashMap<String, SysfsThresholds>,
}

impl Scanner {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            thresholds: HashMap::new(),
        }
    }

    /// The real `/sys/class/hwmon`.
    pub fn system() -> Self {
        Self::new(HWMON_DIR)
    }

    pub fn forget_thresholds(&mut self) {
        self.thresholds.clear();
    }

    /// Read every chip, except a costly one the config has not opted in to.
    ///
    /// A sensor that fails to read is skipped rather than propagated.
    /// This is a resident TUI; one unreadable sensor must not take the whole thing down.
    pub fn read(&mut self, config: &SensorsConfig) -> std::io::Result<Vec<Reading>> {
        let mut found = Vec::new();

        let mut chips: Vec<PathBuf> = std::fs::read_dir(&self.root)?
            .filter_map(|entry| entry.ok().map(|e| e.path()))
            .collect();
        // The numbering cannot be trusted, but the scan order itself should at least be stable.
        chips.sort();

        for chip in chips {
            let Some(name) = read_trimmed(&chip.join("name")) else {
                continue;
            };
            // Before listing the chip, so that nothing in it is opened.
            let costly = COSTLY.iter().any(|pattern| matches(pattern, &name));
            if costly && !config.opt_in.iter().any(|pattern| matches(pattern, &name)) {
                continue;
            }
            let mut inputs: Vec<PathBuf> = match std::fs::read_dir(&chip) {
                Ok(entries) => entries
                    .filter_map(|e| e.ok().map(|e| e.path()))
                    .filter(|p| is_temp_input(p))
                    .collect(),
                Err(_) => continue,
            };
            inputs.sort();

            for input in inputs {
                let Some(millicelsius) = read_trimmed(&input).and_then(|s| s.parse::<i64>().ok())
                else {
                    continue;
                };
                let celsius = millicelsius as f32 / 1000.0;
                let prefix = strip_suffix_path(&input, "_input");
                let label = read_trimmed(&PathBuf::from(format!("{prefix}_label")));

                let key = match &label {
                    Some(l) => format!("{name}/{l}"),
                    None => name.clone(),
                };
                let sysfs =
                    *self
                        .thresholds
                        .entry(key.clone())
                        .or_insert_with(|| SysfsThresholds {
                            crit: read_millicelsius(&format!("{prefix}_crit")),
                            max: read_millicelsius(&format!("{prefix}_max")),
                        });
                let (warn, crit) = resolve_thresholds(config, &key, sysfs);

                let label =
                    friendly_label(config, &key, label.unwrap_or_else(|| default_label(&name)));
                found.push(Reading {
                    group: friendly_group(config, &name),
                    label,
                    key,
                    celsius,
                    warn,
                    crit,
                });
            }
        }

        Ok(apply_config(config, found))
    }
}

/// Whether a chip name matches a pattern. A trailing `*` matches by prefix.
fn matches(pattern: &str, name: &str) -> bool {
    match pattern.strip_suffix('*') {
        Some(prefix) => name.starts_with(prefix),
        None => pattern == name,
    }
}

/// How thresholds resolve.
///
/// 1. an explicit value in the config
/// 2. sysfs `_crit` / `_max`
/// 3. with only `_crit`, warn becomes crit * 0.85
/// 4. the config's fallback
fn resolve_thresholds(config: &SensorsConfig, key: &str, sysfs: SysfsThresholds) -> (f32, f32) {
    let entry = config.entry.iter().find(|e| e.key == key);

    let crit = entry
        .and_then(|e| e.crit)
        .or(sysfs.crit)
        .unwrap_or(config.crit);

    let warn = entry
        .and_then(|e| e.warn)
        .or(sysfs.max)
        .or_else(|| sysfs.crit.map(|c| c * 0.85))
        .unwrap_or(config.warn);

    (warn, crit)
}

/// Apply the config: filtering, ordering and the cap.
fn apply_config(config: &SensorsConfig, mut found: Vec<Reading>) -> Vec<Reading> {
    found.retain(|r| !config.hide.iter().any(|pattern| matches(pattern, &r.key)));
    if config.hide_zero {
        // An unconnected sensor header reports exactly 0.0°C.
        found.retain(|r| r.celsius != 0.0);
    }

    if config.entry.is_empty() {
        // Give it a stable order; ties keep the scan order, since sort_by is stable.
        found.sort_by(|a, b| {
            group_rank(config, &a.group)
                .cmp(&group_rank(config, &b.group))
                .then_with(|| a.group.cmp(&b.group))
        });
        found.truncate(config.max);
        return found;
    }

    // Order by the config's list, pushing anything unlisted to the back.
    let mut ordered = Vec::with_capacity(found.len());
    for entry in &config.entry {
        if let Some(pos) = found.iter().position(|r| r.key == entry.key) {
            let mut reading = found.remove(pos);
            if let Some(label) = &entry.label {
                reading.label = label.clone();
            }
            if let Some(group) = &entry.group {
                reading.group = group.clone();
            }
            ordered.push(reading);
        }
    }
    ordered.extend(found);
    ordered.truncate(config.max);
    ordered
}

fn is_temp_input(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    name.starts_with("temp")
        && name.ends_with("_input")
        && name["temp".len()..name.len() - "_input".len()]
            .chars()
            .all(|c| c.is_ascii_digit())
}

/// A chip with no `tempN_label` (some Wi-Fi chips, say) uses its chip name as the label.
/// That says more than `temp1` would.
fn default_label(chip_name: &str) -> String {
    chip_name.to_string()
}

fn strip_suffix_path(path: &Path, suffix: &str) -> String {
    let s = path.to_string_lossy().into_owned();
    s.strip_suffix(suffix).map(str::to_string).unwrap_or(s)
}

fn read_trimmed(path: &Path) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn read_millicelsius(path: &str) -> Option<f32> {
    read_trimmed(Path::new(path))
        .and_then(|s| s.parse::<i64>().ok())
        .map(|v| v as f32 / 1000.0)
}

pub enum SensorCommand {
    /// Read now, and read the thresholds again too.
    Refresh,
}

impl Coalesce for SensorCommand {
    type Key = ();

    fn key(&self) -> Self::Key {}

    fn fold(&mut self, _next: &Self) -> Fold {
        Fold::Merged
    }
}

/// Reads the temperatures on their own thread, so a slow driver never stalls the event loop.
pub struct SensorProvider {
    pub config: SensorsConfig,
    pub tick: Duration,
    pub scanner: Scanner,
}

impl SensorProvider {
    /// The thread is detached rather than joined on drop: a sysfs read cannot be timed
    /// out, and one that hangs in a driver would otherwise hold up quitting for as long
    /// as it hangs. A read that hangs while running only delays the next sample; the
    /// store keeps showing the last one.
    pub fn spawn(
        self,
        samples: calloop::channel::Sender<Result<Vec<Reading>, String>>,
    ) -> Result<ProviderHandle<SensorCommand>, String> {
        let (tx, rx) = std::sync::mpsc::channel();
        let shutdown = Shutdown::new();
        let stop = shutdown.clone();
        let Self {
            config,
            tick,
            mut scanner,
        } = self;
        let join = std::thread::Builder::new()
            .name("pippipit-sensors".into())
            .spawn(move || {
                loop {
                    let sample = scanner.read(&config).map_err(|e| e.to_string());
                    if stop.is_requested() || samples.send(sample).is_err() {
                        return;
                    }
                    let deadline = Instant::now() + tick;
                    match wait_for_commands(&rx, &stop, deadline, COALESCE_WINDOW) {
                        None => return,
                        // A refresh is also the moment a changed threshold gets noticed.
                        Some(commands) if !commands.is_empty() => scanner.forget_thresholds(),
                        Some(_) => {}
                    }
                }
            })
            .map_err(|e| format!("failed to spawn the sensor thread: {e}"))?;
        Ok(ProviderHandle::detached(tx, shutdown, join))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::SensorEntry;

    fn cfg() -> SensorsConfig {
        SensorsConfig::default()
    }

    fn reading(key: &str, celsius: f32) -> Reading {
        Reading {
            key: key.to_string(),
            group: "X".into(),
            label: key.into(),
            celsius,
            warn: 75.0,
            crit: 90.0,
        }
    }

    #[test]
    fn friendly_group_maps_known_chips() {
        let c = cfg();
        assert_eq!(friendly_group(&c, "k10temp"), "CPU");
        assert_eq!(friendly_group(&c, "amdgpu"), "GPU");
        assert_eq!(friendly_group(&c, "asusec"), "MB");
        assert_eq!(friendly_group(&c, "mt7921_phy0"), "WiFi");
        assert_eq!(friendly_group(&c, "nvme"), "NVMe");
    }

    /// `Tctl`, `junction` and `Composite` say what the driver calls the sensor, not
    /// what it measures.
    #[test]
    fn raw_sysfs_labels_get_readable_names() {
        let c = cfg();
        let name = |key: &str, raw: &str| friendly_label(&c, key, raw.to_string());
        assert_eq!(name("k10temp/Tctl", "Tctl"), "Package");
        assert_eq!(name("amdgpu/edge", "edge"), "Edge");
        assert_eq!(name("amdgpu/junction", "junction"), "Hotspot");
        assert_eq!(name("amdgpu/mem", "mem"), "VRAM");
        assert_eq!(name("nvme/Composite", "Composite"), "Drive");
        // These chips report no label, so the key is the bare chip name.
        assert_eq!(name("mt7921_phy0", "mt7921_phy0"), "Adapter");
        assert_eq!(name("k10temp/Tccd1", "Tccd1"), "Die");
    }

    /// A guess that renames a sensor into something it is not is worse than the raw
    /// name, so anything the table does not know keeps what it reports.
    #[test]
    fn an_unknown_label_is_left_alone() {
        let c = cfg();
        assert_eq!(friendly_label(&c, "asusec/VRM", "VRM".into()), "VRM");
        assert_eq!(
            friendly_label(&c, "weird_chip/temp1", "temp1".into()),
            "temp1"
        );
    }

    /// A config override beats the built-in table, and matches by prefix like the rest.
    #[test]
    fn label_map_overrides_the_builtin_table() {
        let mut c = cfg();
        c.label_map.insert("amdgpu/junction".into(), "Die".into());
        c.label_map.insert("nvme/Sensor*".into(), "Drive".into());
        assert_eq!(
            friendly_label(&c, "amdgpu/junction", "junction".into()),
            "Die"
        );
        assert_eq!(
            friendly_label(&c, "nvme/Sensor 2", "Sensor 2".into()),
            "Drive"
        );
        // Anything not overridden still comes from the built-in table.
        assert_eq!(friendly_label(&c, "amdgpu/mem", "mem".into()), "VRAM");
    }

    /// The key is what the rest of the config is written against, so it must stay raw.
    #[test]
    fn renaming_the_label_leaves_the_key_alone() {
        let c = cfg();
        let key = "amdgpu/junction";
        assert_eq!(friendly_label(&c, key, "junction".into()), "Hotspot");
        // A sparkline pinned by key still matches after the rename.
        let mut pinned = cfg();
        pinned.sparkline = vec![key.to_string()];
        assert!(pinned.wants_sparkline("GPU", key, false));
    }

    #[test]
    fn unknown_chip_keeps_its_name() {
        assert_eq!(friendly_group(&cfg(), "weird_chip"), "weird_chip");
    }

    /// A config override beats the built-in table.
    #[test]
    fn group_map_overrides_builtin_table() {
        let mut c = cfg();
        c.group_map.insert("k10temp".into(), "Processor".into());
        assert_eq!(friendly_group(&c, "k10temp"), "Processor");
        // Anything not overridden still comes from the built-in table.
        assert_eq!(friendly_group(&c, "amdgpu"), "GPU");
    }

    /// A chip the built-in table does not know can still be named in the config.
    #[test]
    fn group_map_names_unknown_chips() {
        let mut c = cfg();
        c.group_map.insert("weird_chip".into(), "MB".into());
        assert_eq!(friendly_group(&c, "weird_chip"), "MB");
    }

    #[test]
    fn group_map_matches_by_prefix() {
        let mut c = cfg();
        c.group_map.insert("iwlwifi*".into(), "WLAN".into());
        assert_eq!(friendly_group(&c, "iwlwifi_1"), "WLAN");
    }

    /// When prefixes collide, the more specific (longer) pattern wins.
    #[test]
    fn longer_prefix_wins() {
        let mut c = cfg();
        c.group_map.insert("nvme*".into(), "Disk".into());
        c.group_map.insert("nvme_boot*".into(), "Boot".into());
        assert_eq!(friendly_group(&c, "nvme_boot0"), "Boot");
        assert_eq!(friendly_group(&c, "nvme_data0"), "Disk");
    }

    /// An exact match beats a prefix match.
    #[test]
    fn exact_match_beats_prefix() {
        let mut c = cfg();
        c.group_map.insert("nvme*".into(), "Disk".into());
        c.group_map.insert("nvme".into(), "NVMe".into());
        assert_eq!(friendly_group(&c, "nvme"), "NVMe");
    }

    #[test]
    fn group_order_is_configurable() {
        let mut c = cfg();
        c.group_order = vec!["MB".into(), "CPU".into()];
        assert!(group_rank(&c, "MB") < group_rank(&c, "CPU"));
        // A group absent from the order goes last.
        assert!(group_rank(&c, "CPU") < group_rank(&c, "GPU"));
    }

    #[test]
    fn is_temp_input_rejects_thresholds() {
        assert!(is_temp_input(Path::new("/x/temp1_input")));
        assert!(is_temp_input(Path::new("/x/temp12_input")));
        assert!(!is_temp_input(Path::new("/x/temp1_crit")));
        assert!(!is_temp_input(Path::new("/x/temp1_label")));
        assert!(!is_temp_input(Path::new("/x/in0_input")));
        assert!(!is_temp_input(Path::new("/x/tempX_input")));
    }

    /// An unconnected sensor header reports 0.0°C.
    #[test]
    fn hide_zero_drops_unconnected_sensors() {
        let mut c = cfg();
        c.hide_zero = true;
        let out = apply_config(
            &c,
            vec![reading("a", 35.0), reading("nct6775/T_Sensor", 0.0)],
        );
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].key, "a");
    }

    /// A hidden reading is gone before the order and the cap are applied, so it does
    /// not take the place of one that would have been shown.
    #[test]
    fn hide_drops_readings_by_key_or_prefix() {
        let mut c = cfg();
        c.hide = vec!["asusec/Motherboard".into(), "amdgpu/e*".into()];
        c.max = 2;
        let out = apply_config(
            &c,
            vec![
                reading("amdgpu/edge", 40.0),
                reading("asusec/Motherboard", 30.0),
                reading("amdgpu/junction", 50.0),
                reading("nvme/Composite", 35.0),
            ],
        );
        assert_eq!(
            out.iter().map(|r| r.key.as_str()).collect::<Vec<_>>(),
            ["amdgpu/junction", "nvme/Composite"]
        );
    }

    #[test]
    fn hide_zero_off_keeps_them() {
        let mut c = cfg();
        c.hide_zero = false;
        let out = apply_config(&c, vec![reading("a", 35.0), reading("b", 0.0)]);
        assert_eq!(out.len(), 2);
    }

    #[test]
    fn entries_define_order_and_labels() {
        let mut c = cfg();
        c.entry = vec![
            SensorEntry {
                key: "b".into(),
                group: Some("GPU".into()),
                label: Some("edge".into()),
                warn: None,
                crit: None,
            },
            SensorEntry {
                key: "a".into(),
                group: None,
                label: None,
                warn: None,
                crit: None,
            },
        ];
        let out = apply_config(
            &c,
            vec![reading("a", 1.0), reading("b", 2.0), reading("z", 3.0)],
        );
        assert_eq!(
            out.iter().map(|r| r.key.as_str()).collect::<Vec<_>>(),
            ["b", "a", "z"]
        );
        assert_eq!(out[0].label, "edge");
        assert_eq!(out[0].group, "GPU");
    }

    #[test]
    fn auto_scan_order_is_stable_regardless_of_hwmon_index() {
        let c = cfg();
        // Suppose they arrive in hwmon-number order: nvme, coretemp, nct6775, i915, iwlwifi.
        let scanned = vec![
            Reading {
                group: "NVMe".into(),
                ..reading("nvme/Composite", 35.0)
            },
            Reading {
                group: "CPU".into(),
                ..reading("coretemp/Package id 0", 43.0)
            },
            Reading {
                group: "MB".into(),
                ..reading("nct6775/VRM", 47.0)
            },
            Reading {
                group: "GPU".into(),
                ..reading("i915/edge", 44.0)
            },
            Reading {
                group: "WiFi".into(),
                ..reading("iwlwifi_1", 52.0)
            },
        ];
        let out = apply_config(&c, scanned);
        assert_eq!(
            out.iter().map(|r| r.group.as_str()).collect::<Vec<_>>(),
            ["CPU", "GPU", "WiFi", "NVMe", "MB"]
        );
    }

    #[test]
    fn unknown_groups_sort_after_known_ones() {
        let c = cfg();
        let scanned = vec![
            Reading {
                group: "weird".into(),
                ..reading("weird/x", 1.0)
            },
            Reading {
                group: "CPU".into(),
                ..reading("coretemp/Package id 0", 2.0)
            },
        ];
        let out = apply_config(&c, scanned);
        assert_eq!(out[0].group, "CPU");
        assert_eq!(out[1].group, "weird");
    }

    #[test]
    fn max_truncates() {
        let mut c = cfg();
        c.max = 2;
        let out = apply_config(
            &c,
            vec![reading("a", 1.0), reading("b", 2.0), reading("c", 3.0)],
        );
        assert_eq!(out.len(), 2);
    }

    #[test]
    fn warn_and_crit_classify() {
        let mut r = reading("a", 80.0);
        r.warn = 75.0;
        r.crit = 90.0;
        assert!(r.is_warn());
        assert!(!r.is_crit());
        r.celsius = 95.0;
        assert!(r.is_crit());
        assert!(!r.is_warn());
    }
}

/// Driving [`Scanner`] and [`SensorProvider`] against a hwmon tree made on disk.
#[cfg(test)]
mod scan_tests {
    use super::*;

    /// A fresh fake `/sys/class/hwmon` for a test, removed first in case a run was cut short.
    fn scratch(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("pippipit-test-hwmon-{name}"));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    /// One chip directory. Each file is `(name, contents)`.
    fn chip(root: &Path, dir: &str, name: &str, files: &[(&str, &str)]) {
        let chip = root.join(dir);
        std::fs::create_dir_all(&chip).unwrap();
        std::fs::write(chip.join("name"), format!("{name}\n")).unwrap();
        for (file, contents) in files {
            std::fs::write(chip.join(file), format!("{contents}\n")).unwrap();
        }
    }

    fn cpu(root: &Path, crit: &str) {
        chip(
            root,
            "hwmon0",
            "k10temp",
            &[
                ("temp1_input", "40000"),
                ("temp1_label", "Tctl"),
                ("temp1_crit", crit),
            ],
        );
    }

    fn keys(readings: &[Reading]) -> Vec<&str> {
        readings.iter().map(|r| r.key.as_str()).collect()
    }

    #[test]
    fn a_costly_chip_is_read_only_when_opted_in() {
        let root = scratch("opt-in");
        cpu(&root, "100000");
        chip(&root, "hwmon1", "mt7921_phy0", &[("temp1_input", "52000")]);

        let config = SensorsConfig::default();
        let out = Scanner::new(&root).read(&config).unwrap();
        assert_eq!(keys(&out), ["k10temp/Tctl"]);

        let config = SensorsConfig {
            opt_in: vec!["mt7921*".into()],
            ..SensorsConfig::default()
        };
        let out = Scanner::new(&root).read(&config).unwrap();
        assert_eq!(keys(&out), ["k10temp/Tctl", "mt7921_phy0"]);
    }

    #[test]
    fn thresholds_are_read_once_until_forgotten() {
        let root = scratch("thresholds");
        cpu(&root, "100000");
        let config = SensorsConfig::default();
        let mut scanner = Scanner::new(&root);

        assert_eq!(scanner.read(&config).unwrap()[0].crit, 100.0);

        cpu(&root, "80000");
        assert_eq!(
            scanner.read(&config).unwrap()[0].crit,
            100.0,
            "a later scan keeps the threshold it read first"
        );

        scanner.forget_thresholds();
        assert_eq!(scanner.read(&config).unwrap()[0].crit, 80.0);
    }

    /// Only the thresholds are kept: the temperature itself is read on every scan.
    #[test]
    fn the_temperature_is_read_every_time() {
        let root = scratch("every-time");
        cpu(&root, "100000");
        let config = SensorsConfig::default();
        let mut scanner = Scanner::new(&root);
        assert_eq!(scanner.read(&config).unwrap()[0].celsius, 40.0);
        std::fs::write(root.join("hwmon0/temp1_input"), "45000\n").unwrap();
        assert_eq!(scanner.read(&config).unwrap()[0].celsius, 45.0);
    }

    #[test]
    fn a_sensor_that_appears_later_gets_its_thresholds() {
        let root = scratch("appears");
        cpu(&root, "100000");
        let config = SensorsConfig::default();
        let mut scanner = Scanner::new(&root);
        scanner.read(&config).unwrap();

        chip(
            &root,
            "hwmon1",
            "nvme",
            &[
                ("temp1_input", "35000"),
                ("temp1_label", "Composite"),
                ("temp1_max", "70000"),
                ("temp1_crit", "85000"),
            ],
        );
        let out = scanner.read(&config).unwrap();
        let drive = out.iter().find(|r| r.key == "nvme/Composite").unwrap();
        assert_eq!((drive.warn, drive.crit), (70.0, 85.0));
    }

    /// The config's own thresholds still beat what sysfs says, kept or not.
    #[test]
    fn an_entry_threshold_beats_the_kept_one() {
        let root = scratch("entry-wins");
        cpu(&root, "100000");
        let mut config = SensorsConfig::default();
        let mut scanner = Scanner::new(&root);
        scanner.read(&config).unwrap();

        config.entry = vec![crate::config::SensorEntry {
            key: "k10temp/Tctl".into(),
            group: None,
            label: None,
            warn: Some(60.0),
            crit: Some(70.0),
        }];
        let out = scanner.read(&config).unwrap();
        assert_eq!((out[0].warn, out[0].crit), (60.0, 70.0));
    }

    /// The provider opens with a read, and a refresh reads the thresholds again.
    #[test]
    fn the_provider_reads_at_once_and_a_refresh_rereads_the_thresholds() {
        let root = scratch("provider");
        cpu(&root, "100000");

        let mut collected: Vec<Result<Vec<Reading>, String>> = Vec::new();
        let mut event_loop = calloop::EventLoop::<Vec<_>>::try_new().unwrap();
        let (samples, rx) = calloop::channel::channel();
        event_loop
            .handle()
            .insert_source(rx, |message, _, out: &mut Vec<_>| {
                if let calloop::channel::Event::Msg(sample) = message {
                    out.push(sample);
                }
            })
            .unwrap();

        let provider = SensorProvider {
            config: SensorsConfig::default(),
            tick: Duration::from_secs(3600),
            scanner: Scanner::new(&root),
        }
        .spawn(samples)
        .unwrap();

        let wait_for =
            |count: usize, event_loop: &mut calloop::EventLoop<Vec<_>>, collected: &mut Vec<_>| {
                let deadline = Instant::now() + Duration::from_secs(5);
                while collected.len() < count && Instant::now() < deadline {
                    event_loop
                        .dispatch(Some(Duration::from_millis(50)), collected)
                        .unwrap();
                }
            };

        wait_for(1, &mut event_loop, &mut collected);
        assert_eq!(collected.len(), 1, "a read at startup, without being asked");
        assert_eq!(collected[0].as_ref().unwrap()[0].crit, 100.0);

        // The tick is an hour away, so the second sample can only be the refresh.
        cpu(&root, "80000");
        provider.sender().send(SensorCommand::Refresh).unwrap();
        wait_for(2, &mut event_loop, &mut collected);
        assert_eq!(collected.len(), 2);
        assert_eq!(collected[1].as_ref().unwrap()[0].crit, 80.0);
    }
}

#[cfg(test)]
mod live_tests {
    use super::*;
    use crate::config::SensorsConfig;

    /// Prints what this machine actually exposes, for eyeballing.
    ///
    /// **Ignored by default, and it must stay that way.** It reads live sensors,
    /// so its output describes this machine's hardware. Run it deliberately, and
    /// do not paste the output anywhere public:
    ///
    /// ```text
    /// cargo test -- --ignored --nocapture dump_live_sensors
    /// ```
    #[test]
    #[ignore = "reads live sensors; its output describes this machine"]
    fn dump_live_sensors() {
        let cfg = SensorsConfig::default();
        match Scanner::system().read(&cfg) {
            Ok(readings) => {
                for r in &readings {
                    println!(
                        "{:<26} group={:<5} label={:<12} {:>6.1}°C  warn={:<6.1} crit={:<6.1}",
                        r.key, r.group, r.label, r.celsius, r.warn, r.crit
                    );
                }
                println!("count = {}", readings.len());
            }
            Err(e) => println!("unavailable: {e}"),
        }
    }
}
