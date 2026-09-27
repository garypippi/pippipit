//! Beats, from a cava of pippipit's own.
//!
//! A cava already drawing in another terminal cannot be read: it has one output, and
//! that output is its own drawing. So this runs a second one with raw output, its
//! config handed over on stdin so no file is left behind, and turns its bars into
//! beats. cava samples audio for as long as it runs, silence included, so it runs only
//! while it is asked to listen: the state asks while something is playing and the
//! pet is on screen.

use std::io::{BufRead, BufReader, Write};
use std::ops::Range;
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStdout, Command, Stdio};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::sources::provider::{
    COALESCE_WINDOW, Coalesce, Fold, ProviderHandle, Shutdown, wait_for_commands,
};
use crate::util::proc;

/// Frames a second. A beat is seen at most one frame late, and cava's cost grows with it.
const FRAMERATE: u32 = 20;

/// cava's config. Mono puts the bass in the first bars; stereo would mirror it into
/// the middle. Little noise reduction keeps the bars quick enough to show a beat.
fn config() -> String {
    format!(
        "[general]\nbars = 8\nframerate = {FRAMERATE}\n\
         [output]\nmethod = raw\nraw_target = /dev/stdout\ndata_format = ascii\n\
         ascii_max_range = 100\nchannels = mono\n\
         [smoothing]\nnoise_reduction = 30\n"
    )
}

/// A hit in the music: a kick in the bass, or a snare (or a sung note's onset) in the mids.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Beat {
    /// A strong one is loud as well as sudden.
    Kick {
        strong: bool,
    },
    Snare,
}

/// Tells hits apart from a band merely being loud or busy: a hit is a rise from one
/// frame to the next well above the band's usual rise. Measuring against the band's own
/// usual rise, not a fixed level, keeps a quiet track and a loud one both dancing.
#[derive(Debug)]
struct Onset {
    /// The bars the band is made of. With cava's 8 mono bars from 50 Hz to 10 kHz,
    /// 0..2 is the kick (up to about 190 Hz) and 2..6 the snare and voices (to about 2.7 kHz).
    bars: Range<usize>,
    /// The band's level in the frame before; `None` before the first frame.
    last: Option<f32>,
    /// The band's rise from frame to frame, averaged over roughly the last second, a
    /// fall counting as no rise.
    usual: f32,
    /// Frames since the last hit.
    since: u32,
}

/// How many times its usual rise a band has to rise.
const RISE: f32 = 2.0;
/// And by at least this much, so near-silence does not make its own tiny hits.
const FLOOR: f32 = 3.0;
/// A kick rising twice as far as it has to is a strong one.
const STRONG: f32 = 2.0;
/// Hits in one band closer than this are one hit: 250 ms, faster than any tempo worth
/// dancing to.
const GAP_FRAMES: u32 = FRAMERATE / 4;

impl Onset {
    fn new(bars: Range<usize>) -> Self {
        Self {
            bars,
            last: None,
            usual: 0.0,
            // The first hit has no earlier one to be too close to.
            since: GAP_FRAMES,
        }
    }

    /// Take one frame and, if it is a hit, say how many times the needed rise it rose.
    fn feed(&mut self, bars: &[u16]) -> Option<f32> {
        let band = bars.get(self.bars.clone()).unwrap_or_default();
        let level = band.iter().map(|&b| f32::from(b)).sum::<f32>() / band.len().max(1) as f32;
        self.since = self.since.saturating_add(1);
        let rise = (level - self.last.replace(level)?).max(0.0);
        let needed = self.usual * RISE + FLOOR;
        self.usual += (rise - self.usual) * 0.05;
        if rise <= needed || self.since < GAP_FRAMES {
            return None;
        }
        self.since = 0;
        Some(rise / needed)
    }
}

/// Turns frames of bars into hits, the bass and the mids each on their own.
#[derive(Debug)]
pub struct Detector {
    bass: Onset,
    mids: Onset,
}

impl Default for Detector {
    fn default() -> Self {
        Self {
            bass: Onset::new(0..2),
            mids: Onset::new(2..6),
        }
    }
}

