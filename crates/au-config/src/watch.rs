//! Filesystem watching for config hot reload.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};

/// Quiet period after the last relevant event before invoking `on_change`.
///
/// Editors commonly truncate a file and then write its contents in a separate
/// step; waiting briefly lets the reload observe the settled file instead of a
/// transient empty or half-written save.
const QUIET_PERIOD: Duration = Duration::from_millis(60);

/// Errors from setting up config file watches.
#[derive(Debug, thiserror::Error)]
pub enum WatchError {
    /// The platform watcher could not be created.
    #[error("could not create config watcher: {0}")]
    Create(#[source] notify::Error),
    /// A directory could not be registered with the watcher.
    #[error("could not watch `{path}`: {source}")]
    Watch {
        /// Directory that could not be watched.
        path: PathBuf,
        /// Underlying notify error.
        #[source]
        source: notify::Error,
    },
    /// The debounce thread could not be started.
    #[error("could not start config watcher thread: {0}")]
    Thread(#[source] std::io::Error),
}

/// Keeps config hot-reload filesystem watches alive.
///
/// Dropping the watcher stops all notifications.
pub struct ConfigWatcher {
    _watcher: RecommendedWatcher,
    _debounce: JoinHandle<()>,
}

/// Watches `config_path` and optional `theme_path` for changes and invokes
/// `on_change` from a background thread.
///
/// The nearest existing ancestor directory of each file is watched
/// non-recursively (the parent itself when it exists, so creating a missing
/// config directory is noticed). Access-only events and events unrelated to
/// the watched files are ignored.
///
/// # Errors
/// Returns [`WatchError`] if the platform watcher cannot be created or a
/// watched directory cannot be registered.
pub fn watch(
    config_path: &Path,
    theme_path: Option<&Path>,
    mut on_change: impl FnMut() + Send + 'static,
) -> Result<ConfigWatcher, WatchError> {
    let config_path = config_path.to_path_buf();
    let theme_path = theme_path.map(Path::to_path_buf);
    let config_parent_exists = parent_dir(&config_path).is_dir();
    let theme_parent_exists = theme_path
        .as_deref()
        .is_some_and(|path| parent_dir(path).is_dir());

    let config_root = nearest_existing_dir(&config_path);
    let theme_root = theme_path.as_deref().map(nearest_existing_dir);

    let (event_tx, event_rx) = mpsc::channel::<()>();
    let mut watcher = notify::recommended_watcher(move |result: notify::Result<Event>| {
        if let Ok(event) = result
            && is_relevant(
                &event,
                &config_path,
                theme_path.as_deref(),
                config_parent_exists,
                theme_parent_exists,
            )
        {
            let _ = event_tx.send(());
        }
    })
    .map_err(WatchError::Create)?;

    let debounce = thread::Builder::new()
        .name("au-config-watch".to_owned())
        .spawn(move || {
            while event_rx.recv().is_ok() {
                loop {
                    match event_rx.recv_timeout(QUIET_PERIOD) {
                        Ok(()) => {}
                        Err(RecvTimeoutError::Timeout) => break,
                        Err(RecvTimeoutError::Disconnected) => return,
                    }
                }
                on_change();
            }
        })
        .map_err(WatchError::Thread)?;

    let mut roots = vec![config_root];
    if let Some(theme_root) = theme_root
        && !roots.contains(&theme_root)
    {
        roots.push(theme_root);
    }
    for root in roots {
        watcher
            .watch(&root, RecursiveMode::NonRecursive)
            .map_err(|source| WatchError::Watch { path: root, source })?;
    }
    Ok(ConfigWatcher {
        _watcher: watcher,
        _debounce: debounce,
    })
}

/// Directory containing `file`, or `.` for a bare file name.
fn parent_dir(file: &Path) -> &Path {
    match file.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

/// The directory itself when it exists, otherwise its nearest existing
/// ancestor (or `.` as a last resort).
fn nearest_existing_dir(file: &Path) -> PathBuf {
    let mut current = parent_dir(file).to_path_buf();
    loop {
        if current.is_dir() {
            return current;
        }
        let Some(parent) = current.parent() else {
            return PathBuf::from(".");
        };
        if parent.as_os_str().is_empty() {
            return PathBuf::from(".");
        }
        if parent == current {
            return PathBuf::from(".");
        }
        current = parent.to_path_buf();
    }
}

fn is_relevant(
    event: &Event,
    config_path: &Path,
    theme_path: Option<&Path>,
    config_parent_exists: bool,
    theme_parent_exists: bool,
) -> bool {
    if matches!(event.kind, EventKind::Access(_) | EventKind::Other) {
        return false;
    }
    if event.paths.is_empty() {
        return true;
    }
    // While the direct parent is missing we are watching an ancestor for the
    // directory to appear; any non-access event there can be that creation.
    if !config_parent_exists {
        return true;
    }
    if event.paths.iter().any(|path| path.ends_with(config_path)) {
        return true;
    }
    match theme_path {
        Some(theme) if theme_parent_exists => event.paths.iter().any(|path| path.ends_with(theme)),
        Some(_) => true,
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;

    use super::watch;

    static NEXT_TEMP: AtomicUsize = AtomicUsize::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let unique = format!(
                "au-config-watch-test-{}-{}",
                std::process::id(),
                NEXT_TEMP.fetch_add(1, Ordering::Relaxed)
            );
            let path = std::env::temp_dir().join(unique);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn notifies_when_the_config_file_is_written() {
        let dir = TempDir::new();
        let config_path = dir.0.join("config.toml");
        std::fs::write(&config_path, "[general]\nscrollback = 1\n").unwrap();
        let (tx, rx) = mpsc::channel();
        let _watcher = watch(&config_path, None, move || {
            let _ = tx.send(());
        })
        .unwrap();
        std::fs::write(&config_path, "[general]\nscrollback = 42\n").unwrap();
        rx.recv_timeout(Duration::from_secs(5))
            .expect("config write should notify");
    }

    #[test]
    fn notifies_when_the_theme_file_is_written() {
        let dir = TempDir::new();
        let config_path = dir.0.join("config.toml");
        let theme_path = dir.0.join("theme.toml");
        std::fs::write(&config_path, "theme = \"theme.toml\"\n").unwrap();
        std::fs::write(&theme_path, "background = \"#000000\"\n").unwrap();
        let (tx, rx) = mpsc::channel();
        let _watcher = watch(&config_path, Some(&theme_path), move || {
            let _ = tx.send(());
        })
        .unwrap();
        std::fs::write(&theme_path, "background = \"#111111\"\n").unwrap();
        rx.recv_timeout(Duration::from_secs(5))
            .expect("theme write should notify");
    }

    #[test]
    fn watches_nearest_existing_ancestor_when_directories_are_missing() {
        let dir = TempDir::new();
        let missing_parent = dir.0.join("missing").join("dir");
        let config_path = missing_parent.join("config.toml");
        let (tx, rx) = mpsc::channel();
        let _watcher = watch(&config_path, None, move || {
            let _ = tx.send(());
        })
        .unwrap();
        std::fs::create_dir_all(&missing_parent).unwrap();
        std::fs::write(&config_path, "[general]\nscrollback = 7\n").unwrap();
        rx.recv_timeout(Duration::from_secs(5))
            .expect("creating the missing config directory should notify");
    }

    #[test]
    fn ignores_unrelated_files_in_the_config_directory() {
        let dir = TempDir::new();
        let config_path = dir.0.join("config.toml");
        std::fs::write(&config_path, "[general]\nscrollback = 1\n").unwrap();
        let (tx, rx) = mpsc::channel();
        let _watcher = watch(&config_path, None, move || {
            let _ = tx.send(());
        })
        .unwrap();
        std::fs::write(dir.0.join("unrelated.txt"), "hello").unwrap();
        assert!(rx.recv_timeout(Duration::from_millis(400)).is_err());
    }

    #[test]
    fn waits_for_rapid_writes_to_settle_before_notifying() {
        let dir = TempDir::new();
        let config_path = dir.0.join("config.toml");
        std::fs::write(&config_path, "initial = true\n").unwrap();
        let (tx, rx) = mpsc::channel();
        let path = config_path.clone();
        let _watcher = watch(&config_path, None, move || {
            let contents = std::fs::read_to_string(&path).unwrap_or_default();
            let _ = tx.send(contents);
        })
        .unwrap();
        // Simulate an editor truncating the file and writing the new contents
        // a few milliseconds later.
        std::fs::write(&config_path, "").unwrap();
        std::thread::sleep(Duration::from_millis(15));
        std::fs::write(&config_path, "settled = true\n").unwrap();
        let observed = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("rapid writes should notify");
        assert_eq!(observed, "settled = true\n");
    }

    #[test]
    fn parent_dir_handles_bare_and_nested_paths() {
        use super::parent_dir;
        assert_eq!(parent_dir(Path::new("config.toml")), Path::new("."));
        assert_eq!(parent_dir(Path::new("dir/config.toml")), Path::new("dir"));
    }
}
