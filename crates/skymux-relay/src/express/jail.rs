//! Starts a program that reads what strangers wrote, so that one which is taken over gains next to
//! nothing.
//!
//! A page's browser and `ffmpeg` run a stranger's code or read a stranger's file next to the relay's secrets. It cannot open a socket of any
//! kind, so it reaches no network and no local service. It can read only programs, libraries and
//! fonts, and write only to a folder of its own. It cannot see, signal or trace other processes.
//! The kernel enforces all of it, for the browser and everything it starts, and without privileges.

use anyhow::{anyhow, bail, Context, Result};
use command_fds::{CommandFdExt, FdMapping};
use landlock::{
    Access, AccessFs, CompatLevel, Compatible, PathBeneath, PathFd, Ruleset, RulesetAttr,
    RulesetCreated, RulesetCreatedAttr, RulesetStatus, ABI,
};
use ring::rand::{SecureRandom, SystemRandom};
use rustix::fs::StatVfs;
use rustix::process::{Pid, Resource, Rlimit, Signal};
use rustix::thread::{set_capabilities, CapabilitySet, CapabilitySets};
use seccompiler::{
    BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter,
    SeccompRule,
};
use std::collections::BTreeMap;
use std::io::{PipeReader, PipeWriter};
use std::os::fd::OwnedFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, LazyLock};
use std::time::Duration;
use tokio::sync::Semaphore;

/// What a browser needs to read besides its own folder. Missing ones are skipped.
const READABLE: [&str; 6] = [
    "/usr",
    "/lib",
    "/lib64",
    "/nix/store",
    "/etc/fonts",
    "/etc/ld.so.cache",
];
const DEVICES: [&str; 2] = ["/dev/null", "/dev/urandom"];
/// For each of the browser's processes.
const LIMITS: [(Resource, u64); 4] = [
    // Private memory. An ordinary page uses under 100 MB.
    (Resource::Data, 512 * 1024 * 1024),
    // For each thread, and all of it counts as private memory, used or not. Some systems give
    // 16 MB, which leaves room for only 30 threads.
    (Resource::Stack, 4 * 1024 * 1024),
    // For one file.
    (Resource::Fsize, 128 * 1024 * 1024),
    // A crash would leave the page's text on the disk. Of all values, 1 also stops a dump that goes
    // to a program, such as systemd's.
    (Resource::Core, 1),
];
/// Behind the relay's own work, which carries everyone's traffic.
const NICENESS: i32 = 10;

