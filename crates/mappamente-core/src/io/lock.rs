//! Cross-process advisory file locking.
//!
//! The lock is advisory: every writer (GUI and MCP) must acquire it before
//! reading or writing the map. The lock file itself is a sibling of the target
//! file and is created on demand. It is released automatically when the guard
//! is dropped.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

use fs2::FileExt;

use crate::error::{Error, Result};

/// An advisory lock held for the lifetime of this value.
pub struct FileLock {
    _file: File,
    #[allow(dead_code)]
    path: PathBuf,
}

impl FileLock {
    /// Acquires an exclusive (writer) lock on `target`.
    ///
    /// Blocks until the lock is available. The lock is associated with a
    /// sibling lock file so it works even when `target` does not exist yet.
    pub fn exclusive(target: &Path) -> Result<Self> {
        let (file, path) = open_lock_file(target)?;
        file.lock_exclusive().map_err(lock_error)?;
        Ok(Self { _file: file, path })
    }

    /// Acquires a shared (reader) lock on `target`, blocking until available.
    pub fn shared(target: &Path) -> Result<Self> {
        let (file, path) = open_lock_file(target)?;
        file.lock_shared().map_err(lock_error)?;
        Ok(Self { _file: file, path })
    }

    /// Tries to acquire an exclusive lock without waiting.
    ///
    /// `Ok(None)` means the lock is held by another process. `Err` is a real
    /// filesystem error and must not be treated as contention.
    pub fn try_exclusive(target: &Path) -> Result<Option<Self>> {
        let (file, path) = open_lock_file(target)?;
        match FileExt::try_lock_exclusive(&file) {
            Ok(()) => Ok(Some(Self { _file: file, path })),
            Err(error) if is_contended(&error) => Ok(None),
            Err(error) => Err(lock_error(error)),
        }
    }

    /// Tries to acquire a shared lock without waiting.
    pub fn try_shared(target: &Path) -> Result<Option<Self>> {
        let (file, path) = open_lock_file(target)?;
        match FileExt::try_lock_shared(&file) {
            Ok(()) => Ok(Some(Self { _file: file, path })),
            Err(error) if is_contended(&error) => Ok(None),
            Err(error) => Err(lock_error(error)),
        }
    }
}

fn open_lock_file(target: &Path) -> Result<(File, PathBuf)> {
    let path = lock_path(target);
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&path)?;
    Ok((file, path))
}

fn lock_error(error: io::Error) -> Error {
    Error::Io(io::Error::new(error.kind(), error.to_string()))
}

/// `fs2` reports contention through a platform-specific OS error; comparing
/// raw codes is the documented way to tell it apart from a real I/O failure.
fn is_contended(error: &io::Error) -> bool {
    match (
        error.raw_os_error(),
        fs2::lock_contended_error().raw_os_error(),
    ) {
        (Some(actual), Some(expected)) => actual == expected,
        _ => false,
    }
}

