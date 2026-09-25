//! Power actions. The defaults target OpenRC + elogind rather than systemd.
//!
//! Every command is configurable, to absorb the differences between elogind, systemd and doas.

use std::sync::Arc;
use std::sync::mpsc::RecvTimeoutError;
use std::time::Duration;

use crate::config::{CommandsConfig, PowerConfig};
use crate::sources::provider::{
    CommandRunner, ProviderHandle, STOP_CHECK_INTERVAL, Shutdown, SystemRunner,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerAction {
    ScreenOff,
    Suspend,
    PowerOff,
}

impl PowerAction {
    pub fn label(self) -> &'static str {
        match self {
            PowerAction::ScreenOff => "Screen Off",
            PowerAction::Suspend => "Suspend",
            PowerAction::PowerOff => "Power Off",
        }
    }

    /// The wording shown in the confirmation modal.
    pub fn question(self) -> &'static str {
        match self {
            PowerAction::ScreenOff => "Turn the screen off?",
            PowerAction::Suspend => "Suspend this machine?",
            PowerAction::PowerOff => "Power off this machine?",
        }
    }

    /// Whether the confirmation may be skipped.
    ///
    /// **Suspend and Power Off can never be skipped, not even by config.** Setting one off by accident costs too much.
    pub fn may_skip_confirm(self, config: &PowerConfig) -> bool {
        matches!(self, PowerAction::ScreenOff) && !config.confirm_screen_off
    }

    fn argv(self, config: &PowerConfig) -> &[String] {
        match self {
            PowerAction::ScreenOff => &config.screen_off,
            PowerAction::Suspend => &config.suspend,
            PowerAction::PowerOff => &config.poweroff,
        }
    }
}

/// Run the configured command now.
///
/// Passed as an argv array, never through a shell, so shell metacharacters in the config are not interpreted.
fn execute(
    action: PowerAction,
    config: &PowerConfig,
    runner: &dyn CommandRunner,
) -> Result<(), String> {
    let argv = action.argv(config);
    let Some((program, args)) = argv.split_first() else {
        return Err(format!("no command configured for {}", action.label()));
    };
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    runner.status(program, &args)
}

pub enum PowerCommand {
    Run(PowerAction),
}

/// What running an action came to.
#[derive(Debug, Clone)]
pub struct PowerOutcome {
    pub action: PowerAction,
    pub result: Result<(), String>,
}

/// Runs the power actions on a thread of their own, so the delay before one never
/// stalls the event loop.
pub struct PowerProvider {
    pub config: PowerConfig,
    pub commands: CommandsConfig,
}

impl PowerProvider {
    pub fn spawn(
        self,
        samples: calloop::channel::Sender<PowerOutcome>,
    ) -> Result<ProviderHandle<PowerCommand>, String> {
        self.spawn_with(samples, None)
    }

