//! Pure decisions shared by the app event loop and window state.
//!
//! Keeping these small functions free of windows, renderers and other GPU
//! state lets unit tests cover bounded draining, mouse routing and config
//! reload decisions without constructing a live window.

use std::path::Path;

use au_config::{Config, ConfigError, Osc52Policy};
use crossbeam_channel::{Receiver, TryRecvError};
use winit::event::{ElementState, MouseButton};

use crate::Overrides;

/// Result of one bounded drain batch from a pty output channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DrainBatch {
    pub(crate) changed: bool,
    pub(crate) disconnected: bool,
    pub(crate) has_more: bool,
}

/// Feeds at most `limit` queued chunks into `feed`, returning how much work
/// remains instead of waiting for the channel to empty.
pub(crate) fn drain_batch(
    output: &Receiver<Vec<u8>>,
    limit: usize,
    mut feed: impl FnMut(&[u8]),
) -> DrainBatch {
    let mut changed = false;
    let mut disconnected = false;
    for _ in 0..limit {
        match output.try_recv() {
            Ok(chunk) => {
                changed = true;
                feed(&chunk);
            }
            Err(TryRecvError::Empty) => break,
            Err(TryRecvError::Disconnected) => {
                disconnected = true;
                break;
            }
        }
    }
    DrainBatch {
        changed,
        disconnected,
        has_more: !disconnected && !output.is_empty(),
    }
}

/// Applies a mouse press/release transition to `held`. Returns false for a
/// release that has no matching press, which must not reach the application.
pub(crate) fn update_mouse_button(held: &mut bool, pressed: bool) -> bool {
    if pressed {
        *held = true;
        true
    } else if *held {
        *held = false;
        true
    } else {
        false
    }
}

/// Whether a middle-button press should paste the X11 `PRIMARY` selection
/// instead of reaching the terminal application.
pub(crate) fn should_paste_primary_on_middle_click(
    primary_supported: bool,
    mouse_reporting: bool,
    selecting: bool,
    button: MouseButton,
    state: ElementState,
) -> bool {
    primary_supported
        && !mouse_reporting
        && !selecting
        && button == MouseButton::Middle
        && state == ElementState::Pressed
}

/// Whether a left-button release should publish the terminal selection to
/// the X11 `PRIMARY` selection.
pub(crate) fn should_update_primary_on_left_release(
    primary_supported: bool,
    mouse_reporting: bool,
    button: MouseButton,
    state: ElementState,
) -> bool {
    primary_supported
        && !mouse_reporting
        && button == MouseButton::Left
        && state == ElementState::Released
}

/// Where one mouse button event should be routed by the app shell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MouseRoute {
    /// Switch the window to this tab and consume the event.
    SwitchTab(usize),
    /// Consume the event without touching terminal state.
    Ignore,
    /// Paste the X11 `PRIMARY` selection.
    PastePrimary,
    /// Pass the event to the window's terminal/selection state, and optionally
    /// update the primary selection on release.
    Terminal { update_primary: bool },
}

/// Decides how a mouse button event is routed before any window state changes.
pub(crate) fn route_mouse(
    state: ElementState,
    button: MouseButton,
    tab_hit: Option<usize>,
    selecting: bool,
    mouse_reporting: bool,
    primary_supported: bool,
) -> MouseRoute {
    if state == ElementState::Pressed && button == MouseButton::Left {
        if let Some(index) = tab_hit {
            return MouseRoute::SwitchTab(index);
        }
    } else if tab_hit.is_some() && !selecting {
        return MouseRoute::Ignore;
    }
    if should_paste_primary_on_middle_click(
        primary_supported,
        mouse_reporting,
        selecting,
        button,
        state,
    ) {
        return MouseRoute::PastePrimary;
    }
    MouseRoute::Terminal {
        update_primary: should_update_primary_on_left_release(
            primary_supported,
            mouse_reporting,
            button,
            state,
        ),
    }
}

/// Loads the config file and reapplies command-line overrides for hot reload.
pub(crate) fn load_reloaded_config(
    config_path: Option<&Path>,
    overrides: &Overrides,
) -> Result<Config, ConfigError> {
    let mut config = au_config::load(config_path)?;
    overrides.apply(&mut config);
    Ok(config)
}

