//! Keep tool descendants rooted in a native subreaper even if they leave the
//! original process group. Only an empty child set after waitpid is final.

use std::fs;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Command, ExitStatus};
use std::time::{Duration, Instant};

use crate::process::{ChildTerminator, ProcessSignal};

pub(super) struct TreeControl(UnixStream);

impl TreeControl {
    pub fn pair() -> io::Result<(Self, UnixStream)> {
        let (parent, child) = UnixStream::pair()?;
        Ok((Self(parent), child))
    }

    pub fn try_clone(&self) -> io::Result<Self> {
        self.0.try_clone().map(Self)
    }

    pub fn confirmed(&mut self) -> bool {
        let mut proof = [0];
        self.0.set_nonblocking(true).is_ok()
            && self.0.read_exact(&mut proof).is_ok()
            && proof == [1]
    }
}

impl ChildTerminator for TreeControl {
    fn signal(&mut self, signal: ProcessSignal) -> io::Result<()> {
        match signal {
            ProcessSignal::Interrupt => self.0.write_all(&[2]),
        }
    }

    fn kill(&mut self) -> io::Result<()> {
        self.0.shutdown(Shutdown::Write)
    }
}

extern "C" fn keep_waiting(_: libc::c_int) {}

pub(super) fn supervise(
    command: &mut Command,
    mut control: UnixStream,
    report: RawFd,
    inherited: &[RawFd],
) -> io::Result<()> {
    // SAFETY: this single-threaded setup process adopts descendants of its
    // own tool. Its parent and the conversation remain outside this tree.
    if unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // Caught handlers reset on exec in the tool and keep the supervisor
    // alive if an interactive terminal signals the whole foreground group.
    for signal in [libc::SIGINT, libc::SIGQUIT, libc::SIGHUP, libc::SIGTERM] {
        if unsafe { libc::signal(signal, keep_waiting as *const () as libc::sighandler_t) }
            == libc::SIG_ERR
        {
            return Err(io::Error::last_os_error());
        }
    }
    control.set_nonblocking(true)?;
    let child_events = child_events(command)?;
    let child = command.spawn()?;
    let leader = child.id() as libc::pid_t;
    // Child's raw status is read here so direct and adopted children have one
    // wait owner. Dropping std::process::Child does not terminate or reap it.
    drop(child);
    // SAFETY: after the synchronous spawn report is complete, the target owns
    // its descriptor copies. Keeping ours open would prevent pipe EOF.
    for fd in (0..=2).chain(inherited.iter().copied()).chain([report]) {
        unsafe { libc::close(fd) };
    }
    let result = drain(leader, &mut control, child_events.as_raw_fd());
    let code = match result {
        Ok(status) if control.write_all(&[1]).is_ok() => status
            .code()
            .or_else(|| status.signal().map(|n| 128 + n))
            .unwrap_or(1),
        _ => 1,
    };
    std::process::exit(code)
}

