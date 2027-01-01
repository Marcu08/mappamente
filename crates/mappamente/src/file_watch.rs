//! Cross-platform file watcher for the currently open map.
//!
//! Wraps `notify::RecommendedWatcher` and forwards events through an
//! unbounded channel. The GUI polls the channel each frame and decides whether
//! the event represents a real external change.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, channel};

use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};

/// Compares paths after resolving filesystem aliases such as macOS `/var` -> `/private/var`.
pub fn same_path(left: &Path, right: &Path) -> bool {
    fn normalized(path: &Path) -> PathBuf {
        if let Ok(path) = path.canonicalize() {
            return path;
        }
        match (path.parent(), path.file_name()) {
            (Some(parent), Some(name)) => parent
                .canonicalize()
                .map(|parent| parent.join(name))
                .unwrap_or_else(|_| path.to_path_buf()),
            _ => path.to_path_buf(),
        }
    }

    normalized(left) == normalized(right)
}

/// A watcher that notifies the GUI when the open file changes on disk.
pub struct FileWatcher {
    /// `None` when the platform watcher cannot be created (for example an
    /// exhausted inotify limit). The GUI still polls revisions periodically.
    watcher: Option<RecommendedWatcher>,
    receiver: Receiver<FileEvent>,
    sender: Sender<FileEvent>,
    watching: Option<PathBuf>,
}

/// Simplified event produced by the watcher.
#[derive(Clone, Debug)]
pub enum FileEvent {
    /// The file content likely changed.
    Changed(PathBuf),
    /// The file was removed or renamed away.
    Removed(PathBuf),
    /// An error occurred while watching.
    Error(String),
}

impl FileWatcher {
    /// Creates a new watcher with no active path.
    pub fn new() -> Self {
        let (sender, receiver) = channel();
        let event_sender = sender.clone();
        let watcher = RecommendedWatcher::new(
            move |result: Result<Event, notify::Error>| match result {
                Ok(event) => {
                    let paths: Vec<_> = event.paths.into_iter().collect();
                    match event.kind {
                        EventKind::Modify(_) | EventKind::Create(_) => {
                            for path in paths {
                                let _ = event_sender.send(FileEvent::Changed(path));
                            }
                        }
                        EventKind::Remove(_) => {
                            for path in paths {
                                let _ = event_sender.send(FileEvent::Removed(path));
                            }
                        }
                        _ => {}
                    }
                }
                Err(error) => {
                    let _ = event_sender.send(FileEvent::Error(error.to_string()));
                }
            },
            notify::Config::default(),
        )
        .ok();

        Self {
            watcher,
            receiver,
            sender,
            watching: None,
        }
    }

    /// A poll-only watcher for deterministic unit tests: it creates no native
    /// backend threads or OS handles. The GUI falls back to revision polling
    /// automatically when a native watcher is unavailable.
    #[cfg(test)]
    pub fn disabled() -> Self {
        let (sender, receiver) = channel();
        Self {
            watcher: None,
            receiver,
            sender,
            watching: None,
        }
    }

    /// Watches `path`, replacing any previous watch.
    pub fn watch(&mut self, path: &Path) {
        let Some(watcher) = self.watcher.as_mut() else {
            // Poll-only fallback: the GUI revision poll still detects changes.
            return;
        };
        if self
            .watching
            .as_deref()
            .is_some_and(|old| same_path(old, path))
        {
            return;
        }
        // Stop watching the previous path so we do not accumulate watches.
        if let Some(old) = self.watching.take() {
            let _ = watcher.unwatch(old.parent().unwrap_or(&old));
        }
        // Drain stale events before switching paths.
        while self.receiver.try_recv().is_ok() {}
        let watch_path = path.parent().unwrap_or(path);
        if let Err(error) = watcher.watch(watch_path, RecursiveMode::NonRecursive) {
            let _ = self.sender.send(FileEvent::Error(format!(
                "failed to watch {}: {error}",
                watch_path.display()
            )));
            return;
        }
        self.watching = Some(path.to_path_buf());
    }

