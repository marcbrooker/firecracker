// Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! Connecting to a Unix stream socket within a time bound, and sizing its send buffer.

use std::io::{Error, ErrorKind};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

/// Connects to the Unix socket at `path`, waiting at most `timeout` while its listen queue is
/// full; past that, fails with [`ErrorKind::WouldBlock`].
///
/// A blocking `connect` to a listener whose queue is full waits until the listener accepts. The
/// socket's send timeout bounds that wait (`unix_stream_connect` sleeps for `SO_SNDTIMEO`), so it
/// is set for the call and cleared before the stream is returned.
pub fn connect_with_timeout(path: &str, timeout: Duration) -> Result<UnixStream, Error> {
    let deadline = Instant::now() + timeout;
    let mut addr = libc::sockaddr_un {
        // AF_UNIX is 1: the cast cannot truncate.
        #[allow(clippy::cast_possible_truncation)]
        sun_family: libc::AF_UNIX as libc::sa_family_t,
        sun_path: [0; 108],
    };
    let bytes = path.as_bytes();
    // The path must leave room for the NUL that ends it.
    if bytes.is_empty() || bytes.len() >= addr.sun_path.len() || bytes.contains(&0) {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "a Unix socket path is 1 to 107 bytes, without NUL",
        ));
    }
    for (dst, &src) in addr.sun_path.iter_mut().zip(bytes) {
        *dst = libc::c_char::from_ne_bytes([src]);
    }

    // SAFETY: socket() takes no pointers; the result is checked.
    let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    if fd < 0 {
        return Err(Error::last_os_error());
    }
    // SAFETY: `fd` is a socket just opened, which nothing else owns.
    let stream = UnixStream::from(unsafe { OwnedFd::from_raw_fd(fd) });
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(Error::from(ErrorKind::WouldBlock));
        }
        stream.set_write_timeout(Some(left))?;
        // SAFETY: `addr` is a valid sockaddr_un, of the size passed, alive for the call.
        let ret = unsafe {
            libc::connect(
                stream.as_raw_fd(),
                (&raw const addr).cast(),
                // 110 bytes: the cast cannot truncate.
                #[allow(clippy::cast_possible_truncation)]
                {
                    std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t
                },
            )
        };
        if ret == 0 {
            break;
        }
        let err = Error::last_os_error();
        // An interrupted connect leaves the socket unconnected, so it can be retried.
        if err.kind() != ErrorKind::Interrupted {
            return Err(err);
        }
    }
    stream.set_write_timeout(None)?;
    Ok(stream)
}

/// The size of `stream`'s send buffer as the kernel reports it: how much its unread messages,
/// counted with the kernel's own overhead, may occupy before a send blocks.
pub fn send_buffer_size(stream: &UnixStream) -> Result<usize, Error> {
    let mut size: libc::c_int = 0;
    // 4 bytes: the cast cannot truncate.
    #[allow(clippy::cast_possible_truncation)]
    let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: `size` and `len` are valid for writes for the call, and `len` is the size of `size`.
    let ret = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_SNDBUF,
            (&raw mut size).cast(),
            &mut len,
        )
    };
    if ret != 0 {
        return Err(Error::last_os_error());
    }
    usize::try_from(size).map_err(|_| Error::from(ErrorKind::InvalidData))
}

/// Asks for a send buffer of `bytes` on `stream`, and returns the size the kernel then reports.
/// Linux doubles the request, after capping it at `net.core.wmem_max`.
pub fn set_send_buffer_size(stream: &UnixStream, bytes: usize) -> Result<usize, Error> {
    let size = libc::c_int::try_from(bytes).map_err(|_| Error::from(ErrorKind::InvalidInput))?;
    // SAFETY: `size` is a c_int, of the size passed, alive for the call.
    let ret = unsafe {
        libc::setsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_SNDBUF,
            (&raw const size).cast(),
            // 4 bytes: the cast cannot truncate.
            #[allow(clippy::cast_possible_truncation)]
            {
                std::mem::size_of::<libc::c_int>() as libc::socklen_t
            },
        )
    };
    if ret != 0 {
        return Err(Error::last_os_error());
    }
    send_buffer_size(stream)
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixListener;

    use vmm_sys_util::tempdir::TempDir;

    use super::*;

    /// A listener whose queue is full: it never accepts, and holds one queued connection.
    fn full_listener(dir: &TempDir) -> (String, UnixListener, UnixStream) {
        let path = dir.as_path().join("full.sock");
        let listener = UnixListener::bind(&path).unwrap();
        // SAFETY: listen() on the listener's own socket, to set its backlog to 0.
        assert_eq!(unsafe { libc::listen(listener.as_raw_fd(), 0) }, 0);
        let path = path.to_str().unwrap().to_string();
        // A backlog of 0 queues one connection; the next one waits.
        let queued = UnixStream::connect(&path).unwrap();
        (path, listener, queued)
    }

    #[test]
    fn test_connect_with_timeout() {
        let dir = TempDir::new().unwrap();
        let path = dir.as_path().join("ok.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let stream = connect_with_timeout(path.to_str().unwrap(), Duration::from_secs(1)).unwrap();
        // The send timeout used for the connect is cleared.
        assert_eq!(stream.write_timeout().unwrap(), None);
        let (accepted, _) = listener.accept().unwrap();
        drop(stream);
        let mut buf = [0u8; 1];
        assert_eq!(std::io::Read::read(&mut &accepted, &mut buf).unwrap(), 0);
    }

    #[test]
    fn test_connect_to_a_full_queue_is_bounded() {
        let dir = TempDir::new().unwrap();
        let (path, _listener, _queued) = full_listener(&dir);
        let timeout = Duration::from_millis(200);
        let start = Instant::now();
        let err = connect_with_timeout(&path, timeout).unwrap_err();
        let elapsed = start.elapsed();
        assert_eq!(err.kind(), ErrorKind::WouldBlock, "{err}");
        assert!(elapsed >= timeout, "{elapsed:?}");
        assert!(elapsed < timeout + Duration::from_secs(1), "{elapsed:?}");
    }

    #[test]
    fn test_send_buffer_size() {
        let (a, _b) = UnixStream::pair().unwrap();
        // Linux doubles the request, and has a floor.
        let floor = set_send_buffer_size(&a, 1).unwrap();
        assert!(floor > 1 && floor < 64 * 1024, "{floor}");
        assert_eq!(send_buffer_size(&a).unwrap(), floor);
        assert_eq!(set_send_buffer_size(&a, 64 * 1024).unwrap(), 128 * 1024);
        assert_eq!(
            set_send_buffer_size(&a, usize::MAX).unwrap_err().kind(),
            ErrorKind::InvalidInput
        );
    }

    #[test]
    fn test_connect_refusals() {
        let long = "x".repeat(108);
        for path in ["", "a\0b", long.as_str()] {
            let err = connect_with_timeout(path, Duration::from_secs(1)).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::InvalidInput, "{path:?}: {err}");
        }
        // The longest path that fits is tried, and is not there.
        let err = connect_with_timeout(&long[..107], Duration::from_secs(1)).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::NotFound, "{err}");
        let err = connect_with_timeout("/nonexistent/fs.sock", Duration::from_secs(1)).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::NotFound, "{err}");
    }
}
