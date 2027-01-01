//! Private Chromium debugging pipe. This transport belongs to a trusted
//! driver, never to an agent. The caller owns profile isolation and policy.

use super::Tree;
use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const LIMIT: usize = 4 * 1024 * 1024;
const MAX_WAIT: Duration = Duration::from_secs(15);

pub struct BrowserPipe {
    tree: Option<Tree>,
    input: UnixStream,
    output: UnixStream,
    buffered: Vec<u8>,
    failed: bool,
}

// Never let installing fd 3 clobber the source for fd 4 or vice versa.
// Retain the original sockets through spawn to reserve the low numbers.
fn duplicate(socket: &UnixStream) -> io::Result<OwnedFd> {
    // SAFETY: socket is live. fcntl returns a new descriptor on success.
    let fd = unsafe { libc::fcntl(socket.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 5) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: ownership of the duplicate transfers to OwnedFd exactly once.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn remaining(deadline: Instant) -> io::Result<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
        .ok_or_else(|| ErrorKind::TimedOut.into())
}

fn check_active(active: &impl Fn() -> bool) -> io::Result<()> {
    if active() {
        Ok(())
    } else {
        Err(ErrorKind::ConnectionAborted.into())
    }
}

// Nonblocking I/O after poll avoids an unbounded write if the peer stops
// reading halfway through a large frame. Never reset the absolute deadline.
fn ready(
    socket: &UnixStream,
    events: libc::c_short,
    deadline: Instant,
    active: &impl Fn() -> bool,
) -> io::Result<()> {
    let mut fd = libc::pollfd {
        fd: socket.as_raw_fd(),
        events,
        revents: 0,
    };
    loop {
        check_active(active)?;
        // A stalled peer must not defer takeover to the frame deadline.
        let timeout = remaining(deadline)?.as_millis().clamp(1, 25) as i32;
        // SAFETY: fd describes one live descriptor and is writable for poll.
        match unsafe { libc::poll(&mut fd, 1, timeout) } {
            0 => continue,
            -1 => {
                let error = io::Error::last_os_error();
                if error.kind() != ErrorKind::Interrupted {
                    return Err(error);
                }
            }
            _ => return check_active(active),
        }
    }
}

impl BrowserPipe {
    /// Consume a trusted, preconfigured command. No debugger TCP listener.
    pub fn spawn(mut command: Command) -> io::Result<Self> {
        if command
            .get_args()
            .any(|arg| arg.as_encoded_bytes().starts_with(b"--remote-debugging-"))
        {
            return Err(ErrorKind::InvalidInput.into());
        }
        let (input, reader) = UnixStream::pair()?;
        let (output, writer) = UnixStream::pair()?;
        input.set_nonblocking(true)?;
        output.set_nonblocking(true)?;
        let read = duplicate(&reader)?;
        let write = duplicate(&writer)?;
        command
            .arg("--remote-debugging-pipe")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // SAFETY: only async-signal-safe dup2 and errno access between fork
        // and exec. The closure owns both source descriptors, each >= 5.
        unsafe {
            command.pre_exec(move || {
                if libc::dup2(read.as_raw_fd(), 3) < 0 || libc::dup2(write.as_raw_fd(), 4) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let tree = Tree::spawn(&mut command)?;
        Ok(Self {
            tree: Some(tree),
            input,
            output,
            buffered: Vec::new(),
            failed: false,
        })
    }

    fn deadline(&mut self, timeout: Duration) -> io::Result<Instant> {
        if self.failed {
            return Err(ErrorKind::BrokenPipe.into());
        }
        // A timeout, partial frame or write error loses synchronization.
        // Only a complete operation can make the pipe usable again.
        self.failed = true;
        Ok(Instant::now() + timeout.min(MAX_WAIT))
    }

    /// Send a single JSON message. Embedded delimiters cannot inject frames.
    pub fn send(&mut self, data: &[u8], timeout: Duration) -> io::Result<()> {
        self.send_while(data, timeout, || true)
    }

    /// A cancelled frame ends the stream. The predicate must not block.
    pub fn send_while(
        &mut self,
        mut data: &[u8],
        timeout: Duration,
        active: impl Fn() -> bool,
    ) -> io::Result<()> {
        let deadline = self.deadline(timeout)?;
        if data.is_empty() || data.len() > LIMIT || data.contains(&0) {
            return Err(ErrorKind::InvalidInput.into());
        }
        while !data.is_empty() {
            ready(&self.input, libc::POLLOUT, deadline, &active)?;
            let written = self.input.write(data)?;
            if written == 0 {
                return Err(ErrorKind::WriteZero.into());
            }
            data = &data[written..];
        }
        ready(&self.input, libc::POLLOUT, deadline, &active)?;
        self.input.write_all(&[0])?;
        self.failed = false;
        Ok(())
    }

    /// Bound the whole frame, including a peer that trickles individual bytes.
    pub fn receive(&mut self, timeout: Duration) -> io::Result<Vec<u8>> {
        self.receive_while(timeout, || true)
    }

    /// Cancellation also discards any buffered reply and prevents reuse.
    pub fn receive_while(
        &mut self,
        timeout: Duration,
        active: impl Fn() -> bool,
    ) -> io::Result<Vec<u8>> {
        let deadline = self.deadline(timeout)?;
        let mut data = Vec::new();
        let mut chunk = [0; 8192];
        loop {
            check_active(&active)?;
            let end = self.buffered.iter().position(|b| *b == 0);
            let len = end.unwrap_or(self.buffered.len());
            if data.len() + len > LIMIT {
                return Err(ErrorKind::InvalidData.into());
            }
            data.extend_from_slice(&self.buffered[..len]);
            if end.is_some() {
                if data.is_empty() {
                    return Err(ErrorKind::InvalidData.into());
                }
                self.buffered.drain(..=len);
                self.failed = false;
                return Ok(data);
            }
            self.buffered.clear();
            ready(&self.output, libc::POLLIN, deadline, &active)?;
            let n = self.output.read(&mut chunk)?;
            if n == 0 {
                return Err(ErrorKind::UnexpectedEof.into());
            }
            self.buffered.extend_from_slice(&chunk[..n]);
        }
    }

    /// The driver sends Browser.close first. Drain queued replies during a
    /// short grace period, then stop the whole private group before reaping.
    pub fn close(mut self) -> io::Result<()> {
        let deadline = Instant::now() + Duration::from_secs(2);
        while let Ok(left) = remaining(deadline) {
            if self.receive(left).is_err() {
                break;
            }
        }
        self.stop()
    }

    fn stop(&mut self) -> io::Result<()> {
        let Some(mut tree) = self.tree.take() else {
            return Ok(());
        };
        let pid = tree.child_mut().id() as libc::pid_t;
        // SAFETY: Tree::spawn creates a new process group. Its leader has
        // never been reaped, so its PID cannot belong to an unrelated group.
        if unsafe { libc::killpg(pid, libc::SIGKILL) } < 0 {
            let error = io::Error::last_os_error();
            // Darwin can report EPERM for a group containing only an
            // exited, unreaped leader. Verify disappearance after reaping.
            if !matches!(error.raw_os_error(), Some(libc::ESRCH | libc::EPERM)) {
                return Err(error);
            }
        }
        let deadline = Instant::now() + Duration::from_secs(1);
        loop {
            // SAFETY: signal zero only probes for remaining group members.
            // Never send another real signal after reaping the group leader.
            if tree.try_wait()?.is_some()
                && unsafe { libc::killpg(pid, 0) } < 0
                && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
            {
                return Ok(());
            }
            std::thread::sleep(remaining(deadline)?.min(Duration::from_millis(10)));
        }
    }
}

impl Drop for BrowserPipe {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}
