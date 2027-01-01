# Test boot and rollback in a VM

[Documentation](../README.md) · [Developers](README.md)

The VM suite boots disposable Btrfs disk images under QEMU and OVMF to test
staging, activation, health gating, blessing, fallback, and rollback end to end.
Everything runs on regular files under software emulation without host root
privileges. Build CPS with `cargo build` and run any script from the checkout
root.

> **Note:** The CI `boot` job runs `systemd-boot-vm.sh health-fail`,
> `file-modes-vm.sh`, and two `boot-capture-vm.sh` runs on every change and
> nightly. See [`.github/workflows/ci.yml`](../../.github/workflows/ci.yml) for
> exact flags.

## On this page

- [Common settings](#common-settings)
- [Offline disk images](#offline-disk-images)
- [systemd-boot scenarios](#systemd-boot-scenarios)
  - [Signed fixtures and release profiles](#signed-fixtures-and-release-profiles)
- [Kernel livepatches](#kernel-livepatches)
- [Staged kernel handover](#staged-kernel-handover)
- [Btrfs snapshot and boot tests](#btrfs-snapshot-and-boot-tests)
- [Measured boot and TPM-bound unlock](#measured-boot-and-tpm-bound-unlock)
- [Verified /usr](#verified-usr)
- [File modes and boot unit tests](#file-modes-and-boot-unit-tests)
- [Rebuild the VM fixtures after packaging changes](#rebuild-the-vm-fixtures-after-packaging-changes)

## Common settings

Every VM script invokes `CPS_BIN` (default `target/debug/cps`). Defaults match
Arch Linux; override firmware, kernel, `systemd-boot`, and BusyBox paths on
other distributions:

| Variable | Default | Purpose |
| --- | --- | --- |
| `CPS_VM_QEMU` | `qemu-system-x86_64` | QEMU executable |
| `CPS_VM_MKFS_BTRFS` | From `PATH` | Trusted `mkfs.btrfs` (`--rootdir`, `--subvol`, `--shrink`) |
| `CPS_VM_QEMU_DATA` | *(unset)* | Firmware data directory passed to QEMU `-L` |
| `CPS_VM_OVMF_CODE`, `CPS_VM_OVMF_VARS` | *(distro-specific)* | Non-Secure-Boot x86-64 OVMF code and vars files |
| `CPS_VM_SYSTEMD_BOOT` | `/usr/lib/systemd/boot/efi/systemd-bootx64.efi` | `systemd-boot` EFI binary |
| `CPS_VM_KERNEL`, `CPS_VM_KERNEL_RELEASE` | `/boot/vmlinuz-linux`, `uname -r` | EFI-stub Linux kernel and release string |
| `CPS_VM_BUSYBOX` | `/usr/lib/initcpio/busybox` | BusyBox binary (`sh`, `cat`, `reboot`, `poweroff`) |
| `CPS_VM_FAT_BUILTIN` | *(unset)* | Set `1` if the guest kernel has built-in VFAT |
| `CPS_VM_TIMEOUT` | *(script default)* | Maximum seconds per QEMU run |

> **Note:** Guest kernels need built-in virtio block, GPT, Btrfs, and serial
> console support. To point `cps image disk` at trusted `btrfs-progs`,
> `dosfstools`, and `mtools` binaries, set `CPS_DISK_TOOLS_DIR` (see
> [offline disk images](../setups/disk-image.md#checks-and-failure-cleanup)).

> **Warning:** Fixture roots installing a package with a
> [trigger](../maintainer/triggers.md) (such as signed `systemd` and its hwdb
> trigger) run the trigger on the host, which requires a working
> `/usr/bin/bwrap` (see
> [Optional host tools for unit tests](README.md#optional-host-tools-for-unit-tests)).

## Offline disk images

[`tests/boot-image.sh`](../../tests/boot-image.sh) tests `cps image disk`
without QEMU or root, needing only `btrfs-progs`, `dosfstools`, `mtools`,
`sfdisk`, OpenSSL, and `setfattr`. It checks Btrfs layout, metadata/xattrs,
ESP entries, `SOURCE_DATE_EPOCH` reproducibility, `systemd-boot` version
checks, input rejections, failure cleanup, and concurrent writes.

## systemd-boot scenarios

[`tests/systemd-boot-vm.sh SCENARIO`](../../tests/systemd-boot-vm.sh) assembles
a base Btrfs disk image from signed packages, stages and activates an upgrade
in a rescue VM, and boots through OVMF and `systemd-boot`. All scenarios need
`qemu-system-x86_64`, `btrfs-progs`, `dosfstools`, `mtools`, `sfdisk`, OpenSSL,
`strip`, and `timeout`:

```sh
CPS_VM_OVMF_CODE=/path/to/OVMF_CODE.fd \
CPS_VM_OVMF_VARS=/path/to/OVMF_VARS.fd \
CPS_VM_KERNEL=/path/to/vmlinuz \
CPS_VM_BUSYBOX=/path/to/busybox \
CPS_VM_MKFS_BTRFS=/path/to/mkfs.btrfs \
tests/systemd-boot-vm.sh bless
```

| Scenario | Verifies | Extra host tools / overrides |
| --- | --- | --- |
| `fallback` *(default)* | Idempotent activation, missing-kernel rejection, fallback after two failed attempts | |
| `bless` | `systemd` PID 1, CPS health gate blessing, reboot into blessed root | Host systemd userspace, `util-linux`, `readelf`, `kmod`, EFI vars + FAT kernel support |
| `health-fail` | Managed-file drift blocks blessing through both attempts | |
| `catalog-health-fail` | Corrupt archived catalog blocks blessing and falls back | `sqlite3` |
| `kernel-upgrade` | Rejects corrupt prepared kernel; verifies ESP kernel, initrd, and `uname -r` | `CPS_VM_TRIAL_KERNEL` + `_RELEASE`, `cpio`, `kernel-install` (`90-loaderentry.install`) |
| `facet-change` | Stages docs facet, preserves edited config when disabling facet, rolls back | |
| `capabilities` | Preflight without `CAP_SETFCAP`, raw socket cap, repair, clone, removal | Static C compiler, `setpriv`, `getcap`, `setcap` |
| `rollback` | Second publisher, `preferred` selection, bless, `boot list`/`rollback`, fallback checks | VFAT in both kernels (`CPS_VM_FAT_BUILTIN=1` or `CPS_VM_KERNEL_MODULES_ROOT` + `_TRIAL_MODULES_ROOT`) |

### Signed fixtures and release profiles

Layer three variants onto `rollback` using
[built signed fixtures](build-fixtures.md):

| Flag | Variant |
| --- | --- |
| `CPS_VM_RELEASE_PROFILE=1` | Installs and upgrades from a signed release profile; add `CPS_VM_STAGED_TRANSACTIONS=1` to freeze the private staged root before activation |
| `CPS_VM_TUF_MIRRORS=1` | Signs local TUF mirrors via `tuf-fixture` (`CPS_VM_TUF_FIXTURE`), tests offline prefetch, pruning, archive repair, replay rejection, and offline staging/rollback |
| `CPS_VM_REPROVISION=1` | Combine with `CPS_VM_RELEASE_PROFILE=1`, `SOURCE_DATE_EPOCH`, and `btrfs` to verify two fresh installs produce matching plans and disk images ([reproducible images](../setups/disk-image.md#reproducible-images)) |

Pass fixture directories via `CPS_VM_CPS_FIXTURE`, `CPS_VM_KERNEL_FIXTURE`,
`CPS_VM_SYSTEMD_FIXTURE`, `CPS_VM_USR_BASE_FIXTURE`, `CPS_VM_UTIL_LINUX_FIXTURE`,
`CPS_VM_BUSYBOX_REPO` + `CPS_VM_BUSYBOX_TRUST_ROOT`, and optional
`CPS_VM_CPS_VERSION` / `CPS_VM_BUSYBOX_VERSION`.

## Kernel livepatches

[`tests/kernel-live-vm.sh`](../../tests/kernel-live-vm.sh) boots an x86-64
kernel in a diskless QEMU VM, then applies and disables the upstream
`livepatch-sample.ko` while a workload runs. It checks digest, build ID, and
signature enforcement.

- **Kernel:** `CONFIG_LIVEPATCH`, `CONFIG_MODULES`, `CONFIG_MODULE_SIG_FORCE`,
  `CONFIG_FILE_LOCKING` (with dynamic ftrace and `CONFIG_KALLSYMS_ALL`), plus
  built-in `devtmpfs`, `procfs`, `sysfs`, gzip initramfs, and serial console.
- **Livepatch module:** build `samples/livepatch/livepatch-sample.c` against
  that kernel and sign the uncompressed module (for SHA-256 signing:
  `scripts/sign-file sha256 certs/signing_key.pem certs/signing_key.x509 /path/to/livepatch-sample.ko`).

Run with `cpio` and `gzip` (plus optional `CPS_VM_BUSYBOX` and `CPS_VM_TIMEOUT`):

```sh
CPS_VM_KERNEL=/path/to/bzImage \
CPS_VM_KERNEL_BUILD_ID=$(readelf -n /path/to/vmlinux | awk '/Build ID:/ {print $3; exit}') \
CPS_VM_LIVEPATCH_MODULE=/path/to/livepatch-sample.ko \
tests/kernel-live-vm.sh
```

To also test installing a packaged livepatch from a signed repo, pass
`CPS_VM_LIVEPATCH_REPO`, `CPS_VM_LIVEPATCH_TRUST_ROOT`, and
`CPS_VM_LIVEPATCH_PACKAGE=cps://PUBLISHER/PACKAGE`.

> **Warning:** A timed-out livepatch `apply` or `disable` may still be
> transitioning—always check `status` before retrying, and remember patches do
> not persist across reboot (see
> [Publish a kernel livepatch](../publisher/publishing.md#publish-a-kernel-livepatch)).

## Staged kernel handover

To test `cps boot handover` on the native
Btrfs fixture, set `CPS_VM_BTRFS_BOOT=1`, `CPS_VM_SYSTEM_COMMANDS=1`, and
`CPS_VM_STAGED_HANDOVER=success` (needs static libc and `systemd-notify`) or
`health-fail`. Both require `systemd` 261+ and a KHO/LUO kernel with built-in
Btrfs and virtio block support.

## Btrfs snapshot and boot tests

[`tests/boot-capture-vm.sh`](../../tests/boot-capture-vm.sh) tests live Btrfs
root capture, subvolume exclusions, concurrent/failed staging, and switching
between staged and previous roots. Provide `CPS_VM_BTRFS`, `CPS_VM_MKFS_BTRFS`,
QEMU, and a built-in Btrfs kernel (plus `CPS_VM_KERNEL_RELEASE` for custom
native boot).

<details markdown="1">
<summary>Extension variables for <code>boot-capture-vm.sh</code></summary>

| Setting | Adds |
| --- | --- |
| `CPS_VM_BTRFS_BOOT=1` | Native `systemd-boot` blessing, ESP free-space check (`boot prune` hint), altered-metadata rejection, and rollback (needs OVMF, `CPS_VM_SYSTEMD_BOOT`, host systemd runtime) |
| `CPS_VM_BTRFS_HEALTH_FAIL=1` | Fails trial health via metadata drift (`readiness` fails a readiness check instead) and verifies fallback |
| `CPS_VM_BTRFS_DISCARD_FAILED=1` | Checks `boot prune --dry-run` and `boot discard-trial` after a failed trial |
| `CPS_VM_BTRFS_DESTROY_FAILED=1` | Removes an exhausted trial with `boot destroy` |
| `CPS_VM_BTRFS_DESTROY=1` | Rejects destroying protected/mounted roots and finishes interrupted destruction |
| `CPS_VM_STAGED_TRANSACTIONS=1` | Freezes, unfreezes, and upgrades the private staged root; rejects a stale plan |
| `CPS_VM_SYSTEM_COMMANDS=1` | Live install/upgrade/remove, backup environment boot, staged `/etc` carryover (`cps-finalize-trial.service`), offline removal |
| `CPS_VM_REBUILD=1` | With `CPS_VM_SYSTEM_COMMANDS=1`, verifies a package and installs edited builds as `cps-build` *(needs user/PID/net/UTS/IPC namespaces, disabled in `packaging/kernel-qemu/vm.config`)* |
| `CPS_VM_KERNEL_FIXTURE` | With native boot, stages the signed Btrfs kernel from `tests/build-kernel.sh` and verifies builder trust and running release |

</details>

For a **full signed-profile native Btrfs test**, run
[`tests/boot-profile-btrfs-vm.sh`](../../tests/boot-profile-btrfs-vm.sh) with
QEMU, OVMF, `CPS_VM_MKFS_BTRFS`, and the full fixture set:
`CPS_VM_CPS_FIXTURE`, `CPS_VM_KERNEL_FIXTURE`, `CPS_VM_NEXT_KERNEL_FIXTURE`,
`CPS_VM_SYSTEMD_FIXTURE`, `CPS_VM_USR_BASE_FIXTURE`, `CPS_VM_UTIL_LINUX_FIXTURE`,
`CPS_VM_BUSYBOX_FIXTURE`, and `CPS_VM_UTILITIES_FIXTURE` (from
[Building GNU tools for boot preparation](build-fixtures.md#building-gnu-tools-for-boot-preparation)).
It installs and boots an entirely signed profile, stages an unfreeze and kernel
upgrade with packaged `kernel-install` and GNU tools, blesses, and rolls back.

## Measured boot and TPM-bound unlock

[`tests/boot-measurements-vm.sh [partuuid|luks|both]`](../../tests/boot-measurements-vm.sh)
demonstrates [signed PCR 11 policies](../setups/btrfs.md#measured-boot-and-tpm-bound-unlock)
under OVMF Secure Boot with a `swtpm` TPM, on two hosts:

| Layout | Root | TPM-bound LUKS2 volume |
| --- | --- | --- |
| `partuuid` | Btrfs on a GPT partition, selected by `PARTUUID` | A separate data partition |
| `luks` | Btrfs inside LUKS2, selected by filesystem UUID | The root |

A setup boot formats LUKS2, enrolls the guest's own `sbctl` keys in firmware
setup mode, and registers the first UKI with `cps boot activate --known-good
--uki --pcr-private-key`. With Secure Boot enforcing, the guest enrolls the
TPM (`--tpm2-public-key`, `--tpm2-pcrs=7+12` with PCR 12 bound to zero), stages a trial with
`cps upgrade --stage` from `pcr-private-key` in `image.kdl`, blesses it, stages
a trial that is never blessed, and falls back after its two attempts. Every
boot compares PCR 11 with `cps boot measurements` and unlocks with the TPM.
Finally it boots a `db`-signed UKI that selects the failed trial's subvolume
without the host PCR key: the TPM refuses to unseal and PCR 11 matches no
record.

The guest is BusyBox with host tools copied in: `ukify` and Python,
`sbctl`, `openssl`, `systemd-cryptenroll`, `systemd-measure`, and `systemd-keyutil`. A small
initramfs runs `systemd-pcrextend` and `systemd-cryptsetup` as the systemd
units would, and the guest blesses a trial by renaming its entry, as
`systemd-bless-boot` does. Every reboot is a cold start of QEMU with the
same `swtpm` state, and a start where OVMF stalls before the boot loader, as
it sometimes does with SMM under KVM, is retried. Besides the common settings,
it needs `swtpm`, `cryptsetup`, `cpio`, `modprobe`, a kernel with built-in TPM
TIS, Btrfs, and virtio block drivers and `dm_crypt` modules
(`CPS_VM_KERNEL_MODULES_ROOT`), and Secure Boot OVMF:

| Variable | Default |
| --- | --- |
| `CPS_VM_OVMF_SECBOOT_CODE` | `/usr/share/edk2/x64/OVMF_CODE.secboot.4m.fd` (needs SMM) |
| `CPS_VM_OVMF_VARS` | `/usr/share/edk2/x64/OVMF_VARS.4m.fd`, an empty store in setup mode |
| `CPS_VM_QEMU_ACCEL` | `tcg`; `kvm` is much faster |

## Verified /usr

[`tests/verified-usr-vm.sh`](../../tests/verified-usr-vm.sh) runs CPS on a
[verified `/usr`](verified-usr.md) under OVMF Secure Boot, without root on the
host. The guest:

1. Enrolls its own keys, stages a first verified trial, and blesses it.
2. Applies a change to `/etc` live, and checks that it survives a reboot.
3. Checks that CPS stages a change to `/usr`, and that `--live-only` holds it
   back.
4. Replaces and deletes files beneath the mount, which then fail to open.
5. Stages a trial and replaces its index with a sealed forgery. The initramfs
   refuses it, and the system falls back.
6. Replaces a file with an identical copy, which `cps verify` reports because
   it has no seal. The change staged next seals it, and the guest boots that.

The initramfs is systemd's with `mount.composefs`, built by `mkinitcpio`. Set
`CPS_VM_INITRD` to test a distribution's own, together with its kernel
(`CPS_VM_KERNEL`, `CPS_VM_KERNEL_RELEASE` and `CPS_VM_KERNEL_MODULES_ROOT`). An
emergency there reboots, which stands in for the user's reset. The guest's
`/usr` is a CPS package with host tools. Besides the common settings and the
OVMF variables above, it needs `ukify`, `sbctl`, `mkfs.erofs`, `cpio` and a
kernel with fs-verity, and without `CPS_VM_INITRD` also `mkinitcpio` and
`mount.composefs` (`CPS_VM_MOUNT_COMPOSEFS`). With KVM it takes about 80
seconds.

## File modes and boot unit tests

[`tests/file-modes-vm.sh`](../../tests/file-modes-vm.sh) boots a small Btrfs
root under QEMU to check setuid/setgid, sticky bits, repair, clone isolation,
and privilege removal as root in the guest (needs static C compiler, `strip`,
`mkfs.btrfs`, and common VM overrides). It runs in the CI `boot` job;
`boot-profile-btrfs-vm.sh` stays manual.

Core boot logic also runs under `cargo test` without QEMU or root: retention in
[`src/boot/systemd_boot/prune.rs`](../../src/boot/systemd_boot/prune.rs),
loader policy, direct UEFI boot against a temporary `efivarfs` directory, and
UKI/GPT/`sfdisk` checks. Direct UEFI boot has no VM scenario yet because it
would require `ukify`, `systemd-stub`, `sbctl`, and persistent OVMF `BootNext`.

## Rebuild the VM fixtures after packaging changes

> **Warning:** Signed fixtures pin manifests by digest, and CPS repositories
> refuse to republish an existing package ID with different content. After
> editing anything under [`packaging/`](../../packaging), rebuild the affected
> fixture into a **new** output directory and update its `CPS_VM_*` variable.

For example, after editing [`packaging/systemd/vm.kdl`](../../packaging/systemd/vm.kdl)
or [`vm-build.kdl.in`](../../packaging/systemd/vm-build.kdl.in), rebuild into a
fresh directory and point your next VM run at `CPS_VM_SYSTEMD_FIXTURE=target/systemd-fixture-2`
(override the expected revision with `CPS_VM_SYSTEMD_VERSION` if needed):

```sh
CPS_SYSTEMD_SOURCE_DIR=/path/to/verified-sources \
CPS_SYSTEMD_CPS_FIXTURE=target/cps-fixture \
CPS_SYSTEMD_UTIL_LINUX_FIXTURE=target/util-linux-fixture \
tests/build-systemd.sh target/systemd-fixture-2
```

> **Tip:** Editing the health and bless units in
> [`packaging/systemd/`](../../packaging/systemd) or
> [`packaging/cps.kdl`](../../packaging/cps.kdl) does **not** require a fixture
> rebuild; the VM scripts read those files directly on the next run.
