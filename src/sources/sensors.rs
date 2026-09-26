//! Temperature sensors, from `/sys/class/hwmon`.
//!
//! **The hwmon numbers change from boot to boot** (a complete reshuffle was observed).
//! Paths never go into the config; a sensor is named by its key,
//! `<hwmon name>/<temp label>`, and the key is matched to a file at run time.
//!
//! A sysfs read looks free but is not always: depending on the driver it can send a
//! command to the hardware or wake it from power saving, and it cannot be given a
//! timeout. So only the sensors the config lists are ever read, their thresholds are
//! read once rather than on every tick, and the reads run on a thread of their own.
//! Whether a sensor is worth its cost is the config's call, not this module's.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::config::SystemConfig;
use crate::sources::provider::{
    COALESCE_WINDOW, Coalesce, Fold, ProviderHandle, Shutdown, wait_for_commands,
};

const HWMON_DIR: &str = "/sys/class/hwmon";

/// One sensor's reading.
#[derive(Debug, Clone, PartialEq)]
pub struct Reading {
    /// `<hwmon name>/<temp label>`, or just `<hwmon name>` when there is no label.
    pub key: String,
    /// The name shown for it.
    pub name: String,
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

/// What kind of part an hwmon chip is, for a name the built-in table does not have.
/// An unknown chip keeps its own name.
fn chip_kind(chip: &str) -> &str {
    match chip {
        "k10temp" | "coretemp" | "zenpower" => "CPU",
        "amdgpu" | "nouveau" | "i915" => "GPU",
        "nvme" => "NVMe",
        "asusec" | "asus_ec_sensors" | "nct6775" => "MB",
        other if other.starts_with("mt7921") || other.starts_with("iwlwifi") => "WiFi",
        other => other,
    }
}

/// The name a sensor is shown by when the config does not give one.
///
/// The table covers the sensors whose meaning is unambiguous and that a panel is
/// usually watching for: the one reading that stands for a CPU, a GPU or a drive gets
/// that part's name alone. Everything else is its chip's kind and its sysfs label
/// (`MB VRM`), since a guess that renames a sensor into something it is not is worse
/// than the raw label.
fn builtin_name(chip: &str, label: Option<&str>) -> String {
    let key = match label {
        Some(label) => format!("{chip}/{label}"),
        None => chip.to_string(),
    };
    let known = match key.as_str() {
        // AMD's control temperature: the die reading the firmware acts on.
        "k10temp/Tctl" | "zenpower/Tdie" => Some("CPU"),
        k if k.starts_with("coretemp/Package") => Some("CPU"),
        // The hottest spot on the die, which is what rises first under load.
        "amdgpu/junction" => Some("GPU"),
        "amdgpu/edge" => Some("GPU Edge"),
        "amdgpu/mem" => Some("VRAM"),
        // The drive-wide composite of every NVMe sensor.
        "nvme/Composite" => Some("NVMe"),
        _ => None,
    };
    match (known, label) {
        (Some(name), _) => name.to_string(),
        (None, Some(label)) => format!("{} {label}", chip_kind(chip)),
        (None, None) => chip_kind(chip).to_string(),
    }
}

/// What sysfs says a sensor's thresholds are. `None` where the driver has no such file.
#[derive(Debug, Clone, Copy, PartialEq)]
struct SysfsThresholds {
    crit: Option<f32>,
    max: Option<f32>,
}

/// How thresholds resolve.
///
/// 1. the config's `[system.thresholds]`
/// 2. sysfs `_crit` / `_max`
/// 3. with only `_crit`, warn becomes crit * 0.85
/// 4. the config's `warn` / `crit`
fn resolve_thresholds(config: &SystemConfig, key: &str, sysfs: SysfsThresholds) -> (f32, f32) {
    let own = config.thresholds.get(key).copied().unwrap_or_default();
    let crit = own.crit.or(sysfs.crit).unwrap_or(config.crit);
    let warn = own
        .warn
        .or(sysfs.max)
        .or_else(|| sysfs.crit.map(|c| c * 0.85))
        .unwrap_or(config.warn);
    (warn, crit)
}

/// A sensor found under hwmon: its key, and what is needed to read it.
struct Found {
    key: String,
    chip: String,
    label: Option<String>,
    /// `.../tempN`, with `_input`, `_crit` and `_max` to be appended.
    prefix: String,
}

impl Found {
    fn read(&self) -> Option<f32> {
        read_millicelsius(&format!("{}_input", self.prefix))
    }

