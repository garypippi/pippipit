//! How busy the machine is: CPU time from `/proc/stat`, memory from `/proc/meminfo`,
//! and the GPU's load and VRAM from the amdgpu files under `/sys/class/drm`.
//!
//! Every file read here is a counter the kernel already keeps, except
//! `gpu_busy_percent`, which asks the SMU for its metrics table. The driver answers that
//! from a copy at most a millisecond old, and refuses rather than waking a GPU that is
//! runtime-suspended - the same cost as the amdgpu temperature the sensors read.
//!
//! The DRM card numbers are not stable either, so the GPU is found by what its
//! directory holds, never by its number.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::config::BarKind;

use crate::sources::provider::{
    COALESCE_WINDOW, Coalesce, Fold, ProviderHandle, Shutdown, wait_for_commands,
};

/// Cumulative CPU time over every core, in clock ticks. A percentage needs two of these.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CpuTimes {
    pub busy: u64,
    pub total: u64,
}

/// How much of something is in use, in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Usage {
    pub used: u64,
    pub total: u64,
}

impl Usage {
    /// The share in use, 0-100.
    pub fn percent(&self) -> u16 {
        if self.total == 0 {
            return 0;
        }
        (self.used.min(self.total) * 100 / self.total) as u16
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Gpu {
    /// `None` while the driver refuses the read, which it does for a suspended GPU, and
    /// when no GPU bar asks for it.
    pub busy: Option<u16>,
    pub vram: Usage,
}

/// One reading. Each part is `None` when no bar asks for it or its files could not be
/// read, and the rest still arrive: a machine with no amdgpu card still has a CPU.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Load {
    pub cpu: Option<CpuTimes>,
    pub memory: Option<Usage>,
    pub gpu: Option<Gpu>,
}

/// The `cpu` line of `/proc/stat`. Idle is `idle` plus `iowait`; guest time is already
/// counted inside `user` and `nice`, so only the first eight fields are summed.
fn parse_stat(stat: &str) -> Option<CpuTimes> {
    let line = stat.lines().find(|l| l.starts_with("cpu "))?;
    let fields: Vec<u64> = line
        .split_whitespace()
        .skip(1)
        .take(8)
        .map(|f| f.parse().ok())
        .collect::<Option<_>>()?;
    if fields.len() < 5 {
        return None;
    }
    let total: u64 = fields.iter().sum();
    let idle = fields[3] + fields[4];
    Some(CpuTimes {
        busy: total - idle,
        total,
    })
}

/// Used memory is `MemTotal - MemAvailable`: page cache the kernel would give back
/// counts as free, which is what "how much room is left" means.
fn parse_meminfo(meminfo: &str) -> Option<Usage> {
    let field = |name: &str| -> Option<u64> {
        let line = meminfo.lines().find(|l| l.starts_with(name))?;
        let kib: u64 = line[name.len()..]
            .trim()
            .trim_end_matches("kB")
            .trim()
            .parse()
            .ok()?;
        Some(kib * 1024)
    };
    let total = field("MemTotal:")?;
    let available = field("MemAvailable:")?;
    Some(Usage {
        used: total.saturating_sub(available),
        total,
    })
}

/// Reads the three, remembering which card is the GPU and how much VRAM it has.
pub struct Reader {
    proc: PathBuf,
    drm: PathBuf,
    /// The card's `device` directory and its VRAM size, which does not change. Found
    /// again when a read from it fails, in case the card went away.
    gpu: Option<(PathBuf, u64)>,
}

impl Reader {
    pub fn new(proc: impl Into<PathBuf>, drm: impl Into<PathBuf>) -> Self {
        Self {
            proc: proc.into(),
            drm: drm.into(),
            gpu: None,
        }
    }

    /// The real `/proc` and `/sys/class/drm`.
    pub fn system() -> Self {
        Self::new("/proc", "/sys/class/drm")
    }

    /// Read what `bars` shows, and nothing else.
    pub fn read(&mut self, bars: &[BarKind]) -> Load {
        let wants = |kind| bars.contains(&kind);
        Load {
            cpu: wants(BarKind::Cpu)
                .then(|| read(&self.proc.join("stat")).and_then(|s| parse_stat(&s)))
                .flatten(),
            memory: wants(BarKind::Mem)
                .then(|| read(&self.proc.join("meminfo")).and_then(|s| parse_meminfo(&s)))
                .flatten(),
            gpu: (wants(BarKind::Gpu) || wants(BarKind::Vram))
                .then(|| self.read_gpu(wants(BarKind::Gpu)))
                .flatten(),
        }
    }

