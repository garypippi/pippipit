//! pippipit - a desktop status TUI built around Hyprland.
//!
//! Providers wait on the outside world from their own threads; calloop multiplexes what
//! they send back, and only this thread touches the state or the terminal.

mod config;
mod event;
mod pet;
mod sources;
mod state;
mod store;
mod ui;
mod util;

use std::io::{self, Stdout};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use std::sync::mpsc::Sender;

use calloop::channel::{Event as ChannelEvent, channel};
use calloop::signals::{Signal, Signals};
use calloop::timer::{TimeoutAction, Timer};
use calloop::{EventLoop, LoopHandle};
use crossterm::event::{
    DisableMouseCapture, EnableMouseCapture, Event as TermEvent, read as read_term,
};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;

use crate::config::{Config, SignalName};
use crate::event::Event;
use crate::sources::provider::ProviderHandle;
use crate::state::{AppState, Senders};

type Tui = Terminal<CrosstermBackend<Stdout>>;

/// Command-line arguments. There are few enough to parse by hand; clap would not earn its place.
struct Cli {
    config: Option<std::path::PathBuf>,
    no_mouse: bool,
    list_sensors: bool,
}

const USAGE: &str = "\
pippipit — Hyprland status TUI

USAGE:
    pippipit [OPTIONS]

OPTIONS:
    -c, --config <PATH>   Use this config file instead of
                          $XDG_CONFIG_HOME/pippipit/config.toml
        --no-mouse        Do not capture the mouse
                          (keeps the terminal's own text selection working)
        --list-sensors    List what [system] can show on this machine, and exit
    -h, --help            Show this help
    -V, --version         Show the version

KEYS:
    r   refresh all sources
    p   hide the SSID and the address, for a screenshot
    ?   help overlay
    q   quit

Volume, playback and workspace switching are Hyprland keybinds, not pippipit's.
";

fn parse_args() -> Result<Option<Cli>> {
    let mut cli = Cli {
        config: None,
        no_mouse: false,
        list_sensors: false,
    };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                print!("{USAGE}");
                return Ok(None);
            }
            "-V" | "--version" => {
                println!("pippipit {}", env!("CARGO_PKG_VERSION"));
                return Ok(None);
            }
            "--no-mouse" => cli.no_mouse = true,
            "--list-sensors" => cli.list_sensors = true,
            "-c" | "--config" => {
                let path = args
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("--config needs a path"))?;
                cli.config = Some(path.into());
            }
            other => anyhow::bail!("unknown argument: {other}\n\n{USAGE}"),
        }
    }
    Ok(Some(cli))
}

/// Print every bar and temperature this machine can show, and which of them the config
/// already lists. Every temperature is read once.
fn list_sensors(system: &config::SystemConfig) -> Result<()> {
    use sources::load::Reader;

    let gpu = Reader::system()
        .read(&[config::BarKind::Vram])
        .gpu
        .is_some();
    let bars = if gpu {
        "cpu mem gpu vram"
    } else {
        "cpu mem (no amdgpu card: no gpu, vram)"
    };
    println!("bars: {bars}\n");

    let sensors = sources::sensors::list(system).context("failed to read /sys/class/hwmon")?;
    let key_width = sensors
        .iter()
        .map(|s| s.key.len())
        .chain(["KEY".len()])
        .max()
        .unwrap_or(0);
    let name_width = sensors
        .iter()
        .map(|s| s.name.len())
        .chain(["NAME".len()])
        .max()
        .unwrap_or(0);
    println!(
        "{:<key_width$}  {:<name_width$}  {:>5}  {:>5}  {:>5}  LISTED",
        "KEY", "NAME", "NOW", "WARN", "CRIT"
    );
    for sensor in &sensors {
        let listed = if system.trend.contains(&sensor.key) {
            "trend"
        } else if system.temps.contains(&sensor.key) {
            "temps"
        } else {
            ""
        };
        let readings = match &sensor.reading {
            Some(r) => format!(
                "{:>5}  {:>5.0}  {:>5.0}",
                format!("{:.0}°C", r.celsius),
                r.warn,
                r.crit
            ),
            None => format!("{:<19}", "unreadable"),
        };
        let line = format!(
            "{:<key_width$}  {:<name_width$}  {readings}  {listed}",
            sensor.key, sensor.name
        );
        println!("{}", line.trim_end());
    }
    println!(
        "\nEvery sensor listed under [system] is read every system_tick_ms, and some reads\n\
         are not free: an mt7921* read wakes the Wi-Fi radio out of power saving and can take\n\
         up to 3 s, and an iwlwifi* read is a command to the firmware. List those only if\n\
         they are worth it."
    );
    Ok(())
}

