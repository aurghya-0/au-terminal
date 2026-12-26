//! Opening OSC 8 hyperlinks in the operating system's default handler.
//!
//! The platform-specific launcher command is isolated in this small module;
//! only `http`, `https` and `mailto` URIs are handed to the OS.

use std::process::Command;

use au_core::MAX_HYPERLINK_URI;

/// Whether `uri` is a scheme we will open and contains no unsafe characters.
pub(crate) fn is_safe_uri(uri: &str) -> bool {
    if uri.is_empty() || uri.len() > MAX_HYPERLINK_URI {
        return false;
    }
    if uri
        .chars()
        .any(|ch| ch.is_control() || ch.is_whitespace() || ch == '"' || ch == '\'')
    {
        return false;
    }
    let lower = uri.to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("mailto:")
}

/// Opens `uri` in the user's default handler when its scheme is allowed.
///
/// Launches asynchronously and reaps the launcher on a helper thread so the
/// UI thread never blocks and Unix does not accumulate zombies.
pub(crate) fn open_uri(uri: &str) -> bool {
    if !is_safe_uri(uri) {
        tracing::warn!(%uri, "refusing to open unsupported hyperlink URI");
        return false;
    }
    let mut command = launcher_command(uri);
    match command.spawn() {
        Ok(mut child) => {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            true
        }
        Err(err) => {
            tracing::warn!(%err, %uri, "could not launch the default URL handler");
            false
        }
    }
}

#[cfg(target_os = "windows")]
fn launcher_command(uri: &str) -> Command {
    // `rundll32 url.dll,FileProtocolHandler` invokes ShellExecute without
    // going through cmd.exe, so URI metacharacters are not interpreted.
    let mut command = Command::new("rundll32");
    command.args(["url.dll,FileProtocolHandler", uri]);
    command
}

#[cfg(target_os = "macos")]
fn launcher_command(uri: &str) -> Command {
    let mut command = Command::new("open");
    command.arg(uri);
    command
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn launcher_command(uri: &str) -> Command {
    let mut command = Command::new("xdg-open");
    command.arg(uri);
    command
}

#[cfg(test)]
mod tests {
    use super::is_safe_uri;

    #[test]
    fn only_web_and_mailto_uris_open() {
        assert!(is_safe_uri("https://example.com/a?b=c#d"));
        assert!(is_safe_uri("HTTP://example.com"));
        assert!(is_safe_uri("http://localhost:8080/"));
        assert!(is_safe_uri("mailto:user@example.com"));

        assert!(!is_safe_uri(""));
        assert!(!is_safe_uri("file:///etc/passwd"));
        assert!(!is_safe_uri("javascript:alert(1)"));
        assert!(!is_safe_uri("https://example.com/has space"));
        assert!(!is_safe_uri("https://example.com/\x1b[31m"));
        assert!(!is_safe_uri("https://example.com/\"quoted\""));
        assert!(!is_safe_uri(&format!(
            "https://example.com/{}",
            "a".repeat(3000)
        )));
    }

    #[test]
    fn uri_length_limit_matches_core_cap() {
        let prefix = "https://example.com/";
        let exact = format!(
            "{prefix}{}",
            "a".repeat(au_core::MAX_HYPERLINK_URI - prefix.len())
        );
        assert_eq!(exact.len(), au_core::MAX_HYPERLINK_URI);
        assert!(is_safe_uri(&exact));
        assert!(!is_safe_uri(&format!("{exact}a")));
    }
}
