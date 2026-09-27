//! The one struct holding every widget's state, and the single point that updates it.

use std::sync::mpsc::Sender;

use std::time::Instant;

use chrono::{DateTime, Local, Timelike};
use crossterm::event::{
    Event as TermEvent, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent,
    MouseEventKind,
};

use crate::config::Config;
use crate::event::Event;
use crate::pet::Pet;
use crate::sources::art::{ArtCommand, Placement};
use crate::sources::audio::AudioCommand;
use crate::sources::cava::{Beat, CavaCommand};
use crate::sources::hyprland::{HyprlandCommand, HyprlandSample};
use crate::sources::load::LoadCommand;
use crate::sources::media::MediaCommand;
use crate::sources::media::Status;
use crate::sources::network::NetworkCommand;
use crate::sources::power::{PowerAction, PowerCommand, PowerOutcome};
use crate::sources::sensors::SensorCommand;
use crate::store::{
    AudioStore, LoadStore, MediaStore, NetworkStore, SensorStore, UiState, WorkspaceStore,
};
use crate::ui::hit::{Action, AudioTarget, ratio_at, volume_at};

/// One channel into each provider. What a provider answers comes back as an [`Event`].
///
/// A send that fails means the provider is gone; the state carries on without it.
pub struct Senders {
    pub sensors: Sender<SensorCommand>,
    pub load: Sender<LoadCommand>,
    pub network: Sender<NetworkCommand>,
    /// Volume reads and writes both.
    pub audio: Sender<AudioCommand>,
    /// Play, previous, next and seek.
    pub media: Sender<MediaCommand>,
    /// Workspace reads and switches.
    pub hyprland: Sender<HyprlandCommand>,
    pub power: Sender<PowerCommand>,
    /// Where the album art goes, and which window has focus. `None` while the art is off.
    pub art: Option<Sender<ArtCommand>>,
    /// Whether the pet's cava runs. `None` while the pet or its dancing is off.
    pub cava: Option<Sender<CavaCommand>>,
}

#[cfg(test)]
impl Senders {
    /// Channels nobody listens on: every send fails, so nothing is ever run.
    pub fn disconnected() -> Self {
        fn gone<C>() -> Sender<C> {
            std::sync::mpsc::channel().0
        }
        Self {
            sensors: gone(),
            load: gone(),
            network: gone(),
            audio: gone(),
            media: gone(),
            hyprland: gone(),
            power: gone(),
            art: None,
            cava: None,
        }
    }
}

pub struct AppState {
    pub config: Config,
    pub now: DateTime<Local>,
    pub sensors: SensorStore,
    pub load: LoadStore,
    pub audio: AudioStore,
    pub workspaces: WorkspaceStore,
    pub network: NetworkStore,
    pub media: MediaStore,
    pub ui: UiState,
    /// The slime above the workspaces. `None` while `[pet]` is off.
    pub pet: Option<Pet>,
    /// Whether the pet's cava was last told to run, so the same word is not sent again.
    cava_listening: bool,
    /// Where commands to the providers go.
    pub senders: Senders,
    /// The placement the art provider was last told, so an unchanged one is not sent again.
    pub art_placed: Option<Placement>,
    /// Once false, the event loop exits.
    pub running: bool,
    /// Whether a redraw is needed; the caller resets it to false after drawing.
    pub dirty: bool,
}

impl AppState {
    pub fn new(config: Config, senders: Senders) -> Self {
        let now = Local::now();
        let pet = config.pet.enabled.then(|| {
            // Seeded from the clock: a replayed walk is for the tests, not for every start.
            Pet::new(now.timestamp_subsec_nanos().into(), Instant::now())
        });
        Self {
            pet,
            cava_listening: false,
            config,
            now: Local::now(),
            sensors: SensorStore::default(),
            load: LoadStore::default(),
            audio: AudioStore::default(),
            workspaces: WorkspaceStore::default(),
            network: NetworkStore::default(),
            media: MediaStore::default(),
            ui: UiState::default(),
            senders,
            art_placed: None,
            running: true,
            dirty: true,
        }
    }