impl Detector {
    /// Take one frame of bars, each 0..=100, and say whether it is a hit. A kick and a
    /// snare together are a kick: the bounce already shows the moment.
    pub fn feed(&mut self, bars: &[u16]) -> Option<Beat> {
        let kick = self.bass.feed(bars);
        let snare = self.mids.feed(bars);
        match (kick, snare) {
            (Some(times), _) => Some(Beat::Kick {
                strong: times >= STRONG,
            }),
            (None, Some(_)) => Some(Beat::Snare),
            (None, None) => None,
        }
    }
}

/// `"0;12;40;"` becomes the bars; anything unreadable is skipped.
pub fn parse_frame(line: &str) -> Vec<u16> {
    line.split(';')
        .filter_map(|bar| bar.trim().parse().ok())
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CavaCommand {
    /// Run cava, or stop it.
    Listen(bool),
}

impl Coalesce for CavaCommand {
    type Key = ();

    fn key(&self) {}

    /// Only the last word counts: a play and a pause in one burst leave cava stopped.
    fn fold(&mut self, next: &Self) -> Fold {
        *self = *next;
        Fold::Merged
    }
}

/// How often a running cava is checked for having died on its own.
const HEALTH_CHECK: Duration = Duration::from_secs(5);

pub struct CavaProvider {
    /// The cava to run.
    pub program: String,
}

/// A running cava and the thread reading it.
struct Running {
    child: Child,
    reader: JoinHandle<()>,
}

impl CavaProvider {
    pub fn spawn(
        self,
        beats: calloop::channel::Sender<Beat>,
    ) -> Result<ProviderHandle<CavaCommand>, String> {
        let (tx, rx) = std::sync::mpsc::channel();
        let shutdown = Shutdown::new();
        let stop = shutdown.clone();
        let join = std::thread::Builder::new()
            .name("pippipit-cava".into())
            .spawn(move || {
                let mut running: Option<Running> = None;
                loop {
                    let deadline = Instant::now() + HEALTH_CHECK;
                    let Some(burst) = wait_for_commands(&rx, &stop, deadline, COALESCE_WINDOW)
                    else {
                        break;
                    };
                    if let Some(CavaCommand::Listen(listen)) = burst.last() {
                        match (listen, running.is_some()) {
                            (true, false) => running = start(&self.program, &beats),
                            (false, true) => end(running.take()),
                            _ => {}
                        }
                    }
                    // A cava that exited is cleared away, and started again only on the
                    // next ask to listen: one that fails at once must not be restarted
                    // every few seconds.
                    if let Some(run) = &mut running
                        && !matches!(run.child.try_wait(), Ok(None))
                    {
                        end(running.take());
                    }
                }
                end(running.take());
            })
            .map_err(|e| format!("failed to spawn the cava thread: {e}"))?;
        Ok(ProviderHandle::new(tx, shutdown, join))
    }
}

/// Start cava and a thread reading its bars. `None` when cava cannot be started, which
/// leaves the pet dancing to nothing rather than stopping the panel.
fn start(program: &str, beats: &calloop::channel::Sender<Beat>) -> Option<Running> {
    let mut command = Command::new(program);
    command
        .args(["-p", "/dev/stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        // Its own group, so a stop takes anything it started with it.
        .process_group(0);
    // This thread outlives the child or kills it, so the child dies with it.
    let mut child = proc::die_with_parent(&mut command).spawn().ok()?;
    // Dropping stdin closes it, which ends the config. A cava that has already exited
    // makes the write fail, and the reader then finds its output closed and ends.
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(config().as_bytes());
    }
    let Some(stdout) = child.stdout.take() else {
        proc::kill_group(&mut child);
        return None;
    };
    let beats = beats.clone();
    match std::thread::Builder::new()
        .name("pippipit-cavar".into())
        .spawn(move || read(stdout, &beats))
    {
        Ok(reader) => Some(Running { child, reader }),
        Err(_) => {
            proc::kill_group(&mut child);
            None
        }
    }
}

/// Send a beat for each frame that is one, until cava's output ends.
fn read(stdout: ChildStdout, beats: &calloop::channel::Sender<Beat>) {
    let mut detector = Detector::default();
    for line in BufReader::new(stdout).lines() {
        let Ok(line) = line else {
            return;
        };
        if let Some(beat) = detector.feed(&parse_frame(&line))
            && beats.send(beat).is_err()
        {
            return; // the event loop is gone
        }
    }
}

/// Stop cava and wait for its reader. The reader blocks on the pipe, which has no
/// timeout, so it is the kill that ends it.
fn end(running: Option<Running>) {
    if let Some(mut run) = running {
        proc::kill_group(&mut run.child);
        let _ = run.reader.join();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Feeds one frame per pair, the bass and the mids each set across their bars, and
    /// says where hits fell. A quiet frame goes first, for the first pair to rise from.
    fn hits(frames: &[(u16, u16)]) -> Vec<(usize, Beat)> {
        let mut detector = Detector::default();
        detector.feed(&[5; 8]);
        frames
            .iter()
            .enumerate()
            .filter_map(|(i, &(bass, mids))| {
                detector
                    .feed(&[bass, bass, mids, mids, mids, mids, 5, 5])
                    .map(|beat| (i, beat))
            })
            .collect()
    }

    /// Frames with the mids held quiet.
    fn bass_only(bass: &[u16]) -> Vec<(u16, u16)> {
        bass.iter().map(|&b| (b, 5)).collect()
    }

    #[test]
    fn a_frame_parses_to_its_bars() {
        assert_eq!(parse_frame("0;12;100;"), vec![0, 12, 100]);
        assert_eq!(parse_frame(""), Vec::<u16>::new());
        assert_eq!(parse_frame("3;x;4;"), vec![3, 4]);
    }

    /// A kick every half second over a quiet bed is one hit each.
    #[test]
    fn kicks_are_hits() {
        let mut bass = Vec::new();
        for _ in 0..8 {
            bass.extend([80, 50, 20, 10, 10, 10, 10, 10, 10, 10]);
        }
        let found = hits(&bass_only(&bass));
        assert_eq!(found.len(), 8, "{found:?}");
        assert!(found.iter().all(|&(i, _)| i % 10 == 0));
        assert!(
            found
                .iter()
                .all(|(_, beat)| *beat == Beat::Kick { strong: true })
        );
    }

    /// A kick that only just clears the bar is a kick all the same, just not a strong one.
    #[test]
    fn a_soft_kick_is_a_weak_one() {
        let found = hits(&bass_only(&[5, 5, 5, 9, 5, 5]));
        assert_eq!(found, vec![(3, Beat::Kick { strong: false })]);
    }

    /// Loud but steady bass, or a slow swell, is not a hit.
    #[test]
    fn steady_or_swelling_bass_is_not_a_hit() {
        assert!(
            hits(&bass_only(&[90; 60])).len() <= 1,
            "only its onset, if that"
        );
        let swell: Vec<u16> = (0..100).step_by(2).collect();
        assert!(hits(&bass_only(&swell)).is_empty());
    }

    /// Mids that wiggle all the time, as a busy mix does, stop counting as hits once
    /// the wiggle is what they usually do.
    #[test]
    fn a_band_that_is_always_busy_settles() {
        let frames: Vec<(u16, u16)> = (0..200)
            .map(|i| (5, if i % 2 == 0 { 20 } else { 28 }))
            .collect();
        let found = hits(&frames);
        assert!(found.iter().all(|&(i, _)| i < 40), "{found:?}");
    }

    /// Two jumps closer together than the gap count once.
    #[test]
    fn jumps_within_the_gap_are_one_hit() {
        let found = hits(&bass_only(&[5, 60, 5, 80, 5, 5]));
        assert_eq!(found.len(), 1, "{found:?}");
    }

    /// Kick on one and three, snare on two and four: each lands as what it is.
    #[test]
    fn kicks_and_snares_are_told_apart() {
        let mut frames = Vec::new();
        for _ in 0..4 {
            frames.extend([(80, 5), (40, 5), (10, 5), (10, 5), (10, 5)]);
            frames.extend([(10, 70), (10, 40), (10, 10), (10, 10), (10, 10)]);
        }
        let found = hits(&frames);
        assert_eq!(found.len(), 8, "{found:?}");
        for (i, beat) in found {
            match i % 10 {
                0 => assert!(matches!(beat, Beat::Kick { .. }), "{i}: {beat:?}"),
                5 => assert_eq!(beat, Beat::Snare, "{i}"),
                _ => panic!("a hit off the beat at {i}: {beat:?}"),
            }
        }
    }

    /// A kick and a snare in the same frame are a kick.
    #[test]
    fn a_kick_and_a_snare_at_once_are_a_kick() {
        let found = hits(&[(5, 5), (80, 80)]);
        assert_eq!(found, vec![(1, Beat::Kick { strong: true })]);
    }

    /// A stand-in for cava: prints a kick twice a second until killed, ignoring its config.
    fn fake_cava(name: &str) -> std::path::PathBuf {
        let path =
            std::env::temp_dir().join(format!("pippipit-test-cava-{name}-{}", std::process::id()));
        std::fs::write(
            &path,
            "#!/bin/sh\ncat > /dev/null\nwhile :; do\n\
             echo '90;90;5;'; for i in 1 2 3 4 5 6 7 8 9; do echo '5;5;5;'; sleep 0.05; done\n\
             done\n",
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn live(script: &std::path::Path) -> usize {
        std::fs::read_dir("/proc")
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| {
                std::fs::read(entry.path().join("cmdline"))
                    .map(|cmdline| {
                        cmdline
                            .split(|&b| b == 0)
                            .any(|arg| arg == script.as_os_str().as_encoded_bytes())
                    })
                    .unwrap_or(false)
            })
            .count()
    }

    /// Asked to listen, it starts cava and passes its beats on; told to stop, and
    /// again on drop, nothing of cava is left.
    #[test]
    fn listening_starts_cava_and_stopping_ends_it() {
        let script = fake_cava("listen");
        let mut event_loop = calloop::EventLoop::<Vec<Beat>>::try_new().unwrap();
        let (tx, rx) = calloop::channel::channel();
        event_loop
            .handle()
            .insert_source(rx, |event, _, got: &mut Vec<Beat>| {
                if let calloop::channel::Event::Msg(beat) = event {
                    got.push(beat);
                }
            })
            .unwrap();
        let handle = CavaProvider {
            program: script.to_string_lossy().into_owned(),
        }
        .spawn(tx)
        .unwrap();

        let mut got = Vec::new();
        let dispatch_until = |got: &mut Vec<Beat>,
                              event_loop: &mut calloop::EventLoop<'_, Vec<Beat>>,
                              done: &dyn Fn(&Vec<Beat>) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !done(got) && Instant::now() < deadline {
                event_loop
                    .dispatch(Some(Duration::from_millis(50)), got)
                    .unwrap();
            }
        };

        handle.sender().send(CavaCommand::Listen(true)).unwrap();
        dispatch_until(&mut got, &mut event_loop, &|got| got.len() >= 2);
        assert!(got.len() >= 2, "beats arrive: {got:?}");
        assert_eq!(live(&script), 1);

        handle.sender().send(CavaCommand::Listen(false)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while live(&script) > 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(live(&script), 0, "stopped");

        handle.sender().send(CavaCommand::Listen(true)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while live(&script) == 0 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(live(&script), 1, "started again");
        drop(handle);
        assert_eq!(live(&script), 0, "gone with the provider");
        let _ = std::fs::remove_file(&script);
    }

    /// A cava that is not there leaves the provider running and quiet.
    #[test]
    fn a_missing_cava_is_not_fatal() {
        let (tx, _rx) = calloop::channel::channel();
        let handle = CavaProvider {
            program: "/nonexistent/pippipit-cava".into(),
        }
        .spawn(tx)
        .unwrap();
        handle.sender().send(CavaCommand::Listen(true)).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        let t0 = Instant::now();
        drop(handle);
        assert!(t0.elapsed() < Duration::from_secs(2));
    }
}
