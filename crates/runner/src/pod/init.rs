//! The pod's first process. It reaps every process left without a parent,
//! passes SIGTERM and SIGINT on to the worker, reads the pod's token for it,
//! and exits as the worker does. It runs nothing the agent asks for, and
//! nothing it starts can look into it.

use std::io::{Read, Write};
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicI32, Ordering};

use nix::errno::Errno;
use nix::libc::c_int;
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::sys::signal::{SaFlags, SigAction, SigHandler, SigSet, Signal, kill, sigaction};
use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
use nix::unistd::Pid;

/// What the worker sends to ask for the token. The answer is one line:
/// `+` and the token, or `-` and why there is none.
pub const ASK: &[u8] = b"?";

/// Where a signal handler writes to wake the loop.
static WAKE: AtomicI32 = AtomicI32::new(-1);
/// A signal to pass on to the worker.
static PENDING: AtomicI32 = AtomicI32::new(0);

extern "C" fn on_signal(signal: c_int) {
    if signal != Signal::SIGCHLD as c_int {
        PENDING.store(signal, Ordering::Relaxed);
    }
    let fd = WAKE.load(Ordering::Relaxed);
    if fd >= 0 {
        // SAFETY: write(2) may be called from a signal handler.
        unsafe { nix::libc::write(fd, [1u8].as_ptr().cast(), 1) };
    }
}

/// Serve `worker` until it exits, then exit as it did.
pub fn run(worker: Pid, socket: UnixStream, token_file: &Path) -> ! {
    #[cfg(target_os = "linux")]
    {
        // Nothing of the same user may read this process's memory or files,
        // and orphans come here even where this is not process 1.
        let _ = nix::sys::prctl::set_dumpable(false);
        let _ = nix::sys::prctl::set_child_subreaper(true);
    }
    let (wake, woken) = match UnixStream::pair() {
        Ok(pair) => pair,
        Err(error) => {
            eprintln!("runner pod: {error}");
            std::process::exit(1);
        }
    };
    for end in [&wake, &woken] {
        let _ = end.set_nonblocking(true);
    }
    WAKE.store(wake.as_raw_fd(), Ordering::Relaxed);
    let action = SigAction::new(
        SigHandler::Handler(on_signal),
        SaFlags::empty(),
        SigSet::empty(),
    );
    for signal in [Signal::SIGTERM, Signal::SIGINT, Signal::SIGCHLD] {
        // SAFETY: the handler only touches atomics and calls write(2).
        let _ = unsafe { sigaction(signal, &action) };
    }

    let mut socket = Some(socket);
    loop {
        let pending = PENDING.swap(0, Ordering::Relaxed);
        if let Ok(signal) = Signal::try_from(pending) {
            let _ = kill(worker, signal);
        }
        reap(worker);

        let mut fds = vec![PollFd::new(woken.as_fd(), PollFlags::POLLIN)];
        if let Some(socket) = &socket {
            fds.push(PollFd::new(socket.as_fd(), PollFlags::POLLIN));
        }
        match poll(&mut fds, PollTimeout::NONE) {
            Ok(_) | Err(Errno::EINTR) => {}
            Err(error) => {
                eprintln!("runner pod: {error}");
                std::process::exit(1);
            }
        }
        let asked = fds
            .get(1)
            .and_then(PollFd::revents)
            .is_some_and(|events| !events.is_empty());
        drop(fds);
        let _ = (&woken).read(&mut [0; 64]);
        if asked
            && let Some(open) = socket.as_mut()
            && !serve(open, token_file)
        {
            socket = None;
        }
    }
}

/// Reap every process that has ended, and exit if the worker has.
fn reap(worker: Pid) {
    loop {
        match waitpid(None, Some(WaitPidFlag::WNOHANG)) {
            Ok(WaitStatus::Exited(pid, code)) if pid == worker => std::process::exit(code),
            Ok(WaitStatus::Signaled(pid, signal, _)) if pid == worker => {
                std::process::exit(128 + signal as i32)
            }
            Ok(WaitStatus::StillAlive) => return,
            Ok(_) | Err(Errno::EINTR) => {}
            // No child at all, so the worker is gone too.
            Err(_) => std::process::exit(1),
        }
    }
}

/// Answer what the worker asked. False once it can ask no more.
fn serve(socket: &mut UnixStream, token_file: &Path) -> bool {
    let mut asked = [0; 64];
    let count = match socket.read(&mut asked) {
        Ok(0) | Err(_) => return false,
        Ok(count) => count,
    };
    for _ in 0..count {
        let reply = match std::fs::read_to_string(token_file) {
            Ok(token) if !token.trim().is_empty() && !token.trim().contains('\n') => {
                format!("+{}\n", token.trim())
            }
            Ok(_) => format!("-{} holds no token\n", token_file.display()),
            Err(error) => format!("-could not read {}: {error}\n", token_file.display()),
        };
        if socket.write_all(reply.as_bytes()).is_err() {
            return false;
        }
    }
    true
}
