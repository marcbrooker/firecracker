// Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! A fake vhost-user-fs backend on a real Unix socket. It records every message, and can stall,
//! close, or send a malformed reply at a chosen exchange. Shared by the device's unit tests,
//! `tests/fs_fd_leak.rs`, and the `fs` fuzz target (`src/vmm/fuzz`). It uses only std, libc and
//! vmm-sys-util, so each of them can include it by path.
//!
//! Every wait of the backend is bounded by [`WAIT_LIMIT`], so a device that never connects, never
//! sends, or never closes fails its test instead of hanging it.

#![allow(
    dead_code,
    clippy::undocumented_unsafe_blocks,
    clippy::cast_possible_truncation
)]

use std::io::{ErrorKind, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use vmm_sys_util::sock_ctrl_msg::ScmSocket;
use vmm_sys_util::tempdir::TempDir;

/// The longest the backend waits for the device to connect, to send its next message, or to read
/// a reply. Longer than any wait of a passing test, including the 5 s configuration bound.
pub const WAIT_LIMIT: Duration = Duration::from_secs(10);

/// vhost-user request codes.
pub const GET_FEATURES: u32 = 1;
pub const SET_FEATURES: u32 = 2;
pub const SET_OWNER: u32 = 3;
pub const SET_MEM_TABLE: u32 = 5;
pub const SET_VRING_NUM: u32 = 8;
pub const SET_VRING_ADDR: u32 = 9;
pub const SET_VRING_BASE: u32 = 10;
pub const SET_VRING_KICK: u32 = 12;
pub const SET_VRING_CALL: u32 = 13;
pub const GET_PROTOCOL_FEATURES: u32 = 15;
pub const SET_PROTOCOL_FEATURES: u32 = 16;
pub const SET_VRING_ENABLE: u32 = 18;
pub const GET_CONFIG: u32 = 24;

/// `VIRTIO_F_VERSION_1`.
pub const VERSION_1: u64 = 1 << 32;
/// `VIRTIO_FS_F_NOTIFICATION`.
pub const FS_NOTIFICATION: u64 = 1 << 0;
/// `VHOST_USER_F_PROTOCOL_FEATURES`.
pub const PROTOCOL_FEATURES: u64 = 1 << 30;
/// `VHOST_USER_PROTOCOL_F_MQ`, `_REPLY_ACK`, `_CONFIG`.
pub const PROTOCOL_MQ: u64 = 1 << 0;
pub const PROTOCOL_REPLY_ACK: u64 = 1 << 3;
pub const PROTOCOL_CONFIG: u64 = 1 << 9;

const HEADER_SIZE: usize = 12;
const VERSION: u32 = 0x1;
const REPLY: u32 = 0x4;
const NEED_REPLY: u32 = 0x8;
const MAX_FDS: usize = 32;

/// What the backend does wrong at one exchange.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    /// Stop replying, but keep the socket open and keep reading.
    Stall,
    /// Close the socket.
    Close,
    /// Answer with a reply of the expected length, for another request.
    Malformed,
    /// Answer with a reply header promising a body, and no body.
    Short,
    /// Answer, then read nothing more, keeping the socket open until the device closes it.
    StopReading,
}

/// What the backend offers, and where it fails.
#[derive(Debug, Clone)]
pub struct Behaviour {
    /// Virtio features answered to `GET_FEATURES`.
    pub features: u64,
    /// Protocol features answered to `GET_PROTOCOL_FEATURES`.
    pub protocol_features: u64,
    /// The config answered to `GET_CONFIG`, whatever size was asked for.
    pub config: Vec<u8>,
    /// The exchange, counted from 0, at which the backend fails, and how.
    pub fault: Option<(usize, Fault)>,
}

/// A valid config: `tag`, NUL padded to 36 bytes, then `queues` request queues.
pub fn config(tag: &[u8], queues: u32) -> Vec<u8> {
    let mut config = vec![0u8; 40];
    config[..tag.len()].copy_from_slice(tag);
    config[36..].copy_from_slice(&queues.to_le_bytes());
    config
}

impl Default for Behaviour {
    /// A backend virtiofsd could be: more features than the device takes, one request queue.
    fn default() -> Self {
        Self {
            features: VERSION_1 | FS_NOTIFICATION | PROTOCOL_FEATURES | (1 << 29) | (1 << 33),
            protocol_features: PROTOCOL_MQ | PROTOCOL_REPLY_ACK | PROTOCOL_CONFIG | (1 << 5),
            config: config(b"share", 1),
            fault: None,
        }
    }
}

/// One message the backend received.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub request: u32,
    pub flags: u32,
    pub body: Vec<u8>,
    /// How many file descriptors came with it.
    pub fds: usize,
}

impl Message {
    /// The body's `u64` at `offset`.
    pub fn u64_at(&self, offset: usize) -> u64 {
        u64::from_le_bytes(self.body[offset..offset + 8].try_into().unwrap())
    }

    /// The body's `u32` at `offset`.
    pub fn u32_at(&self, offset: usize) -> u32 {
        u32::from_le_bytes(self.body[offset..offset + 4].try_into().unwrap())
    }
}