fn lock_path(target: &Path) -> PathBuf {
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    let name = target
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("map");
    parent.join(format!(".{name}.mappamente-lock"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_target(label: &str) -> (PathBuf, PathBuf) {
        let directory = std::env::temp_dir().join(format!(
            "mappamente-lock-{label}-{}-{}",
            std::process::id(),
            fastrand::u64(..)
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let target = directory.join("map.mappa");
        (directory, target)
    }

    #[test]
    fn lock_path_is_a_sibling() {
        let path = Path::new("/tmp/maps/ideas.mappa");
        assert_eq!(
            lock_path(path),
            Path::new("/tmp/maps/.ideas.mappa.mappamente-lock")
        );
    }

    #[test]
    fn is_contended_only_matches_the_fs2_contention_error() {
        assert!(is_contended(&fs2::lock_contended_error()));
        assert!(!is_contended(&io::Error::new(
            io::ErrorKind::NotFound,
            "missing"
        )));
    }

    #[test]
    fn try_exclusive_acquires_a_free_lock() {
        let (directory, target) = temp_target("exclusive-free");
        assert!(FileLock::try_exclusive(&target).unwrap().is_some());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn try_shared_acquires_a_free_lock() {
        let (directory, target) = temp_target("shared-free");
        assert!(FileLock::try_shared(&target).unwrap().is_some());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn try_shared_accepts_multiple_readers() {
        let (directory, target) = temp_target("shared-many");
        let first = FileLock::try_shared(&target).unwrap();
        let second = FileLock::try_shared(&target).unwrap();
        assert!(first.is_some() && second.is_some());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn try_exclusive_reports_contention_without_blocking() {
        let (directory, target) = temp_target("exclusive-busy");
        let holder = FileLock::exclusive(&target).unwrap();
        assert!(FileLock::try_exclusive(&target).unwrap().is_none());
        drop(holder);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn try_shared_reports_contention_without_blocking() {
        let (directory, target) = temp_target("shared-busy");
        let holder = FileLock::exclusive(&target).unwrap();
        assert!(FileLock::try_shared(&target).unwrap().is_none());
        drop(holder);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn lock_is_released_when_the_guard_is_dropped() {
        let (directory, target) = temp_target("released");
        {
            let holder = FileLock::exclusive(&target).unwrap();
            assert!(FileLock::try_exclusive(&target).unwrap().is_none());
            drop(holder);
        }
        assert!(FileLock::try_exclusive(&target).unwrap().is_some());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn open_failure_is_an_error_not_contention() {
        let (directory, target) = temp_target("io-error");
        // A directory at the lock path makes OpenOptions fail with an I/O
        // error that must not be reported as contention.
        std::fs::create_dir(lock_path(&target)).unwrap();
        assert!(FileLock::try_exclusive(&target).is_err());
        std::fs::remove_dir_all(directory).unwrap();
    }

    /// Helper run in a child process by `try_lock_observes_a_lock_from_another_process`.
    /// Ignored in normal runs so it never blocks the suite.
    #[test]
    #[ignore = "helper for the cross-process lock test"]
    fn lock_helper_holds_exclusive() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let Some(target) = std::env::var_os("MAPPAMENTE_LOCK_HELPER_TARGET") else {
            return;
        };
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        // Acquire the lock before announcing readiness: the parent may only
        // start checking after this point.
        let _holder = FileLock::exclusive(Path::new(&target)).unwrap();
        let line = format!("READY:{}\n", listener.local_addr().unwrap().port());
        std::io::stdout().write_all(line.as_bytes()).unwrap();
        std::io::stdout().flush().unwrap();
        let (mut stream, _) = listener.accept().unwrap();
        let mut byte = [0u8; 1];
        stream.read_exact(&mut byte).unwrap();
        // `_holder` is dropped as this helper returns.
    }

    struct ChildGuard {
        child: std::process::Child,
    }

    impl Drop for ChildGuard {
        fn drop(&mut self) {
            // Ensure a failed test never leaves the helper or its lock behind.
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    fn wait_for_child(
        child: &mut std::process::Child,
        timeout: std::time::Duration,
    ) -> std::process::ExitStatus {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            if let Some(status) = child.try_wait().unwrap() {
                return status;
            }
            if std::time::Instant::now() >= deadline {
                let _ = child.kill();
                let status = child.wait().unwrap();
                panic!("lock helper did not exit within {timeout:?}; killed with {status:?}");
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[test]
    fn try_lock_observes_a_lock_from_another_process() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::{SocketAddr, TcpStream};
        use std::process::{Command, Stdio};
        use std::sync::mpsc;
        use std::time::{Duration, Instant};

        let (directory, target) = temp_target("cross-process");
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--nocapture", "lock_helper_holds_exclusive"])
            .env("MAPPAMENTE_LOCK_HELPER_TARGET", &target)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let mut guard = ChildGuard { child };

        // Drain the child's stdout for its whole lifetime. This delivers READY
        // without blocking and prevents a BrokenPipe when libtest writes its
        // own final status after the helper returns.
        let (sender, receiver) = mpsc::channel();
        let reader = std::thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines() {
                match line {
                    Ok(line) => {
                        if sender.send(line).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });

        let deadline = Instant::now() + Duration::from_secs(10);
        let port = loop {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .unwrap_or_default();
            let line = receiver
                .recv_timeout(remaining)
                .expect("lock helper did not report READY");
            if let Some(value) = line.trim().strip_prefix("READY:") {
                break value.parse::<u16>().unwrap();
            }
        };

        // READY is written only after the child holds the exclusive lock.
        let address = SocketAddr::from(([127, 0, 0, 1], port));
        let mut stream = TcpStream::connect_timeout(&address, Duration::from_secs(5)).unwrap();
        assert!(FileLock::try_exclusive(&target).unwrap().is_none());
        assert!(FileLock::try_shared(&target).unwrap().is_none());

        stream.write_all(&[1]).unwrap();
        let status = wait_for_child(&mut guard.child, Duration::from_secs(10));
        assert!(status.success());
        let _ = reader.join();
        assert!(FileLock::try_exclusive(&target).unwrap().is_some());
        std::fs::remove_dir_all(directory).unwrap();
    }
}