/// System calls that a browser with no network, no children to trace and nothing to mount does
/// not need: ways out of the jail, and corners of the kernel where escapes are found.
const FORBIDDEN: [i64; 63] = [
    libc::SYS_socket,
    libc::SYS_io_uring_setup,
    libc::SYS_io_uring_enter,
    libc::SYS_io_uring_register,
    libc::SYS_ptrace,
    libc::SYS_process_vm_readv,
    libc::SYS_process_vm_writev,
    libc::SYS_kill,
    libc::SYS_tkill,
    libc::SYS_tgkill,
    libc::SYS_rt_sigqueueinfo,
    libc::SYS_rt_tgsigqueueinfo,
    libc::SYS_pidfd_open,
    libc::SYS_pidfd_getfd,
    libc::SYS_pidfd_send_signal,
    // Leaving the process group would outlive the page.
    libc::SYS_setsid,
    libc::SYS_setpgid,
    libc::SYS_unshare,
    libc::SYS_setns,
    libc::SYS_mount,
    libc::SYS_umount2,
    libc::SYS_pivot_root,
    libc::SYS_chroot,
    libc::SYS_bpf,
    libc::SYS_perf_event_open,
    libc::SYS_userfaultfd,
    libc::SYS_add_key,
    libc::SYS_request_key,
    libc::SYS_keyctl,
    libc::SYS_open_by_handle_at,
    libc::SYS_init_module,
    libc::SYS_finit_module,
    libc::SYS_kexec_load,
    libc::SYS_open_tree,
    libc::SYS_fsopen,
    // Datagrams from a `socketpair` could otherwise reach other programs' sockets.
    libc::SYS_connect,
    libc::SYS_bind,
    // Landlock does not cover who may use a file, so the relay's key could be opened to everyone.
    libc::SYS_fchmod,
    libc::SYS_fchmodat,
    SYS_FCHMODAT2,
    libc::SYS_fchown,
    libc::SYS_fchownat,
    libc::SYS_setxattr,
    libc::SYS_lsetxattr,
    libc::SYS_fsetxattr,
    SYS_SETXATTRAT,
    libc::SYS_removexattr,
    libc::SYS_lremovexattr,
    libc::SYS_fremovexattr,
    SYS_REMOVEXATTRAT,
    libc::SYS_utimensat,
    // The relay runs as the same user, so these could slow it down.
    libc::SYS_setpriority,
    libc::SYS_ioprio_set,
    // Outlive the process that made them, or belong to another.
    libc::SYS_shmget,
    libc::SYS_shmat,
    libc::SYS_shmctl,
    libc::SYS_semget,
    libc::SYS_semctl,
    libc::SYS_msgget,
    libc::SYS_msgctl,
    libc::SYS_mq_open,
    libc::SYS_mq_unlink,
    libc::SYS_move_pages,
];
/// Older calls that only x86-64 still has.
#[cfg(target_arch = "x86_64")]
const FORBIDDEN_OLD: [i64; 5] = [
    libc::SYS_chmod,
    libc::SYS_chown,
    libc::SYS_lchown,
    libc::SYS_utime,
    libc::SYS_utimes,
];
#[cfg(not(target_arch = "x86_64"))]
const FORBIDDEN_OLD: [i64; 0] = [];
// The same numbers everywhere, and not in `libc` for every system yet.
const SYS_FCHMODAT2: i64 = 452;
const SYS_SETXATTRAT: i64 = 463;
const SYS_REMOVEXATTRAT: i64 = 466;

const PR_SET_DUMPABLE: u64 = 4;
const F_SETSIG: i32 = 10;
const F_SETOWN_EX: i32 = 15;
const FIOSETOWN: i32 = 0x8901;
const SIOCSPGRP: i32 = 0x8902;

/// How often a running browser is measured against the limits below. The kernel has no limit for a
/// group of processes that works without privileges.
const CHECK_INTERVAL: Duration = Duration::from_millis(100);
/// Threads of all the browser's processes. An ordinary page needs about 50.
const MAX_THREADS: u64 = 400;
/// Private and shared memory of all the browser's processes. Shared memory is also measured for the
/// whole machine, like the disk below, because a process can hold it without it showing as its own.
/// A browser is ended above this, and one may run for each time the machine has it.
const MAX_BYTES: u64 = 512 * 1024 * 1024;
/// How far free space may fall on the disk that holds the folder. Measured on the disk, because
/// deleted files that are still open take space without showing in the folder. Something else that
/// fills the disk this fast also ends the browser, and the page opens without it.
const MAX_DISK_BYTES: u64 = 256 * 1024 * 1024;
const MAX_NEW_FILES: u64 = 20_000;

/// The programs that may run at once, of all kinds together.
pub(super) static PLACES: LazyLock<Arc<Semaphore>> =
    LazyLock::new(|| Arc::new(Semaphore::new(places())));

/// How many programs may run at once: one per 512 MB of memory, at least one, at most one
/// per core.
pub(super) fn places() -> usize {
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    let by_memory = usize::try_from(memory_limit() / MAX_BYTES).unwrap_or(cores);
    by_memory.clamp(1, cores)
}

/// What this machine or container may use, or 0 when that is unknown.
fn memory_limit() -> u64 {
    let read = |path| std::fs::read_to_string(path).unwrap_or_default();
    let machine = read("/proc/meminfo")
        .split_whitespace()
        .nth(1)
        .and_then(|kb| kb.parse::<u64>().ok())
        .map_or(0, |kb| kb * 1024);
    let container = read("/sys/fs/cgroup/memory.max").trim().parse();
    container.unwrap_or(machine).min(machine)
}