/// How the backend's connection ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    /// The device closed its end, or the socket failed.
    DeviceClosed,
    /// The backend closed it, as its fault said.
    BackendClosed,
    /// The device sent nothing, and did not close, for [`WAIT_LIMIT`].
    DeviceIdle,
    /// The device did not connect within [`WAIT_LIMIT`].
    NoConnection,
}

/// A backend serving one connection on a socket in a fresh directory.
pub struct FakeBackend {
    /// The socket to configure the device with.
    pub path: String,
    _dir: TempDir,
    log: Arc<Mutex<Vec<Message>>>,
    thread: Option<JoinHandle<End>>,
}

impl FakeBackend {
    /// Listen, and serve the first connection as `behaviour` says, until it closes.
    pub fn start(behaviour: Behaviour) -> Self {
        let dir = TempDir::new().unwrap();
        let path: PathBuf = dir.as_path().join("fs.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let log = Arc::new(Mutex::new(Vec::new()));
        let thread_log = Arc::clone(&log);
        let thread = std::thread::spawn(move || {
            let Some(stream) = accept(&listener) else {
                return End::NoConnection;
            };
            drop(listener);
            serve(stream, &behaviour, &thread_log)
        });
        Self {
            path: path.to_str().unwrap().to_string(),
            _dir: dir,
            log,
            thread: Some(thread),
        }
    }

    /// The messages received so far.
    pub fn messages(&self) -> Vec<Message> {
        self.log.lock().unwrap().clone()
    }

    /// The request codes received so far.
    pub fn requests(&self) -> Vec<u32> {
        self.messages().iter().map(|m| m.request).collect()
    }

    /// Wait until the device closes its end (or the backend closed it), then return the log.
    ///
    /// Panics if the device did not connect, or left the socket open and idle for
    /// [`WAIT_LIMIT`]; this returns within that bound of the device's last message.
    pub fn wait_closed(mut self) -> Vec<Message> {
        let end = self.thread.take().unwrap().join().unwrap();
        assert!(
            matches!(end, End::DeviceClosed | End::BackendClosed),
            "the fake backend ended with {end:?}: {:?}",
            self.requests()
        );
        self.messages()
    }
}

/// Accept one connection, waiting at most [`WAIT_LIMIT`].
fn accept(listener: &UnixListener) -> Option<UnixStream> {
    let mut poll = libc::pollfd {
        fd: listener.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // `poll` points at one pollfd, which lives for the call.
    let ready = unsafe { libc::poll(&mut poll, 1, WAIT_LIMIT.as_millis() as libc::c_int) };
    if ready != 1 {
        return None;
    }
    let (stream, _) = listener.accept().ok()?;
    stream.set_read_timeout(Some(WAIT_LIMIT)).ok()?;
    stream.set_write_timeout(Some(WAIT_LIMIT)).ok()?;
    Some(stream)
}

/// A backend whose listen queue is full: it holds one queued connection and accepts nothing, so
/// the next `connect` waits. After [`WAIT_LIMIT`] it drains the queue, so that a device whose
/// connect is unbounded fails its test instead of hanging it.
pub struct FullBackend {
    /// The socket to configure the device with.
    pub path: String,
    _dir: TempDir,
    stop: Option<mpsc::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl FullBackend {
    /// Listen with a backlog of 0, and queue the one connection it holds.
    pub fn start() -> Self {
        let dir = TempDir::new().unwrap();
        let path = dir.as_path().join("fs.sock");
        let listener = UnixListener::bind(&path).unwrap();
        // listen() on the listener's own socket again sets its backlog.
        assert_eq!(unsafe { libc::listen(listener.as_raw_fd(), 0) }, 0);
        let path = path.to_str().unwrap().to_string();
        let queued = UnixStream::connect(&path).unwrap();
        let (stop, stopped) = mpsc::channel::<()>();
        let thread = std::thread::spawn(move || {
            if stopped.recv_timeout(WAIT_LIMIT) == Err(RecvTimeoutError::Timeout) {
                drop(queued);
                listener.set_nonblocking(true).unwrap();
                for _ in 0..100 {
                    // Accept and close whatever connected.
                    if listener.accept().is_err() {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                }
            }
        });
        Self {
            path,
            _dir: dir,
            stop: Some(stop),
            thread: Some(thread),
        }
    }
}

impl Drop for FullBackend {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(thread) = self.thread.take() {
            thread.join().unwrap();
        }
    }
}

fn serve(stream: UnixStream, behaviour: &Behaviour, log: &Mutex<Vec<Message>>) -> End {
    let mut stream = stream;
    let mut exchange = 0;
    loop {
        let message = match recv(&mut stream) {
            Ok(Some(message)) => message,
            Ok(None) => return End::DeviceClosed,
            Err(end) => return end,
        };
        log.lock().unwrap().push(message.clone());
        match behaviour.fault {
            Some((at, Fault::Close)) if at == exchange => return End::BackendClosed,
            Some((at, Fault::Stall)) if at == exchange => {
                // Read, never answer, until the device hangs up.
                loop {
                    match recv(&mut stream) {
                        Ok(Some(_)) => {}
                        Ok(None) => return End::DeviceClosed,
                        Err(end) => return end,
                    }
                }
            }
            Some((at, Fault::StopReading)) if at == exchange => {
                if let Some(reply) = reply(behaviour, &message)
                    && stream.write_all(&reply).is_err()
                {
                    return End::DeviceClosed;
                }
                return wait_hang_up(&stream);
            }
            Some((at, Fault::Malformed)) if at == exchange => {
                // A reply for a request that was not sent, as long as the right one.
                let len = reply(behaviour, &message).map_or(HEADER_SIZE + 8, |r| r.len());
                let mut wrong = vec![0u8; len];
                wrong[..HEADER_SIZE].copy_from_slice(&header(
                    message.request.wrapping_add(100),
                    VERSION | REPLY,
                    (len - HEADER_SIZE) as u32,
                ));
                if stream.write_all(&wrong).is_err() {
                    return End::DeviceClosed;
                }
            }
            Some((at, Fault::Short)) if at == exchange => {
                let header = header(message.request, VERSION | REPLY, 8);
                if stream.write_all(&header).is_err() {
                    return End::DeviceClosed;
                }
            }
            _ => {
                if let Some(reply) = reply(behaviour, &message)
                    && stream.write_all(&reply).is_err()
                {
                    return End::DeviceClosed;
                }
            }
        }
        exchange += 1;
    }
}

/// Wait, without reading, for the device to close its end.
fn wait_hang_up(stream: &UnixStream) -> End {
    let mut poll = libc::pollfd {
        fd: stream.as_raw_fd(),
        events: libc::POLLRDHUP,
        revents: 0,
    };
    // `poll` points at one pollfd, which lives for the call.
    let ready = unsafe { libc::poll(&mut poll, 1, WAIT_LIMIT.as_millis() as libc::c_int) };
    if ready == 1 {
        End::DeviceClosed
    } else {
        End::DeviceIdle
    }
}

fn header(request: u32, flags: u32, size: u32) -> [u8; HEADER_SIZE] {
    let mut header = [0u8; HEADER_SIZE];
    header[0..4].copy_from_slice(&request.to_le_bytes());
    header[4..8].copy_from_slice(&flags.to_le_bytes());
    header[8..12].copy_from_slice(&size.to_le_bytes());
    header
}

/// Whether a socket error is the read timeout passing.
fn timed_out(err: &std::io::Error) -> bool {
    matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut)
}

/// The end a failed read means.
fn read_end(err: &std::io::Error) -> End {
    if timed_out(err) {
        End::DeviceIdle
    } else {
        End::DeviceClosed
    }
}

/// Receive one message, closing the file descriptors that came with it. `None` when the device
/// closed its end.
fn recv(stream: &mut UnixStream) -> Result<Option<Message>, End> {
    let mut header = [0u8; HEADER_SIZE];
    let mut fds = [-1 as RawFd; MAX_FDS];
    let mut iovecs = [libc::iovec {
        iov_base: header.as_mut_ptr().cast(),
        iov_len: HEADER_SIZE,
    }];
    // `iovecs` points into `header`, which lives for the call.
    let (read, nfds) = match unsafe { stream.recv_with_fds(&mut iovecs, &mut fds) } {
        Ok(received) => received,
        Err(err) if err.errno() == libc::EAGAIN => return Err(End::DeviceIdle),
        Err(_) => return Err(End::DeviceClosed),
    };
    for &fd in &fds[..nfds] {
        // The descriptors are ours, received just now.
        drop(unsafe { OwnedFd::from_raw_fd(fd) });
    }
    if read == 0 {
        return Ok(None);
    }
    if read < HEADER_SIZE {
        stream
            .read_exact(&mut header[read..])
            .map_err(|err| read_end(&err))?;
    }
    let request = u32::from_le_bytes(header[0..4].try_into().unwrap());
    let flags = u32::from_le_bytes(header[4..8].try_into().unwrap());
    let size = u32::from_le_bytes(header[8..12].try_into().unwrap()) as usize;
    let mut body = vec![0u8; size];
    stream.read_exact(&mut body).map_err(|err| read_end(&err))?;
    Ok(Some(Message {
        request,
        flags,
        body,
        fds: nfds,
    }))
}

fn reply(behaviour: &Behaviour, message: &Message) -> Option<Vec<u8>> {
    let body = match message.request {
        GET_FEATURES => behaviour.features.to_le_bytes().to_vec(),
        GET_PROTOCOL_FEATURES => behaviour.protocol_features.to_le_bytes().to_vec(),
        GET_CONFIG => {
            // offset, size, flags, then the payload.
            let mut body = message.body[..12].to_vec();
            body[4..8].copy_from_slice(&(behaviour.config.len() as u32).to_le_bytes());
            body.extend_from_slice(&behaviour.config);
            body
        }
        _ if message.flags & NEED_REPLY != 0 => 0u64.to_le_bytes().to_vec(),
        _ => return None,
    };
    let mut reply = header(message.request, VERSION | REPLY, body.len() as u32).to_vec();
    reply.extend_from_slice(&body);
    Some(reply)
}
