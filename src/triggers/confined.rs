//! Runs trigger handlers for a caller that is itself confined, such as a
//! service in a container whose Landlock domain refuses every mount.
//!
//! No namespace or mount is involved. Copies of the directories that hold the
//! outputs take their places in the image, the handler runs in a `chroot` of
//! the image under a Landlock domain that can write only to those copies, and
//! then the original directories return. CPS inspects the copies and publishes
//! declared outputs from them, as it does from Bubblewrap's overlays.
//!
//! Landlock does not cover the metadata of files outside the copies. The
//! check that ends every transaction finds such changes on managed paths.

use std::{
    collections::BTreeSet,
    fs::{self, File},
    io::{self, Read, Write as _},
    mem,
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::{
            fs::{MetadataExt, PermissionsExt},
            process::{CommandExt, ExitStatusExt},
        },
    },
    path::Path,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use rustix::{
    fs::{
        AtFlags, FileType, Mode, OFlags, RenameFlags, ResolveFlags, fstat, openat2, renameat_with,
        statat,
    },
    io::Errno,
};

use super::{Change, FILE_LIMIT, Trigger, change, environment, generated, kind, landlock};
use crate::{
    boot::etc_merge::copy_entry,
    image::{STATE_DIRECTORY, root::Root},
    model::validate_path,
};

/// Names the directories that copies replace. Written before the first one
/// moves, so that [`restore`] can finish after an interruption.
const BASES: &str = "bases.json";
const TEMPORARY: &str = "tmp";

fn copy_name(index: usize) -> String {
    format!("copy-{index}")
}

fn original_name(index: usize) -> String {
    format!("original-{index}")
}

/// Run a handler against copies of `bases`, which it leaves in `scratch` for
/// [`changes`].
pub(super) fn execute(
    root: &Root,
    scratch: &Path,
    bases: &[String],
    trigger: &Trigger,
    handler: &str,
    label: &str,
) -> Result<()> {
    let area = Root::open(scratch)?;
    let temporary = scratch.join(TEMPORARY);
    fs::create_dir(&temporary)?;
    fs::set_permissions(&temporary, fs::Permissions::from_mode(0o700))?;
    let mut writable = vec![File::open(&temporary)?];
    for (index, base) in bases.iter().enumerate() {
        let (parent, leaf) = parent(root, base)?;
        let copy = copy_name(index);
        copy_tree(&parent, leaf, area.as_file(), &copy, base)
            .with_context(|| format!("copying {base} for trigger {label}"))?;
        writable.push(area.dir(&copy)?);
    }
    let mut record = tempfile::NamedTempFile::new_in(scratch)?;
    record.write_all(&serde_json::to_vec(bases)?)?;
    record.as_file().sync_all()?;
    record.persist(scratch.join(BASES))?;
    area.as_file().sync_all()?;

    let result = (|| -> Result<()> {
        for (index, base) in bases.iter().enumerate() {
            let (parent, leaf) = parent(root, base)?;
            move_entry(&parent, leaf, area.as_file(), &original_name(index))?;
            move_entry(area.as_file(), &copy_name(index), &parent, leaf)?;
        }
        spawn(root, &writable, trigger, handler, label)
    })();
    restore(root, &area)?;
    result
}

/// Return the directories that an interrupted [`execute`] left in its scratch
/// directory to the image.
pub(super) fn restore(root: &Root, area: &Root) -> Result<()> {
    let bases: Vec<String> = match area.read_file(BASES) {
        Ok(bytes) => serde_json::from_slice(&bytes).context("reading replaced directories")?,
        Err(error) if error.downcast_ref::<Errno>() == Some(&Errno::NOENT) => return Ok(()),
        Err(error) => return Err(error),
    };
    for (index, base) in bases.iter().enumerate() {
        validate_path(base)?;
        let original = original_name(index);
        if kind(area, &original)?.is_none() {
            continue;
        }
        let (parent, leaf) = parent(root, base)?;
        // While the original is here, only the copy can be in its place.
        if kind(root, base)?.is_some() {
            move_entry(&parent, leaf, area.as_file(), &copy_name(index))?;
        }
        move_entry(area.as_file(), &original, &parent, leaf)
            .with_context(|| format!("restoring {base}"))?;
        parent.sync_all()?;
    }
    Ok(area.as_file().sync_all()?)
}

/// Whether [`restore`] has not finished, so that removing `scratch` would
/// lose directories of the image.
pub(super) fn holds_originals(scratch: &Path) -> Result<bool> {
    Ok(names(scratch)?
        .iter()
        .any(|name| name.starts_with("original-")))
}