    /// `runner` stands in for the real commands, which is what lets a test press the
    /// buttons without suspending the machine.
    fn spawn_with(
        self,
        samples: calloop::channel::Sender<PowerOutcome>,
        runner: Option<Arc<dyn CommandRunner>>,
    ) -> Result<ProviderHandle<PowerCommand>, String> {
        let (tx, rx) = std::sync::mpsc::channel();
        let shutdown = Shutdown::new();
        let stop = shutdown.clone();
        let join = std::thread::Builder::new()
            .name("pippipit-power".into())
            .spawn(move || {
                // Suspend can hold the command until resume, so it gets the longer budget.
                let runner: Arc<dyn CommandRunner> = runner.unwrap_or_else(|| {
                    Arc::new(SystemRunner::new(
                        self.commands.power_timeout(),
                        stop.clone(),
                    ))
                });
                let delay = Duration::from_millis(self.config.delay_ms);
                loop {
                    let action = match rx.recv_timeout(STOP_CHECK_INTERVAL) {
                        Ok(PowerCommand::Run(action)) => action,
                        Err(RecvTimeoutError::Timeout) if !stop.is_requested() => continue,
                        Err(_) => return,
                    };
                    // The release event of the Enter key or mouse button just pressed
                    // would otherwise undo the suspend or DPMS at once (with Hyprland's
                    // `key_press_enables_dpms` / `mouse_move_enables_dpms` on). Quitting
                    // during the wait cancels the action rather than leaving it to run.
                    if !stop.sleep(delay) {
                        return;
                    }
                    let result = execute(action, &self.config, runner.as_ref());
                    if samples.send(PowerOutcome { action, result }).is_err() {
                        return; // the event loop is gone
                    }
                }
            })
            .map_err(|e| format!("failed to spawn the power thread: {e}"))?;
        Ok(ProviderHandle::new(tx, shutdown, join))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::time::Instant;

    #[test]
    fn screen_off_may_skip_confirm_by_default() {
        let c = PowerConfig::default();
        assert!(!c.confirm_screen_off);
        assert!(PowerAction::ScreenOff.may_skip_confirm(&c));
    }

    #[test]
    fn screen_off_confirmation_can_be_turned_on() {
        let c = PowerConfig {
            confirm_screen_off: true,
            ..PowerConfig::default()
        };
        assert!(!PowerAction::ScreenOff.may_skip_confirm(&c));
    }

    /// **Not skippable, not even by config.** Loosening this loses work to a misclick.
    #[test]
    fn suspend_and_poweroff_always_confirm() {
        for c in [
            PowerConfig::default(),
            PowerConfig {
                confirm_screen_off: false,
                ..PowerConfig::default()
            },
        ] {
            assert!(!PowerAction::Suspend.may_skip_confirm(&c));
            assert!(!PowerAction::PowerOff.may_skip_confirm(&c));
        }
    }

    #[test]
    fn default_commands_match_the_openrc_elogind_environment() {
        let c = PowerConfig::default();
        assert_eq!(c.suspend, ["loginctl", "suspend"]);
        assert_eq!(c.poweroff, ["loginctl", "poweroff"]);
        // The defaults target OpenRC + elogind, so systemctl is not used.
        assert!(!c.suspend.iter().any(|a| a.contains("systemctl")));
        assert_eq!(c.screen_off[0], "hyprctl");
        // The default is the upstream Hyprland spelling; any other form goes in the config.
        assert_eq!(c.screen_off, ["hyprctl", "dispatch", "dpms", "off"]);
    }

    #[test]
    fn empty_command_is_an_error_not_a_panic() {
        let c = PowerConfig {
            suspend: vec![],
            ..PowerConfig::default()
        };
        let fake = Fake::default();
        assert!(execute(PowerAction::Suspend, &c, &fake).is_err());
        assert!(fake.calls().is_empty());
    }

    /// The argv goes to the runner as it is, never through a shell.
    #[test]
    fn the_configured_argv_is_what_runs() {
        let fake = Fake::default();
        execute(PowerAction::ScreenOff, &PowerConfig::default(), &fake).unwrap();
        assert_eq!(fake.calls(), ["hyprctl dispatch dpms off"]);
    }

    /// **A zero delay causes accidents.** The default must wait one second.
    #[test]
    fn there_is_a_delay_before_executing() {
        assert_eq!(PowerConfig::default().delay_ms, 1000);
    }

    #[test]
    fn the_delay_elapses_before_the_command_runs() {
        let fake = Fake::default();
        let (provider, mut event_loop, mut outcomes) = spawn(120, &fake);
        let t0 = Instant::now();
        provider
            .sender()
            .send(PowerCommand::Run(PowerAction::Suspend))
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while outcomes.is_empty() && Instant::now() < deadline {
            event_loop
                .dispatch(Some(Duration::from_millis(20)), &mut outcomes)
                .unwrap();
        }
        assert!(
            t0.elapsed() >= Duration::from_millis(120),
            "{:?}",
            t0.elapsed()
        );
        assert_eq!(fake.calls(), ["loginctl suspend"]);
        assert_eq!(outcomes.len(), 1);
        assert_eq!(outcomes[0].action, PowerAction::Suspend);
        assert!(outcomes[0].result.is_ok());
    }

    /// Quitting during the delay must not leave a suspend behind to go off later.
    #[test]
    fn quitting_during_the_delay_cancels_the_action() {
        let fake = Fake::default();
        let (provider, _event_loop, _outcomes) = spawn(30_000, &fake);
        provider
            .sender()
            .send(PowerCommand::Run(PowerAction::PowerOff))
            .unwrap();
        // Let the thread take the command and start waiting.
        std::thread::sleep(Duration::from_millis(50));
        let t0 = Instant::now();
        drop(provider);
        assert!(t0.elapsed() < Duration::from_secs(2), "{:?}", t0.elapsed());
        assert!(fake.calls().is_empty(), "nothing ran: {:?}", fake.calls());
    }

    /// Records what it was asked to run and pretends it worked.
    #[derive(Clone, Default)]
    struct Fake {
        calls: Arc<Mutex<Vec<String>>>,
    }

    impl Fake {
        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl CommandRunner for Fake {
        fn output(&self, program: &str, args: &[&str]) -> Result<String, String> {
            let mut call = vec![program];
            call.extend_from_slice(args);
            self.calls.lock().unwrap().push(call.join(" "));
            Ok(String::new())
        }
    }

    fn spawn(
        delay_ms: u64,
        fake: &Fake,
    ) -> (
        ProviderHandle<PowerCommand>,
        calloop::EventLoop<'static, Vec<PowerOutcome>>,
        Vec<PowerOutcome>,
    ) {
        let event_loop = calloop::EventLoop::<Vec<PowerOutcome>>::try_new().unwrap();
        let (samples, rx) = calloop::channel::channel();
        event_loop
            .handle()
            .insert_source(rx, |message, _, out: &mut Vec<PowerOutcome>| {
                if let calloop::channel::Event::Msg(outcome) = message {
                    out.push(outcome);
                }
            })
            .unwrap();
        let provider = PowerProvider {
            config: PowerConfig {
                delay_ms,
                ..PowerConfig::default()
            },
            commands: CommandsConfig::default(),
        }
        .spawn_with(samples, Some(Arc::new(fake.clone())))
        .unwrap();
        (provider, event_loop, Vec::new())
    }

    #[test]
    fn labels_and_questions_are_present() {
        for a in [
            PowerAction::ScreenOff,
            PowerAction::Suspend,
            PowerAction::PowerOff,
        ] {
            assert!(!a.label().is_empty());
            assert!(a.question().ends_with('?'));
        }
    }
}