    /// The single point where state is updated.
    pub fn reduce(&mut self, event: Event) {
        match event {
            Event::Tick => {
                let now = Local::now();
                // Redraw only when the second changes.
                // The interpolated playback position rides along on that same tick.
                if now.timestamp() != self.now.timestamp() {
                    self.dirty = true;
                }
                self.now = now;
            }
            Event::Sensors(result) => {
                let history_len = self.config.general.history_len;
                self.dirty |= self.sensors.apply(result, history_len);
            }
            Event::Load(load) => self.dirty |= self.load.apply(load),
            Event::Audio(sample) => self.dirty |= self.audio.apply(sample),
            Event::Workspaces(HyprlandSample::Focus(address)) => {
                self.send_art(ArtCommand::Focus(address))
            }
            Event::Workspaces(sample) => self.dirty |= self.workspaces.apply(sample),
            Event::Network(result) => {
                let history_len = self.config.general.history_len;
                self.dirty |= self.network.apply(result, history_len);
            }
            Event::Media(sample) => self.dirty |= self.media.apply(sample),
            Event::Power(outcome) => self.on_power_result(outcome),
            Event::Refresh => {
                self.now = Local::now();
                self.refresh_sensors();
                let _ = self.senders.load.send(LoadCommand::Refresh);
                self.refresh_audio();
                self.refresh_workspaces();
                self.refresh_network();
                self.dirty = true;
            }
            Event::Pet => self.step_pet(Instant::now()),
            Event::Beat(beat) => self.beat_pet(Instant::now(), beat),
            Event::Quit => self.running = false,
            Event::Input(term_event) => self.on_input(term_event),
        }
    }

    /// Take the pet's step that is due, or put it off while the pet is not on screen.
    fn step_pet(&mut self, now: Instant) {
        let Some(pet) = &mut self.pet else {
            return;
        };
        let Some(area) = self.ui.hits.pet else {
            pet.hold(now);
            return;
        };
        let sprite = crate::ui::pet::width(self.config.theme.nerd_font);
        let room = area.width.saturating_sub(sprite);
        let night = self.now.hour() < 5;
        self.dirty |= pet.step(now, room, night);
    }

    /// Let the pet dance to a hit in the music, if it is on screen.
    fn beat_pet(&mut self, now: Instant, beat: Beat) {
        let (Some(pet), Some(area)) = (&mut self.pet, self.ui.hits.pet) else {
            return;
        };
        let room = area
            .width
            .saturating_sub(crate::ui::pet::width(self.config.theme.nerd_font));
        self.dirty |= match beat {
            Beat::Kick { strong } => pet.kick(now, strong, room),
            Beat::Snare => pet.snare(now, room),
        };
    }

    /// When the pet's next step is due, if there is a pet.
    pub fn pet_due(&self) -> Option<Instant> {
        self.pet.as_ref().map(Pet::next)
    }

    /// Run the pet's cava only while something plays and the pet is on screen to dance:
    /// cava costs CPU for as long as it runs, silence included. Called after each draw,
    /// which is when both can have changed.
    pub fn sync_cava(&mut self) {
        let Some(cava) = &self.senders.cava else {
            return;
        };
        let playing = self
            .media
            .latest
            .as_ref()
            .is_some_and(|media| media.status == Status::Playing);
        let listen = playing && self.ui.hits.pet.is_some();
        if listen != self.cava_listening {
            let _ = cava.send(CavaCommand::Listen(listen));
            self.cava_listening = listen;
        }
    }

    /// Ask for a fresh temperature read, thresholds included. The provider answers with
    /// `Event::Sensors` later.
    pub fn refresh_sensors(&mut self) {
        let _ = self.senders.sensors.send(SensorCommand::Refresh);
    }

    /// Ask for a fresh volume read. The provider answers with `Event::Audio` later.
    pub fn refresh_audio(&mut self) {
        self.send_audio(AudioCommand::Refresh);
    }