fn parent<'a>(root: &Root, path: &'a str) -> Result<(File, &'a str)> {
    Ok(match path.rsplit_once('/') {
        Some((parent, leaf)) => (root.dir(parent)?, leaf),
        None => (root.as_file().try_clone()?, path),
    })
}

fn move_entry(from: &File, name: &str, to: &File, new: &str) -> Result<()> {
    renameat_with(from, name, to, new, RenameFlags::NOREPLACE)
        .with_context(|| format!("moving {name} to {new}"))
}

fn copy_tree(source: &File, name: &str, target: &File, leaf: &str, path: &str) -> Result<()> {
    copy_entry(source, name, target, leaf, path)?;
    let info = statat(source, name, AtFlags::SYMLINK_NOFOLLOW)?;
    if FileType::from_raw_mode(info.st_mode) != FileType::Directory {
        return Ok(());
    }
    let from = Root::fd_path(source).join(name);
    let (source, target) = (
        File::open(&from)?,
        File::open(Root::fd_path(target).join(leaf))?,
    );
    for name in names(&from)? {
        copy_tree(&source, &name, &target, &name, &format!("{path}/{name}"))?;
    }
    Ok(())
}

fn names(directory: &Path) -> Result<BTreeSet<String>> {
    fs::read_dir(directory)?
        .map(|entry| {
            entry?
                .file_name()
                .into_string()
                .map_err(|name| anyhow::anyhow!("non-UTF-8 name {name:?}"))
        })
        .collect()
}

/// Turn what a handler did to the copies of `bases` into changes, refusing
/// every change that is not a declared output of the trigger.
pub(super) fn changes(
    root: &Root,
    scratch: &Path,
    bases: &[String],
    trigger: &Trigger,
    others: &[&str],
) -> Result<Vec<Change>> {
    let mut changes = Vec::new();
    for (index, base) in bases.iter().enumerate() {
        let original = Root::fd_path(root.as_file()).join(base);
        let copy = scratch.join(copy_name(index));
        compare(
            root,
            &copy,
            Some(&original),
            base,
            trigger,
            others,
            &mut changes,
        )?;
    }
    Ok(changes)
}

/// Compare the directories `copy` and `original` of the image path `logical`.
/// `original` is `None` inside a directory that the handler created.
fn compare(
    root: &Root,
    copy: &Path,
    original: Option<&Path>,
    logical: &str,
    trigger: &Trigger,
    others: &[&str],
    changes: &mut Vec<Change>,
) -> Result<()> {
    let written = names(copy)?;
    let mut all = written.clone();
    if let Some(original) = original {
        all.extend(names(original)?);
    }
    for name in all {
        let path = format!("{logical}/{name}");
        validate_path(&path)?;
        let source = copy.join(&name);
        let before = match original.map(|original| original.join(&name)) {
            Some(before) => match fs::symlink_metadata(&before) {
                Ok(metadata) => Some((before, metadata)),
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                Err(error) => return Err(error.into()),
            },
            None => None,
        };
        let changed = |what: &str| -> Result<()> {
            ensure!(trigger.generates(&path), "{what} {path}");
            ensure!(
                !generated(others, &path),
                "{path} is also generated by another trigger"
            );
            Ok(())
        };
        if !written.contains(&name) {
            changed("removed")?;
            changes.push(Change::Remove { path });
            continue;
        }
        let metadata = fs::symlink_metadata(&source)?;
        let same = match &before {
            Some((before, old)) => {
                (old.mode(), old.uid(), old.gid())
                    == (metadata.mode(), metadata.uid(), metadata.gid())
                    && same_contents(before, &source, &metadata)?
            }
            None => false,
        };
        if !same {
            changed(if metadata.is_dir() && before.is_some() {
                "changed directory"
            } else {
                "wrote"
            })?;
            changes.push(change(
                root,
                path.clone(),
                source.clone(),
                &metadata,
                false,
            )?);
        }
        if metadata.is_dir() {
            let before = before
                .filter(|(_, old)| old.is_dir())
                .map(|(before, _)| before);
            compare(
                root,
                &source,
                before.as_deref(),
                &path,
                trigger,
                others,
                changes,
            )?;
        }
    }
    Ok(())
}

/// Whether two entries of the same type hold the same. A directory's entries
/// are compared on their own.
fn same_contents(left: &Path, right: &Path, metadata: &fs::Metadata) -> Result<bool> {
    if metadata.is_symlink() {
        return Ok(fs::read_link(left)? == fs::read_link(right)?);
    }
    if !metadata.is_file() {
        return Ok(true);
    }
    let (mut left, mut right) = (File::open(left)?, File::open(right)?);
    if left.metadata()?.len() != right.metadata()?.len() {
        return Ok(false);
    }
    let mut buffers = [vec![0; 1 << 16], vec![0; 1 << 16]];
    loop {
        let [a, b] = &mut buffers;
        let read = left.read(a)?;
        if read == 0 {
            return Ok(true);
        }
        match right.read_exact(&mut b[..read]) {
            Ok(()) if a[..read] == b[..read] => {}
            Ok(()) => return Ok(false),
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(false),
            Err(error) => return Err(error.into()),
        }
    }
}

