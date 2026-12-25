//! Kexec and Live Update Orchestrator checks behind `cps boot handover`.

use std::{
    ffi::CString,
    fs::{self, File},
    io,
    os::{fd::AsRawFd, unix::fs::FileTypeExt},
    path::Path,
};

use anyhow::{Context, Result, ensure};

const KEXEC_FILE_UNLOAD: libc::c_ulong = 1;
const LUO_DEVICE: &str = "/dev/liveupdate";

pub(crate) fn require_options(cmdline: &str) -> Result<()> {
    let args = cmdline
        .split_ascii_whitespace()
        .take_while(|arg| *arg != "--");
    for option in ["kho", "liveupdate"] {
        ensure!(
            args.clone()
                .filter_map(|arg| arg.split_once('='))
                .filter_map(|(key, value)| (key == option).then_some(value))
                .eq(["on"]),
            "the kernel command line must set {option}=on once"
        );
    }
    Ok(())
}

pub(crate) fn check_staged_support() -> Result<()> {
    ensure!(
        cfg!(target_arch = "x86_64"),
        "staged handover requires x86-64"
    );
    require_options(&fs::read_to_string("/proc/cmdline")?)?;
    require_luo()?;
    ensure!(
        rustix::fs::access("/run/initramfs/shutdown", rustix::fs::Access::EXEC_OK).is_err(),
        "staged handover requires systemd to finish the shutdown without an exitrd"
    );
    require_no_target()
}

pub(crate) fn require_luo() -> Result<()> {
    // Opening the device takes exclusive control and may deserialize sessions.
    // Leave the LUO device to the service manager on a staged handover.
    ensure!(
        fs::metadata(LUO_DEVICE).is_ok_and(|metadata| metadata.file_type().is_char_device())
            && Path::new("/sys/class/misc/liveupdate").is_dir(),
        "the kernel does not expose the Live Update Orchestrator ({LUO_DEVICE})"
    );
    Ok(())
}

fn require_no_target() -> Result<()> {
    ensure!(
        fs::read_to_string("/sys/kernel/kexec_loaded")?.trim() == "0",
        "a kexec target is already loaded"
    );
    Ok(())
}

pub(crate) fn load(kernel: &File, initrd: &File, cmdline: &str) -> Result<()> {
    require_no_target()?;
    let cmdline = CString::new(cmdline)?;
    // SAFETY: both checked FDs and the NUL-terminated command line outlive the call.
    let result = unsafe {
        libc::syscall(
            libc::SYS_kexec_file_load,
            kernel.as_raw_fd(),
            initrd.as_raw_fd(),
            cmdline.as_bytes_with_nul().len(),
            cmdline.as_ptr(),
            0 as libc::c_ulong,
        )
    };
    syscall_result(result).context("loading the checked kexec target with KHO")
}

pub(crate) fn unload() -> Result<()> {
    // SAFETY: KEXEC_FILE_UNLOAD ignores both descriptor arguments and the command line.
    let result = unsafe {
        libc::syscall(
            libc::SYS_kexec_file_load,
            -1i32,
            -1i32,
            0usize,
            std::ptr::null::<libc::c_char>(),
            KEXEC_FILE_UNLOAD,
        )
    };
    syscall_result(result).context("unloading the checked kexec target")
}

fn syscall_result(result: libc::c_long) -> io::Result<()> {
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
