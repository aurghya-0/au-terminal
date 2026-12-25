//! System clipboard access for copy/paste and allowed OSC 52 requests.
//!
//! `arboard` is opened lazily on first use; failures (for example in a
//! headless or unsupported session) are logged and treated as an empty
//! clipboard instead of failing the app.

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

    /// Reads the clipboard as text; missing or non-text contents are `None`.
    pub(crate) fn get_text(&mut self) -> Option<String> {
        let clipboard = self.handle()?;
        match clipboard.get_text() {
            Ok(text) => Some(text),
            Err(arboard::Error::ContentNotAvailable) => None,
            Err(err) => {
                tracing::warn!(%err, "could not read the system clipboard");
                None
            }
        }
    }

    /// Replaces the clipboard with `text`; returns whether it was stored.
    pub(crate) fn set_text(&mut self, text: &str) -> bool {
        let Some(clipboard) = self.handle() else {
            return false;
        };
        match clipboard.set_text(text.to_owned()) {
            Ok(()) => true,
            Err(err) => {
                tracing::warn!(%err, "could not write the system clipboard");
                false
            }
        }
    }
}
