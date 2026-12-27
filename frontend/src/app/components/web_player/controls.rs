//! Keyboard actions of the player and the next-episode countdown, as pure logic.

use super::{channels::ChannelStep, media};
use crate::hooks::{is_interactive_target, is_text_input_focused};
use wasm_bindgen::JsCast;
use web_sys::{Element, KeyboardEvent};

/// Seconds the panel waits before the next episode starts on its own.
pub const NEXT_EPISODE_COUNTDOWN_SECS: u32 = 10;

/// Seconds a seek key moves the picture.
pub const SEEK_STEP_SECS: i32 = 10;

/// What a key press asks the player to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PlayerAction {
    TogglePlay,
    ToggleFullscreen,
    ToggleMute,
    /// Relative seek in seconds; never offered for live.
    SeekBy(i32),
    TogglePictureInPicture,
    /// Channel list beside the picture in full screen.
    ToggleChannels,
    /// Previous channel of the loaded group.
    ChannelUp,
    /// Next channel of the loaded group.
    ChannelDown,
}

/// Facts about one key press that decide whether it may act.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) struct KeyGuard {
    pub ctrl: bool,
    pub alt: bool,
    pub meta: bool,
    /// A handler earlier in the chain already claimed the press.
    pub default_prevented: bool,
    /// Focus sits where letters are typed, or a dialog is open.
    pub target_blocked: bool,
    /// The keyboard is on a button or the like. It uses Space, Enter and the arrows itself, so
    /// letters and the page keys are free. A button that was clicked keeps the focus, but its
    /// keys belong to the player.
    pub on_control: bool,
    /// A live channel plays, so seeking is off and channel keys are on.
    pub is_live: bool,
    /// The page steps channels through the stage, so its keys are on without seeking being off.
    pub channel_step: bool,
    /// The browser offers picture in picture.
    pub pip_enabled: bool,
}

impl KeyGuard {
    /// The guard of a press that reached the window. An open dialog or menu keeps the keys for itself.
    pub fn of(event: &KeyboardEvent, is_live: bool, pip_enabled: bool) -> Self {
        Self {
            ctrl: event.ctrl_key(),
            alt: event.alt_key(),
            meta: event.meta_key(),
            default_prevented: event.default_prevented(),
            target_blocked: takes_letters(event) || media::dialog_open() || media::popup_menu_open(),
            on_control: is_interactive_target(event) && !media::was_clicked(event.target()),
            is_live,
            channel_step: false,
            pip_enabled,
        }
    }

    /// Whether the press of `key` is free for the player to claim.
    fn free(self, key: &str) -> bool {
        let letter = key.len() == 1 && key.bytes().all(|byte| byte.is_ascii_alphabetic());
        !self.ctrl
            && !self.alt
            && !self.meta
            && !self.default_prevented
            && !self.target_blocked
            && (letter || !self.on_control || matches!(key, "PageUp" | "PageDown"))
    }
}

/// Whether the press started where letters are typed or search in a list.
fn takes_letters(event: &KeyboardEvent) -> bool {
    is_text_input_focused(event)
        || event.target().and_then(|target| target.dyn_into::<Element>().ok()).is_some_and(|element| {
            matches!(element.get_attribute("role").as_deref(), Some("combobox" | "textbox" | "searchbox" | "option"))
        })
}

impl PlayerAction {
    /// Whether a held key does it again and again. The others would switch back and forth.
    pub const fn repeats(self) -> bool { matches!(self, Self::SeekBy(_)) }
}

/// The action for `key`, or `None` when the press belongs to someone else.
///
/// Escape is never claimed here: the browser leaves full screen with it and
/// the page handles going back itself.
pub(super) fn action_for_key(key: &str, guard: KeyGuard) -> Option<PlayerAction> {
    if !guard.free(key) {
        return None;
    }
    match key {
        " " | "Spacebar" | "k" | "K" => Some(PlayerAction::TogglePlay),
        "f" | "F" => Some(PlayerAction::ToggleFullscreen),
        "m" | "M" => Some(PlayerAction::ToggleMute),
        "p" | "P" if guard.pip_enabled => Some(PlayerAction::TogglePictureInPicture),
        "ArrowLeft" if !guard.is_live => Some(PlayerAction::SeekBy(-SEEK_STEP_SECS)),
        "ArrowRight" if !guard.is_live => Some(PlayerAction::SeekBy(SEEK_STEP_SECS)),
        "c" | "C" if guard.is_live => Some(PlayerAction::ToggleChannels),
        "PageUp" if guard.is_live || guard.channel_step => Some(PlayerAction::ChannelUp),
        "PageDown" if guard.is_live || guard.channel_step => Some(PlayerAction::ChannelDown),
        _ => None,
    }
}

