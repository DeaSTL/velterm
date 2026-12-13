//! Non-blocking dual-socket Unix IPC client for `veltermd`.
//!
//! - `watch_fd`: streams `Status` snapshots and `FocusSession` pushes straight into `epoll`.
//! - `rpc_fd`: sends newline-delimited JSON `Request`s and reads `Response`s without Tokio.

use velterm_core::model::sibling_binary;
use velterm_core::protocol::{Request, Response, socket_path};
use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const MAX_READ_BUF_BYTES: usize = 16 * 1024 * 1024;
const SHRINK_THRESHOLD_BYTES: usize = 65_536;
const SHRINK_TARGET_BYTES: usize = 16_384;
const SPAWN_WAIT_TOTAL: Duration = Duration::from_millis(700);
const SPAWN_POLL_STEP: Duration = Duration::from_millis(20);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_millis(250);

pub struct DaemonClient {
    watch: Option<UnixStream>,
    watch_buf: Vec<u8>,
    rpc: Option<UnixStream>,
    rpc_read_buf: Vec<u8>,
    rpc_write_queue: VecDeque<Vec<u8>>,
    rpc_write_off: usize,
    conn_gen: u64,
}

impl DaemonClient {
    pub fn connect_or_spawn() -> Self {
        let mut client = Self {
            watch: None,
            watch_buf: Vec::with_capacity(4096),
            rpc: None,
            rpc_read_buf: Vec::with_capacity(16384),
            rpc_write_queue: VecDeque::new(),
            rpc_write_off: 0,
            conn_gen: 0,
        };
        if client.try_connect_both() {
            return client;
        }
        spawn_daemon();
        let deadline = Instant::now() + SPAWN_WAIT_TOTAL;
        while Instant::now() < deadline {
            if client.try_connect_both() {
                return client;
            }
            std::thread::sleep(SPAWN_POLL_STEP);
        }
        client
    }

    pub fn try_reconnect(&mut self) -> bool {
        self.disconnect();
        self.try_connect_both()
    }

    pub fn reconnect_or_spawn(&mut self) -> bool {
        self.disconnect();
        if self.try_connect_both() {
            return true;
        }
        spawn_daemon();
        let deadline = Instant::now() + SPAWN_WAIT_TOTAL;
        while Instant::now() < deadline {
            if self.try_connect_both() {
                return true;
            }
            std::thread::sleep(SPAWN_POLL_STEP);
        }
        false
    }

    pub fn is_connected(&self) -> bool {
        self.watch.is_some() && self.rpc.is_some()
    }

    pub fn watch_fd(&self) -> Option<RawFd> {
        self.watch.as_ref().map(AsRawFd::as_raw_fd)
    }

    pub fn rpc_fd(&self) -> Option<RawFd> {
        self.rpc.as_ref().map(AsRawFd::as_raw_fd)
    }

    pub fn conn_gen(&self) -> u64 {
        self.conn_gen
    }

    pub fn rpc_wants_write(&self) -> bool {
        !self.rpc_write_queue.is_empty()
    }

    fn disconnect(&mut self) {
        self.watch = None;
        self.watch_buf.clear();
        self.watch_buf.shrink_to(SHRINK_TARGET_BYTES);
        self.rpc = None;
        self.rpc_read_buf.clear();
        self.rpc_read_buf.shrink_to(SHRINK_TARGET_BYTES);
        self.rpc_write_queue.clear();
        self.rpc_write_off = 0;
    }

