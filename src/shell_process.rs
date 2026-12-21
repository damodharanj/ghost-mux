//! Lifetime management for the shell behind a PTY.
//!
//! Shared by the desktop app and `ghost-mux-server` (via `#[path]`).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use portable_pty::Child;

#[cfg(unix)]
const KILL_GRACE: std::time::Duration = std::time::Duration::from_secs(2);

/// A spawned shell that is always reaped when it exits, so it can't linger as a zombie.
pub struct ShellProcess {
    pid: Option<u32>,
    exited: Arc<AtomicBool>,
}

impl ShellProcess {
    pub fn new(mut child: Box<dyn Child + Send + Sync>) -> Self {
        let pid = child.process_id();
        let exited = Arc::new(AtomicBool::new(false));
        let exited_flag = exited.clone();
        std::thread::spawn(move || {
            let _ = child.wait();
            exited_flag.store(true, Ordering::SeqCst);
        });
        Self { pid, exited }
    }

    #[allow(dead_code)]
    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    /// Hang up the shell and the terminal's foreground job, then force-kill
    /// whichever of them survives the grace period. Doesn't block.
    ///
    /// Background jobs get their hangup from the shell, so jobs the user
    /// detached with `nohup`/`disown` keep running.
    #[cfg(unix)]
    pub fn hang_up(&self, foreground_pgid: Option<i32>) {
        let Some(shell) = self.pid.map(|pid| pid as i32).filter(|pid| *pid > 1) else {
            return;
        };
        let foreground = foreground_pgid.filter(|pgid| *pgid > 1 && *pgid != shell);
        let exited = self.exited.clone();

        let signal_all = move |signal: i32| {
            if let Some(pgid) = foreground {
                // Skip the group if its ID now belongs to another session.
                let session = unsafe { libc::getsid(pgid) };
                if session == -1 || session == shell {
                    unsafe { libc::killpg(pgid, signal) };
                }
            }
            // Once reaped, the shell's PID may be reused.
            if !exited.load(Ordering::SeqCst) {
                unsafe { libc::killpg(shell, signal) };
            }
        };

        signal_all(libc::SIGHUP);
        std::thread::spawn(move || {
            std::thread::sleep(KILL_GRACE);
            signal_all(libc::SIGKILL);
        });
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use portable_pty::{native_pty_system, CommandBuilder, PtySize};
    use std::io::{Read, Write};
    use std::time::{Duration, Instant};

    /// True while the PID exists, including as a zombie.
    fn exists(pid: i32) -> bool {
        unsafe { libc::kill(pid, 0) == 0 }
    }

    fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
        let start = Instant::now();
        while !condition() {
            assert!(start.elapsed() < Duration::from_secs(10), "timed out: {what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn reaps_shell_that_exits_by_itself() {
        let pair = native_pty_system().openpty(PtySize::default()).unwrap();
        let mut cmd = CommandBuilder::new("/bin/sh");
        cmd.args(["-c", "exit 0"]);
        let shell = ShellProcess::new(pair.slave.spawn_command(cmd).unwrap());
        let pid = shell.pid().unwrap() as i32;
        wait_until("shell reaped", || !exists(pid));
    }

    /// The reader thread keeps a PTY handle open, as it does in the app, and the
    /// foreground job ignores SIGHUP, so only the force-kill can end it.
    #[test]
    fn hang_up_ends_stubborn_foreground_job() {
        let pair = native_pty_system().openpty(PtySize::default()).unwrap();
        let mut cmd = CommandBuilder::new("/bin/sh");
        cmd.arg("-i");
        let shell = ShellProcess::new(pair.slave.spawn_command(cmd).unwrap());
        drop(pair.slave);
        let shell_pid = shell.pid().unwrap() as i32;

        let mut reader = pair.master.try_clone_reader().unwrap();
        std::thread::spawn(move || {
            let mut buf = [0u8; 1024];
            while matches!(reader.read(&mut buf), Ok(n) if n > 0) {}
        });
        let mut writer = pair.master.take_writer().unwrap();
        writer
            .write_all(b"/bin/sh -c 'trap \"\" HUP; while :; do sleep 1; done'\n")
            .unwrap();

        let mut job = 0;
        wait_until("foreground job started", || {
            job = pair.master.process_group_leader().unwrap_or(0);
            job > 1 && job != shell_pid
        });
        // Let the job install its trap.
        std::thread::sleep(Duration::from_millis(300));

        shell.hang_up(Some(job));
        wait_until("foreground job gone", || !exists(job));
        wait_until("shell reaped", || !exists(shell_pid));
    }
}