pub(super) fn new_folder() -> Result<PathBuf> {
    let mut id = [0u8; 8];
    if SystemRandom::new().fill(&mut id).is_err() {
        bail!("no random numbers available");
    }
    let name = format!("skymux-express-{:016x}", u64::from_ne_bytes(id));
    Ok(std::env::temp_dir().join(name))
}

/// What a program may do with its folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Files {
    /// Keep files there.
    Write,
    /// Not write at all, there or anywhere else. Nothing else on the machine that fills the disk or
    /// its shared memory can then end the program, which matters for one that runs for hours.
    ReadOnly,
}

/// A running program. Dropping it ends every process it started and deletes its folder.
pub(super) struct Jailed {
    /// Nothing is sent. Closing it tells the thread that watches the browser to end it.
    _running: Sender<()>,
}

impl Jailed {
    /// Start `program`, which reads commands from file descriptor 3 and answers on 4.
    pub(super) fn start(
        program: &Path,
        args: &[String],
        folder: PathBuf,
        commands: PipeReader,
        answers: PipeWriter,
        files: Files,
    ) -> Result<Self> {
        // Canonical, because the rules apply to where a link leads.
        let program = program.canonicalize().context("no such program")?;
        std::fs::create_dir(&folder).context("no folder for the program")?;
        let folder = Folder(folder);
        let before = match files {
            Files::Write => Some((rustix::fs::statvfs(&folder.0)?, shared_memory()?)),
            Files::ReadOnly => None,
        };
        let mut command = Command::new(&program);
        command
            .args(args)
            .env_clear()
            .env("HOME", &folder.0)
            .env("TMPDIR", &folder.0)
            .current_dir(&folder.0)
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .fd_mappings(vec![
                FdMapping {
                    parent_fd: OwnedFd::from(commands),
                    child_fd: 3,
                },
                FdMapping {
                    parent_fd: OwnedFd::from(answers),
                    child_fd: 4,
                },
            ])?;
        let rules = file_rules(&program, &folder.0, files)?;
        let filters = system_call_filters(files)?;
        // Where the machine allows less already, raising it would be refused.
        let limits = LIMITS.map(|(resource, most)| {
            // This covers files in memory too, which would show in no measurement.
            let writes_nothing = resource == Resource::Fsize && files == Files::ReadOnly;
            let most = if writes_nothing { 0 } else { most };
            let allowed = rustix::process::getrlimit(resource).maximum;
            let limit = Some(allowed.map_or(most, |allowed| allowed.min(most)));
            let limit = Rlimit {
                current: limit,
                maximum: limit,
            };
            (resource, limit)
        });
        let confine = move || {
            for (resource, limit) in &limits {
                rustix::process::setrlimit(*resource, *limit)?;
            }
            let apply = |filter: &BpfProgram| seccompiler::apply_filter(filter);
            filters.iter().try_for_each(apply).map_err(|e| match e {
                seccompiler::Error::Prctl(e) | seccompiler::Error::Seccomp(e) => e,
                _ => std::io::ErrorKind::Other.into(),
            })
        };
        // SAFETY: between fork and exec this makes system calls only. It allocates nothing and
        // takes no lock. It has to run there, after the new process has its own group.
        unsafe { command.pre_exec(confine) };
        // The file rules bind one thread and whatever it starts, so a thread that only starts
        // the browser leaves the relay as it was.
        let started = std::thread::spawn(move || -> Result<Child> {
            // A relay run as root must not lend the browser its powers.
            let none = CapabilitySet::empty();
            let sets = CapabilitySets {
                effective: none,
                permitted: none,
                inheritable: none,
            };
            set_capabilities(None, sets)?;
            let status = rules.restrict_self()?;
            if status.ruleset != RulesetStatus::FullyEnforced || !status.no_new_privs {
                bail!("this kernel cannot confine files (it needs Landlock, Linux 6.2 or later)");
            }
            Ok(command.spawn()?)
        });
        let child = started
            .join()
            .map_err(|_| anyhow!("the program's thread failed"))??;
        let pid = Pid::from_child(&child);
        let running = Running {
            child,
            before,
            folder,
        };
        rustix::process::setpriority_process(Some(pid), NICENESS)?;
        // When memory runs out, the kernel ends the browser before the relay.
        std::fs::write(
            format!("/proc/{}/oom_score_adj", pid.as_raw_nonzero()),
            "1000",
        )?;
        let (sender, ended) = mpsc::channel();
        std::thread::spawn(move || {
            while ended.recv_timeout(CHECK_INTERVAL) == Err(RecvTimeoutError::Timeout) {
                // What cannot be measured is not left running.
                let excess = running.excess().unwrap_or(Some("measurements"));
                if let Some(what) = excess {
                    tracing::warn!(
                        "ended a program of Express, because it went over its {what} limit"
                    );
                    return;
                }
            }
        });
        Ok(Self { _running: sender })
    }
}