    fn try_connect_both(&mut self) -> bool {
        let path = socket_path();
        let Ok(mut watch) = UnixStream::connect(&path) else {
            return false;
        };
        let Ok(rpc) = UnixStream::connect(&path) else {
            return false;
        };
        if watch.set_read_timeout(Some(HANDSHAKE_TIMEOUT)).is_err()
            || watch.set_write_timeout(Some(HANDSHAKE_TIMEOUT)).is_err()
            || rpc.set_read_timeout(Some(HANDSHAKE_TIMEOUT)).is_err()
            || rpc.set_write_timeout(Some(HANDSHAKE_TIMEOUT)).is_err()
        {
            return false;
        }
        if watch.write_all(b"{\"cmd\":\"watch\"}\n").is_err() {
            return false;
        }
        if watch.set_nonblocking(true).is_err() || rpc.set_nonblocking(true).is_err() {
            return false;
        }
        let _ = watch.set_read_timeout(None);
        let _ = watch.set_write_timeout(None);
        let _ = rpc.set_read_timeout(None);
        let _ = rpc.set_write_timeout(None);
        self.watch = Some(watch);
        self.rpc = Some(rpc);
        self.watch_buf.clear();
        self.rpc_read_buf.clear();
        self.rpc_write_queue.clear();
        self.rpc_write_off = 0;
        self.conn_gen = self.conn_gen.wrapping_add(1);
        true
    }

    pub fn send(&mut self, req: &Request) -> bool {
        if self.rpc.is_none() {
            return false;
        }
        let Ok(mut bytes) = serde_json::to_vec(req) else {
            return false;
        };
        bytes.push(b'\n');
        self.rpc_write_queue.push_back(bytes);
        self.flush_writes();
        self.rpc.is_some()
    }

    /// Synchronously drains queued RPC writes (up to `timeout`) so critical shutdown requests
    /// like `Request::Quit` (`:qa`) reach `veltermd` before the UI process exits.
    pub fn flush_blocking(&mut self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while !self.rpc_write_queue.is_empty() {
            self.flush_writes();
            if self.rpc_write_queue.is_empty() || self.rpc.is_none() {
                break;
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                break;
            }
            let Some(fd) = self.rpc_fd() else {
                break;
            };
            let mut pfd = libc::pollfd {
                fd,
                events: libc::POLLOUT,
                revents: 0,
            };
            let ms = rem.as_millis().clamp(1, i32::MAX as u128) as i32;
            let rc = unsafe { libc::poll(&mut pfd, 1, ms) };
            if rc <= 0 || (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
                break;
            }
        }
    }