/// One shortcut row of the help dialog: the keys and the i18n key of the action.
const SHORTCUT_HELP: [(&str, &str); 9] = [
    ("Space, K", "LABEL.WEB_PLAYER_KEY_PAUSE"),
    ("F", "LABEL.WEB_PLAYER_FULLSCREEN"),
    ("Double-click", "LABEL.WEB_PLAYER_KEY_DOUBLE_CLICK"),
    ("M", "LABEL.WEB_PLAYER_KEY_MUTE"),
    ("\u{2190} \u{2192}", "LABEL.WEB_PLAYER_KEY_SEEK"),
    ("P", "LABEL.WEB_PLAYER_PICTURE_IN_PICTURE"),
    ("PageUp, PageDown", "LABEL.WEB_PLAYER_KEY_CHANNEL"),
    ("C", "LABEL.WEB_PLAYER_KEY_CHANNELS"),
    ("Esc", "LABEL.WEB_PLAYER_KEY_ESCAPE"),
];

/// The shortcuts that do something for what plays: a live channel has no position to jump in, a title no channels.
pub(super) fn shortcut_help(is_live: bool, channel_step: bool) -> impl Iterator<Item = (&'static str, &'static str)> {
    SHORTCUT_HELP.into_iter().filter(move |(_, label)| match *label {
        "LABEL.WEB_PLAYER_KEY_SEEK" => !is_live,
        "LABEL.WEB_PLAYER_KEY_CHANNEL" => is_live || channel_step,
        "LABEL.WEB_PLAYER_KEY_CHANNELS" => is_live,
        _ => true,
    })
}

/// Countdown to the next episode. Ticking is driven by the view, one step per second.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) struct AutoplayCountdown {
    remaining_secs: u32,
    active: bool,
}

impl AutoplayCountdown {
    /// Starts (or restarts) the countdown at `secs` seconds.
    pub const fn start(secs: u32) -> Self { Self { remaining_secs: secs, active: secs > 0 } }

    pub const fn remaining(self) -> u32 { self.remaining_secs }

    /// Stops the countdown; later ticks do nothing.
    pub fn cancel(&mut self) {
        self.active = false;
        self.remaining_secs = 0;
    }

    /// Advances one second. Returns `true` once, when the time is up.
    pub fn tick(&mut self) -> bool {
        if !self.active {
            return false;
        }
        if self.remaining_secs <= 1 {
            self.cancel();
            return true;
        }
        self.remaining_secs -= 1;
        false
    }
}

/// Milliseconds the bar over the picture stays after the last activity.
pub(super) const BAR_HIDE_AFTER_MS: u64 = 3_000;

/// Smallest vertical way of a channel swipe, in pixels.
pub(super) const SWIPE_MIN_PX: f64 = 60.0;

/// When the bar over the picture shows. A pointer that rests on it does not hold it. The timer only feeds the facts; this decides.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) struct BarVisibility {
    last_activity_ms: u64,
    focus_inside: bool,
}

impl BarVisibility {
    /// Pointer, tap or key activity at `now_ms`.
    pub fn activity(&mut self, now_ms: u64) { self.last_activity_ms = now_ms; }

    pub fn set_focus_inside(&mut self, inside: bool) { self.focus_inside = inside; }

    /// A bar below the picture always shows; only one `over_picture` hides.
    pub fn visible(self, now_ms: u64, over_picture: bool, channels_open: bool, menu_open: bool, paused: bool) -> bool {
        !over_picture
            || channels_open
            || menu_open
            || paused
            || self.focus_inside
            || now_ms.saturating_sub(self.last_activity_ms) < BAR_HIDE_AFTER_MS
    }
}

