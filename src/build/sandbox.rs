use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    fs::File,
    io::{self, IsTerminal, PipeReader, Read, Seek, Write},
    os::{fd::AsRawFd, unix::process::CommandExt},
    path::Path,
    process::{Child, Command, ExitStatus, Stdio},
    sync::mpsc::{self, RecvTimeoutError},
    thread,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use libseccomp::{ScmpAction, ScmpFilterContext, ScmpSyscall, scmp_cmp};
use rustix::{
    io::{Errno, FdFlags, fcntl_setfd},
    process::{Pid, PidfdFlags, Signal, pidfd_open, pidfd_send_signal},
};

use super::{
    BuildRecipe, BuildWorker,
    cgroup::{self, Cgroup},
};

/// Socket families that a recipe can allow by name. UNIX sockets are always
/// allowed. The build's network namespace has only a loopback interface, so
/// none of these reaches anything outside the sandbox.
const SOCKETS: [(&str, libc::c_int, Option<libc::c_int>); 3] = [
    ("inet", libc::AF_INET, None),
    ("inet6", libc::AF_INET6, None),
    ("netlink-route", libc::AF_NETLINK, Some(libc::NETLINK_ROUTE)),
];

/// System calls that a build cannot make unless its recipe allows them.
const SYSCALLS: [&str; 13] = [
    "bpf",
    "perf_event_open",
    "userfaultfd",
    "add_key",
    "keyctl",
    "request_key",
    "ptrace",
    "process_vm_readv",
    "process_vm_writev",
    "pidfd_getfd",
    // io_uring can create sockets without going through the socket system
    // call. Denied, it fails with ENOSYS so that programs fall back.
    "io_uring_setup",
    "io_uring_enter",
    "io_uring_register",
];