    /// Stops watching.
    pub fn clear(&mut self) {
        if let (Some(watcher), Some(path)) = (self.watcher.as_mut(), self.watching.take()) {
            let _ = watcher.unwatch(path.parent().unwrap_or(&path));
        }
        while self.receiver.try_recv().is_ok() {}
    }

    /// Polls pending events.
    pub fn poll(&self) -> Vec<FileEvent> {
        let mut events = Vec::new();
        while let Ok(event) = self.receiver.try_recv() {
            events.push(event);
        }
        events
    }
}

impl Drop for FileWatcher {
    fn drop(&mut self) {
        self.clear();
    }
}

impl Default for FileWatcher {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::thread;
    use std::time::Duration;

    #[test]
    fn watcher_without_a_backend_falls_back_to_polling() {
        let (sender, receiver) = channel();
        let mut watcher = FileWatcher {
            watcher: None,
            receiver,
            sender,
            watching: None,
        };
        watcher.watch(Path::new("missing.mappa"));
        assert!(watcher.watching.is_none());
        watcher.clear();
    }

    #[test]
    fn watcher_reports_a_file_change() {
        let dir = std::env::temp_dir().join(format!(
            "mappamente-watch-{}-{}",
            std::process::id(),
            fastrand::u64(..)
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("map.mappa");
        fs::write(&path, "first").unwrap();

        let mut watcher = FileWatcher::new();
        watcher.watch(&path);

        // Native macOS filesystem notifications can take around one second
        // to be delivered. Give the backend time to attach before writing.
        thread::sleep(Duration::from_millis(250));
        fs::write(&path, "second").unwrap();

        let mut found = false;
        let mut observed = Vec::new();
        // FSEvents may batch notifications; allow up to five seconds.
        for _ in 0..100 {
            for event in watcher.poll() {
                observed.push(format!("{event:?}"));
                if let FileEvent::Changed(changed) = event
                    && same_path(&changed, &path)
                {
                    found = true;
                }
            }
            if found {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }

        assert!(
            found,
            "watcher did not report the change; observed events: {observed:?}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn switching_paths_tracks_the_new_target() {
        let dir = std::env::temp_dir().join(format!(
            "mappamente-watch-switch-{}-{}",
            std::process::id(),
            fastrand::u64(..)
        ));
        fs::create_dir_all(&dir).unwrap();
        let first = dir.join("first.mappa");
        let second = dir.join("second.mappa");
        fs::write(&first, "a").unwrap();
        fs::write(&second, "b").unwrap();

        let mut watcher = FileWatcher::new();
        watcher.watch(&first);
        // Allow the native backend to finish registering the first watch.
        thread::sleep(Duration::from_millis(250));
        watcher.watch(&second);
        assert_eq!(watcher.watching, Some(second.clone()));
        // Re-registering a directory watch can be asynchronous on macOS.
        thread::sleep(Duration::from_millis(250));

        fs::write(&second, "changed").unwrap();
        let mut found = false;
        let mut observed = Vec::new();
        // FSEvents may batch notifications; allow up to five seconds.
        for _ in 0..100 {
            for event in watcher.poll() {
                observed.push(format!("{event:?}"));
                if let FileEvent::Changed(changed) = event
                    && same_path(&changed, &second)
                {
                    found = true;
                }
            }
            if found {
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        assert!(
            found,
            "new path should emit events; observed events: {observed:?}"
        );

        watcher.clear();
        assert!(watcher.watching.is_none());

        // Wait for any in-flight events to drain, then write again and verify
        // no further events arrive. The watcher teardown is asynchronous on
        // some platforms, so we poll repeatedly until the queue stays empty.
        let mut empty_cycles = 0;
        for _ in 0..60 {
            if watcher.poll().is_empty() {
                empty_cycles += 1;
                if empty_cycles >= 5 {
                    break;
                }
            } else {
                empty_cycles = 0;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(
            empty_cycles >= 5,
            "previous watcher events should drain after clear"
        );

        fs::write(&second, "changed again").unwrap();
        empty_cycles = 0;
        for _ in 0..60 {
            if watcher.poll().is_empty() {
                empty_cycles += 1;
                if empty_cycles >= 5 {
                    break;
                }
            } else {
                empty_cycles = 0;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(
            empty_cycles >= 5,
            "clear should stop new events from the old watcher"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
