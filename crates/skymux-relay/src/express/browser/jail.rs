//! Starts the browser so that a page which takes it over gains next to nothing.
//!
//! The browser runs a stranger's code next to the relay's secrets. It cannot open a socket of any
//! kind, so it reaches no network and no local service. It can read only programs, libraries and
//! fonts, and write only to a folder of its own. It cannot see, signal or trace other processes.
//! The kernel enforces all of it, for the browser and everything it starts, and without privileges.

use anyhow::{anyhow, bail, Context, Result};
use command_fds::{CommandFdExt, FdMapping};
use landlock::{
    Access, AccessFs, CompatLevel, Compatible, PathBeneath, PathFd, Ruleset, RulesetAttr,
    RulesetCreated, RulesetCreatedAttr, RulesetStatus, ABI,
};
use rustix::process::{Pid, Resource, Rlimit, Signal};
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
use std::time::Duration;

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
/// Private memory for each of the browser's processes. An ordinary page uses under 100 MB.
const MAX_PROCESS_BYTES: u64 = 512 * 1024 * 1024;
/// Behind the relay's own work, which carries everyone's traffic.
const NICENESS: i32 = 10;

/// System calls that a browser with no network, no children to trace and nothing to mount does
/// not need: ways out of the jail, and corners of the kernel where escapes are found.
const FORBIDDEN: [i64; 35] = [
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
];

/// A running browser. Dropping it ends every process it started and deletes its folder.
pub(super) struct Jailed {
    child: Option<Child>,
    folder: PathBuf,
}

impl Jailed {
    /// Start `program`, which reads commands from file descriptor 3 and answers on 4.
    pub(super) fn start(
        program: &Path,
        args: &[String],
        folder: PathBuf,
        commands: PipeReader,
        answers: PipeWriter,
    ) -> Result<Self> {
        // Canonical, because the rules apply to where a link leads.
        let program = program.canonicalize().context("no browser there")?;
        std::fs::create_dir(&folder).context("no folder for the browser")?;
        let mut jailed = Self {
            child: None,
            folder,
        };
        let mut command = Command::new(&program);
        command
            .args(args)
            .env_clear()
            .env("HOME", &jailed.folder)
            .env("TMPDIR", &jailed.folder)
            .current_dir(&jailed.folder)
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
        let rules = file_rules(&program, &jailed.folder)?;
        let filters = system_call_filters()?;
        let confine = move || {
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
            let status = rules.restrict_self()?;
            if status.ruleset != RulesetStatus::FullyEnforced || !status.no_new_privs {
                bail!("this kernel cannot confine files (it needs Landlock, Linux 6.2 or later)");
            }
            Ok(command.spawn()?)
        });
        let child = started
            .join()
            .map_err(|_| anyhow!("the browser's thread failed"))??;
        let pid = Pid::from_child(&child);
        jailed.child = Some(child);
        let limit = Rlimit {
            current: Some(MAX_PROCESS_BYTES),
            maximum: Some(MAX_PROCESS_BYTES),
        };
        rustix::process::prlimit(Some(pid), Resource::Data, limit)?;
        rustix::process::setpriority_process(Some(pid), NICENESS)?;
        // When memory runs out, the kernel ends the browser before the relay.
        std::fs::write(
            format!("/proc/{}/oom_score_adj", pid.as_raw_nonzero()),
            "1000",
        )?;
        Ok(jailed)
    }
}

impl Drop for Jailed {
    fn drop(&mut self) {
        let child = self.child.take();
        let folder = std::mem::take(&mut self.folder);
        if let Some(child) = &child {
            let _ = rustix::process::kill_process_group(Pid::from_child(child), Signal::KILL);
        }
        // Waiting takes a few milliseconds, which an async worker must not spend.
        std::thread::spawn(move || {
            if let Some(mut child) = child {
                let _ = child.wait();
            }
            // The browser's other processes end a moment after it, and may write until then.
            for _ in 0..20 {
                match std::fs::remove_dir_all(&folder) {
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    _ => return,
                }
            }
        });
    }
}

fn file_rules(program: &Path, folder: &Path) -> Result<RulesetCreated> {
    let abi = ABI::V3;
    let read = AccessFs::from_read(abi);
    let mut rules = Ruleset::default()
        .set_compatibility(CompatLevel::HardRequirement)
        .handle_access(AccessFs::from_all(abi))?
        .create()?;
    let own = program.parent().context("the browser has no folder")?;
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
    // Nothing the browser writes can be run.
    let write = AccessFs::from_all(abi) & !AccessFs::Execute;
    Ok(rules.add_rule(PathBeneath::new(PathFd::new(folder)?, write))?)
}

/// On x86-64 the same call also answers to a second number, meant for programs with 32-bit pointers.
fn numbers(call: i64) -> impl Iterator<Item = i64> {
    let alias = cfg!(target_arch = "x86_64").then_some(call | 0x4000_0000);
    std::iter::once(call).chain(alias)
}

fn system_call_filters() -> Result<[BpfProgram; 2]> {
    let on_first_argument = |op, value| -> Result<SeccompRule> {
        let condition = SeccompCondition::new(0, SeccompCmpArgLen::Dword, op, value)?;
        Ok(SeccompRule::new(vec![condition])?)
    };
    // Limits may be changed for the caller only, not for the relay.
    let of_others = vec![on_first_argument(SeccompCmpOp::Ne, 0)?];
    let mut new_namespace = Vec::new();
    for flag in [
        libc::CLONE_NEWUSER,
        libc::CLONE_NEWNS,
        libc::CLONE_NEWNET,
        libc::CLONE_NEWPID,
    ] {
        let flag = u64::from(flag.cast_unsigned());
        new_namespace.push(on_first_argument(SeccompCmpOp::MaskedEq(flag), flag)?);
    }
    let mut refused: BTreeMap<i64, Vec<SeccompRule>> = BTreeMap::new();
    let calls = FORBIDDEN.map(|call| (call, vec![]));
    let conditional = [
        (libc::SYS_prlimit64, of_others),
        (libc::SYS_clone, new_namespace),
    ];
    for (call, rules) in calls.into_iter().chain(conditional) {
        refused.extend(numbers(call).map(|n| (n, rules.clone())));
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
