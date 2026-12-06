//! RAII wrapper around a Linux file descriptor.

use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd as StdOwnedFd, RawFd};

/// Owned Linux file descriptor that closes on drop.
#[derive(Debug)]
pub struct OwnedFd {
    inner: StdOwnedFd,
}

impl OwnedFd {
    /// Takes ownership of an already-open raw fd.
    ///
    /// # Safety
    ///
    /// `fd` must be open and not owned elsewhere. After this call, only `OwnedFd`
    /// may close or otherwise operate on the descriptor.
    #[must_use]
    pub unsafe fn from_raw_fd(fd: RawFd) -> Self {
        // SAFETY: caller guarantees unique ownership of an open fd.
        Self {
            inner: unsafe { StdOwnedFd::from_raw_fd(fd) },
        }
    }

    #[must_use]
    pub fn as_raw_fd(&self) -> RawFd {
        self.inner.as_raw_fd()
    }

    /// Releases ownership without closing.
    #[must_use]
    pub fn into_raw_fd(self) -> RawFd {
        self.inner.into_raw_fd()
    }
}

impl AsRawFd for OwnedFd {
    fn as_raw_fd(&self) -> RawFd {
        self.inner.as_raw_fd()
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn owned_fd_closes_on_drop() {
        let mut fds = [-1, -1];
        // SAFETY: `fds` is a valid two-slot buffer for pipe2.
        let rc = unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) };
        assert_eq!(rc, 0, "pipe2 failed");

        let read_raw = fds[0];
        let write_raw = fds[1];

        // SAFETY: unique ownership of the read end after pipe2.
        let owned = unsafe { OwnedFd::from_raw_fd(read_raw) };
        assert!(owned.as_raw_fd() >= 0);
        drop(owned);
        // SAFETY: read end must be closed by `OwnedFd` drop.
        let getfd_rc = unsafe { libc::fcntl(read_raw, libc::F_GETFD) };
        assert_eq!(
            getfd_rc, -1,
            "read fd should be closed after drop (still open?)"
        );
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::EBADF)
        );

        // SAFETY: unique ownership of the write end.
        let write = unsafe { OwnedFd::from_raw_fd(write_raw) };
        drop(write);
        // SAFETY: write end must be closed by `OwnedFd` drop.
        let getfd_write = unsafe { libc::fcntl(write_raw, libc::F_GETFD) };
        assert_eq!(getfd_write, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::EBADF)
        );
    }
}