fn main() -> Result<()> {
    let Some(cli) = parse_args()? else {
        return Ok(());
    };
    let mut config = match &cli.config {
        Some(path) => Config::load_from(path)?,
        None => Config::load()?,
    };
    if cli.no_mouse {
        config.input.mouse = false;
    }
    if cli.list_sensors {
        return list_sensors(&config.system);
    }

    // Block the signals the panel listens for, before anything else spawns a thread.
    //
    // The signalfd behind the event loop only receives a signal that every thread blocks;
    // one thread left unblocked is enough for the kernel to deliver there instead, and the
    // default action for `SIGUSR1` is to terminate the process. A mask is per-thread and is
    // inherited at spawn, so blocking here - while this is the only thread - covers every
    // thread the run goes on to create, whatever order they are created in.
    block_signals(&[
        to_raw_signal(config.signals.audio),
        to_raw_signal(config.signals.refresh_all),
    ])?;

    // Install the hook before entering raw mode, so a panic cannot leave the terminal wrecked.
    install_panic_hook();

    let mouse = config.input.mouse;

    // From here on, **every failure path restores the terminal**.
    //
    // A `?` fired after raw mode is enabled would exit without restoring it.
    // A mid-way failure in `setup_terminal` and `terminal.clear()?` are both such exits.
    // Wrapping the whole initialisation means the restore runs regardless of the result.
    enable_raw_mode().context("failed to enter raw mode")?;
    let result = (|| -> Result<()> {
        let mut terminal = enter_screen(mouse).context("failed to set up terminal")?;
        terminal.clear()?;
        // The hook aborts, so the panic path can only be exercised from another
        // process - and only from here, with raw mode on and the alternate screen up,
        // is there anything for it to put back.
        if std::env::var_os("PIPPIPIT_PANIC_ON_THREAD").is_some() {
            let _ = std::thread::spawn(|| panic!("provider thread panicked")).join();
        }
        run(&mut terminal, config)
    })();
    let restored = restore_terminal();
    result.and(restored)
}

/// The provider threads the panel runs, stopped as a group.
///
/// Dropped one at a time they each take up to their stop-check interval, and the waits
/// add up; asked to stop together they wind down side by side. The handles are dropped
/// after this runs, which is where each one is waited for.
#[derive(Default)]
struct Providers {
    running: Vec<Box<dyn Stop>>,
}

/// What `Providers` needs of a handle, whatever its commands are.
trait Stop {
    fn stop(&self);
}

impl<C> Stop for ProviderHandle<C> {
    fn stop(&self) {
        ProviderHandle::stop(self);
    }
}