/// The step of a swipe on the picture, or `None` when it was no clear vertical swipe.
/// A swipe up asks for the next channel, a swipe down for the previous one. `blocked` covers a
/// start on the bar, the list or near the lower edge.
pub(super) fn channel_step_for_swipe(
    delta_x: f64,
    delta_y: f64,
    pointers: usize,
    blocked: bool,
) -> Option<ChannelStep> {
    if blocked || pointers != 1 || !delta_x.is_finite() || !delta_y.is_finite() {
        return None;
    }
    let vertical = delta_y.abs();
    if vertical < SWIPE_MIN_PX || vertical <= 2.0 * delta_x.abs() {
        return None;
    }
    Some(if delta_y < 0.0 { ChannelStep::Down } else { ChannelStep::Up })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn guard() -> KeyGuard { KeyGuard::default() }

    #[test]
    fn keys_map_to_actions_in_vod_state() {
        assert_eq!(action_for_key(" ", guard()), Some(PlayerAction::TogglePlay));
        assert_eq!(action_for_key("k", guard()), Some(PlayerAction::TogglePlay));
        assert_eq!(action_for_key("K", guard()), Some(PlayerAction::TogglePlay));
        assert_eq!(action_for_key("f", guard()), Some(PlayerAction::ToggleFullscreen));
        assert_eq!(action_for_key("m", guard()), Some(PlayerAction::ToggleMute));
        assert_eq!(action_for_key("ArrowLeft", guard()), Some(PlayerAction::SeekBy(-10)));
        assert_eq!(action_for_key("ArrowRight", guard()), Some(PlayerAction::SeekBy(10)));
        assert_eq!(action_for_key("PageDown", guard()), None);
        assert_eq!(action_for_key("x", guard()), None);
        assert_eq!(action_for_key("Escape", guard()), None);
    }

    #[test]
    fn keys_map_to_actions_in_live_state_without_seek() {
        let live = KeyGuard { is_live: true, ..guard() };
        assert_eq!(action_for_key("PageUp", live), Some(PlayerAction::ChannelUp));
        assert_eq!(action_for_key("PageDown", live), Some(PlayerAction::ChannelDown));
        assert_eq!(action_for_key("ArrowLeft", live), None);
        assert_eq!(action_for_key("c", live), Some(PlayerAction::ToggleChannels));
        assert_eq!(action_for_key("c", guard()), None);
        assert_eq!(action_for_key("ArrowRight", live), None);
        assert_eq!(action_for_key(" ", live), Some(PlayerAction::TogglePlay));
        assert_eq!(action_for_key("m", live), Some(PlayerAction::ToggleMute));
    }

    #[test]
    fn picture_in_picture_key_needs_browser_support() {
        assert_eq!(action_for_key("p", guard()), None);
        let pip = KeyGuard { pip_enabled: true, ..guard() };
        assert_eq!(action_for_key("p", pip), Some(PlayerAction::TogglePictureInPicture));
        assert_eq!(action_for_key("P", pip), Some(PlayerAction::TogglePictureInPicture));
    }

    #[test]
    fn modifiers_prevented_and_blocked_targets_claim_no_key() {
        for blocked in [
            KeyGuard { ctrl: true, ..guard() },
            KeyGuard { alt: true, ..guard() },
            KeyGuard { meta: true, ..guard() },
            KeyGuard { default_prevented: true, ..guard() },
            KeyGuard { target_blocked: true, ..guard() },
        ] {
            for key in [" ", "k", "f", "m", "p", "ArrowRight"] {
                let pip = KeyGuard { pip_enabled: true, ..blocked };
                assert_eq!(action_for_key(key, pip), None, "{key} with {blocked:?}");
            }
            let live = KeyGuard { is_live: true, ..blocked };
            assert_eq!(action_for_key("PageDown", live), None);
            assert_eq!(action_for_key("Escape", live), None);
        }
    }

    #[test]
    fn a_focused_button_leaves_letters_and_page_keys_free() {
        let button = KeyGuard { on_control: true, is_live: true, pip_enabled: true, ..guard() };
        assert_eq!(action_for_key("c", button), Some(PlayerAction::ToggleChannels));
        assert_eq!(action_for_key("F", button), Some(PlayerAction::ToggleFullscreen));
        assert_eq!(action_for_key("PageDown", button), Some(PlayerAction::ChannelDown));
        for key in [" ", "Spacebar", "Enter"] {
            assert_eq!(action_for_key(key, button), None, "{key}");
        }
        let film = KeyGuard { is_live: false, ..button };
        assert_eq!(action_for_key("ArrowRight", film), None);
    }

    #[test]
    fn countdown_fires_once_at_zero() {
        let mut countdown = AutoplayCountdown::start(3);
        assert_eq!(countdown.remaining(), 3);
        assert!(!countdown.tick());
        assert_eq!(countdown.remaining(), 2);
        assert!(!countdown.tick());
        assert_eq!(countdown.remaining(), 1);
        assert!(countdown.tick());
        assert_eq!(countdown.remaining(), 0);
        assert!(!countdown.tick());
    }

    #[test]
    fn countdown_cancel_stops_it_and_start_restarts_it() {
        let mut countdown = AutoplayCountdown::start(10);
        assert!(!countdown.tick());
        countdown.cancel();
        assert_eq!(countdown.remaining(), 0);
        for _ in 0..12 {
            assert!(!countdown.tick());
        }

        let mut restarted = AutoplayCountdown::start(10);
        assert!(!restarted.tick());
        restarted = AutoplayCountdown::start(2);
        assert_eq!(restarted.remaining(), 2);
        assert!(!restarted.tick());
        assert!(restarted.tick());

        let mut inert = AutoplayCountdown::start(0);
        assert_eq!(inert.remaining(), 0);
        assert!(!inert.tick());

        // The stage resets with the default value on cancel; later ticks must stay inert.
        let mut reset = AutoplayCountdown::default();
        assert_eq!(reset.remaining(), 0);
        for _ in 0..12 {
            assert!(!reset.tick());
        }
    }

    #[test]
    fn channel_keys_work_with_a_step_callback_without_live_seek_block() {
        let stepped = KeyGuard { channel_step: true, ..guard() };
        assert_eq!(action_for_key("PageUp", stepped), Some(PlayerAction::ChannelUp));
        assert_eq!(action_for_key("PageDown", stepped), Some(PlayerAction::ChannelDown));
        assert_eq!(action_for_key("ArrowRight", stepped), Some(PlayerAction::SeekBy(10)));
        assert_eq!(action_for_key("c", stepped), None);
        let blocked = KeyGuard { target_blocked: true, ..stepped };
        assert_eq!(action_for_key("PageDown", blocked), None);
    }

    #[test]
    fn bar_below_the_picture_always_shows() {
        let bar = BarVisibility::default();
        assert!(bar.visible(1_000_000, false, false, false, false));
    }

    #[test]
    fn bar_hides_three_seconds_after_the_last_activity() {
        let mut bar = BarVisibility::default();
        assert!(!bar.visible(BAR_HIDE_AFTER_MS, true, false, false, false));
        bar.activity(10_000);
        assert!(bar.visible(10_000, true, false, false, false));
        assert!(bar.visible(10_000 + BAR_HIDE_AFTER_MS - 1, true, false, false, false));
        assert!(!bar.visible(10_000 + BAR_HIDE_AFTER_MS, true, false, false, false));
        bar.activity(20_000);
        assert!(bar.visible(20_000, true, false, false, false), "new activity shows it again");
    }

    #[test]
    fn bar_stays_for_each_holding_fact() {
        let idle = BarVisibility::default();
        assert!(!idle.visible(100_000, true, false, false, false));
        assert!(idle.visible(100_000, true, true, false, false), "channel list open");
        assert!(idle.visible(100_000, true, false, true, false), "menu or dialog open");
        assert!(idle.visible(100_000, true, false, false, true), "video paused");

        let mut focused = BarVisibility::default();
        focused.set_focus_inside(true);
        assert!(focused.visible(100_000, true, false, false, false), "focus inside the bar");
        focused.set_focus_inside(false);
        assert!(!focused.visible(100_000, true, false, false, false));
    }

    #[test]
    fn swipe_up_is_the_next_and_down_the_previous_channel() {
        assert_eq!(channel_step_for_swipe(0.0, -60.0, 1, false), Some(ChannelStep::Down));
        assert_eq!(channel_step_for_swipe(0.0, 60.0, 1, false), Some(ChannelStep::Up));
        assert_eq!(channel_step_for_swipe(4.0, -200.0, 1, false), Some(ChannelStep::Down));
    }

    #[test]
    fn swipe_needs_sixty_pixels_and_more_than_twice_the_horizontal_way() {
        assert_eq!(channel_step_for_swipe(0.0, -59.0, 1, false), None);
        assert_eq!(channel_step_for_swipe(0.0, 0.0, 1, false), None);
        assert_eq!(channel_step_for_swipe(31.0, -62.0, 1, false), None, "exactly twice is not more than twice");
        assert_eq!(channel_step_for_swipe(31.0, -63.0, 1, false), Some(ChannelStep::Down));
        assert_eq!(channel_step_for_swipe(-100.0, 150.0, 1, false), None);
    }

    #[test]
    fn swipe_needs_one_unblocked_finger() {
        assert_eq!(channel_step_for_swipe(0.0, -120.0, 0, false), None);
        assert_eq!(channel_step_for_swipe(0.0, -120.0, 2, false), None);
        assert_eq!(channel_step_for_swipe(0.0, -120.0, 1, true), None, "bar, list or lower edge");
        assert_eq!(channel_step_for_swipe(f64::NAN, -120.0, 1, false), None);
        assert_eq!(channel_step_for_swipe(0.0, f64::INFINITY, 1, false), None);
    }

    #[test]
    fn the_help_lists_only_keys_that_work() {
        let keys = |is_live, step| shortcut_help(is_live, step).map(|(keys, _)| keys).collect::<Vec<_>>();
        let (seek, channel, list) = ("\u{2190} \u{2192}", "PageUp, PageDown", "C");
        let shown = |is_live, step| [seek, channel, list].map(|key| keys(is_live, step).contains(&key));
        assert_eq!(shown(true, true), [false, true, true], "live");
        assert_eq!(shown(false, false), [true, false, false], "film");
        assert_eq!(shown(false, true), [true, true, false], "past programme");
    }
}
