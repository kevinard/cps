use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    fs::{self, File},
    io::{self, IsTerminal, PipeReader, Read, Seek, Write},
    os::{
        fd::AsRawFd,
        unix::{fs::PermissionsExt, process::CommandExt},
    },
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
};

use anyhow::{Context, Result, ensure};
use libseccomp::{ScmpAction, ScmpFilterContext, ScmpSyscall, scmp_cmp};
use rustix::io::{FdFlags, fcntl_setfd};

use super::BuildRecipe;
use crate::parallel;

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
/// above stderr on exec. Builds pass `RLIM_INFINITY` to keep the inherited
/// file size limit. For use in `pre_exec`, so it makes only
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
    // In memory, since a confined caller may have no writable /tmp.
    let mut file = File::from(rustix::fs::memfd_create(
        "cps-seccomp",
        rustix::fs::MemfdFlags::CLOEXEC,
    )?);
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

/// The writable scratch directories of a sandbox run.
const SCRATCH: [&str; 3] = ["build", "tmp", "run"];

/// A temporary directory that sandboxed programs write into, removed with
/// [`remove_tree`] when dropped.
pub(crate) struct WorkTree(PathBuf);

impl WorkTree {
    /// A new directory in `$TMPDIR`, so the host decides whether build work
    /// lives on disk or in RAM, and how much room it has.
    pub(crate) fn new() -> io::Result<Self> {
        Self::new_in(&std::env::temp_dir(), ".cps-build-")
    }

    fn new_in(parent: &Path, prefix: &str) -> io::Result<Self> {
        let path = tempfile::Builder::new()
            .prefix(prefix)
            .tempdir_in(parent)?
            .keep();
        Ok(Self(path))
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for WorkTree {
    fn drop(&mut self) {
        let _ = remove_tree(&self.0);
    }
}

/// Empty scratch directories for one sandbox run, in its work directory.
fn scratch(work: &Path) -> Result<WorkTree> {
    let scratch = WorkTree::new_in(work, "scratch-").context("creating build scratch directory")?;
    for name in SCRATCH {
        fs::create_dir(scratch.path().join(name))?;
    }
    Ok(scratch)
}

/// Remove a tree that a sandboxed program wrote, including directories it
/// left without write or search permission, as Go's module cache and overlay
/// work directories do.
///
/// Toolchains have tens of thousands of files, so directories are emptied in
/// parallel, one level at a time. No sandboxed program may still be running.
pub(crate) fn remove_tree(path: &Path) -> Result<()> {
    // Never empty the directory that a symlink in place of the tree points to.
    if !fs::symlink_metadata(path)?.is_dir() {
        return Ok(fs::remove_file(path)?);
    }
    let mut levels = vec![vec![path.to_owned()]];
    while let Some(level) = levels.last().filter(|level| !level.is_empty()) {
        let below = parallel::map(level, |dir| {
            if fs::symlink_metadata(dir)?.permissions().mode() & 0o700 != 0o700 {
                fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
            }
            let mut children = Vec::new();
            for entry in fs::read_dir(dir)? {
                let entry = entry?;
                if entry.file_type()?.is_dir() {
                    children.push(entry.path());
                } else {
                    fs::remove_file(entry.path())?;
                }
            }
            Ok(children)
        })?;
        levels.push(below.into_iter().flatten().collect());
    }
    for level in levels.iter().rev() {
        parallel::map(level, |dir| Ok(fs::remove_dir(dir)?))?;
    }
    Ok(())
}

/// Run MODE in the sandbox of RECIPE on the root TOOLCHAIN, with the restrictions in ALLOWED
/// lifted: the recipe's own allowances for its script, none for steps that
/// CPS adds, such as stripping.
///
/// CPS bounds neither time nor resources: the host runs it under the limits
/// it wants. Every process of the build lives in the sandbox's PID namespace,
/// which dies with CPS, so killing CPS ends the whole build.
pub(super) fn run(
    work: &Path,
    toolchain: &Path,
    output: &Path,
    recipe: &BuildRecipe,
    allowed: &BTreeSet<Allowance>,
    jobs: u32,
    mode: Mode<'_>,
) -> Result<ExitStatus> {
    let epoch = recipe.epoch;
    let terminal = matches!(mode, Mode::Develop { .. }) && io::stdin().is_terminal();
    let scratch = scratch(work)?;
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
        .arg(toolchain)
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
    for name in SCRATCH {
        command
            .arg("--bind")
            .arg(scratch.path().join(name))
            .arg(format!("/{name}"));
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
    for (key, value) in environment(toolchain, &reserved)? {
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
    // SAFETY: the closure runs between fork and exec and makes only
    // async-signal-safe system calls; it allocates nothing.
    unsafe {
        command.pre_exec(move || {
            limit_child(libc::RLIM_INFINITY)?;
            fcntl_setfd(&filter, FdFlags::empty())?;
            Ok(())
        });
    }
    let child = command
        .spawn()
        .context("starting rootless bubblewrap build")?;
    drop(command);
    let status = monitor(child, logs);
    drop(scratch);
    status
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

fn monitor(mut child: Child, logs: Option<PipeReader>) -> Result<ExitStatus> {
    let copied = logs.map_or(Ok(()), |mut logs| {
        relay_logs(&mut logs, &mut io::stderr().lock())
    });
    if copied.is_err() {
        let _ = child.kill();
    }
    let status = child.wait();
    copied.context("relaying build logs")?;
    Ok(status?)
}

/// Copy build output to OUTPUT, replacing control and non-ASCII bytes so a
/// build cannot drive the operator's terminal.
fn relay_logs(input: &mut impl Read, output: &mut impl Write) -> io::Result<()> {
    let mut buffer = [0u8; 8192];
    loop {
        let length = input.read(&mut buffer)?;
        if length == 0 {
            return Ok(());
        }
        for byte in &mut buffer[..length] {
            if !byte.is_ascii_graphic() && !matches!(*byte, b' ' | b'\t' | b'\n') {
                *byte = b'?';
            }
        }
        output.write_all(&buffer[..length])?;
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
    fn remove_tree_opens_closed_directories_and_keeps_symlink_targets() -> Result<()> {
        let work = tempfile::tempdir()?;
        let outside = work.path().join("outside");
        fs::create_dir(&outside)?;
        fs::write(outside.join("kept"), "")?;
        let tree = work.path().join("tree");
        fs::create_dir_all(tree.join("a/b/c"))?;
        fs::write(tree.join("a/b/file"), "")?;
        std::os::unix::fs::symlink(&outside, tree.join("a/link"))?;
        for closed in ["a/b", "a"] {
            fs::set_permissions(tree.join(closed), fs::Permissions::from_mode(0o000))?;
        }
        remove_tree(&tree)?;
        assert!(!tree.try_exists()?);
        assert!(outside.join("kept").try_exists()?);
        assert!(remove_tree(&tree).is_err());
        Ok(())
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