/// Resolves pending OSC 52 prompts when a config reload changes the policy
/// away from `ask`; `None` keeps waiting for the user.
pub(crate) fn clipboard_prompt_answer(policy: Osc52Policy) -> Option<bool> {
    match policy {
        Osc52Policy::Deny => Some(false),
        Osc52Policy::Allow => Some(true),
        Osc52Policy::Ask => None,
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use au_config::Osc52Policy;
    use crossbeam_channel::bounded;
    use winit::event::{ElementState, MouseButton};

    use super::{
        MouseRoute, clipboard_prompt_answer, drain_batch, load_reloaded_config, route_mouse,
        update_mouse_button,
    };
    use crate::Overrides;

    #[test]
    fn orphan_mouse_release_is_ignored() {
        let mut held = false;
        assert!(!update_mouse_button(&mut held, false));
        assert!(!held);
        assert!(update_mouse_button(&mut held, true));
        assert!(held);
        assert!(update_mouse_button(&mut held, false));
        assert!(!held);
        assert!(!update_mouse_button(&mut held, false));
    }

    #[test]
    fn mouse_routes_tab_clicks_primary_paste_and_orphan_release() {
        let pressed = ElementState::Pressed;
        let released = ElementState::Released;
        assert_eq!(
            route_mouse(pressed, MouseButton::Left, Some(2), false, true, true),
            MouseRoute::SwitchTab(2)
        );
        assert_eq!(
            route_mouse(pressed, MouseButton::Right, Some(2), false, false, true),
            MouseRoute::Ignore
        );
        assert_eq!(
            route_mouse(released, MouseButton::Left, Some(2), false, true, true),
            MouseRoute::Ignore
        );
        assert_eq!(
            route_mouse(released, MouseButton::Left, Some(2), true, false, true),
            MouseRoute::Terminal {
                update_primary: true
            }
        );
        assert_eq!(
            route_mouse(pressed, MouseButton::Middle, None, false, false, true),
            MouseRoute::PastePrimary
        );
        assert_eq!(
            route_mouse(pressed, MouseButton::Left, None, false, false, true),
            MouseRoute::Terminal {
                update_primary: false
            }
        );
        assert_eq!(
            route_mouse(released, MouseButton::Left, None, false, false, true),
            MouseRoute::Terminal {
                update_primary: true
            }
        );
        assert_eq!(
            route_mouse(released, MouseButton::Left, None, false, true, true),
            MouseRoute::Terminal {
                update_primary: false
            }
        );
    }

    #[test]
    fn drain_batch_limits_chunks_and_reports_remaining_work() {
        let (tx, rx) = bounded(4);
        tx.send(b"one".to_vec()).expect("send first");
        tx.send(b"two".to_vec()).expect("send second");
        tx.send(b"three".to_vec()).expect("send third");
        let mut fed = Vec::new();
        let first = drain_batch(&rx, 2, |chunk| fed.extend_from_slice(chunk));
        assert_eq!(fed, b"onetwo");
        assert!(first.changed && !first.disconnected && first.has_more);
        let second = drain_batch(&rx, 2, |chunk| fed.extend_from_slice(chunk));
        assert_eq!(fed, b"onetwothree");
        assert!(second.changed && !second.disconnected && !second.has_more);
        drop(tx);
        let closed = drain_batch(&rx, 2, |_| {});
        assert!(!closed.changed && closed.disconnected && !closed.has_more);
    }

    #[test]
    fn config_reload_applies_overrides_and_resolves_policies() {
        let path =
            std::env::temp_dir().join(format!("au-dispatch-reload-{}.toml", std::process::id()));
        std::fs::write(&path, "").expect("write empty config");
        let overrides = Overrides {
            shell: Some("from-cli".to_owned()),
            working_directory: Some(PathBuf::from("/tmp/au-reload")),
            allow_osc52: true,
        };
        let config = load_reloaded_config(Some(&path), &overrides).expect("reload config");
        let _ = std::fs::remove_file(&path);
        assert_eq!(config.general.shell.as_deref(), Some("from-cli"));
        assert_eq!(
            config.general.working_directory,
            Some(PathBuf::from("/tmp/au-reload"))
        );
        assert_eq!(config.clipboard.osc52, Osc52Policy::Allow);
        assert_eq!(clipboard_prompt_answer(Osc52Policy::Allow), Some(true));
        assert_eq!(clipboard_prompt_answer(Osc52Policy::Deny), Some(false));
        assert_eq!(clipboard_prompt_answer(Osc52Policy::Ask), None);
    }
}