/// The browser's processes. Dropping this ends them, which takes a few milliseconds.
struct Running {
    child: Child,
    /// The disk and the machine's shared memory before the program started, if it can use any.
    before: Option<(StatVfs, u64)>,
    /// Last, so that it is deleted once the processes are gone.
    folder: Folder,
}

impl Running {
    /// The limit that the browser has gone over, if any.
    fn excess(&self) -> Result<Option<&'static str>> {
        let (threads, bytes) = group_use(self.child.id())?;
        if threads == 0 {
            // Until it is waited for, even an ended program shows.
            bail!("the program cannot be seen");
        }
        if threads > MAX_THREADS {
            return Ok(Some("process"));
        }
        if bytes > MAX_BYTES {
            return Ok(Some("memory"));
        }
        let Some((disk_before, shared_before)) = &self.before else {
            return Ok(None);
        };
        let disk = rustix::fs::statvfs(&self.folder.0)?;
        let free = |disk: &StatVfs| disk.f_bfree * disk.f_frsize;
        // Not the free ones, which some file systems work out from the free space.
        let files = |disk: &StatVfs| disk.f_files.saturating_sub(disk.f_ffree);
        if free(disk_before).saturating_sub(free(&disk)) > MAX_DISK_BYTES
            || files(&disk).saturating_sub(files(disk_before)) > MAX_NEW_FILES
        {
            return Ok(Some("disk"));
        }
        let shared = shared_memory()?.saturating_sub(*shared_before);
        Ok((shared > MAX_BYTES).then_some("memory"))
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        // Until it is waited for, its number belongs to no other process.
        let _ = rustix::process::kill_process_group(Pid::from_child(&self.child), Signal::KILL);
        let _ = self.child.wait();
    }
}

/// Bytes of shared memory in use on the whole machine.
fn shared_memory() -> Result<u64> {
    let memory = std::fs::read_to_string("/proc/meminfo")?;
    let line = memory.lines().find_map(|l| l.strip_prefix("Shmem:"));
    let kilobytes = line.and_then(|l| l.split_whitespace().next()?.parse::<u64>().ok());
    Ok(kilobytes.context("no measure of shared memory")? * 1024)
}