    /// Hand a volume command to the provider. A burst of them collapses on the way.
    fn send_audio(&mut self, command: AudioCommand) {
        let _ = self.senders.audio.send(command);
    }

    fn on_input(&mut self, event: TermEvent) {
        match event {
            TermEvent::Key(key) => self.on_key(key),
            TermEvent::Mouse(mouse) => self.on_mouse(mouse),
            TermEvent::Resize(_, _) => self.dirty = true,
            _ => {}
        }
    }

    /// Ask for a fresh workspace read. The provider answers with `Event::Workspaces` later.
    pub fn refresh_workspaces(&mut self) {
        self.send_hyprland(HyprlandCommand::Refresh);
    }

    /// Hand a command to the Hyprland provider. Socket events collapse there, not here.
    fn send_hyprland(&mut self, command: HyprlandCommand) {
        let _ = self.senders.hyprland.send(command);
    }

    /// Ask for a fresh network read. The provider answers with `Event::Network` later.
    pub fn refresh_network(&mut self) {
        let _ = self.senders.network.send(NetworkCommand::Refresh);
    }

    fn on_mouse(&mut self, mouse: MouseEvent) {
        let action = self.ui.hits.at(mouse.column, mouse.row);
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => match action {
                Some(Action::VolumeBar { target, x, width }) => {
                    let percent = volume_at(x, width, mouse.column);
                    self.set_volume(target, percent);
                }
                Some(Action::ToggleMute { target }) => self.toggle_mute(target),
                Some(Action::Workspace { id }) => self.switch_workspace(id),
                Some(Action::SeekBar { x, width }) => {
                    let ratio = ratio_at(x, width, mouse.column);
                    self.seek(ratio);
                }
                Some(Action::Previous) => self.send_media(MediaCommand::Previous),
                Some(Action::PlayPause) => self.send_media(MediaCommand::PlayPause),
                Some(Action::Next) => self.send_media(MediaCommand::Next),
                Some(Action::Power(action)) => self.request_power(action),
                Some(Action::ConfirmYes) => self.confirm_power(true),
                Some(Action::ConfirmNo) | Some(Action::ConfirmCancel) => self.confirm_power(false),
                Some(Action::NetworkSelect { index }) => self.select_network(index as usize),
                None => {}
            },
            // The wheel is volume, and only over the volume rows; picking an interface is
            // a click on its name. It is never bound to track skipping - that invites
            // accidents.
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                // It works over the icon as well as the bar, so a wheel that misses by
                // a column or two still does what was meant - on **that row's** device.
                let target = match action {
                    Some(Action::VolumeBar { target, .. })
                    | Some(Action::ToggleMute { target }) => target,
                    _ => return,
                };
                let step = self.config.audio.step as i16;
                self.nudge_volume(
                    target,
                    if mouse.kind == MouseEventKind::ScrollUp {
                        step
                    } else {
                        -step
                    },
                );
            }
            _ => {}
        }
    }

    /// Show a different interface.
    ///
    /// The index names a position in the list as it stood when the row was drawn, and
    /// **what is kept is the name it resolves to**. The list is re-sorted on every
    /// refresh, so an index held across one would drift: a docker container starting is
    /// enough to slide it onto a different interface.
    fn select_network(&mut self, index: usize) {
        let Some(iface) = self.network.latest.interfaces.get(index) else {
            return;
        };
        if self.network.selected.as_deref() != Some(iface.name.as_str()) {
            self.network.selected = Some(iface.name.clone());
            self.dirty = true;
        }
    }

    /// Switch to a workspace.
    ///
    /// Nothing is refreshed here on purpose: Hyprland answers the switch with a
    /// `workspace` event on socket2, and the subscription already redraws from that.
    fn switch_workspace(&mut self, id: i64) {
        self.workspaces.switch_error = None;
        self.send_hyprland(HyprlandCommand::Switch(id));
    }

    fn set_volume(&mut self, target: AudioTarget, percent: u16) {
        self.send_audio(AudioCommand::Set(target, percent));
    }

    fn nudge_volume(&mut self, target: AudioTarget, delta: i16) {
        self.send_audio(AudioCommand::Nudge(target, delta));
    }

    /// A power button was pressed. **The confirmation modal is always shown**, except that screen off may skip it by config.
    fn request_power(&mut self, action: PowerAction) {
        // Refuse while an action is pending. Pressing again during the one-second wait
        // would queue a second suspend or poweroff.
        if self.ui.power_running.is_some() {
            return;
        }
        if action.may_skip_confirm(&self.config.power) {
            self.run_power(action);
            return;
        }
        self.ui.pending_power = Some(action);
        // Focus always defaults to No.
        self.ui.confirm_yes_focused = false;
        self.dirty = true;
    }

    fn confirm_power(&mut self, yes: bool) {
        let Some(action) = self.ui.pending_power.take() else {
            return;
        };
        self.dirty = true;
        if yes {
            self.run_power(action);
        }
    }

    /// Hand the action to the power provider, which waits `delay_ms` and runs it.
    fn run_power(&mut self, action: PowerAction) {
        if self.ui.power_running.is_some() {
            return;
        }
        self.dirty = true;
        // A provider that is gone would leave `power_running` stuck showing "running"
        // and the buttons unpressable, so say so instead.
        if self.senders.power.send(PowerCommand::Run(action)).is_err() {
            self.ui.power_error = Some("the power thread is not running".to_string());
            return;
        }
        self.ui.power_running = Some(action);
        self.ui.power_error = None;
    }

    fn on_power_result(&mut self, outcome: PowerOutcome) {
        if self.ui.power_running == Some(outcome.action) {
            self.ui.power_running = None;
        }
        if let Err(message) = outcome.result {
            self.ui.power_error = Some(message);
        }
        self.dirty = true;
    }

    /// Keys while the modal is up. Everything is consumed here and nothing falls through.
    fn on_confirm_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') => self.confirm_power(true),
            KeyCode::Enter => {
                let yes = self.ui.confirm_yes_focused;
                self.confirm_power(yes);
            }
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc | KeyCode::Char('q') => {
                self.confirm_power(false)
            }
            KeyCode::Left
            | KeyCode::Right
            | KeyCode::Tab
            | KeyCode::Char('h')
            | KeyCode::Char('l') => {
                self.ui.confirm_yes_focused = !self.ui.confirm_yes_focused;
                self.dirty = true;
            }
            _ => {}
        }
    }

    fn seek(&mut self, ratio: f64) {
        let Some(media) = &self.media.latest else {
            return;
        };
        if media.length_us == 0 {
            return;
        }
        let seconds = ratio * (media.length_us as f64) / 1_000_000.0;
        self.send_media(MediaCommand::SeekTo(seconds));
    }

    /// Hand a transport command to the media provider. Failures come back as samples.
    fn send_media(&mut self, command: MediaCommand) {
        let _ = self.senders.media.send(command);
    }

    /// Tell the art provider where the art goes after a draw, if that changed.
    ///
    /// The frame comes from the hit table the draw just built, and the art only goes in
    /// it when the track has some. `terminal` is the terminal's columns and rows.
    pub fn place_art(&mut self, terminal: (u16, u16)) {
        let placement = self.ui.hits.art.and_then(|frame| {
            let media = self.media.latest.as_ref()?;
            Some(Placement {
                url: crate::sources::art::url_for(media)?,
                x: frame.x,
                y: frame.y,
                width: frame.width,
                height: frame.height,
                terminal,
            })
        });
        if placement == self.art_placed {
            return;
        }
        let command = match &placement {
            Some(placement) => ArtCommand::Show(placement.clone()),
            None => ArtCommand::Hide,
        };
        self.art_placed = placement;
        self.send_art(command);
    }

    fn send_art(&mut self, command: ArtCommand) {
        if let Some(tx) = &self.senders.art {
            let _ = tx.send(command);
        }
    }

    fn toggle_mute(&mut self, target: AudioTarget) {
        self.send_audio(AudioCommand::ToggleMute(target));
    }

    /// Only pippipit's own keys are handled.
    ///
    /// Volume, playback and workspace switching belong to the Hyprland keybinds, not here.
    fn on_key(&mut self, key: KeyEvent) {
        // Avoid picking up the Windows-style KeyEventKind::Release a second time.
        if key.kind != KeyEventKind::Press {
            return;
        }
        // While the modal is up, nothing falls through.
        if self.ui.pending_power.is_some() {
            self.on_confirm_key(key);
            return;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Char('c') if ctrl => self.reduce(Event::Quit),
            KeyCode::Char('q') => self.reduce(Event::Quit),
            KeyCode::Char('r') => self.reduce(Event::Refresh),
            KeyCode::Char('p') => {
                self.network.redact = !self.network.redact;
                self.dirty = true;
            }
            KeyCode::Char('?') => {
                self.ui.show_help = !self.ui.show_help;
                self.dirty = true;
            }
            KeyCode::Esc if self.ui.show_help => {
                self.ui.show_help = false;
                self.dirty = true;
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crossterm::event::{KeyEventKind, KeyEventState};

    fn state() -> AppState {
        AppState::new(Config::default(), Senders::disconnected())
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent {
            code,
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        }
    }

    /// **Suspend and Power Off always go through the confirmation.**
    #[test]
    fn destructive_actions_open_the_modal_instead_of_running() {
        for action in [PowerAction::Suspend, PowerAction::PowerOff] {
            let mut s = state();
            s.request_power(action);
            assert_eq!(
                s.ui.pending_power,
                Some(action),
                "{action:?} must ask first"
            );
            // Focus defaults to No.
            assert!(!s.ui.confirm_yes_focused, "default focus must be No");
        }
    }

    /// Screen off skips the confirmation by default, since it does no harm.
    #[test]
    fn screen_off_skips_the_modal_by_default() {
        let mut s = state();
        s.request_power(PowerAction::ScreenOff);
        assert_eq!(s.ui.pending_power, None);
    }

    #[test]
    fn screen_off_can_be_made_to_confirm() {
        let mut s = state();
        s.config.power.confirm_screen_off = true;
        s.request_power(PowerAction::ScreenOff);
        assert_eq!(s.ui.pending_power, Some(PowerAction::ScreenOff));
    }

    /// **Enter while the modal is up does nothing, because focus defaults to No.**
    #[test]
    fn enter_on_default_focus_cancels() {
        let mut s = state();
        s.request_power(PowerAction::PowerOff);
        s.on_key(key(KeyCode::Enter));
        assert_eq!(s.ui.pending_power, None, "modal must close");
        assert!(
            s.ui.power_error.is_none(),
            "nothing should have been executed"
        );
    }

    /// The screenshot key. Nothing else about the display changes, and pressing it
    /// again puts it back.
    #[test]
    fn p_toggles_the_redaction() {
        let mut s = state();
        assert!(!s.network.redact);
        s.on_key(key(KeyCode::Char('p')));
        assert!(s.network.redact);
        assert!(s.dirty, "the screen has to be redrawn");
        s.on_key(key(KeyCode::Char('p')));
        assert!(!s.network.redact);
    }

    #[test]
    fn esc_and_n_cancel() {
        for code in [KeyCode::Esc, KeyCode::Char('n')] {
            let mut s = state();
            s.request_power(PowerAction::Suspend);
            s.on_key(key(code));
            assert_eq!(s.ui.pending_power, None, "{code:?} must cancel");
        }
    }

    /// While the modal is up, `q` cancels instead of quitting.
    #[test]
    fn q_cancels_instead_of_quitting_while_the_modal_is_open() {
        let mut s = state();
        s.request_power(PowerAction::PowerOff);
        s.on_key(key(KeyCode::Char('q')));
        assert_eq!(s.ui.pending_power, None);
        assert!(s.running, "must not quit while confirming");
    }

    /// While the modal is up, the underlying keys (r / ? / q) never see the input.
    #[test]
    fn modal_swallows_other_keys() {
        let mut s = state();
        s.request_power(PowerAction::PowerOff);
        s.on_key(key(KeyCode::Char('?')));
        assert!(!s.ui.show_help, "help must not open behind the modal");
        assert_eq!(
            s.ui.pending_power,
            Some(PowerAction::PowerOff),
            "modal stays"
        );
    }

    #[test]
    fn arrows_move_focus_between_yes_and_no() {
        let mut s = state();
        s.request_power(PowerAction::PowerOff);
        assert!(!s.ui.confirm_yes_focused);
        s.on_key(key(KeyCode::Left));
        assert!(s.ui.confirm_yes_focused);
        s.on_key(key(KeyCode::Right));
        assert!(!s.ui.confirm_yes_focused);
    }

    /// **Pressing again during the delay must not queue a second action.**
    /// If a re-click landed during the one-second wait, suspend would be issued twice.
    #[test]
    fn power_requests_are_ignored_while_one_is_running() {
        let mut s = state();
        s.ui.power_running = Some(PowerAction::Suspend);
        s.request_power(PowerAction::PowerOff);
        assert_eq!(s.ui.pending_power, None, "must not open a second modal");
        assert_eq!(s.ui.power_running, Some(PowerAction::Suspend), "unchanged");
    }

    #[test]
    fn confirming_twice_only_runs_once() {
        let mut s = state();
        let (tx, rx) = std::sync::mpsc::channel();
        s.senders.power = tx;
        s.request_power(PowerAction::Suspend);
        s.confirm_power(true);
        assert_eq!(s.ui.power_running, Some(PowerAction::Suspend));
        // The modal is closed, so the second confirm does nothing.
        s.confirm_power(true);
        assert_eq!(s.ui.pending_power, None);
        let sent: Vec<_> = rx.try_iter().collect();
        assert!(
            matches!(sent.as_slice(), [PowerCommand::Run(PowerAction::Suspend)]),
            "sent {} commands",
            sent.len()
        );
    }

    /// The buttons come back once the action has run, with its error if it had one.
    #[test]
    fn the_outcome_frees_the_buttons_and_shows_the_error() {
        let mut s = state();
        let (tx, _rx) = std::sync::mpsc::channel();
        s.senders.power = tx;
        s.request_power(PowerAction::ScreenOff);
        assert_eq!(s.ui.power_running, Some(PowerAction::ScreenOff));
        s.reduce(Event::Power(PowerOutcome {
            action: PowerAction::ScreenOff,
            result: Err("hyprctl: no such command".into()),
        }));
        assert_eq!(s.ui.power_running, None);
        assert_eq!(
            s.ui.power_error.as_deref(),
            Some("hyprctl: no such command")
        );
    }

    /// With the provider gone, a press says so rather than showing "running" forever.
    #[test]
    fn a_missing_power_thread_is_reported() {
        let mut s = state();
        s.request_power(PowerAction::ScreenOff);
        assert_eq!(s.ui.power_running, None);
        assert!(s.ui.power_error.is_some());
    }

    /// Outside the modal there are only four keys; volume and workspace keys do not
    /// exist here.
    #[test]
    fn only_four_keys_are_owned() {
        let mut s = state();
        for code in [
            KeyCode::Char('1'),
            KeyCode::Char('h'),
            KeyCode::Char('l'),
            KeyCode::Char('-'),
            KeyCode::Char('='),
            KeyCode::Char(' '),
            KeyCode::Char('s'),
            KeyCode::Char('z'),
        ] {
            s.on_key(key(code));
            assert!(s.running, "{code:?} must not quit");
            assert_eq!(s.ui.pending_power, None, "{code:?} must not touch power");
            assert!(!s.ui.show_help, "{code:?} must not open help");
            assert!(!s.network.redact, "{code:?} must not redact");
        }
        s.on_key(key(KeyCode::Char('?')));
        assert!(s.ui.show_help);
        s.on_key(key(KeyCode::Char('q')));
        assert!(!s.running);
    }
}
