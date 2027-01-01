//! The few Landlock calls that confining a trigger handler takes.

use std::{
    fs::File,
    io, mem,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
};

use anyhow::{Context, Result, ensure};

/// The Landlock version that added scopes, in Linux 6.12.
const SCOPES_VERSION: libc::c_long = 6;
const CREATE_RULESET_VERSION: u32 = 1;
const RULE_PATH_BENEATH: u32 = 1;
const SCOPE_ABSTRACT_UNIX_SOCKET: u64 = 1;
const SCOPE_SIGNAL: u64 = 1 << 1;

const WRITE_FILE: u64 = 1 << 1;
const REMOVE_DIR: u64 = 1 << 4;
const REMOVE_FILE: u64 = 1 << 5;
const MAKE_CHAR: u64 = 1 << 6;
const MAKE_DIR: u64 = 1 << 7;
const MAKE_REG: u64 = 1 << 8;
const MAKE_SOCK: u64 = 1 << 9;
const MAKE_FIFO: u64 = 1 << 10;
const MAKE_BLOCK: u64 = 1 << 11;
const MAKE_SYM: u64 = 1 << 12;
const REFER: u64 = 1 << 13;
const TRUNCATE: u64 = 1 << 14;
/// What a handler may do beneath its writable directories.
const ALLOWED: u64 =
    WRITE_FILE | REMOVE_DIR | REMOVE_FILE | MAKE_DIR | MAKE_REG | MAKE_SYM | REFER | TRUNCATE;
/// What it may do nowhere else. Special files are never outputs.
const HANDLED: u64 = ALLOWED | MAKE_CHAR | MAKE_SOCK | MAKE_FIFO | MAKE_BLOCK;

/// `struct landlock_ruleset_attr` of the version that added scopes.
#[repr(C)]
struct RulesetAttr {
    handled_access_fs: u64,
    handled_access_net: u64,
    scoped: u64,
}

/// `struct landlock_path_beneath_attr`.
#[repr(C, packed)]
struct PathBeneathAttr {
    allowed_access: u64,
    parent_fd: i32,
}

/// A domain that can write only beneath the directories `writable` and to the
/// file `null`, and can reach no process outside itself with a signal or an
/// abstract socket.
pub(super) fn ruleset(writable: &[File], null: Option<&File>) -> Result<OwnedFd> {
    // SAFETY: a version query passes no attributes.
    let version = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<RulesetAttr>(),
            0_usize,
            CREATE_RULESET_VERSION,
        )
    };
    if version == -1 {
        return Err(io::Error::last_os_error()).context("Landlock is unavailable");
    }
    ensure!(
        version >= SCOPES_VERSION,
        "confining triggers takes Landlock version {SCOPES_VERSION} (Linux 6.12); this kernel has \
         version {version}"
    );
    let attributes = RulesetAttr {
        handled_access_fs: HANDLED,
        handled_access_net: 0,
        scoped: SCOPE_ABSTRACT_UNIX_SOCKET | SCOPE_SIGNAL,
    };
    // SAFETY: the pointer and size describe `attributes`.
    let ruleset = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            &raw const attributes,
            mem::size_of::<RulesetAttr>(),
            0_u32,
        )
    };
    if ruleset == -1 {
        return Err(io::Error::last_os_error()).context("creating a Landlock ruleset");
    }
    // SAFETY: the call returned a new descriptor that nothing else owns.
    let ruleset = unsafe { OwnedFd::from_raw_fd(ruleset as i32) };
    let directories = writable.iter().map(|directory| (directory, ALLOWED));
    for (path, allowed_access) in directories.chain(null.map(|null| (null, WRITE_FILE))) {
        let rule = PathBeneathAttr {
            allowed_access,
            parent_fd: path.as_raw_fd(),
        };
        // SAFETY: `rule` is a path rule whose descriptor is open.
        let added = unsafe {
            libc::syscall(
                libc::SYS_landlock_add_rule,
                ruleset.as_raw_fd(),
                RULE_PATH_BENEATH,
                &raw const rule,
                0_u32,
            )
        };
        if added == -1 {
            return Err(io::Error::last_os_error()).context("adding a Landlock rule");
        }
    }
    Ok(ruleset)
}

/// Enter a new domain nested in the current one. For use between fork and
/// exec, so it allocates nothing.
pub(super) fn restrict(ruleset: &OwnedFd) -> io::Result<()> {
    // SAFETY: the call takes a descriptor and no pointers.
    let restricted =
        unsafe { libc::syscall(libc::SYS_landlock_restrict_self, ruleset.as_raw_fd(), 0_u32) };
    if restricted == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