/// How many threads a process group has, and how much memory that is not a file's.
fn group_use(group: u32) -> Result<(u64, u64)> {
    let group = group.to_string();
    let (mut threads, mut bytes) = (0, 0);
    for entry in std::fs::read_dir("/proc")? {
        let path = entry?.path();
        // Anything that is not a process, or no longer one, has no such file.
        let Ok(stat) = std::fs::read(path.join("stat")) else {
            continue;
        };
        // A program chooses its own name, which stands in brackets and need not be text.
        let stat = String::from_utf8_lossy(&stat);
        let after_name = stat.rsplit_once(')').map_or("", |(_, rest)| rest);
        let fields: Vec<_> = after_name.split_whitespace().collect();
        if fields.get(2) != Some(&&*group) {
            continue;
        }
        threads += fields.get(17).and_then(|n| n.parse().ok()).unwrap_or(1);
        let status = std::fs::read(path.join("status")).unwrap_or_default();
        let kilobytes = String::from_utf8_lossy(&status)
            .lines()
            .filter(|l| l.starts_with("RssAnon:") || l.starts_with("RssShmem:"))
            .filter_map(|l| l.split_whitespace().nth(1)?.parse::<u64>().ok())
            .sum::<u64>();
        bytes += kilobytes * 1024;
    }
    Ok((threads, bytes))
}

/// The browser's folder, deleted when dropped.
struct Folder(PathBuf);

impl Drop for Folder {
    fn drop(&mut self) {
        // The browser's other processes end a moment after it, and may write until then.
        for _ in 0..20 {
            match std::fs::remove_dir_all(&self.0) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                _ => return,
            }
        }
    }
}

fn file_rules(program: &Path, folder: &Path, files: Files) -> Result<RulesetCreated> {
    let abi = ABI::V3;
    let read = AccessFs::from_read(abi);
    let mut rules = Ruleset::default()
        .set_compatibility(CompatLevel::HardRequirement)
        .handle_access(AccessFs::from_all(abi))?
        .create()?;
    let own = program.parent().context("the program has no folder")?;
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let relay_folders = [std::env::current_dir().ok(), home];
    if relay_folders.iter().flatten().any(|f| f.starts_with(own)) {
        bail!("the program needs a folder of its own, because it can read all of that folder");
    }
    let readable = READABLE.iter().map(Path::new).chain([own]);
    for path in readable {
        let Ok(fd) = PathFd::new(path) else { continue };
        let access = if path.is_dir() {
            read
        } else {
            AccessFs::ReadFile.into()
        };
        rules = rules.add_rule(PathBeneath::new(fd, access))?;
    }
    for path in DEVICES {
        let access = AccessFs::ReadFile | AccessFs::WriteFile;
        rules = rules.add_rule(PathBeneath::new(PathFd::new(path)?, access))?;
    }
    if files == Files::ReadOnly {
        return Ok(rules);
    }
    // Nothing the program writes can be run.
    let write = AccessFs::from_all(abi) & !AccessFs::Execute;
    Ok(rules.add_rule(PathBeneath::new(PathFd::new(folder)?, write))?)
}

/// On x86-64 the same call also answers to a second number, meant for programs with 32-bit pointers.
fn numbers(call: i64) -> impl Iterator<Item = i64> {
    let alias = cfg!(target_arch = "x86_64").then_some(call | 0x4000_0000);
    std::iter::once(call).chain(alias)
}