    fn sysfs_thresholds(&self) -> SysfsThresholds {
        SysfsThresholds {
            crit: read_millicelsius(&format!("{}_crit", self.prefix)),
            max: read_millicelsius(&format!("{}_max", self.prefix)),
        }
    }
}

/// Every temperature sensor under `root`, in a stable order. Only the chip names and
/// the labels are read, which are fixed strings in every driver: no temperature.
///
/// Two sensors with the same key (two drives of the same kind) are both listed; the
/// first in path order is the one a key refers to.
fn find_all(root: &Path) -> std::io::Result<Vec<Found>> {
    let mut chips: Vec<PathBuf> = std::fs::read_dir(root)?
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .collect();
    chips.sort();

    let mut found = Vec::new();
    for chip in chips {
        let Some(name) = read_trimmed(&chip.join("name")) else {
            continue;
        };
        let Ok(entries) = std::fs::read_dir(&chip) else {
            continue;
        };
        let mut inputs: Vec<PathBuf> = entries
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| is_temp_input(p))
            .collect();
        inputs.sort();
        for input in inputs {
            let prefix = strip_suffix_path(&input, "_input");
            let label = read_trimmed(&PathBuf::from(format!("{prefix}_label")));
            let key = match &label {
                Some(l) => format!("{name}/{l}"),
                None => name.clone(),
            };
            found.push(Found {
                key,
                chip: name.clone(),
                label,
                prefix,
            });
        }
    }
    Ok(found)
}

/// A listed sensor, matched to its file.
struct Resolved {
    found: Found,
    sysfs: SysfsThresholds,
}

/// Reads the sensors the config lists, remembering which file each one is.
///
/// The files are looked up again whenever a listed key has none - a driver loaded
/// after startup, or a key that matches nothing - and when a read fails. Thresholds
/// are read when a key is matched and kept, since on some drivers each read is a
/// command to the device (nvme answers `temp1_max` with a Get Features admin command).
/// [`Scanner::forget`] makes the next read look everything up again.
pub struct Scanner {
    root: PathBuf,
    resolved: HashMap<String, Resolved>,
}

impl Scanner {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            resolved: HashMap::new(),
        }
    }

    /// The real `/sys/class/hwmon`.
    pub fn system() -> Self {
        Self::new(HWMON_DIR)
    }

    pub fn forget(&mut self) {
        self.resolved.clear();
    }

    /// Read the listed sensors, in the config's order. A key with no sensor, or one
    /// that fails to read, is left out rather than failing the rest.
    pub fn read(&mut self, config: &SystemConfig) -> std::io::Result<Vec<Reading>> {
        let keys = config.keys();
        if keys.iter().any(|key| !self.resolved.contains_key(*key)) {
            self.resolve(&keys)?;
        }
        let mut readings = Vec::new();
        for key in keys {
            let Some(resolved) = self.resolved.get(key) else {
                continue;
            };
            let Some(celsius) = resolved.found.read() else {
                // Gone, or the driver refused: look it up again next time.
                self.resolved.remove(key);
                continue;
            };
            let (warn, crit) = resolve_thresholds(config, key, resolved.sysfs);
            let name = config.names.get(key).cloned().unwrap_or_else(|| {
                builtin_name(&resolved.found.chip, resolved.found.label.as_deref())
            });
            readings.push(Reading {
                key: key.to_string(),
                name,
                celsius,
                warn,
                crit,
            });
        }
        Ok(readings)
    }

    fn resolve(&mut self, keys: &[&str]) -> std::io::Result<()> {
        for found in find_all(&self.root)? {
            if keys.contains(&found.key.as_str()) && !self.resolved.contains_key(&found.key) {
                let sysfs = found.sysfs_thresholds();
                self.resolved
                    .insert(found.key.clone(), Resolved { found, sysfs });
            }
        }
        Ok(())
    }
}

/// A sensor this machine has, for `--list-sensors`.
pub struct Available {
    pub key: String,
    pub name: String,
    /// The reading and its thresholds. `None` for a sensor that failed to read.
    pub reading: Option<Reading>,
}

