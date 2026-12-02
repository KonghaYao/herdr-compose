use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::time::sleep;

use crate::tunnel::state_dir;

/// Orders CLI changes sharing the same controller. The Core's versioned
/// document also detects clients using another state directory.
pub struct MutationLock {
    file: File,
}

impl Drop for MutationLock {
    fn drop(&mut self) {
        // Closing the descriptor releases the flock; unlock explicitly so the
        // ordering is obvious.
        unsafe {
            libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

pub async fn lock_mutations() -> Result<MutationLock> {
    let dir = state_dir()?;
    lock_mutations_in(&dir).await
}

pub(crate) async fn lock_mutations_in(dir: &Path) -> Result<MutationLock> {
    let path = dir.join("projects.lock");
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(&path)
        .with_context(|| format!("open {}", path.display()))?;
    loop {
        let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if result == 0 {
            return Ok(MutationLock { file });
        }
        let error = io::Error::last_os_error();
        let blocking = matches!(
            error.raw_os_error(),
            Some(code) if code == libc::EWOULDBLOCK || code == libc::EAGAIN
        );
        if !blocking {
            return Err(error).context("lock projects.lock");
        }
        sleep(Duration::from_millis(80)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[tokio::test]
    async fn lock_is_exclusive() {
        let dir = TempDir::new().unwrap();
        let first = lock_mutations_in(dir.path()).await.unwrap();
        let second =
            tokio::time::timeout(Duration::from_millis(200), lock_mutations_in(dir.path())).await;
        assert!(second.is_err(), "second lock was not blocked");
        drop(first);
        let third =
            tokio::time::timeout(Duration::from_secs(2), lock_mutations_in(dir.path())).await;
        assert!(third.is_ok(), "lock was not released");
    }
}