/// Verify that this process can confine a handler before a transaction writes
/// files.
pub(super) fn check(root: &Root) -> Result<()> {
    let confinement = Confinement::new(root, &[])?;
    let mut command = Command::new("/");
    // SAFETY: as in `spawn`. The child exits here instead of running anything.
    unsafe {
        command.pre_exec(move || {
            confinement.enter()?;
            confinement.enter_handler()?;
            libc::_exit(0)
        });
    }
    let status = command.spawn().and_then(|mut child| child.wait()).context(
        "cannot confine triggers with Landlock and chroot, which takes CAP_SYS_CHROOT in the \
             caller's user namespace",
    )?;
    ensure!(
        status.success(),
        "probing the trigger sandbox failed with {status}"
    );
    Ok(())
}

fn spawn(
    root: &Root,
    writable: &[File],
    trigger: &Trigger,
    handler: &str,
    label: &str,
) -> Result<()> {
    let confinement = Confinement::new(root, writable)?;
    let timeout = trigger.timeout();
    // The image's own /tmp is not writable.
    let temporary = format!("/{STATE_DIRECTORY}/stage/{}/{TEMPORARY}", super::SCRATCH);
    let mut command = Command::new(format!("/{handler}"));
    command
        .args(&trigger.args)
        .env_clear()
        .envs(environment(label, &temporary))
        .stdin(Stdio::null())
        .stdout(io::stderr());
    // SAFETY: the closure runs between fork and exec and makes only
    // async-signal-safe system calls; it allocates nothing.
    unsafe {
        command.pre_exec(move || {
            confinement.enter()?;
            supervise(timeout)?;
            confinement.enter_handler()
        });
    }
    let started = Instant::now();
    let status = command
        .spawn()
        .and_then(|mut child| child.wait())
        .with_context(|| format!("starting trigger {label}"))?;
    if status.signal() == Some(libc::SIGALRM) && started.elapsed() >= timeout {
        bail!(
            "trigger {label} did not finish within {} seconds",
            timeout.as_secs()
        );
    }
    ensure!(status.success(), "trigger {label} failed with {status}");
    Ok(())
}

/// Everything a forked child needs to confine itself, prepared before the
/// fork because the child may not allocate.
struct Confinement {
    root: File,
    ruleset: OwnedFd,
    filter: Vec<libc::sock_filter>,
}

impl Confinement {
    fn new(root: &Root, writable: &[File]) -> Result<Self> {
        let mut policy = Vec::new();
        crate::build::sandbox::trigger_filter()
            .context("creating seccomp trigger policy")?
            .read_to_end(&mut policy)?;
        let filter = policy
            .as_chunks::<{ mem::size_of::<libc::sock_filter>() }>()
            .0
            .iter()
            .map(|raw| libc::sock_filter {
                code: u16::from_ne_bytes([raw[0], raw[1]]),
                jt: raw[2],
                jf: raw[3],
                k: u32::from_ne_bytes([raw[4], raw[5], raw[6], raw[7]]),
            })
            .collect();
        Ok(Self {
            root: root.as_file().try_clone()?,
            ruleset: landlock::ruleset(writable, null_device(root)?.as_ref())?,
            filter,
        })
    }

    /// Confine the calling process to the image, with writes only beneath the
    /// writable directories and only the file ownership capabilities.
    fn enter(&self) -> io::Result<()> {
        // SAFETY: these calls take no pointers but a constant string.
        unsafe {
            call(libc::setsid().into())?;
            call(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0).into())?;
            crate::build::sandbox::limit_child(FILE_LIMIT)?;
            landlock::restrict(&self.ruleset)?;
            call(libc::fchdir(self.root.as_raw_fd()).into())?;
            call(libc::chroot(c".".as_ptr()).into())?;
            call(libc::chdir(c"/".as_ptr()).into())?;
        }
        // CAP_SYS_CHROOT would let the handler leave the chroot.
        drop_capabilities()?;
        // The supervisor kills every process that it may signal, so the
        // Landlock scope has to hold: CPS must be out of reach.
        // SAFETY: signal 0 only checks permission.
        match unsafe { call(libc::kill(libc::getppid(), 0).into()) } {
            Err(error) if error.raw_os_error() == Some(libc::EPERM) => Ok(()),
            _ => Err(io::Error::from_raw_os_error(libc::ENOTSUP)),
        }
    }

    /// Put the handler in a domain of its own, so that it cannot signal its
    /// supervisor, and install the system call filter.
    fn enter_handler(&self) -> io::Result<()> {
        landlock::restrict(&self.ruleset)?;
        let program = libc::sock_fprog {
            len: self.filter.len() as _,
            filter: self.filter.as_ptr().cast_mut(),
        };
        // SAFETY: `program` describes the filter, which outlives the call.
        call(unsafe {
            libc::syscall(
                libc::SYS_seccomp,
                libc::SECCOMP_SET_MODE_FILTER,
                0,
                &raw const program,
            )
        })
    }
}

