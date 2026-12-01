# Test boot and rollback in a VM

[Documentation](../README.md) · [Developers](README.md)

The VM suite boots disposable Btrfs disk images under QEMU and OVMF to test
staging, activation, health gating, blessing, fallback, and rollback end to end.
Everything runs on regular files under software emulation, so you need no root
privileges on the host. Build CPS with `cargo build` and run any script from the
checkout root.

> **Note:** On every change and nightly, the CI `boot` job runs
> `systemd-boot-vm.sh health-fail`, `file-modes-vm.sh`, and two
> `boot-capture-vm.sh` configurations. See the
> [CI workflow](../../.github/workflows/ci.yml) for the exact flags.

## On this page

- [Common settings](#common-settings)
- [Offline disk images](#offline-disk-images)
- [systemd-boot scenarios](#systemd-boot-scenarios)
  - [Available scenarios](#available-scenarios)
  - [Running a scenario](#running-a-scenario)
  - [Host requirements and scenario-specific overrides](#host-requirements-and-scenario-specific-overrides)
  - [Signed fixtures and release profiles](#signed-fixtures-and-release-profiles)
- [Kernel livepatch and handover](#kernel-livepatch-and-handover)
  - [Kernel configuration and signing requirements](#kernel-configuration-and-signing-requirements)
  - [Running the livepatch and handover VM test](#running-the-livepatch-and-handover-vm-test)
  - [Commands exercised and operational notes](#commands-exercised-and-operational-notes)
  - [Staged handover through systemd](#staged-handover-through-systemd)
- [Btrfs snapshot and boot tests](#btrfs-snapshot-and-boot-tests)
  - [Extending the Btrfs capture test](#extending-the-btrfs-capture-test)
  - [Full signed-profile native Btrfs test](#full-signed-profile-native-btrfs-test)
- [File modes and capabilities in a guest](#file-modes-and-capabilities-in-a-guest)
- [Rebuild the VM fixtures after packaging changes](#rebuild-the-vm-fixtures-after-packaging-changes)
- [Unit tests for retention, loader policy, and direct UEFI boot](#unit-tests-for-retention-loader-policy-and-direct-uefi-boot)

## Common settings

Every VM script invokes `CPS_BIN` (defaulting to `target/debug/cps`) and reads
these shared overrides. Default paths match Arch Linux; on other distributions,
override the firmware, kernel, `systemd-boot`, and BusyBox paths for your host.

| Variable | Default | Purpose |
| --- | --- | --- |
| `CPS_VM_QEMU` | `qemu-system-x86_64` | QEMU executable |
| `CPS_VM_MKFS_BTRFS` | From `PATH` | Trusted `mkfs.btrfs` supporting `--rootdir`, `--subvol`, and `--shrink` |
| `CPS_VM_QEMU_DATA` | *(unset)* | Directory passed to QEMU with `-L` for its firmware data |
| `CPS_VM_OVMF_CODE`, `CPS_VM_OVMF_VARS` | *(distribution-specific)* | Matching non-Secure-Boot x86-64 OVMF code and variables files |
| `CPS_VM_SYSTEMD_BOOT` | `/usr/lib/systemd/boot/efi/systemd-bootx64.efi` | `systemd-boot` EFI binary |
| `CPS_VM_KERNEL`, `CPS_VM_KERNEL_RELEASE` | `/boot/vmlinuz-linux`, `uname -r` | EFI-stub Linux kernel and its release string |
| `CPS_VM_BUSYBOX` | `/usr/lib/initcpio/busybox` | BusyBox binary providing `sh`, `cat`, `reboot`, and `poweroff` |
| `CPS_VM_FAT_BUILTIN` | *(unset)* | Set to `1` if the guest kernel has built-in VFAT and its character sets |
| `CPS_VM_TIMEOUT` | *(script default)* | Maximum seconds each QEMU run may take |

> **Note:** Your guest kernel must have built-in virtio block, GPT, Btrfs, and
> serial console support. To run trusted `btrfs-progs`, `dosfstools`, and
> `mtools` binaries during `cps image disk`, set `CPS_DISK_TOOLS_DIR` as
> described in [offline disk images](../setups/disk-image.md#checks-and-failure-cleanup).

> **Warning:** Fixture roots that install a package with a
> [trigger](../maintainer/triggers.md) (such as the signed `systemd` package
> and its hardware database trigger) run the trigger handler on the host. That
> requires a working `/usr/bin/bwrap`; see
> [Optional host tools for unit tests](README.md#optional-host-tools-for-unit-tests).

## Offline disk images

To test disk-image creation without booting QEMU or needing root, run
[`tests/boot-image.sh`](../../tests/boot-image.sh). It only needs `btrfs-progs`,
`dosfstools`, `mtools`, `sfdisk`, OpenSSL, and `setfattr`.

The script builds an image with `cps image disk` and checks:

- The Btrfs layout and registration inside the image
- File owners, modes, links, and extended attributes
- The known-good boot entry written to the ESP
- Reproducibility across repeated runs under `SOURCE_DATE_EPOCH`
- Input rejections, the `systemd-boot` version check, failure cleanup, and
  concurrent writes

## systemd-boot scenarios

[`tests/systemd-boot-vm.sh SCENARIO`](../../tests/systemd-boot-vm.sh) runs the
full `systemd-boot` lifecycle in three steps:

1. Assembles a base root from signed packages, runs `verify --pristine`, and
   writes a Btrfs disk image with `cps image disk`.
2. Boots a rescue system with the host kernel and a read-only disk holding CPS
   and the test repositories, then captures the base, stages the upgrade with
   `boot stage`, and activates it with `boot activate`.
3. Boots the disk through OVMF and `systemd-boot` to verify the scenario's
   expected outcome.

The runtime package imports host binaries, libraries, and VFAT and ISO-8859-1
kernel modules into a prototype, generates the manifest, and publishes it
through CPS. The host also applies the same plan to a plain copy of the base
root so it can cross-check the staged files.

### Available scenarios

| Scenario | What it verifies |
| --- | --- |
| `fallback` *(default)* | Rejects activation with a missing fallback kernel, repeats idempotently, boots the previous root after two failed attempts, and refuses to replenish the exhausted counter |
| `bless` | Runs `systemd` as PID 1, installs the health gate via the CPS package, removes the boot counter, and reboots into the blessed root |
| `health-fail` | Modifies a managed file after activation so the health gate blocks blessing through both attempts |
| `catalog-health-fail` | Corrupts the trial's archived catalog so catalog verification fails and `systemd-boot` falls back after both attempts |
| `kernel-upgrade` | Rejects activation of a corrupt prepared kernel, then verifies the ESP kernel, initrd, and `uname -r` on both roots |
| `facet-change` | Stages documentation from the installed manifest, preserves edited config while disabling its facet, boots the blessed trial, and rolls back to the original facets |
| `capabilities` | Tests a signed capability-bearing package: failed preflight without `CAP_SETFCAP`, unprivileged raw socket access, repair, cloning, and capability removal on upgrade |
| `rollback` | Adds a second signed publisher, adds a dependency from it and removes an obsolete one, rejects replay, selects the trial with `preferred` after pinning the base, blesses, runs `boot list` and `boot rollback` in rescue, rejects rollback to a corrupt fallback kernel, and boots the previous kernel and dependencies |

### Running a scenario

Pass your host overrides followed by the scenario name:

```sh
CPS_VM_OVMF_CODE=/path/to/OVMF_CODE.fd \
CPS_VM_OVMF_VARS=/path/to/OVMF_VARS.fd \
CPS_VM_KERNEL=/path/to/vmlinuz \
CPS_VM_BUSYBOX=/path/to/busybox \
CPS_VM_MKFS_BTRFS=/path/to/mkfs.btrfs \
tests/systemd-boot-vm.sh bless
```

### Host requirements and scenario-specific overrides

All scenarios need `qemu-system-x86_64`, `btrfs-progs`, `dosfstools`
(`mkfs.fat`, `fsck.fat`), `mtools`, `sfdisk`, OpenSSL, binutils `strip`, and
`timeout`. Because the rescue image copies the host's util-linux `mount` and
`sfdisk`, kmod `insmod`, and the GNU tools used by `kernel-install`, BusyBox
only needs `sh` and basic file applets.

<details markdown="1">
<summary>Extra host tools and overrides by scenario</summary>

| Scenario | Extra requirements and overrides |
| --- | --- |
| `catalog-health-fail` | `sqlite3`. |
| `bless` | Local systemd userspace, `util-linux`, binutils `readelf`, `kmod`, and kernel support for EFI variables and FAT. |
| `kernel-upgrade` | Set `CPS_VM_KERNEL` and `CPS_VM_KERNEL_RELEASE` for the base kernel, and `CPS_VM_TRIAL_KERNEL` and `CPS_VM_TRIAL_KERNEL_RELEASE` for a distinct upgrade kernel (both need the built-in storage and console support from [Common settings](#common-settings)). Also needs `cpio` and the host's `kernel-install` with its `90-loaderentry.install` plugin. |
| `capabilities` | A C compiler with static libc, `setpriv`, `getcap`, and `setcap`. |
| `rollback` | Both kernels need VFAT support. Point `CPS_VM_KERNEL_MODULES_ROOT` and `CPS_VM_TRIAL_MODULES_ROOT` at extracted kernel roots with indexed `lib/modules` trees, or set `CPS_VM_FAT_BUILTIN=1` when both kernels have VFAT built in (such as the [kernel fixtures](build-fixtures.md)). |

</details>

### Signed fixtures and release profiles

You can layer three variants onto `rollback` using the
[signed package fixtures](build-fixtures.md) and a local CPS binary:

| Flag | Variant |
| --- | --- |
| `CPS_VM_RELEASE_PROFILE=1` | Assembles roots from a signed release profile using the signed CPS and BusyBox fixtures. Add `CPS_VM_STAGED_TRANSACTIONS=1` to also apply a freeze to the private staged root before activation. |
| `CPS_VM_TUF_MIRRORS=1` | Signs local TUF mirrors with throwaway keys via `tuf-fixture` (`cargo build --locked --example tuf-fixture`; override path with `CPS_VM_TUF_FIXTURE`), tests offline prefetching, pruning, archive repair, and replay rejection, then boots and rolls back offline. |
| `CPS_VM_REPROVISION=1` | Combine with `CPS_VM_RELEASE_PROFILE=1`, `SOURCE_DATE_EPOCH`, and `btrfs` installed to verify that two fresh installations produce matching saved plans and disk images (apart from randomized Btrfs subvolume identities; see [reproducible images](../setups/disk-image.md#reproducible-images)). |

Point the script at your built fixtures using the variables described in
[Build signed packages for tests](build-fixtures.md):

- `CPS_VM_CPS_FIXTURE`, `CPS_VM_KERNEL_FIXTURE`, `CPS_VM_SYSTEMD_FIXTURE`,
  `CPS_VM_USR_BASE_FIXTURE`, and `CPS_VM_UTIL_LINUX_FIXTURE`
- `CPS_VM_BUSYBOX_REPO` with `CPS_VM_BUSYBOX_TRUST_ROOT`
- Optional `CPS_VM_CPS_VERSION` and `CPS_VM_BUSYBOX_VERSION` when a fixture
  uses a different revision

<details markdown="1">
<summary>Detailed checks performed by each signed-fixture variant</summary>

- **`CPS_VM_RELEASE_PROFILE=1`:** Installs the signed base composition,
  publishes a companion update, and checks that the profile still selects the
  old kernel before advancing through the automatic upgrade check, staging, and
  trial boot. In the local repository case, it also moves the primary and
  companion repositories together and verifies that the saved plan is detected
  as stale. With `CPS_VM_STAGED_TRANSACTIONS=1`, it applies a reviewed freeze to
  the private staged root in rescue before activation, checking that the trial
  keeps its original boot parent and only the trial sees the freeze.
- **`CPS_VM_TUF_MIRRORS=1`:** Syncs the base profile index-only, fetches
  planned payloads, advances a companion while the primary pins the previous
  catalog, and checks that pruning keeps the old kernel after its mirror drops
  the pin. It repairs a copy of the base root from a signed archive after
  deleting that cached kernel, restores a missing catalog from the archive, and
  replays the saved installation against the original cache paths. It then
  rejects a replayed TUF timestamp, confirms missing or corrupt payloads block
  promotion under `--profile-payloads`, retries cleanly, and takes the mirrors
  offline so the rescue system stages from cache and boots through blessing and
  rollback.
- **`CPS_VM_REPROVISION=1`:** Installs the signed profile into two fresh roots
  and compares their saved plans and disk images before booting the upgrade
  scenario.

</details>

## Kernel livepatch and handover

[`tests/kernel-live-vm.sh`](../../tests/kernel-live-vm.sh) boots two x86-64
kernels sequentially inside one disposable QEMU VM with no disks or network:

1. Applies and disables the upstream livepatch sample while a workload reads
   `/proc/cmdline`, checking process continuity, boot ID stability, and build
   ID, hash, and signature rejection.
2. Switches to the second kernel via Kexec Handover (KHO), where the receiver
   recovers the workload's `memfd` from Linux's Live Update Orchestrator (LUO),
   resumes its counter, checks a runtime nonce in the `memfd`, and verifies
   that both kernel release and boot ID changed.

### Kernel configuration and signing requirements

Build two kernels with compatible KHO/LUO ABIs and distinct releases (for
example, Linux 7.3.5 built twice with different `CONFIG_LOCALVERSION` values):

- **Both kernels:** Enable `CONFIG_KEXEC_FILE`, `CONFIG_KEXEC_HANDOVER`,
  `CONFIG_LIVEUPDATE`, and `CONFIG_LIVEUPDATE_MEMFD`, plus built-in `devtmpfs`,
  `procfs`, `sysfs`, gzip initramfs, and serial console support.
- **Source kernel:** Also enable `CONFIG_LIVEPATCH`, `CONFIG_MODULES`,
  `CONFIG_MODULE_SIG_FORCE`, and `CONFIG_FILE_LOCKING` (x86-64 livepatch
  requires dynamic ftrace and `CONFIG_KALLSYMS_ALL`).
- **Livepatch module:** Build `samples/livepatch/livepatch-sample.c` from the
  source kernel tree as `livepatch-sample.ko` and sign the uncompressed module
  with a key trusted by the source kernel. For a kernel built with
  `CONFIG_MODULE_SIG_SHA256`, run from the kernel build directory:

```sh
scripts/sign-file sha256 certs/signing_key.pem certs/signing_key.x509 /path/to/livepatch-sample.ko
```

### Running the livepatch and handover VM test

You need a built CPS binary, `cpio`, `gzip`, and a C compiler with static libc
(the script also reads `CPS_VM_BUSYBOX` and `CPS_VM_TIMEOUT` from
[Common settings](#common-settings)):

```sh
CPS_VM_KERNEL=/path/to/source/bzImage \
CPS_VM_KERNEL_BUILD_ID=$(readelf -n /path/to/source/vmlinux | awk '/Build ID:/ {print $3; exit}') \
CPS_VM_HANDOVER_KERNEL=/path/to/target/bzImage \
CPS_VM_LIVEPATCH_MODULE=/path/to/livepatch-sample.ko \
tests/kernel-live-vm.sh
```

> **Tip:** To also test installing a packaged livepatch inside the VM, set
> `CPS_VM_LIVEPATCH_REPO`, `CPS_VM_LIVEPATCH_TRUST_ROOT`, and
> `CPS_VM_LIVEPATCH_PACKAGE=cps://PUBLISHER/PACKAGE` (containing the module at
> `CPS_VM_LIVEPATCH_MODULE`). The test installs from the signed repository,
> rejects a modified module, and applies the exact published bytes.

### Commands exercised and operational notes

> **Warning:** Keep these operational limits in mind:
> - A timed-out livepatch `apply` or `disable` may still be transitioning, so
>   always check `status` before retrying. Patches apply only to the current
>   boot and are not automatically reapplied after reboot (see
>   [Build and publish a kernel livepatch](../publisher/publishing.md#build-and-publish-a-kernel-livepatch)).
> - Make sure a handover receiver can `exec` immediately on retrieval; failing
>   after consuming the session permanently loses that state. Handover restarts
>   userspace, validates only the state explicitly carried in the `memfd`, skips
>   the CPS bootloader trial path, and provides no firmware fallback or
>   availability guarantee.

<details markdown="1">
<summary>Commands exercised inside the VM</summary>

- `cps kernel livepatch status --json` reports the kernel release, build ID,
  and kernel patch state.
- `cps kernel livepatch apply MODULE --sha256 DIGEST --kernel-build-id ID`
  verifies the digest and target build ID from a trusted source and requires
  kernel module signature enforcement.
- `cps kernel livepatch disable NAME` waits for the kernel to revert the patch
  so the module can be unloaded with `rmmod`.
- `cps kernel handover start` runs as PID 1 in a RAM-backed initramfs; the
  caller quiesces its workload and passes one inherited, populated `memfd`,
  with both kernel and initramfs pinned by digest.
- `cps kernel handover receive --session NAME -- /path/to/program` runs in the
  target initramfs, consumes the session, and `exec`s the receiver with
  `CPS_HANDOVER_FD` set to the descriptor number.

</details>

### Staged handover through systemd

To test staged handover on the native Btrfs fixture, set `CPS_VM_BTRFS_BOOT=1`,
`CPS_VM_SYSTEM_COMMANDS=1`, and `CPS_VM_STAGED_HANDOVER=success` or
`CPS_VM_STAGED_HANDOVER=health-fail`. Both modes require `systemd` 261 or newer
and a KHO/LUO kernel with built-in Btrfs and virtio block support (you can reuse
the same kernel binary on both sides).

The fixture stages an upgrade and invokes `cps boot handover`:

- `success` checks that `kexec` changes the boot ID, a cooperating systemd
  service recovers its `memfd`, `/etc` edits reach the trial, and the next
  firmware boot selects the promoted root (requires a C compiler with static
  libc and `systemd-notify`).
- `health-fail` rejects trial health and verifies that firmware boots the
  fallback.

## Btrfs snapshot and boot tests

[`tests/boot-capture-vm.sh`](../../tests/boot-capture-vm.sh) tests live Btrfs
root capture and boot switching. Point `CPS_VM_BTRFS` and `CPS_VM_MKFS_BTRFS`
at trusted Btrfs tools, alongside QEMU and a kernel with built-in Btrfs support
(set `CPS_VM_KERNEL_RELEASE` too for native boot with a custom kernel).

By default, it captures the running root, rejects nested subvolumes outside the
exclusions, turns `var/lib/machines` and `--exclude-subvolume` paths into empty
directories with preserved metadata, confirms later writes leave the read-only
capture intact, exercises failed and concurrent staging, and boots both the
staged subvolume and the previous root.

### Extending the Btrfs capture test

Combine environment variables to layer native `systemd-boot` blessing, failure
and cleanup paths, staged transactions, everyday system commands, Git installs,
or a signed kernel upgrade onto `boot-capture-vm.sh`.

<details markdown="1">
<summary>All <code>boot-capture-vm.sh</code> extension variables</summary>

| Setting | Adds |
| --- | --- |
| `CPS_VM_BTRFS_BOOT=1` | Native boot through `systemd-boot` with the package's health service and blessing (needs `CPS_VM_OVMF_CODE`, `CPS_VM_OVMF_VARS`, a trusted `CPS_VM_SYSTEMD_BOOT`, and the installed systemd runtime). Checks activation, a transaction waiting for registration, blessing, the trial becoming default on reboot, rejection of altered subvolume metadata, and rollback. Also fills the ESP to confirm activation fails its free-space check with a pointer to `boot prune` while keeping the known-good selection, then retries after freeing space. |
| `CPS_VM_BTRFS_HEALTH_FAIL=1` | Modifies a managed file's metadata on trial boot and verifies two unblessed attempts fall back to the original subvolume. Set to `readiness` instead to fail a readiness check after image verification. |
| `CPS_VM_BTRFS_DISCARD_FAILED=1` | From fallback after a failed trial, verifies `boot prune --dry-run` lists the exhausted trial without touching the ESP, `boot discard-trial` removes its root and boot files, and nothing remains to prune or discard. |
| `CPS_VM_BTRFS_DESTROY_FAILED=1` | After a failed trial, removes the exhausted trial with `boot destroy`. |
| `CPS_VM_BTRFS_DESTROY=1` | After a successful trial, stages another trial from the blessed root, rejects destroying protected or mounted roots, and retires the old root after an interrupted destruction. |
| `CPS_VM_STAGED_TRANSACTIONS=1` | After a successful trial, freezes, unfreezes, and upgrades the private staged root, and rejects a stale plan. |
| `CPS_VM_SYSTEM_COMMANDS=1` | After a successful trial, tests live installs saving an unselected backup environment, live service upgrades, staged upgrades carrying pre-reboot `/etc` edits via `cps-finalize-trial.service`, rollback keeping the live package, live removal followed by booting the backup, and staged removal of an unused dependency while the repository is offline. |
| `CPS_VM_GIT_INSTALLS=1` | With `CPS_VM_SYSTEM_COMMANDS=1`, tests a tracked Git install advancing, a pinned install staying put, and rollback of the tracked commit, with root fetching and building as `cps-build`. *(Needs user, PID, network, UTS, and IPC namespaces, which are disabled in the CI kernel from `packaging/kernel-qemu/vm.config`.)* |
| `CPS_VM_KERNEL_FIXTURE` | With native boot, stages the signed Btrfs kernel from `tests/build-kernel.sh` in the upgrade, enforces its builder signature, audits installed evidence after boot, and verifies the running kernel in both trial and previous roots. |

</details>

### Full signed-profile native Btrfs test

[`tests/boot-profile-btrfs-vm.sh`](../../tests/boot-profile-btrfs-vm.sh) boots
a native Btrfs root built entirely from a signed release profile. Provide QEMU,
OVMF, a trusted `CPS_VM_MKFS_BTRFS`, and the full fixture set:

- `CPS_VM_CPS_FIXTURE`, `CPS_VM_KERNEL_FIXTURE`, `CPS_VM_SYSTEMD_FIXTURE`,
  `CPS_VM_USR_BASE_FIXTURE`, `CPS_VM_UTIL_LINUX_FIXTURE`, and
  `CPS_VM_BUSYBOX_FIXTURE`
- `CPS_VM_NEXT_KERNEL_FIXTURE` pointing to a distinct signed kernel build
- `CPS_VM_UTILITIES_FIXTURE` pointing to the
  [GNU tools fixture](build-fixtures.md#building-gnu-tools-for-boot-preparation)

The test installs source-built CPS, `systemd`, `util-linux`, BusyBox, and the
Btrfs kernel with builder trust enforced by the signed profile, taking the ELF
runtime from the signed merged `/usr` seed. Signing keys stay outside the guest
and repositories mount read-only.

Inside the guest, it captures the running root, stages an unfreeze, applies the
profile and kernel upgrade to that private root, boots and blesses it, checks
the default on reboot, and rolls back to the previous root with its original
freeze and kernel. Both verified kernel bundles are imported under a temporary
release key with their builder keys pinned in the signed profile; the guest runs
its packaged `kernel-install` and GNU utilities to prepare artifacts, and the
test checks distinct kernel bytes, prepared artifacts, and the running release
across trial boots and after rollback.

## File modes and capabilities in a guest

[`tests/file-modes-vm.sh`](../../tests/file-modes-vm.sh) boots a small Btrfs
root under QEMU to verify privileged execution, sticky deletion, group
inheritance, offline recovery, repair, clone isolation, and privilege removal
as root inside the guest. It needs a C compiler with static libc, `strip`,
`mkfs.btrfs`, and the common QEMU, kernel, and BusyBox overrides.

The CI `boot` job runs `file-modes-vm.sh` with the pinned VM kernel alongside
the `systemd-boot` and Btrfs capture tests on every change and nightly.
`boot-profile-btrfs-vm.sh` stays manual because it requires the full chain of
signed fixtures.

## Rebuild the VM fixtures after packaging changes

> **Warning:** Signed fixtures pin manifests by digest, and CPS repositories
> refuse to republish an existing package ID with different content. After
> editing anything under [`packaging/`](../../packaging), rebuild the affected
> fixture into a **new** output directory and update its `CPS_VM_*` variable.

For example, [`packaging/systemd/vm.kdl`](../../packaging/systemd/vm.kdl) is
the manifest for `system/systemd-vm` (including its `hwdb` trigger) and
[`vm-build.kdl.in`](../../packaging/systemd/vm-build.kdl.in) is its recipe
template. After editing either file:

1. Rebuild the systemd fixture into a fresh output directory:

   ```sh
   CPS_SYSTEMD_SOURCE_DIR=/path/to/verified-sources \
   CPS_SYSTEMD_CPS_FIXTURE=target/cps-fixture \
   CPS_SYSTEMD_UTIL_LINUX_FIXTURE=target/util-linux-fixture \
   tests/build-systemd.sh target/systemd-fixture-2
   ```

2. Point your next VM run at `CPS_VM_SYSTEMD_FIXTURE=target/systemd-fixture-2`
   alongside the other fixture variables.

`build-systemd.sh` substitutes worker UIDs, GIDs, and the package revision into
a copy of `vm.kdl`, pins its digest, builds twice, and publishes with signed
build evidence. Because the revision tracks `libseccomp` and `util-linux`
inputs rather than the manifest itself, rebuilding reuses the package ID with
new content and therefore needs a new directory. Set `CPS_VM_SYSTEMD_VERSION`
if you need to override the revision `systemd-boot-vm.sh` expects.

> **Tip:** Editing the health and bless units in
> [`packaging/systemd/`](../../packaging/systemd) or
> [`packaging/cps.kdl`](../../packaging/cps.kdl) does **not** require a fixture
> rebuild; the VM scripts read those files directly on the next run.

## Unit tests for retention, loader policy, and direct UEFI boot

You can test the core logic behind these boot features without root or QEMU
using `cargo test`:

- Retention (`src/boot/systemd_boot/prune.rs`) checks which boot environments
  `prune` protects and which it removes.
- Loader policy verifies that administrator lines survive edits and conflicts
  name the offending key.
- Direct UEFI boot exercises activation, blessing, rollback, and option removal
  against a temporary directory standing in for `efivarfs`.
- UKI, GPT, and mount tests check a hand-built PE image, run `sfdisk` with
  512-byte and 4096-byte sectors, and verify automount mount-table logic.

> **Note:** Direct UEFI boot has no VM scenario yet because it would need
> `ukify`, `systemd-stub`, and an `sbctl` key inside the guest plus OVMF
> variables that persist `BootNext` across resets.