    /// The load is asked of the GPU's firmware, so it is read only when `busy` says a
    /// bar shows it; the VRAM figures are the driver's own counters.
    fn read_gpu(&mut self, busy: bool) -> Option<Gpu> {
        if self.gpu.is_none() {
            self.gpu = find_gpu(&self.drm);
        }
        let (device, total) = self.gpu.as_ref()?;
        let Some(used) = read_number(&device.join("mem_info_vram_used")) else {
            self.gpu = None;
            return None;
        };
        Some(Gpu {
            busy: busy
                .then(|| read_number(&device.join("gpu_busy_percent")))
                .flatten()
                .map(|p| p.min(100) as u16),
            vram: Usage {
                used,
                total: *total,
            },
        })
    }
}

/// The first `cardN` whose device reports a load and a VRAM size, in name order.
///
/// Connector entries (`card0-DP-1`) point at the same device and are skipped. So is a
/// card without `gpu_busy_percent`, which is every driver but amdgpu.
fn find_gpu(drm: &Path) -> Option<(PathBuf, u64)> {
    let mut cards: Vec<PathBuf> = std::fs::read_dir(drm)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.strip_prefix("card"))
                .is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
        })
        .collect();
    cards.sort();
    cards.into_iter().find_map(|card| {
        let device = card.join("device");
        if !device.join("gpu_busy_percent").exists() {
            return None;
        }
        let total = read_number(&device.join("mem_info_vram_total")).filter(|t| *t > 0)?;
        Some((device, total))
    })
}

fn read(path: &Path) -> Option<String> {
    std::fs::read_to_string(path).ok()
}

fn read_number(path: &Path) -> Option<u64> {
    read(path)?.trim().parse().ok()
}

pub enum LoadCommand {
    /// Read now.
    Refresh,
}

impl Coalesce for LoadCommand {
    type Key = ();

    fn key(&self) -> Self::Key {}

    fn fold(&mut self, _next: &Self) -> Fold {
        Fold::Merged
    }
}

/// Reads the load on its own thread. Detached for the same reason the sensors are: a
/// sysfs read cannot be timed out, and one stuck in a driver must not hold up quitting.
pub struct LoadProvider {
    pub bars: Vec<BarKind>,
    pub tick: Duration,
    pub reader: Reader,
}

impl LoadProvider {
    pub fn spawn(
        self,
        samples: calloop::channel::Sender<Load>,
    ) -> Result<ProviderHandle<LoadCommand>, String> {
        let (tx, rx) = std::sync::mpsc::channel();
        let shutdown = Shutdown::new();
        let stop = shutdown.clone();
        let Self {
            bars,
            tick,
            mut reader,
        } = self;
        let join = std::thread::Builder::new()
            .name("pippipit-load".into())
            .spawn(move || {
                loop {
                    let sample = reader.read(&bars);
                    if stop.is_requested() || samples.send(sample).is_err() {
                        return;
                    }
                    let deadline = Instant::now() + tick;
                    if wait_for_commands(&rx, &stop, deadline, COALESCE_WINDOW).is_none() {
                        return;
                    }
                }
            })
            .map_err(|e| format!("failed to spawn the load thread: {e}"))?;
        Ok(ProviderHandle::detached(tx, shutdown, join))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: &[BarKind] = &[BarKind::Cpu, BarKind::Mem, BarKind::Gpu, BarKind::Vram];

    #[test]
    fn stat_counts_iowait_as_idle_and_skips_guest_time() {
        // user nice system idle iowait irq softirq steal guest guest_nice
        let stat = "cpu  100 10 50 800 40 0 0 0 30 5\ncpu0 1 1 1 1 1 0 0 0 0 0\n";
        assert_eq!(
            parse_stat(stat),
            Some(CpuTimes {
                busy: 160,
                total: 1000
            })
        );
    }

    #[test]
    fn stat_without_a_cpu_line_is_none() {
        assert_eq!(parse_stat("intr 1 2 3\n"), None);
    }

    #[test]
    fn meminfo_counts_available_memory_as_free() {
        let meminfo = "MemTotal:       1000 kB\nMemFree:         100 kB\nMemAvailable:    600 kB\n";
        assert_eq!(
            parse_meminfo(meminfo),
            Some(Usage {
                used: 400 * 1024,
                total: 1000 * 1024
            })
        );
    }

    #[test]
    fn percent_saturates_and_survives_an_empty_total() {
        assert_eq!(Usage { used: 5, total: 10 }.percent(), 50);
        assert_eq!(
            Usage {
                used: 20,
                total: 10
            }
            .percent(),
            100
        );
        assert_eq!(Usage { used: 5, total: 0 }.percent(), 0);
    }

    /// A fresh fake `/proc` and `/sys/class/drm`, removed first in case a run was cut short.
    fn scratch(name: &str) -> (PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!("pippipit-test-load-{name}"));
        let _ = std::fs::remove_dir_all(&root);
        let (proc, drm) = (root.join("proc"), root.join("drm"));
        std::fs::create_dir_all(&proc).unwrap();
        std::fs::create_dir_all(&drm).unwrap();
        (proc, drm)
    }