/// The image's `/dev/null`, if the caller provides one.
fn null_device(root: &Root) -> Result<Option<File>> {
    let null = openat2(
        root.as_file(),
        "dev/null",
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS,
    );
    match null {
        Ok(null) => {
            let info = fstat(&null)?;
            let is_null = FileType::from_raw_mode(info.st_mode) == FileType::CharacterDevice
                && info.st_rdev == libc::makedev(1, 3);
            Ok(is_null.then(|| null.into()))
        }
        Err(Errno::NOENT | Errno::NOTDIR | Errno::LOOP) => Ok(None),
        Err(error) => Err(error).context("opening the image's /dev/null"),
    }
}

/// The error of a system call that returns -1.
fn call(result: libc::c_long) -> io::Result<()> {
    if result == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Keep only what a Bubblewrap handler has: `CAP_CHOWN`, `CAP_DAC_OVERRIDE`
/// and `CAP_FOWNER`. No-new-privileges keeps exec from raising the rest.
fn drop_capabilities() -> io::Result<()> {
    const KEPT: u32 = 1 << 0 | 1 << 1 | 1 << 3;
    const VERSION_3: u32 = 0x2008_0522;
    #[repr(C)]
    struct Header {
        version: u32,
        pid: i32,
    }
    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct Data {
        effective: u32,
        permitted: u32,
        inheritable: u32,
    }
    let header = Header {
        version: VERSION_3,
        pid: 0,
    };
    let mut data = [Data::default(); 2];
    // SAFETY: version 3 reads and writes two data elements.
    call(unsafe { libc::syscall(libc::SYS_capget, &raw const header, data.as_mut_ptr()) })?;
    let kept = data[0].permitted & KEPT;
    data = [
        Data {
            effective: kept,
            permitted: kept,
            inheritable: 0,
        },
        Data::default(),
    ];
    // SAFETY: as above.
    call(unsafe { libc::syscall(libc::SYS_capset, &raw const header, data.as_ptr()) })
}

/// Fork, and return in the child, which becomes the handler. The parent
/// waits for it and stands in for the PID namespace that this runner lacks:
/// it ends the handler on a timeout or when CPS dies, kills every process
/// the handler left, so that none can write after CPS inspects the outputs,
/// and exits as the handler did.
///
/// Requires [`Confinement::enter`], whose signal scope is what limits
/// `kill(-1)` to the handler's processes.
fn supervise(timeout: Duration) -> io::Result<()> {
    let started = Instant::now();
    // SAFETY: only async-signal-safe calls follow a fork of a possibly
    // multithreaded process. The raw call skips the C library's fork
    // handlers, which could take locks that another thread held.
    unsafe {
        let cps = libc::getppid();
        // Processes that the handler orphans become children of this one.
        call(libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0).into())?;
        let handler = libc::syscall(libc::SYS_clone, libc::SIGCHLD, 0, 0, 0, 0);
        call(handler)?;
        if handler == 0 {
            return Ok(());
        }
        // Spawning waits until every copy of its error pipe closes.
        libc::close_range(3, u32::MAX, 0);
        let mut status = 0;
        while libc::waitpid(handler as i32, &mut status, libc::WNOHANG) == 0 {
            if libc::getppid() != cps {
                status = libc::SIGKILL;
                break;
            }
            if started.elapsed() >= timeout {
                status = libc::SIGALRM;
                break;
            }
            let pause = libc::timespec {
                tv_sec: 0,
                tv_nsec: 5_000_000,
            };
            libc::nanosleep(&pause, std::ptr::null_mut());
        }
        loop {
            libc::kill(-1, libc::SIGKILL);
            if libc::waitpid(-1, std::ptr::null_mut(), 0) == -1
                && io::Error::last_os_error().raw_os_error() == Some(libc::ECHILD)
            {
                break;
            }
        }
        if libc::WIFSIGNALED(status) {
            libc::kill(libc::getpid(), libc::WTERMSIG(status));
        }
        libc::_exit(if libc::WIFEXITED(status) {
            libc::WEXITSTATUS(status)
        } else {
            1
        })
    }
}
