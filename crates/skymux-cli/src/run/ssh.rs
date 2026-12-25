//! `skymux run ssh`: runs `ssh` in a terminal of its own, so that typed letters can show at once.

use super::typing::Typing;
use anyhow::{Context, Result};
use rustix::fs::OFlags;
use rustix::io::{fcntl_setfd, FdFlags};
use rustix::process::{ioctl_tiocsctty, kill_process, setsid, Pid, Signal};
use rustix::pty::{grantpt, openpt, ptsname, unlockpt, OpenptFlags};
use rustix::stdio::{stdin, stdout};
use rustix::termios::{
    isatty, tcgetattr, tcgetwinsize, tcsetattr, tcsetwinsize, OptionalActions, Termios, Winsize,
};
use std::fs::File;
use std::io::{ErrorKind, Read, Write};
use std::num::NonZeroU16;
use std::os::fd::OwnedFd;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Command, ExitStatus};
use std::time::{Duration, Instant};
use tokio::signal::unix::{signal, SignalKind};
use tokio::sync::mpsc;

const CHUNK: usize = 16 * 1024;
/// For what a program wrote just before it ended.
const LAST_WORDS: Duration = Duration::from_millis(100);

/// Whether a person sits in front of this.
pub(super) fn has_terminal() -> bool {
    isatty(stdin()) && isatty(stdout())
}

/// Puts the person's terminal back as it was.
struct Raw(Termios);

impl Raw {
    fn start() -> Result<Self> {
        let before = tcgetattr(stdin())?;
        let mut raw = before.clone();
        raw.make_raw();
        tcsetattr(stdin(), OptionalActions::Flush, &raw)?;
        Ok(Self(before))
    }
}

impl Drop for Raw {
    fn drop(&mut self) {
        let _ = tcsetattr(stdin(), OptionalActions::Drain, &self.0);
    }
}

fn size_of(window: Winsize) -> (NonZeroU16, NonZeroU16) {
    let or = |n, or: NonZeroU16| NonZeroU16::new(n).unwrap_or(or);
    const ROWS: NonZeroU16 = NonZeroU16::new(24).unwrap();
    const COLS: NonZeroU16 = NonZeroU16::new(80).unwrap();
    (or(window.ws_row, ROWS), or(window.ws_col, COLS))
}

/// Reads `from` on a thread of its own, until it ends.
fn read_all(mut from: File) -> mpsc::Receiver<Vec<u8>> {
    let (send, receive) = mpsc::channel(8);
    std::thread::spawn(move || {
        let mut chunk = vec![0; CHUNK];
        loop {
            match from.read(&mut chunk) {
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                // Linux reports an error when the program at the other end is gone.
                Ok(0) | Err(_) => return,
                Ok(n) => {
                    if send.blocking_send(chunk[..n].to_vec()).is_err() {
                        return;
                    }
                }
            }
        }
    });
    receive
}

/// Writes to `to` on a thread of its own. A program that is busy sending may not read for a while.
fn write_all(mut to: File) -> mpsc::UnboundedSender<Vec<u8>> {
    let (send, mut receive) = mpsc::unbounded_channel::<Vec<u8>>();
    std::thread::spawn(move || {
        while let Some(bytes) = receive.blocking_recv() {
            if to.write_all(&bytes).is_err() {
                return;
            }
        }
    });
    send
}

/// Runs `command` in a new terminal of the same size.
fn start(mut command: Command, window: Winsize) -> Result<(std::process::Child, OwnedFd)> {
    let ours = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY)?;
    // A Mac can't do this while opening. The program must not hold our end, or it never sees it close.
    fcntl_setfd(&ours, FdFlags::CLOEXEC)?;
    grantpt(&ours)?;
    unlockpt(&ours)?;
    let name = ptsname(&ours, Vec::new())?;
    let theirs = File::options()
        .read(true)
        .write(true)
        .custom_flags(OFlags::NOCTTY.bits() as i32)
        .open(name.to_str()?)?;
    // It starts with the settings of the real one, such as which key erases a letter.
    tcsetattr(&theirs, OptionalActions::Now, &tcgetattr(stdin())?)?;
    tcsetwinsize(&theirs, window)?;
    command
        .stdin(theirs.try_clone()?)
        .stdout(theirs.try_clone()?)
        .stderr(theirs);
    // SAFETY: this runs between fork and exec, where only system calls without locks or memory
    // are allowed. These two are.
    unsafe {
        command.pre_exec(|| {
            setsid()?;
            ioctl_tiocsctty(stdin())?;
            Ok(())
        });
    }
    let child = command
        .spawn()
        .with_context(|| format!("can't run {}", command.get_program().to_string_lossy()))?;
    Ok((child, ours))
}

/// Runs `command` until it ends, and returns its exit code.
pub(super) async fn run(command: Command) -> Result<i32> {
    let mut resized = signal(SignalKind::window_change())?;
    let mut ended = signal(SignalKind::terminate())?;
    let mut hung_up = signal(SignalKind::hangup())?;
    let window = tcgetwinsize(stdin())?;
    let (mut child, ours) = start(command, window)?;
    let raw = Raw::start()?;
    let to_program = write_all(File::from(ours.try_clone()?));
    let mut output = read_all(File::from(ours.try_clone()?));
    let mut keys = read_all(File::from(rustix::io::dup(stdin())?));
    let mut terminal = File::from(rustix::io::dup(stdout())?);
    let (rows, cols) = size_of(window);
    let mut typing = Typing::new(rows, cols);
    let mut has_keys = true;
    let pid = Pid::from_child(&child);
    let mut status = tokio::task::spawn_blocking(move || child.wait());
    let mut code = None;

    loop {
        let wake_at = typing.wake_at();
        let wake = async {
            match wake_at {
                Some(at) => tokio::time::sleep_until(at.into()).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            typed = keys.recv(), if has_keys => match typed {
                Some(typed) => {
                    let drawn = typing.typed(&typed, Instant::now());
                    terminal.write_all(&drawn)?;
                    // It fails only if the program has just ended, which shows below.
                    let _ = to_program.send(typed);
                }
                None => has_keys = false,
            },
            bytes = output.recv() => match bytes {
                Some(bytes) => terminal.write_all(&typing.arrived(&bytes, Instant::now()))?,
                None => break,
            },
            () = wake => terminal.write_all(&typing.tick(Instant::now()))?,
            _ = resized.recv() => {
                let window = tcgetwinsize(stdin())?;
                let (rows, cols) = size_of(window);
                typing.resize(rows, cols);
                tcsetwinsize(&ours, window)?;
            }
            status = &mut status, if code.is_none() => code = Some(code_of(status??)),
            // A connection that `ssh` shares and leaves open keeps this terminal, too.
            () = tokio::time::sleep(LAST_WORDS), if code.is_some() => break,
            _ = ended.recv() => kill_process(pid, Signal::HUP)?,
            _ = hung_up.recv() => kill_process(pid, Signal::HUP)?,
        }
    }
    drop(raw);
    match code {
        Some(code) => Ok(code),
        None => Ok(code_of(status.await??)),
    }
}

/// The code a shell would report.
fn code_of(status: ExitStatus) -> i32 {
    status
        .code()
        .or_else(|| status.signal().map(|n| 128 + n))
        .unwrap_or(1)
}