    fn card(drm: &Path, name: &str, files: &[(&str, &str)]) {
        let device = drm.join(name).join("device");
        std::fs::create_dir_all(&device).unwrap();
        for (file, contents) in files {
            std::fs::write(device.join(file), format!("{contents}\n")).unwrap();
        }
    }

    #[test]
    fn the_gpu_is_the_card_that_reports_a_load() {
        let (proc, drm) = scratch("find");
        // A display-only card first, then a connector entry that must be skipped.
        card(&drm, "card0", &[("mem_info_vram_total", "100")]);
        card(&drm, "card1-DP-1", &[("gpu_busy_percent", "99")]);
        card(
            &drm,
            "card1",
            &[
                ("gpu_busy_percent", "45"),
                ("mem_info_vram_used", "25"),
                ("mem_info_vram_total", "100"),
            ],
        );
        let gpu = Reader::new(&proc, &drm).read(ALL).gpu.unwrap();
        assert_eq!(gpu.busy, Some(45));
        assert_eq!(
            gpu.vram,
            Usage {
                used: 25,
                total: 100
            }
        );
    }

    #[test]
    fn a_refused_load_read_keeps_the_vram() {
        let (proc, drm) = scratch("refused");
        card(
            &drm,
            "card0",
            &[
                ("gpu_busy_percent", "45"),
                ("mem_info_vram_used", "25"),
                ("mem_info_vram_total", "100"),
            ],
        );
        let mut reader = Reader::new(&proc, &drm);
        reader.read(ALL);
        std::fs::write(drm.join("card0/device/gpu_busy_percent"), "").unwrap();
        let gpu = reader.read(ALL).gpu.unwrap();
        assert_eq!(gpu.busy, None);
        assert_eq!(gpu.vram.used, 25);
    }

    #[test]
    fn the_vram_size_is_read_once() {
        let (proc, drm) = scratch("total-once");
        card(
            &drm,
            "card0",
            &[
                ("gpu_busy_percent", "0"),
                ("mem_info_vram_used", "25"),
                ("mem_info_vram_total", "100"),
            ],
        );
        let mut reader = Reader::new(&proc, &drm);
        reader.read(ALL);
        std::fs::write(drm.join("card0/device/mem_info_vram_total"), "999\n").unwrap();
        assert_eq!(reader.read(ALL).gpu.unwrap().vram.total, 100);
    }

    /// A VRAM bar alone does not ask the firmware for the load.
    #[test]
    fn only_what_the_bars_show_is_read() {
        let (proc, drm) = scratch("wanted");
        std::fs::write(proc.join("stat"), "cpu  1 0 1 8 0 0 0 0 0 0\n").unwrap();
        card(
            &drm,
            "card0",
            &[
                ("gpu_busy_percent", "45"),
                ("mem_info_vram_used", "25"),
                ("mem_info_vram_total", "100"),
            ],
        );
        let load = Reader::new(&proc, &drm).read(&[BarKind::Vram]);
        assert_eq!(load.cpu, None);
        assert_eq!(load.gpu.unwrap().busy, None);
        assert_eq!(Reader::new(&proc, &drm).read(&[]), Load::default());
    }

    #[test]
    fn a_machine_without_the_files_reads_as_nothing() {
        let (proc, drm) = scratch("empty");
        assert_eq!(Reader::new(&proc, &drm).read(ALL), Load::default());
    }
}
