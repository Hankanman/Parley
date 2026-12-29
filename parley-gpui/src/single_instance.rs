//! One running Parley per data directory. A second copy would treat the
//! first one's live recording as left over from a crash, and both would
//! write to the same database. Launching again shows the running window.

use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;

use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

const LOCK_FILE: &str = "parley.lock";
const SOCKET_FILE: &str = "parley.sock";

pub enum Claim {
    /// This is the only copy. Yields once per later launch attempt.
    First(Instance),
    /// Another copy is running, and has been asked to show its window.
    AlreadyRunning,
}

pub struct Instance {
    /// The kernel drops the lock when this closes, even after a crash.
    _lock: Option<File>,
    /// Private on purpose: a closure that used this field directly would
    /// capture only it, and the lock would be dropped with the rest.
    show_requests: UnboundedReceiver<()>,
}

impl Instance {
    /// Wait for another launch attempt. The lock is held for as long as
    /// `self` lives, so keep it for the life of the app.
    pub async fn next_show_request(&mut self) -> Option<()> {
        self.show_requests.recv().await
    }
}

pub fn claim(data_dir: &Path) -> Claim {
    let lock = match lock(data_dir) {
        Ok(Some(file)) => Some(file),
        Ok(None) => {
            if let Err(e) = UnixStream::connect(data_dir.join(SOCKET_FILE)) {
                log::warn!("Couldn't ask the running Parley to show its window: {e}");
            }
            return Claim::AlreadyRunning;
        }
        // Some filesystems can't lock. Better to start than to refuse.
        Err(e) => {
            log::warn!("Couldn't check for another running Parley: {e}");
            None
        }
    };

    let (tx, show_requests) = unbounded_channel();
    if lock.is_some() {
        let socket = data_dir.join(SOCKET_FILE);
        let _ = std::fs::remove_file(&socket);
        match UnixListener::bind(&socket) {
            Ok(listener) => {
                std::thread::spawn(move || {
                    for connection in listener.incoming() {
                        if connection.is_ok() && tx.send(()).is_err() {
                            break;
                        }
                    }
                });
            }
            Err(e) => log::warn!("Launching Parley again won't show this window: {e}"),
        }
    }
    Claim::First(Instance { _lock: lock, show_requests })
}

/// `None` when another process holds the lock.
fn lock(data_dir: &Path) -> std::io::Result<Option<File>> {
    std::fs::create_dir_all(data_dir)?;
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(data_dir.join(LOCK_FILE))?;
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return Ok(Some(file));
    }
    let error = std::io::Error::last_os_error();
    if error.kind() == std::io::ErrorKind::WouldBlock { Ok(None) } else { Err(error) }
}

#[cfg(test)]
mod tests {
    use super::{Claim, claim};

    #[test]
    fn second_claim_is_refused_and_signals_the_first() {
        let dir = std::env::temp_dir().join(format!("parley-instance-{}", std::process::id()));
        let Claim::First(mut first) = claim(&dir) else {
            panic!("nothing else is running");
        };
        assert!(matches!(claim(&dir), Claim::AlreadyRunning));
        assert_eq!(first.show_requests.blocking_recv(), Some(()));
        drop(first);
        assert!(matches!(claim(&dir), Claim::First(_)));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