/// Every temperature sensor under hwmon, each read once.
pub fn list(config: &SystemConfig) -> std::io::Result<Vec<Available>> {
    list_in(Path::new(HWMON_DIR), config)
}

fn list_in(root: &Path, config: &SystemConfig) -> std::io::Result<Vec<Available>> {
    Ok(find_all(root)?
        .into_iter()
        .map(|found| {
            let name = config
                .names
                .get(&found.key)
                .cloned()
                .unwrap_or_else(|| builtin_name(&found.chip, found.label.as_deref()));
            let reading = found.read().map(|celsius| {
                let (warn, crit) = resolve_thresholds(config, &found.key, found.sysfs_thresholds());
                Reading {
                    key: found.key.clone(),
                    name: name.clone(),
                    celsius,
                    warn,
                    crit,
                }
            });
            Available {
                key: found.key,
                name,
                reading,
            }
        })
        .collect())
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
    /// Read now, looking every sensor and its thresholds up again.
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
    pub config: SystemConfig,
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
                        Some(commands) if !commands.is_empty() => scanner.forget(),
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
    use crate::config::Thresholds;

    #[test]
    fn a_part_known_by_one_reading_takes_the_parts_name() {
        assert_eq!(builtin_name("k10temp", Some("Tctl")), "CPU");
        assert_eq!(builtin_name("coretemp", Some("Package id 0")), "CPU");
        assert_eq!(builtin_name("amdgpu", Some("junction")), "GPU");
        assert_eq!(builtin_name("amdgpu", Some("edge")), "GPU Edge");
        assert_eq!(builtin_name("amdgpu", Some("mem")), "VRAM");
        assert_eq!(builtin_name("nvme", Some("Composite")), "NVMe");
    }

    /// Anything the table does not know is its chip's kind and its raw label.
    #[test]
    fn anything_else_is_its_kind_and_label() {
        assert_eq!(builtin_name("asusec", Some("VRM")), "MB VRM");
        assert_eq!(builtin_name("k10temp", Some("Tccd1")), "CPU Tccd1");
        assert_eq!(builtin_name("mt7921_phy0", None), "WiFi");
        assert_eq!(
            builtin_name("weird_chip", Some("temp1")),
            "weird_chip temp1"
        );
    }

    #[test]
    fn thresholds_resolve_config_then_sysfs_then_fallback() {
        let mut c = SystemConfig::default();
        let only_crit = SysfsThresholds {
            crit: Some(100.0),
            max: None,
        };
        assert_eq!(resolve_thresholds(&c, "k", only_crit), (85.0, 100.0));
        let none = SysfsThresholds {
            crit: None,
            max: None,
        };
        assert_eq!(resolve_thresholds(&c, "k", none), (75.0, 90.0));
        c.thresholds.insert(
            "k".into(),
            Thresholds {
                warn: Some(60.0),
                crit: None,
            },
        );
        assert_eq!(resolve_thresholds(&c, "k", only_crit), (60.0, 100.0));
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

    #[test]
    fn warn_and_crit_classify() {
        let mut r = Reading {
            key: "a".into(),
            name: "a".into(),
            celsius: 80.0,
            warn: 75.0,
            crit: 90.0,
        };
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

    fn drive(root: &Path) {
        chip(
            root,
            "hwmon1",
            "nvme",
            &[
                ("temp1_input", "35000"),
                ("temp1_label", "Composite"),
                ("temp1_max", "70000"),
                ("temp1_crit", "85000"),
            ],
        );
    }

    fn listing(keys: &[&str]) -> SystemConfig {
        SystemConfig {
            temps: keys.iter().map(|k| k.to_string()).collect(),
            ..SystemConfig::default()
        }
    }

    fn keys(readings: &[Reading]) -> Vec<&str> {
        readings.iter().map(|r| r.key.as_str()).collect()
    }

    /// The config's order, whatever order hwmon numbers the chips in.
    #[test]
    fn only_the_listed_sensors_are_read_in_the_listed_order() {
        let root = scratch("listed");
        cpu(&root, "100000");
        drive(&root);
        chip(
            &root,
            "hwmon2",
            "asusec",
            &[("temp1_input", "30000"), ("temp1_label", "VRM")],
        );
        let out = Scanner::new(&root)
            .read(&listing(&["nvme/Composite", "k10temp/Tctl"]))
            .unwrap();
        assert_eq!(keys(&out), ["nvme/Composite", "k10temp/Tctl"]);
        assert_eq!(out[0].name, "NVMe");
    }

    /// Nothing listed means nothing opened, not even the hwmon directory.
    #[test]
    fn an_empty_list_reads_nothing() {
        let missing = std::env::temp_dir().join("pippipit-test-hwmon-does-not-exist");
        let out = Scanner::new(&missing).read(&SystemConfig::default());
        assert_eq!(out.unwrap(), []);
    }

    #[test]
    fn a_configured_name_wins() {
        let root = scratch("named");
        drive(&root);
        let mut config = listing(&["nvme/Composite"]);
        config.names.insert("nvme/Composite".into(), "SSD".into());
        assert_eq!(Scanner::new(&root).read(&config).unwrap()[0].name, "SSD");
    }

    #[test]
    fn thresholds_are_read_once_until_forgotten() {
        let root = scratch("thresholds");
        cpu(&root, "100000");
        let config = listing(&["k10temp/Tctl"]);
        let mut scanner = Scanner::new(&root);

        assert_eq!(scanner.read(&config).unwrap()[0].crit, 100.0);

        cpu(&root, "80000");
        assert_eq!(
            scanner.read(&config).unwrap()[0].crit,
            100.0,
            "a later read keeps the threshold it read first"
        );

        scanner.forget();
        assert_eq!(scanner.read(&config).unwrap()[0].crit, 80.0);
    }

    /// Only the thresholds are kept: the temperature itself is read every time.
    #[test]
    fn the_temperature_is_read_every_time() {
        let root = scratch("every-time");
        cpu(&root, "100000");
        let config = listing(&["k10temp/Tctl"]);
        let mut scanner = Scanner::new(&root);
        assert_eq!(scanner.read(&config).unwrap()[0].celsius, 40.0);
        std::fs::write(root.join("hwmon0/temp1_input"), "45000\n").unwrap();
        assert_eq!(scanner.read(&config).unwrap()[0].celsius, 45.0);
    }

    /// A listed sensor whose driver loads after startup shows up on the next read.
    #[test]
    fn a_sensor_that_appears_later_is_found() {
        let root = scratch("appears");
        cpu(&root, "100000");
        let config = listing(&["k10temp/Tctl", "nvme/Composite"]);
        let mut scanner = Scanner::new(&root);
        assert_eq!(keys(&scanner.read(&config).unwrap()), ["k10temp/Tctl"]);

        drive(&root);
        let out = scanner.read(&config).unwrap();
        assert_eq!(keys(&out), ["k10temp/Tctl", "nvme/Composite"]);
        assert_eq!((out[1].warn, out[1].crit), (70.0, 85.0));
    }

    /// The hwmon numbers change between boots, so a sensor whose file moves is found
    /// again rather than lost.
    #[test]
    fn a_sensor_that_moves_is_found_again() {
        let root = scratch("moves");
        cpu(&root, "100000");
        let config = listing(&["k10temp/Tctl"]);
        let mut scanner = Scanner::new(&root);
        scanner.read(&config).unwrap();

        std::fs::rename(root.join("hwmon0"), root.join("hwmon5")).unwrap();
        assert_eq!(scanner.read(&config).unwrap(), [], "the old file is gone");
        assert_eq!(keys(&scanner.read(&config).unwrap()), ["k10temp/Tctl"]);
    }

    /// The listing has every sensor, with the name the panel would show.
    #[test]
    fn the_listing_has_every_sensor() {
        let root = scratch("list");
        cpu(&root, "100000");
        chip(&root, "hwmon1", "mt7921_phy0", &[("temp1_input", "52000")]);
        let mut config = SystemConfig::default();
        config.names.insert("k10temp/Tctl".into(), "Die".into());
        let all = list_in(&root, &config).unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].name, "Die", "the name the panel would show");
        assert_eq!(all[0].reading.as_ref().unwrap().celsius, 40.0);
        assert_eq!(all[1].name, "WiFi");
        assert_eq!(all[1].reading.as_ref().unwrap().celsius, 52.0);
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
            config: listing(&["k10temp/Tctl"]),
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
