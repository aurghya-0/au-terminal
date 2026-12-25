//! System clipboard and X11 primary-selection access for copy/paste and
//! allowed OSC 52 requests.
//!
//! `arboard` is opened lazily on first use; failures (for example in a
//! headless or unsupported session) are logged and treated as an empty
//! clipboard instead of failing the app.

use au_core::ClipboardTarget;

/// Which clipboard selection an operation targets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClipboardSelection {
    /// Explicit copy/paste clipboard (X11 `CLIPBOARD`, Windows/macOS pasteboard).
    Clipboard,
    /// X11 `PRIMARY` selection, used for select-to-copy and middle-click paste.
    Primary,
}

/// Whether this build targets Linux's X11-backed clipboard, where arboard
/// provides the `PRIMARY` selection. On native Wayland without `XWayland`,
/// arboard's clipboard operations fail and are treated as empty.
pub(crate) const PRIMARY_SELECTION: bool = cfg!(target_os = "linux");

/// Maps an OSC 52 target to the backing selection.
///
/// X11 distinguishes `PRIMARY` (`p`) and the selectable `s` target (which
/// defaults to `PRIMARY` because au has no xterm `selectToClipboard` mode)
/// from the explicit `CLIPBOARD` (`c`). Other platforms preserve the existing
/// fallback that maps every target to the system clipboard.
pub(crate) fn selection_for_target(target: ClipboardTarget) -> ClipboardSelection {
    selection_for_target_host(target, PRIMARY_SELECTION)
}

fn selection_for_target_host(
    target: ClipboardTarget,
    primary_supported: bool,
) -> ClipboardSelection {
    if !primary_supported {
        return ClipboardSelection::Clipboard;
    }
    match target {
        ClipboardTarget::Clipboard => ClipboardSelection::Clipboard,
        ClipboardTarget::Primary | ClipboardTarget::Select => ClipboardSelection::Primary,
    }
}

/// Lazily opened system clipboard.
pub(crate) struct Clipboard {
    inner: Option<arboard::Clipboard>,
}

impl Clipboard {
    /// Creates a handle that opens the OS clipboard on first use.
    pub(crate) fn new() -> Self {
        Self { inner: None }
    }

    fn handle(&mut self) -> Option<&mut arboard::Clipboard> {
        if self.inner.is_none() {
            match arboard::Clipboard::new() {
                Ok(clipboard) => self.inner = Some(clipboard),
                Err(err) => {
                    tracing::warn!(%err, "could not open the system clipboard");
                    return None;
                }
            }
        }
        self.inner.as_mut()
    }

    /// Replaces the clipboard with `text`; returns whether it was stored.
    pub(crate) fn set_text(&mut self, text: &str) -> bool {
        self.set_selection_text(ClipboardSelection::Clipboard, text)
    }

    /// Reads a clipboard selection as text.
    pub(crate) fn get_selection_text(&mut self, selection: ClipboardSelection) -> Option<String> {
        let clipboard = self.handle()?;
        match get_text_for(clipboard, selection) {
            Ok(text) => Some(text),
            Err(arboard::Error::ContentNotAvailable) => None,
            Err(err) => {
                tracing::warn!(%err, ?selection, "could not read the clipboard selection");
                None
            }
        }
    }

    /// Replaces a clipboard selection with `text`; returns whether it was stored.
    pub(crate) fn set_selection_text(&mut self, selection: ClipboardSelection, text: &str) -> bool {
        let Some(clipboard) = self.handle() else {
            return false;
        };
        match set_text_for(clipboard, selection, text) {
            Ok(()) => true,
            Err(err) => {
                tracing::warn!(%err, ?selection, "could not write the clipboard selection");
                false
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn linux_selection(selection: ClipboardSelection) -> arboard::LinuxClipboardKind {
    match selection {
        ClipboardSelection::Clipboard => arboard::LinuxClipboardKind::Clipboard,
        ClipboardSelection::Primary => arboard::LinuxClipboardKind::Primary,
    }
}

#[cfg(target_os = "linux")]
fn get_text_for(
    clipboard: &mut arboard::Clipboard,
    selection: ClipboardSelection,
) -> Result<String, arboard::Error> {
    use arboard::GetExtLinux;
    clipboard.get().clipboard(linux_selection(selection)).text()
}

#[cfg(not(target_os = "linux"))]
fn get_text_for(
    clipboard: &mut arboard::Clipboard,
    _selection: ClipboardSelection,
) -> Result<String, arboard::Error> {
    clipboard.get_text()
}

#[cfg(target_os = "linux")]
fn set_text_for(
    clipboard: &mut arboard::Clipboard,
    selection: ClipboardSelection,
    text: &str,
) -> Result<(), arboard::Error> {
    use arboard::SetExtLinux;
    clipboard
        .set()
        .clipboard(linux_selection(selection))
        .text(text.to_owned())
}

#[cfg(not(target_os = "linux"))]
fn set_text_for(
    clipboard: &mut arboard::Clipboard,
    _selection: ClipboardSelection,
    text: &str,
) -> Result<(), arboard::Error> {
    clipboard.set_text(text.to_owned())
}

#[cfg(test)]
mod tests {
    use au_core::ClipboardTarget;

    use super::{ClipboardSelection, selection_for_target_host};

    #[test]
    fn osc52_targets_route_to_primary_only_when_supported() {
        assert_eq!(
            selection_for_target_host(ClipboardTarget::Clipboard, true),
            ClipboardSelection::Clipboard
        );
        assert_eq!(
            selection_for_target_host(ClipboardTarget::Primary, true),
            ClipboardSelection::Primary
        );
        assert_eq!(
            selection_for_target_host(ClipboardTarget::Select, true),
            ClipboardSelection::Primary
        );
        for target in [
            ClipboardTarget::Clipboard,
            ClipboardTarget::Primary,
            ClipboardTarget::Select,
        ] {
            assert_eq!(
                selection_for_target_host(target, false),
                ClipboardSelection::Clipboard
            );
        }
    }
}