impl Providers {
    /// Keep a provider running until the panel quits, and hand back the way in to it.
    fn hold<C: 'static>(&mut self, provider: ProviderHandle<C>) -> Sender<C> {
        let sender = provider.sender();
        self.running.push(Box::new(provider));
        sender
    }

    /// Start a provider whose samples arrive as `event`, and hold it.
    ///
    /// `spawn` is given the channel the provider sends on; each thing it sends becomes
    /// `event(sample)` and goes through `AppState::reduce`.
    fn wire<S: 'static, C: 'static>(
        &mut self,
        handle: &LoopHandle<'_, AppCtx<'_>>,
        name: &str,
        spawn: impl FnOnce(calloop::channel::Sender<S>) -> Result<ProviderHandle<C>, String>,
        event: fn(S) -> Event,
    ) -> Result<Sender<C>> {
        let (samples, rx) = channel::<S>();
        let provider = spawn(samples).map_err(|err| anyhow::anyhow!("{err}"))?;
        handle
            .insert_source(rx, move |message, _, ctx: &mut AppCtx<'_>| {
                if let ChannelEvent::Msg(sample) = message {
                    ctx.state.reduce(event(sample));
                }
            })
            .map_err(|err| anyhow::anyhow!("failed to insert the {name} source: {err}"))?;
        Ok(self.hold(provider))
    }
}

impl Drop for Providers {
    fn drop(&mut self) {
        for provider in &self.running {
            provider.stop();
        }
    }
}