    fn flush_writes(&mut self) {
        let Some(stream) = self.rpc.as_mut() else {
            return;
        };
        while let Some(front) = self.rpc_write_queue.front() {
            let slice = &front[self.rpc_write_off..];
            match stream.write(slice) {
                Ok(0) => {
                    self.disconnect();
                    return;
                }
                Ok(n) => {
                    self.rpc_write_off += n;
                    if self.rpc_write_off >= front.len() {
                        self.rpc_write_queue.pop_front();
                        self.rpc_write_off = 0;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    self.disconnect();
                    return;
                }
            }
        }
    }

    pub fn poll_watch(&mut self) -> Vec<Response> {
        let Some(stream) = self.watch.as_mut() else {
            return Vec::new();
        };
        match read_available(stream, &mut self.watch_buf) {
            Ok(closed) => {
                let resps = drain_lines(&mut self.watch_buf);
                if closed {
                    self.disconnect();
                }
                resps
            }
            Err(_) => {
                self.disconnect();
                Vec::new()
            }
        }
    }

    pub fn flush_and_poll_rpc(&mut self) -> Vec<Response> {
        self.flush_writes();
        let Some(stream) = self.rpc.as_mut() else {
            return Vec::new();
        };
        match read_available(stream, &mut self.rpc_read_buf) {
            Ok(closed) => {
                let resps = drain_lines(&mut self.rpc_read_buf);
                if closed {
                    self.disconnect();
                }
                resps
            }
            Err(_) => {
                self.disconnect();
                Vec::new()
            }
        }
    }
}

fn read_available(stream: &mut UnixStream, buf: &mut Vec<u8>) -> io::Result<bool> {
    let mut tmp = [0u8; 16384];
    loop {
        match stream.read(&mut tmp) {
            Ok(0) => return Ok(true),
            Ok(n) => {
                if buf.len() + n > MAX_READ_BUF_BYTES {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "IPC buffer overflow",
                    ));
                }
                buf.extend_from_slice(&tmp[..n]);
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(false),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
}

fn drain_lines(buf: &mut Vec<u8>) -> Vec<Response> {
    let mut out = Vec::new();
    let mut start = 0usize;
    while let Some(rel) = buf[start..].iter().position(|&b| b == b'\n') {
        let end = start + rel;
        let line = &buf[start..end];
        if !line.is_empty() {
            match serde_json::from_slice::<Response>(line) {
                Ok(resp) => out.push(resp),
                Err(e) => {
                    let preview = String::from_utf8_lossy(&line[..line.len().min(120)]);
                    eprintln!("veltermui: malformed IPC JSON ({e}): {preview}");
                }
            }
        }
        start = end + 1;
    }
    if start > 0 {
        buf.drain(..start);
        if buf.is_empty() && buf.capacity() > SHRINK_THRESHOLD_BYTES {
            buf.shrink_to(SHRINK_TARGET_BYTES);
        }
    }
    out
}

fn spawn_daemon() {
    let bin = sibling_binary("veltermd");
    let mut cmd = Command::new(bin);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    if let Ok(mut child) = cmd.spawn() {
        let _ = std::thread::Builder::new()
            .name("veltermd-reaper".into())
            .spawn(move || {
                let _ = child.wait();
            });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drain_lines_buffers_partial_json_across_chunks() {
        let full = serde_json::to_vec(&Response::ok("hello")).unwrap();
        let split = full.len() / 2;
        let mut buf = Vec::new();
        buf.extend_from_slice(&full[..split]);

        // Partial line without newline must remain buffered.
        assert!(drain_lines(&mut buf).is_empty());
        assert_eq!(buf.len(), split);

        // Completing the line yields the parsed Response and empties the buffer.
        buf.extend_from_slice(&full[split..]);
        buf.push(b'\n');
        let resps = drain_lines(&mut buf);
        assert_eq!(resps.len(), 1);
        assert!(matches!(&resps[0], Response::Ok { message } if message == "hello"));
        assert!(buf.is_empty());
    }

    #[test]
    fn drain_lines_logs_malformed_json_and_recovers_valid_lines() {
        let mut buf = Vec::new();
        buf.extend_from_slice(b"{not-valid-json\n");
        buf.extend_from_slice(&serde_json::to_vec(&Response::ok("recovered")).unwrap());
        buf.push(b'\n');
        buf.extend_from_slice(b"{\"type\":\"ok\",\"message\":\"trailing");

        let resps = drain_lines(&mut buf);
        assert_eq!(resps.len(), 1);
        assert!(matches!(&resps[0], Response::Ok { message } if message == "recovered"));
        assert_eq!(buf, b"{\"type\":\"ok\",\"message\":\"trailing");
    }

    #[test]
    fn poll_watch_disconnects_on_max_read_buf_overflow() {
        let (watch_client, mut watch_server) = UnixStream::pair().unwrap();
        let (rpc_client, _rpc_server) = UnixStream::pair().unwrap();
        watch_client.set_nonblocking(true).unwrap();
        rpc_client.set_nonblocking(true).unwrap();

        let mut client = DaemonClient {
            watch: Some(watch_client),
            watch_buf: vec![b'a'; MAX_READ_BUF_BYTES],
            rpc: Some(rpc_client),
            rpc_read_buf: Vec::new(),
            rpc_write_queue: VecDeque::new(),
            rpc_write_off: 0,
            conn_gen: 1,
        };
        assert!(client.is_connected());

        watch_server.write_all(b"overflow-bytes\n").unwrap();
        let resps = client.poll_watch();
        assert!(resps.is_empty());
        assert!(!client.is_connected());
        assert!(client.watch_buf.is_empty());
    }
}