/// A default restriction of the build sandbox that a recipe lifts by naming
/// it in its `sandbox` block: `socket:FAMILY`, `syscall:NAME`, or
/// `user-namespaces`. The isolation boundary itself cannot be lifted: the
/// private namespaces with a loopback-only network, the read-only toolchain
/// and sources, the dropped capabilities, and the unprivileged user.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum Allowance {
    Socket(&'static str),
    Syscall(&'static str),
    UserNamespaces,
}

impl std::str::FromStr for Allowance {
    type Err = anyhow::Error;

    fn from_str(name: &str) -> Result<Self> {
        let known = if let Some(family) = name.strip_prefix("socket:") {
            SOCKETS
                .iter()
                .find(|(known, ..)| *known == family)
                .map(|(known, ..)| Self::Socket(known))
        } else if let Some(call) = name.strip_prefix("syscall:") {
            SYSCALLS
                .iter()
                .find(|known| **known == call)
                .map(|known| Self::Syscall(known))
        } else {
            (name == "user-namespaces").then_some(Self::UserNamespaces)
        };
        known.with_context(|| {
            format!(
                "unknown sandbox allowance {name:?}; expected socket:{{{}}}, syscall:{{{}}}, or user-namespaces",
                SOCKETS.map(|(name, ..)| name).join(","),
                SYSCALLS.join(",")
            )
        })
    }
}

/// The seccomp policy of a build, with the default restrictions that its
/// recipe does not lift.
pub(crate) fn filter(terminal: bool, allowed: &BTreeSet<Allowance>) -> Result<File> {
    policy(terminal, Some(allowed))
}

/// The seccomp policy of trigger handlers. A live handler runs as root
/// over the image's read-only files, and a read-only mount does not stop
/// connect() to a UNIX socket, so handlers cannot create a socket that
/// could address one. Connected stream and sequenced-packet pairs remain.
///
/// A live handler also keeps the file ownership capabilities in the initial
/// user namespace, so it may not create or enter namespaces, where it would
/// gain every capability, or touch mounts, where it could undo the read-only
/// view of the image.
pub(crate) fn trigger_filter() -> Result<File> {
    policy(false, None)
}

/// Mount and namespace system calls that no trigger handler may make.
const TRIGGER_SYSCALLS: [&str; 12] = [
    "mount",
    "umount2",
    "mount_setattr",
    "move_mount",
    "open_tree",
    "fsopen",
    "fsmount",
    "fsconfig",
    "fspick",
    "pivot_root",
    "setns",
    "unshare",
];

/// Flags that make `clone` create a namespace.
const NAMESPACE_FLAGS: [libc::c_int; 7] = [
    libc::CLONE_NEWUSER,
    libc::CLONE_NEWNS,
    libc::CLONE_NEWPID,
    libc::CLONE_NEWNET,
    libc::CLONE_NEWUTS,
    libc::CLONE_NEWIPC,
    libc::CLONE_NEWCGROUP,
];

/// Limit core dumps and file sizes, and close every inherited descriptor
/// above stderr on exec. For use in `pre_exec`, so it makes only
/// async-signal-safe system calls.
pub(crate) fn limit_child(file_bytes: u64) -> io::Result<()> {
    for (resource, limit) in [(libc::RLIMIT_CORE, 0), (libc::RLIMIT_FSIZE, file_bytes)] {
        let mut inherited = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: `inherited` is a valid rlimit for the kernel to fill.
        if unsafe { libc::getrlimit(resource, &mut inherited) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let limit = libc::rlimit {
            rlim_cur: inherited.rlim_cur.min(limit),
            rlim_max: inherited.rlim_max.min(limit),
        };
        // SAFETY: `limit` is a valid rlimit that only lowers the inherited one.
        if unsafe { libc::setrlimit(resource, &limit) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    // SAFETY: marking descriptors close-on-exec touches no memory.
    if unsafe { libc::close_range(3, u32::MAX, libc::CLOSE_RANGE_CLOEXEC as _) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// A build (`Some` allowances) may create UNIX sockets and the families its
/// recipe allows; a trigger handler (`None`) may create no socket. Both are
/// denied the system calls in `SYSCALLS`, except those a build's recipe
/// allows.
fn policy(terminal: bool, build: Option<&BTreeSet<Allowance>>) -> Result<File> {
    let mut rules = ScmpFilterContext::new(ScmpAction::Allow)?;
    let denied = ScmpAction::Errno(libc::EPERM);
    let none = BTreeSet::new();
    if let Some(allowed) = build {
        let socket = ScmpSyscall::from_name("socket")?;
        let lifted = SOCKETS
            .iter()
            .filter(|(name, ..)| allowed.contains(&Allowance::Socket(name)));
        let mut families = vec![libc::AF_UNIX];
        families.extend(lifted.clone().map(|(_, family, _)| *family));
        // A rule compares an argument once, so deny the families below the
        // largest one allowed one by one, and every family above it.
        let largest = *families.iter().max().unwrap_or(&libc::AF_UNIX);
        for family in (0..largest).filter(|family| !families.contains(family)) {
            rules.add_rule_conditional(denied, socket, &[scmp_cmp!($arg0 == family as u64)])?;
        }
        rules.add_rule_conditional(denied, socket, &[scmp_cmp!($arg0 > largest as u64)])?;
        for (_, family, protocol) in lifted {
            if let Some(protocol) = protocol {
                rules.add_rule_conditional(
                    denied,
                    socket,
                    &[
                        scmp_cmp!($arg0 == *family as u64),
                        scmp_cmp!($arg2 != *protocol as u64),
                    ],
                )?;
            }
        }
    } else {
        for syscall in TRIGGER_SYSCALLS {
            rules.add_rule(denied, ScmpSyscall::from_name(syscall)?)?;
        }
        let clone = ScmpSyscall::from_name("clone")?;
        for flag in NAMESPACE_FLAGS {
            let flag = flag as u64;
            rules.add_rule_conditional(denied, clone, &[scmp_cmp!($arg0 & flag == flag)])?;
        }
        // Seccomp cannot read clone3's flags, which it passes in memory.
        // ENOSYS makes the C library fall back to clone.
        rules.add_rule(
            ScmpAction::Errno(libc::ENOSYS),
            ScmpSyscall::from_name("clone3")?,
        )?;
        rules.add_rule(denied, ScmpSyscall::from_name("socket")?)?;
        // A datagram socket from a pair can still send to any address.
        rules.add_rule_conditional(
            denied,
            ScmpSyscall::from_name("socketpair")?,
            &[scmp_cmp!($arg1 & 0xf == libc::SOCK_DGRAM as u64)],
        )?;
    }
    rules.add_rule_conditional(
        denied,
        ScmpSyscall::from_name("socketpair")?,
        &[scmp_cmp!($arg0 != libc::AF_UNIX as u64)],
    )?;
    let allowed = build.unwrap_or(&none);
    for syscall in SYSCALLS
        .iter()
        .filter(|syscall| !allowed.contains(&Allowance::Syscall(syscall)))
    {
        let action = if syscall.starts_with("io_uring_") {
            ScmpAction::Errno(libc::ENOSYS)
        } else {
            denied
        };
        rules.add_rule(action, ScmpSyscall::from_name(syscall)?)?;
    }
    if terminal {
        // The developer shell can share the user's controlling terminal.
        for request in [libc::TIOCSTI as u32, libc::TIOCLINUX as u32] {
            rules.add_rule_conditional(
                denied,
                ScmpSyscall::from_name("ioctl")?,
                &[scmp_cmp!($arg1 & (u32::MAX as u64) == u64::from(request))],
            )?;
        }
    }
    let mut file = tempfile::tempfile()?;
    rules.export_bpf(&file)?;
    file.rewind()?;
    ensure!(
        file.as_raw_fd() >= 3,
        "build requires open standard descriptors"
    );
    Ok(file)
}

pub(super) enum Mode<'a> {
    /// Run a script noninteractively, such as the recipe script or the strip step.
    Build { script: &'a Path },
    Develop {
        workspace: Option<&'a Path>,
        command: &'a [OsString],
    },
}

/// Run MODE in the sandbox of RECIPE, with the restrictions in ALLOWED
/// lifted: the recipe's own allowances for its script, none for steps that
/// CPS adds, such as stripping.
pub(super) fn run(
    work: &Path,
    output: &Path,
    recipe: &BuildRecipe,
    allowed: &BTreeSet<Allowance>,
    worker: &BuildWorker,
    jobs: u32,
    mode: Mode<'_>,
) -> Result<ExitStatus> {
    let epoch = recipe.epoch;
    let terminal = matches!(mode, Mode::Develop { .. }) && io::stdin().is_terminal();
    let group = worker.cgroup.as_ref().map(Cgroup::create).transpose()?;
    let enter = group.as_ref().map(Cgroup::processes).transpose()?;
    let killer = group.as_ref().map(Cgroup::killer).transpose()?;
    let filter = filter(terminal, allowed).context("creating seccomp build policy")?;
    let mut command = Command::new("/usr/bin/bwrap");
    command
        .env_clear()
        .args(["--unshare-all", "--unshare-user"])
        .args(
            (!allowed.contains(&Allowance::UserNamespaces))
                .then_some("--disable-userns")
                .as_slice(),
        )
        .args([
            "--cap-drop",
            "ALL",
            "--die-with-parent",
            "--hostname",
            "cps-build",
            "--uid",
            "1000",
            "--gid",
            "1000",
            "--clearenv",
            "--seccomp",
        ])
        .arg(filter.as_raw_fd().to_string())
        .arg("--ro-bind")
        .arg(work.join("toolchain"))
        .arg("/")
        .arg("--ro-bind")
        .arg(work.join("sources"))
        .arg("/sources")
        .arg("--ro-bind")
        .arg(match &mode {
            Mode::Build { script } => script.to_path_buf(),
            Mode::Develop { .. } => work.join("build.sh"),
        })
        .arg("/recipe/build.sh")
        .arg("--bind")
        .arg(output)
        .arg("/out")
        .args(["--proc", "/proc", "--dev", "/dev"]);
    for (path, size) in [
        ("/tmp", worker.scratch_bytes),
        ("/run", worker.scratch_bytes.min(64 << 20)),
        ("/build", worker.scratch_bytes),
    ] {
        command
            .arg("--size")
            .arg(size.to_string())
            .args(["--tmpfs", path]);
    }
    command.args(["--dir", "/build/home"]);
    if !terminal {
        command.arg("--new-session");
    }
    if let Mode::Develop {
        workspace: Some(workspace),
        ..
    } = &mode
    {
        command.args(["--bind"]).arg(workspace).args([
            "/build/workspace",
            "--chdir",
            "/build/workspace",
        ]);
    } else {
        command.args(["--chdir", "/build"]);
    }
    let epoch = epoch.to_string();
    // The job count is a worker property. It must never change the outputs,
    // and --check-reproducible repeats the build with a different count.
    let jobs = jobs.to_string();
    let makeflags = format!("-j{jobs}");
    let fixed = [
        ("PATH", "/usr/bin:/bin"),
        ("HOME", "/build/home"),
        ("USER", "builder"),
        ("LOGNAME", "builder"),
        ("HOSTNAME", "cps-build"),
        ("LC_ALL", "C"),
        ("LANG", "C"),
        ("TZ", "UTC"),
        ("TMPDIR", "/tmp"),
        ("SOURCE_DATE_EPOCH", &epoch),
        ("CPS_SOURCES", "/sources"),
        ("DESTDIR", "/out"),
        ("CPS_BUILD_JOBS", &jobs),
        ("MAKEFLAGS", &makeflags),
    ];
    let reserved: Vec<&str> = fixed.iter().map(|(key, _)| *key).collect();
    for (key, value) in environment(&work.join("toolchain"), &reserved)? {
        command.arg("--setenv").arg(key).arg(value);
    }
    for (key, value) in fixed {
        command.args(["--setenv", key, value]);
    }
    for (name, value) in &recipe.options {
        command
            .arg("--setenv")
            .arg(format!("CPS_BUILD_{name}"))
            .arg(value);
    }
    let logs = match mode {
        Mode::Build { .. } => {
            let (logs, writer) = io::pipe()?;
            command
                .args([
                    "--",
                    "/bin/sh",
                    "-eu",
                    "-c",
                    "umask 022; exec /bin/sh -eu /recipe/build.sh",
                ])
                .stdin(Stdio::null())
                .stdout(writer.try_clone()?)
                .stderr(writer);
            Some(logs)
        }
        Mode::Develop { command: args, .. } => {
            if terminal && let Some(term) = std::env::var_os("TERM") {
                command.args(["--setenv", "TERM"]).arg(term);
            }
            command.args([
                "--",
                "/bin/sh",
                "-c",
                "umask 022; exec \"$@\"",
                "cps-develop",
            ]);
            if args.is_empty() {
                command.args(["/bin/sh", "-i"]);
            } else {
                command.args(args);
            }
            None
        }
    };
    let file_bytes = worker.file_bytes;
    // SAFETY: the closure runs between fork and exec and makes only
    // async-signal-safe system calls; it allocates nothing.
    unsafe {
        command.pre_exec(move || {
            limit_child(file_bytes)?;
            if let Some(file) = &enter {
                // cgroup.procs treats 0 as the writing process. The fd is close-on-exec.
                let pid = b"0\n";
                let written = libc::write(file.as_raw_fd(), pid.as_ptr().cast(), pid.len());
                if written < 0 {
                    return Err(io::Error::last_os_error());
                }
                if written as usize != pid.len() {
                    return Err(io::ErrorKind::WriteZero.into());
                }
            }
            fcntl_setfd(&filter, FdFlags::empty())?;
            Ok(())
        });
    }
    let child = command
        .spawn()
        .context("starting rootless bubblewrap build")?;
    drop(command);
    let result = monitor(child, logs, worker, killer);
    if let Some(group) = group {
        let oom = group.oom_killed();
        group.finish()?;
        ensure!(!oom?, "isolated build exceeded its cgroup memory limit");
    }
    result
}

/// The toolchain file that sets defaults for the build environment.
pub(crate) const ENVIRONMENT: &str = "usr/lib/cps/build-environment";

/// The variables that the toolchain's `usr/lib/cps/build-environment` sets,
/// one `NAME=value` per line, taken literally; blank lines and lines that
/// start with `#` are ignored. The toolchain decides these defaults, such as
/// a `QUOTING_STYLE` for the coreutils it ships. CPS's own variables and
/// `CPS_BUILD_*` options cannot be set this way.
fn environment(toolchain: &Path, reserved: &[&str]) -> Result<Vec<(String, String)>> {
    let path = toolchain.join(ENVIRONMENT);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).with_context(|| format!("reading {ENVIRONMENT}")),
    };
    let mut variables = BTreeMap::new();
    for (number, line) in text.lines().enumerate() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let context = || format!("{ENVIRONMENT} line {}", number + 1);
        let (name, value) = line
            .split_once('=')
            .with_context(|| format!("{}: expected NAME=value", context()))?;
        ensure!(
            name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
                && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_'),
            "{}: invalid variable name {name:?}",
            context()
        );
        ensure!(
            !reserved.contains(&name) && !name.starts_with("CPS_BUILD_"),
            "{}: {name} is set by CPS",
            context()
        );
        ensure!(
            variables
                .insert(name.to_owned(), value.to_owned())
                .is_none(),
            "{}: {name} is set twice",
            context()
        );
    }
    Ok(variables.into_iter().collect())
}

fn monitor(
    mut child: Child,
    logs: Option<PipeReader>,
    worker: &BuildWorker,
    killer: Option<File>,
) -> Result<ExitStatus> {
    let (finished, watchdog) =
        match start_watchdog(&child, Duration::from_secs(worker.timeout_secs), killer) {
            Ok(watchdog) => watchdog,
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(error.context("starting build watchdog"));
            }
        };
    let copied = logs.map_or(Ok(()), |mut logs| {
        relay_logs(&mut logs, &mut io::stderr().lock(), worker.log_bytes)
    });
    if copied.is_err() {
        let _ = child.kill();
    }
    let status = child.wait();
    drop(finished);
    let expired = watchdog
        .join()
        .map_err(|_| anyhow::anyhow!("build watchdog panicked"))??;
    ensure!(
        !expired,
        "isolated build exceeded its {}-second deadline",
        worker.timeout_secs
    );
    copied.context("relaying build logs")?;
    Ok(status?)
}

fn start_watchdog(
    child: &Child,
    timeout: Duration,
    mut killer: Option<File>,
) -> Result<(mpsc::Sender<()>, thread::JoinHandle<io::Result<bool>>)> {
    let pid = Pid::from_raw(i32::try_from(child.id())?).context("invalid sandbox PID")?;
    let pidfd = pidfd_open(pid, PidfdFlags::empty())?;
    let (finished, receiver) = mpsc::channel::<()>();
    let watchdog = thread::Builder::new()
        .name("cps-build-watchdog".to_owned())
        .spawn(move || {
            if receiver.recv_timeout(timeout) == Err(RecvTimeoutError::Timeout) {
                let killed_group = killer.as_mut().map(cgroup::kill).transpose();
                let killed_process = pidfd_send_signal(&pidfd, Signal::KILL);
                killed_group?;
                return match killed_process {
                    Ok(()) | Err(Errno::SRCH) => Ok(true),
                    Err(error) => Err(error.into()),
                };
            }
            Ok(false)
        })?;
    Ok((finished, watchdog))
}

fn relay_logs(
    input: &mut impl Read,
    output: &mut impl Write,
    mut remaining: u64,
) -> io::Result<()> {
    let mut buffer = [0u8; 8192];
    let mut truncated = false;
    loop {
        let length = input.read(&mut buffer)?;
        if length == 0 {
            return Ok(());
        }
        let visible = (length as u64).min(remaining) as usize;
        for byte in &mut buffer[..visible] {
            if !byte.is_ascii_graphic() && !matches!(*byte, b' ' | b'\t' | b'\n') {
                *byte = b'?';
            }
        }
        output.write_all(&buffer[..visible])?;
        remaining -= visible as u64;
        if visible < length && !truncated {
            output.write_all(b"\n[cps: build log limit reached]\n")?;
            truncated = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(text: &str) -> Result<Vec<(String, String)>> {
        let toolchain = tempfile::tempdir()?;
        let path = toolchain.path().join(ENVIRONMENT);
        std::fs::create_dir_all(path.parent().context("no parent")?)?;
        std::fs::write(&path, text)?;
        environment(toolchain.path(), &["PATH", "DESTDIR"])
    }

    #[test]
    fn toolchain_environment_sets_literal_defaults() -> Result<()> {
        assert!(environment(tempfile::tempdir()?.path(), &[])?.is_empty());
        assert_eq!(
            read("# Coreutils\nQUOTING_STYLE=literal\n\nGREETING=a = b\n")?,
            [
                ("GREETING".to_owned(), "a = b".to_owned()),
                ("QUOTING_STYLE".to_owned(), "literal".to_owned()),
            ]
        );
        for invalid in [
            "PATH=/opt/bin",
            "CPS_BUILD_JOBS=1",
            "1NAME=x",
            "NAME",
            "A-B=x",
            "NAME=1\nNAME=2",
        ] {
            assert!(read(invalid).is_err(), "accepted {invalid:?}");
        }
        Ok(())
    }
}