fn run(terminal: &mut Tui, config: Config) -> Result<()> {
    // App wants the Terminal, but the caller owns it, so a wrapped reference is passed instead.
    let mut event_loop: EventLoop<AppCtx<'_>> =
        EventLoop::try_new().context("failed to create event loop")?;
    let handle = event_loop.handle();

    let tick = Duration::from_millis(config.general.tick_ms.max(50));

    handle
        .insert_source(Timer::from_duration(tick), move |_deadline, _, ctx| {
            ctx.state.reduce(Event::Tick);
            TimeoutAction::ToDuration(tick)
        })
        .map_err(|err| anyhow::anyhow!("failed to insert timer source: {err}"))?;

    // A signal triggers an immediate refresh (a Hyprland keybind sends it with `pkill`).
    let audio_signal = to_signal(config.signals.audio);
    let refresh_signal = to_signal(config.signals.refresh_all);
    handle
        .insert_source(
            Signals::new(&[audio_signal, refresh_signal]).context("failed to set up signals")?,
            move |event, _, ctx: &mut AppCtx<'_>| {
                if event.signal() == audio_signal {
                    ctx.state.refresh_audio();
                } else {
                    ctx.state.reduce(Event::Refresh);
                }
            },
        )
        .map_err(|err| anyhow::anyhow!("failed to insert signal source: {err}"))?;

    let network_tick = Duration::from_millis(config.general.network_tick_ms.max(500));
    // The load bars and the temperatures are one panel, so they are read together.
    let system_tick = Duration::from_millis(config.general.system_tick_ms.max(200));

    // Each provider runs on its own thread and opens with a read of its own, except the
    // workspaces, which are asked for below, and power, which waits to be pressed.
    let mut providers = Providers::default();
    let senders = Senders {
        sensors: providers.wire(
            &handle,
            "sensor",
            |tx| {
                sources::sensors::SensorProvider {
                    config: config.system.clone(),
                    tick: system_tick,
                    scanner: sources::sensors::Scanner::system(),
                }
                .spawn(tx)
            },
            Event::Sensors,
        )?,
        load: providers.wire(
            &handle,
            "load",
            |tx| {
                sources::load::LoadProvider {
                    bars: config.system.bars.clone(),
                    tick: system_tick,
                    reader: sources::load::Reader::system(),
                }
                .spawn(tx)
            },
            Event::Load,
        )?,
        network: providers.wire(
            &handle,
            "network",
            |tx| {
                sources::network::NetworkProvider {
                    config: config.network.clone(),
                    commands: config.commands.clone(),
                    tick: network_tick,
                }
                .spawn(tx)
            },
            Event::Network,
        )?,
        // Volume reads and writes share one thread, so a wheel spin cannot pile up: the
        // notches waiting behind the first one collapse into a single `pactl` call.
        audio: providers.wire(
            &handle,
            "audio",
            |tx| {
                sources::audio::AudioProvider {
                    config: config.audio.clone(),
                    commands: config.commands.clone(),
                    tick: (config.audio.poll_ms > 0)
                        .then(|| Duration::from_millis(config.audio.poll_ms.max(500))),
                }
                .spawn(tx)
            },
            Event::Audio,
        )?,
        // mpris arrives as pushes from a resident `playerctl -F`, read on a thread of its
        // own. The transport controls run there too, in the order they were pressed.
        media: providers.wire(
            &handle,
            "media",
            |tx| {
                sources::media::MediaProvider {
                    commands: config.commands.clone(),
                    mpris: config.mpris.clone(),
                    liveness_tick: network_tick,
                }
                .spawn(tx)
            },
            Event::Media,
        )?,
        // Hyprland's socket2 is watched on a reader thread, which only reports. The
        // coordinator behind it turns a burst of events into a single re-read, and
        // answers workspace switches in the order they were clicked.
        hyprland: providers.wire(
            &handle,
            "hyprland",
            |tx| {
                sources::hyprland::HyprlandProvider {
                    workspaces: config.workspaces.clone(),
                    commands: config.commands.clone(),
                    // Only the art cares which window has focus.
                    focus: config.art.enabled,
                }
                .spawn(tx)
            },
            Event::Workspaces,
        )?,
        // A power action waits `delay_ms` before running, on this thread rather than
        // the event loop's, so the panel stays alive through the wait.
        power: providers.wire(
            &handle,
            "power",
            |tx| {
                sources::power::PowerProvider {
                    config: config.power.clone(),
                    commands: config.commands.clone(),
                }
                .spawn(tx)
            },
            Event::Power,
        )?,
        // The album art has a resident Überzug++ of its own. It is told where to draw
        // after each draw and which window has focus as that changes, and says nothing back.
        art: match config.art.enabled {
            true => Some(
                providers.hold(
                    sources::art::ArtProvider {
                        config: config.art.clone(),
                        commands: config.commands.clone(),
                    }
                    .spawn()
                    .map_err(|err| anyhow::anyhow!("{err}"))?,
                ),
            ),
            false => None,
        },
        // The pet's dancing hears the music through a cava of its own, which runs only
        // while the state asks it to.
        cava: match config.pet.enabled && config.pet.cava {
            true => Some(providers.wire(
                &handle,
                "cava",
                |tx| {
                    sources::cava::CavaProvider {
                        program: config.commands.cava.clone(),
                    }
                    .spawn(tx)
                },
                Event::Beat,
            )?),
            false => None,
        },
    };

    // Terminal input comes from a **blocking read on a dedicated thread**.
    //
    // Watching stdin through calloop's `Generic` (level-triggered) can enter a state where
    // the fd stays readable but crossterm cannot assemble an event, at which point
    // dispatch returns immediately over and over: **a 100% spin with nothing to show for it**.
    // One run burned 132 seconds of CPU over 392 seconds of uptime.
    // The cause was never pinned down, so the mechanism that could produce it was removed outright.
    // With a blocking read, only channels and timers can wake the event loop.
    let (tx, rx) = channel::<TermEvent>();
    std::thread::Builder::new()
        .name("pippipit-input".into())
        .spawn(move || {
            // Leave when the terminal closes (Err) or the receiver is gone (send fails).
            while let Ok(event) = read_term() {
                if tx.send(event).is_err() {
                    break;
                }
            }
        })
        .context("failed to spawn input thread")?;

    handle
        .insert_source(rx, |message, _, ctx: &mut AppCtx<'_>| {
            if let ChannelEvent::Msg(event) = message {
                ctx.state.reduce(Event::Input(event));
            }
        })
        .map_err(|err| anyhow::anyhow!("failed to insert input source: {err}"))?;

    let mut ctx = AppCtx {
        state: AppState::new(config, senders),
        terminal,
    };
    // Held until `run` returns, so that quitting asks every provider to stop before
    // waiting on any of them.
    let _providers = providers;

    // The workspaces are asked for, and answer when the provider gets to it.
    ctx.state.refresh_workspaces();

    // The first draw.
    ctx.redraw()?;

    while ctx.state.running {
        // The pet's steps come when the next one is due rather than at a frame rate, so
        // a slime standing still wakes nothing. A beat can bring that moment forward,
        // which is why it is asked for anew each time round instead of kept on a timer.
        let wait = ctx.state.pet_due().map_or(IDLE_WAIT, |due| {
            due.saturating_duration_since(Instant::now()).min(IDLE_WAIT)
        });
        event_loop
            .dispatch(Some(wait), &mut ctx)
            .context("event loop dispatch failed")?;
        if ctx.state.pet_due().is_some_and(|due| due <= Instant::now()) {
            ctx.state.reduce(Event::Pet);
        }
        ctx.redraw()?;
    }
    Ok(())
}