fn system_call_filters(files: Files) -> Result<[BpfProgram; 2]> {
    let on_argument = |argument, op, value| -> Result<SeccompRule> {
        let condition = SeccompCondition::new(argument, SeccompCmpArgLen::Dword, op, value)?;
        Ok(SeccompRule::new(vec![condition])?)
    };
    let on_first_argument = |op, value| on_argument(0, op, value);
    let of_others = vec![on_first_argument(SeccompCmpOp::Ne, 0)?];
    // Limits may be changed for the caller only, not for the relay, and memory dumps stay off.
    let dumps = Resource::Core as u64;
    let mut limits = of_others.clone();
    limits.push(on_argument(1, SeccompCmpOp::Eq, dumps)?);
    let mut new_namespace = Vec::new();
    for flag in [
        libc::CLONE_NEWUSER,
        libc::CLONE_NEWNS,
        libc::CLONE_NEWNET,
        libc::CLONE_NEWPID,
        // Would make the relay the parent, which never collects such a child.
        libc::CLONE_PARENT,
    ] {
        let flag = u64::from(flag.cast_unsigned());
        new_namespace.push(on_first_argument(SeccompCmpOp::MaskedEq(flag), flag)?);
    }
    // Having the kernel send a signal, of any kind and to any process of the same user, when a
    // pipe or socket is ready.
    let is_command = |c: i32| on_argument(1, SeccompCmpOp::Eq, u64::from(c.cast_unsigned()));
    let signal_owner = [libc::F_SETOWN, F_SETSIG, F_SETOWN_EX].map(is_command);
    let signal_owner = signal_owner.into_iter().collect::<Result<Vec<_>>>()?;
    let socket_owner = [FIOSETOWN, SIOCSPGRP].map(is_command);
    let socket_owner = socket_owner.into_iter().collect::<Result<Vec<_>>>()?;
    // Would hide the process from the relay's measurements where `/proc` shows only one's own.
    let hiding = vec![on_first_argument(SeccompCmpOp::Eq, PR_SET_DUMPABLE)?];
    // Pairs of connected streams only. Datagrams can be sent to any address, connected or not.
    let kind = |k: i32| {
        let k = u64::from(k.cast_unsigned());
        on_argument(1, SeccompCmpOp::MaskedEq(0xf), k)
    };
    let family = u64::from(libc::AF_UNIX.cast_unsigned());
    let other_pairs = vec![
        on_first_argument(SeccompCmpOp::Ne, family)?,
        kind(libc::SOCK_DGRAM)?,
        kind(libc::SOCK_RAW)?,
    ];
    let mut refused: BTreeMap<i64, Vec<SeccompRule>> = BTreeMap::new();
    let calls = FORBIDDEN.into_iter().chain(FORBIDDEN_OLD);
    let calls = calls.map(|call| (call, vec![]));
    let conditional = [
        (libc::SYS_prlimit64, limits),
        (
            libc::SYS_setrlimit,
            vec![on_first_argument(SeccompCmpOp::Eq, dumps)?],
        ),
        (libc::SYS_sched_setaffinity, of_others.clone()),
        (libc::SYS_sched_setscheduler, of_others.clone()),
        (libc::SYS_sched_setparam, of_others.clone()),
        (libc::SYS_sched_setattr, of_others),
        (libc::SYS_clone, new_namespace),
        (libc::SYS_fcntl, signal_owner),
        (libc::SYS_ioctl, socket_owner),
        (libc::SYS_socketpair, other_pairs),
        (libc::SYS_prctl, hiding),
    ];
    for (call, rules) in calls.chain(conditional) {
        refused.extend(numbers(call).map(|n| (n, rules.clone())));
    }
    // Calls that programs with 32-bit pointers make under numbers of their own, `ptrace` among them.
    if cfg!(target_arch = "x86_64") {
        refused.extend((0x4000_0000 + 512..0x4000_0000 + 548).map(|n| (n, vec![])));
    }
    if files == Files::ReadOnly {
        // Memory that programs share. One can hold it without it showing as its own, and here
        // nothing measures the machine's.
        let shared = libc::MAP_SHARED | libc::MAP_ANONYMOUS;
        let shared = u64::from(shared.cast_unsigned());
        let rule = on_argument(3, SeccompCmpOp::MaskedEq(shared), shared)?;
        refused.extend(numbers(libc::SYS_mmap).map(|n| (n, vec![rule.clone()])));
    }
    // Its flags are out of a filter's reach. Reported as missing, so that callers use `clone`.
    let missing = numbers(libc::SYS_clone3).map(|n| (n, vec![])).collect();
    let filter = |rules, errno: i32| -> Result<BpfProgram> {
        let action = SeccompAction::Errno(errno.cast_unsigned());
        let arch = std::env::consts::ARCH.try_into()?;
        Ok(SeccompFilter::new(rules, SeccompAction::Allow, action, arch)?.try_into()?)
    };
    Ok([
        filter(refused, libc::EPERM)?,
        filter(missing, libc::ENOSYS)?,
    ])
}