fn child_events(command: &mut Command) -> io::Result<OwnedFd> {
    // SAFETY: the setup helper is single threaded. A signalfd makes a quiet
    // tool cost no polling, and the exec restores the target's usual mask.
    unsafe {
        let mut watched = std::mem::zeroed();
        let mut original = std::mem::zeroed();
        if libc::sigemptyset(&mut watched) != 0
            || libc::sigaddset(&mut watched, libc::SIGCHLD) != 0
            || libc::sigprocmask(libc::SIG_BLOCK, &watched, &mut original) != 0
        {
            return Err(io::Error::last_os_error());
        }
        let fd = libc::signalfd(-1, &watched, libc::SFD_CLOEXEC | libc::SFD_NONBLOCK);
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        command.pre_exec(move || {
            if libc::sigprocmask(libc::SIG_SETMASK, &original, std::ptr::null_mut()) != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
        Ok(OwnedFd::from_raw_fd(fd))
    }
}

fn wait_for_change(control: RawFd, children: RawFd, killing: bool) -> io::Result<()> {
    let mut channels = [
        libc::pollfd {
            fd: if killing { -1 } else { control },
            events: libc::POLLIN,
            revents: 0,
        },
        libc::pollfd {
            fd: children,
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    // SAFETY: the two live descriptors and their writable poll records are held
    // for the call. SIGCHLD records are only wake hints. waitpid is authoritative.
    unsafe {
        if libc::poll(channels.as_mut_ptr(), 2, if killing { 10 } else { -1 }) < 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
        if channels[1].revents & libc::POLLIN != 0 {
            let mut event: libc::signalfd_siginfo = std::mem::zeroed();
            if libc::read(
                children,
                (&mut event as *mut libc::signalfd_siginfo).cast(),
                std::mem::size_of_val(&event),
            ) < 0
            {
                let error = io::Error::last_os_error();
                if !matches!(
                    error.kind(),
                    io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                ) {
                    return Err(error);
                }
            }
        }
    }
    Ok(())
}

fn drain(
    leader: libc::pid_t,
    control: &mut UnixStream,
    child_events: RawFd,
) -> io::Result<ExitStatus> {
    let mut leader_exit = None;
    let mut cancel = None;
    loop {
        loop {
            let mut status = 0;
            // SAFETY: this process exclusively waits for its own children.
            let pid = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
            if pid == 0 {
                break;
            }
            if pid < 0 {
                let error = io::Error::last_os_error();
                match error.raw_os_error() {
                    Some(libc::EINTR) => continue,
                    Some(libc::ECHILD) => return leader_exit.ok_or(error),
                    _ => return Err(error),
                }
            }
            if pid == leader {
                leader_exit = Some(ExitStatus::from_raw(status));
            }
        }

        let mut instruction = [0];
        let interrupt = match control.read(&mut instruction) {
            Ok(1) => instruction == [2],
            Ok(_) => {
                cancel.get_or_insert_with(Instant::now);
                false
            }
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) =>
            {
                false
            }
            Err(_) => {
                cancel.get_or_insert_with(Instant::now);
                false
            }
        };
        if interrupt && cancel.is_none() {
            // The keeper is still in the original tool group, so this group
            // cannot be reused. Its caught SIGINT does not stop the waiter.
            if unsafe { libc::killpg(libc::getpgrp(), libc::SIGINT) } != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        let signal = cancel.map(|started| {
            if started.elapsed() < Duration::from_millis(100) {
                libc::SIGTERM
            } else {
                libc::SIGKILL
            }
        });
        if let Some(signal) = signal {
            for pid in children()? {
                // SAFETY: a direct child cannot recycle its PID until this
                // single-threaded subreaper waits for it again.
                if unsafe { libc::kill(pid, signal) } != 0 {
                    let error = io::Error::last_os_error();
                    if error.raw_os_error() != Some(libc::ESRCH) {
                        return Err(error);
                    }
                }
            }
        }
        wait_for_change(control.as_raw_fd(), child_events, cancel.is_some())?;
    }
}

/// Direct children of this process, adopted descendants included.
///
/// Every procfs lists each process's parent in `stat`. The per-task `children`
/// file is a kernel build option that sandbox guest kernels may leave out.
fn children() -> io::Result<Vec<libc::pid_t>> {
    let parent = std::process::id().to_string();
    // A procfs of another PID namespace numbers processes differently. Its
    // records must never select the processes this one signals.
    if fs::read_link("/proc/self")?.as_os_str() != parent.as_str() {
        return Err(io::Error::other("procfs is not of this PID namespace"));
    }
    let mut children = Vec::new();
    for entry in fs::read_dir("/proc")? {
        let name = entry?.file_name();
        let Some(pid) = name.to_str().and_then(|name| name.parse().ok()) else {
            continue;
        };
        let stat = match fs::read(format!("/proc/{pid}/stat")) {
            Ok(stat) => stat,
            // A process that exits during the scan has no record left to read.
            Err(error)
                if error.kind() == io::ErrorKind::NotFound
                    || error.raw_os_error() == Some(libc::ESRCH) =>
            {
                continue;
            }
            // An unreadable record may be a child that would go unsignalled.
            Err(error) => return Err(error),
        };
        // The command name is arbitrary bytes and may itself hold spaces and
        // parentheses, so the state and parent fields are located after its
        // final delimiter.
        let Some(name_end) = stat.iter().rposition(|byte| *byte == b')') else {
            return Err(io::Error::other("malformed process record"));
        };
        let mut fields = stat[name_end + 1..]
            .split(u8::is_ascii_whitespace)
            .filter(|field| !field.is_empty());
        if pid > 0 && fields.nth(1) == Some(parent.as_bytes()) {
            children.push(pid);
        }
    }
    Ok(children)
}

#[cfg(test)]
#[path = "tool_process_tree_tests.rs"]
mod tests;