/// The longest the event loop sleeps with nothing to do.
const IDLE_WAIT: Duration = Duration::from_millis(200);

/// A borrowing flavour of `App`, so that `main` keeps ownership of the `Terminal`.
struct AppCtx<'a> {
    state: AppState,
    terminal: &'a mut Tui,
}

impl AppCtx<'_> {
    fn redraw(&mut self) -> Result<()> {
        if !self.state.dirty {
            return Ok(());
        }
        // The hit table is rebuilt on every draw. state and terminal are separate fields,
        // so the borrows do not conflict.
        let mut hits = std::mem::take(&mut self.state.ui.hits);
        let state = &self.state;
        let result = self
            .terminal
            .draw(|frame| ui::draw(frame, state, &mut hits));
        self.state.ui.hits = hits;
        result?;
        // Where the art goes is only known once the pane has been laid out.
        let size = self.terminal.size()?;
        self.state.place_art((size.width, size.height));
        self.state.sync_cava();
        self.state.dirty = false;
        Ok(())
    }
}

fn to_signal(name: SignalName) -> Signal {
    match name {
        SignalName::Usr1 => Signal::SIGUSR1,
        SignalName::Usr2 => Signal::SIGUSR2,
    }
}

fn to_raw_signal(name: SignalName) -> libc::c_int {
    match name {
        SignalName::Usr1 => libc::SIGUSR1,
        SignalName::Usr2 => libc::SIGUSR2,
    }
}

/// Add `signals` to the calling thread's blocked set.
fn block_signals(signals: &[libc::c_int]) -> Result<()> {
    // SAFETY: `set` is filled by `sigemptyset` before it is read, and every call is
    // handed a pointer to a live local of the right type.
    let ok = unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for &signal in signals {
            libc::sigaddset(&mut set, signal);
        }
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut())
    };
    if ok != 0 {
        return Err(std::io::Error::from_raw_os_error(ok)).context("failed to block signals");
    }
    Ok(())
}

/// Enter the alternate screen and build the `Terminal`.
///
/// **The caller must have enabled raw mode first.**
/// A failure here still leaves the caller's restore path guaranteed to run.
fn enter_screen(mouse: bool) -> Result<Tui> {
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    if mouse {
        execute!(stdout, EnableMouseCapture)?;
    }
    Ok(Terminal::new(CrosstermBackend::new(stdout))?)
}

fn restore_terminal() -> Result<()> {
    let mut stdout = io::stdout();
    // One failing step must not stop the rest.
    let _ = execute!(stdout, DisableMouseCapture, LeaveAlternateScreen);
    disable_raw_mode()?;
    Ok(())
}

/// Restore the terminal on a panic, then end the process.
///
/// A panic on a provider thread would otherwise kill only that thread, leaving a panel
/// where the clock still ticks and one row never updates again. Aborting from the hook
/// makes any panic, on any thread, the end of the run.
///
/// The restore is best-effort: a failure here must not panic, or the process dies with
/// the terminal still in raw mode.
fn install_panic_hook() {
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = restore_terminal();
        hook(info);
        std::process::abort();
    }));
}
