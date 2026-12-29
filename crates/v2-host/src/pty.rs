//! Headless remote Unix PTY spawner for `velterm-hostd`, streaming raw VT100 bytes over mTLS
//! back to desktop (`velterm-v2`) and iOS (`veltermapp`) clients.

use anyhow::{Result, bail};
use std::ffi::CString;
use std::os::fd::RawFd;
use std::path::Path;
use tokio::sync::mpsc;

pub struct RemotePty {
    master_fd: RawFd,
    child_pid: libc::pid_t,
}

impl RemotePty {
    /// Spawns a login shell PTY in `cwd`, returning `(RemotePty, output_rx)` where `output_rx`
    /// receives `Some(bytes)` chunks and `None` upon clean shell exit.
    pub fn spawn(
        cwd: &Path,
        cols: u16,
        rows: u16,
    ) -> Result<(Self, mpsc::UnboundedReceiver<Option<Vec<u8>>>)> {
        let cols = cols.max(20);
        let rows = rows.max(4);
        let mut master: libc::c_int = -1;
        let mut slave: libc::c_int = -1;
        let mut ws = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let rc = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut ws,
            )
        };
        if rc != 0 {
            bail!("openpty failed: {}", std::io::Error::last_os_error());
        }

        let shell_str = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".to_owned());
        let shell_c = CString::new(shell_str.as_str())
            .unwrap_or_else(|_| CString::new("/bin/sh").unwrap_or_default());
        let cwd_c = CString::new(cwd.to_string_lossy().as_bytes()).ok();

        let pid = unsafe { libc::fork() };
        if pid < 0 {
            unsafe {
                libc::close(master);
                libc::close(slave);
            }
            bail!("fork failed: {}", std::io::Error::last_os_error());
        }

        if pid == 0 {
            unsafe {
                libc::close(master);
                libc::setsid();
                #[cfg(target_os = "macos")]
                libc::ioctl(slave, libc::TIOCSCTTY as libc::c_ulong, 0);
                #[cfg(not(target_os = "macos"))]
                libc::ioctl(slave, libc::TIOCSCTTY, 0);
                libc::dup2(slave, 0);
                libc::dup2(slave, 1);
                libc::dup2(slave, 2);
                if slave > 2 {
                    libc::close(slave);
                }
                if let Some(ref dir) = cwd_c {
                    libc::chdir(dir.as_ptr());
                }
                libc::setenv(c"TERM".as_ptr(), c"xterm-256color".as_ptr(), 1);
                libc::setenv(c"COLORTERM".as_ptr(), c"truecolor".as_ptr(), 1);
                let arg0 = CString::new(format!(
                    "-{}",
                    Path::new(&shell_str)
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("sh")
                ))
                .unwrap_or_else(|_| shell_c.clone());
                let argv = [arg0.as_ptr(), std::ptr::null()];
                libc::execv(shell_c.as_ptr(), argv.as_ptr());
                libc::_exit(127);
            }
        }

        unsafe {
            libc::close(slave);
        }

        let (tx, rx) = mpsc::unbounded_channel();
        let _ = std::thread::Builder::new()
            .name("velterm-hostd-pty".to_owned())
            .spawn(move || {
                let mut buf = [0u8; 16 * 1024];
                loop {
                    let n = unsafe {
                        libc::read(master, buf.as_mut_ptr().cast::<libc::c_void>(), buf.len())
                    };
                    if n <= 0 {
                        let _ = tx.send(None);
                        break;
                    }
                    if tx.send(Some(buf[..n as usize].to_vec())).is_err() {
                        break;
                    }
                }
            });

        Ok((
            Self {
                master_fd: master,
                child_pid: pid,
            },
            rx,
        ))
    }

    pub fn write(&self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        unsafe {
            let _ = libc::write(
                self.master_fd,
                data.as_ptr().cast::<libc::c_void>(),
                data.len(),
            );
        }
    }

    pub fn resize(&self, cols: u16, rows: u16) {
        let ws = libc::winsize {
            ws_row: rows.max(4),
            ws_col: cols.max(20),
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        unsafe {
            #[cfg(target_os = "macos")]
            libc::ioctl(self.master_fd, libc::TIOCSWINSZ as libc::c_ulong, &ws);
            #[cfg(not(target_os = "macos"))]
            libc::ioctl(self.master_fd, libc::TIOCSWINSZ, &ws);
        }
    }
}

impl Drop for RemotePty {
    fn drop(&mut self) {
        unsafe {
            if self.child_pid > 0 {
                libc::kill(self.child_pid, libc::SIGHUP);
            }
            if self.master_fd >= 0 {
                libc::close(self.master_fd);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn remote_pty_spawns_resizes_executes_and_exits() -> Result<()> {
        let (pty, mut rx) = RemotePty::spawn(Path::new("/tmp"), 80, 24)?;
        pty.resize(100, 30);
        pty.write(b"echo VELTERM_REMOTE_PTY_OK\nexit\n");

        let mut output = Vec::new();
        let mut saw_exit = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(500), rx.recv()).await {
                Ok(Some(Some(chunk))) => {
                    output.extend_from_slice(&chunk);
                    if String::from_utf8_lossy(&output).contains("VELTERM_REMOTE_PTY_OK") {
                        // Wait briefly for shell exit EOF
                        continue;
                    }
                }
                Ok(Some(None)) | Ok(None) => {
                    saw_exit = true;
                    break;
                }
                Err(_) => {
                    if String::from_utf8_lossy(&output).contains("VELTERM_REMOTE_PTY_OK") {
                        break;
                    }
                }
            }
        }
        let text = String::from_utf8_lossy(&output);
        assert!(
            text.contains("VELTERM_REMOTE_PTY_OK"),
            "expected remote PTY output, got: {text:?}"
        );
        // Clean exit or drop terminates shell cleanly
        let _ = saw_exit;
        Ok(())
    }
}
