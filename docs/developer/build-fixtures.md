# Build signed packages for tests

[Documentation](../README.md) · [Developers](README.md)

The scripts under `tests/build-*.sh` build reproducible, signed packages in
offline sandboxes for the
[VM tests](boot-tests.md#signed-fixtures-and-release-profiles). Every script
writes into a **new** output directory using `CPS_TEST_BINARY` (defaulting to
`target/debug/cps`). Source builders compile twice in fresh sandboxes and
publish only if both builds match; the merged `/usr` base publishes signed
prebuilt runtime files instead.

## On this page

- [Building CPS itself](#building-cps-itself)
- [Testing a source-built Linux kernel](#testing-a-source-built-linux-kernel)
- [Testing source-built systemd and systemd-boot](#testing-source-built-systemd-and-systemd-boot)
- [Testing a merged `/usr` image](#testing-a-merged-usr-image)
- [Building util-linux for the boot image](#building-util-linux-for-the-boot-image)
- [Building GNU tools for boot preparation](#building-gnu-tools-for-boot-preparation)
- [Testing a source-built BusyBox](#testing-a-source-built-busybox)

| Fixture | Script | Depends on | VM variable |
| --- | --- | --- | --- |
| [CPS itself](#building-cps-itself) | `tests/build-cps.sh` | Verified SQLite + `libseccomp` sources, crates.io cache, TUF root | `CPS_VM_CPS_FIXTURE` |
| [Linux kernel](#testing-a-source-built-linux-kernel) | `tests/build-kernel.sh` | Verified Linux 6.12.115 archive | `CPS_VM_KERNEL_FIXTURE`, `CPS_VM_NEXT_KERNEL_FIXTURE` |
| [Merged `/usr` base](#testing-a-merged-usr-image) | `tests/build-usr-base.sh` | `target/cps-fixture` | `CPS_VM_USR_BASE_FIXTURE` |
| [`util-linux`](#building-util-linux-for-the-boot-image) | `tests/build-util-linux.sh` | `target/usr-base-fixture`, verified `util-linux` 2.42.4 archive | `CPS_VM_UTIL_LINUX_FIXTURE` |
| [`systemd` and `systemd-boot`](#testing-source-built-systemd-and-systemd-boot) | `tests/build-systemd.sh` | `target/cps-fixture`, verified `systemd` 262.1 archive *(optional: `target/util-linux-fixture`)* | `CPS_VM_SYSTEMD_FIXTURE` |
| [GNU tools](#building-gnu-tools-for-boot-preparation) | `tests/build-gnu-tools.sh` | `target/usr-base-fixture`, verified `coreutils` + `grep` archives | `CPS_VM_UTILITIES_FIXTURE` |
| [BusyBox](#testing-a-source-built-busybox) | `tests/build-busybox.sh` | BusyBox 1.38.0 archive *(cached or fetched)* | `CPS_VM_BUSYBOX_REPO` + `CPS_VM_BUSYBOX_TRUST_ROOT` *(or `CPS_VM_BUSYBOX_FIXTURE`)* |

> **Warning:** Package manifests and recipe templates live under
> [`packaging/`](../../packaging), and every recipe pins its manifest by digest.
> After editing files under `packaging/`, rebuild that fixture into a new
> output directory so VM tests pick up the change (see
> [Rebuild the VM fixtures after packaging changes](boot-tests.md#rebuild-the-vm-fixtures-after-packaging-changes)).

> **Tip:** Plain `make` recipes inherit `MAKEFLAGS`, while Ninja and Cargo read
> `CPS_BUILD_JOBS`. CPS strips ELF outputs with the seeded `objcopy` and ships
> split debug info under the `debug.symbols` facet (see
> [parallel jobs](../maintainer/builds.md#parallel-jobs) and
> [stripping](../maintainer/builds.md#stripping-and-debug-information)).

## Building CPS itself

Run on an x86-64 Arch Linux worker with Rust, the native GCC toolchain, `jq`,
`zstd`, and Python 3.11 or newer. Before building, prepare:

- A sparse crates.io cache populated for the target revision's `Cargo.lock`
- A local directory with the SQLite 3.54.1 autoconf archive and `libseccomp`
  2.6.1 release archive (verified by size and digest on import):
  [SQLite downloads](https://www.sqlite.org/download.html) ·
  [libseccomp release](https://github.com/seccomp/libseccomp/releases/tag/v2.6.1)
- The reviewed public bootstrap TUF root from the offline signing ceremony,
  passed via `CPS_MIRROR_TUF_ROOT`

Populate the Cargo cache and build into a fresh directory:

```sh
cargo fetch --locked
CPS_MIRROR_TUF_ROOT=/path/to/reviewed-public-root.json \
  CPS_RUNTIME_SOURCE_DIR=/path/to/runtime-sources tests/build-cps.sh target/cps-fixture HEAD
```

Point systemd VM boot tests at the output with
`CPS_VM_CPS_FIXTURE=target/cps-fixture` so the guest installs the protected
CPS, trust, and Git build packages and their dependencies. You can also set
`CPS_BIN=target/cps-fixture/image/usr/bin/cps` to assemble the guest with that
freshly built binary.

<details markdown="1">
<summary>What <code>build-cps.sh</code> builds and writes</summary>

1. Reads manifests, build recipes, and worker seed scripts from the chosen Git
   commit (`HEAD` above) and checks every cached crate against `Cargo.lock`
   before vendoring from a fresh offline Cargo home.
2. Compiles SQLite and `libseccomp` twice offline and publishes both to an
   initial protected catalog, placing headers, `pkg-config` files, and linker
   symlinks under `devel`. The `cps-build-libs` profile validates both with
   `devel` enabled.
3. Compiles x86-64 CPS twice offline using a recipe pinning the library
   catalog, Rust and C toolchain catalog, and `runtime-seed` catalog (prebuilt
   ELF loader plus C and GCC runtime libraries, with both loader paths used by
   CPS and glibc hard-linked to one inode). The signed manifest declares the
   x86-64 target explicitly.
4. Publishes CPS, `system/canopa-trust`, and `system/git-build` into the
   catalog and validates the signed `cps-runtime` profile with `devel`
   disabled:
   - `system/canopa-trust` pins the reviewed public TUF root by size and
     SHA-256 and installs it at `/etc/cps/tuf-root.json` (mode `0644`),
     versioned `1.0.0-N` where `N` is the TUF root version.
   - `system/git-build` ships the default config, public key, and a signed
     local catalog holding BusyBox and its runtime files (read from
     `/usr/lib/initcpio/busybox`, override with `CPS_GIT_BUILD_BUSYBOX`).
5. Installs the profile into a test image, checks the root and Git toolchain,
   and runs the installed CPS binary using the image's own loader and libraries
   to verify the image.

The output directory contains `source-revision`, the recipes, source cache,
toolchain repository, protected package repository, and runtime seed
repository.

</details>

## Testing a source-built Linux kernel

On an x86-64 Arch Linux worker, install GCC, binutils, `libelf` headers, `bc`,
Bison, Flex, M4, XZ, and the standard native build tools. Verify the Linux
6.12.115 release signature
([Linux release signatures](https://www.kernel.org/signature.html)), put
`linux-6.12.115.tar.xz` in a local directory, and run:

```sh
CPS_KERNEL_SOURCE_DIR=/path/to/verified-sources tests/build-kernel.sh target/kernel-fixture
```

The recipe pins the source archive, VM config, and signed worker toolchain
(drawn from prebuilt Arch packages), compiles the EFI kernel twice offline, and
publishes `system/kernel-qemu` with signed build evidence. If `bc` is not
installed on your worker, point `CPS_KERNEL_BC` at a trusted extracted `bc`
binary.

For kernel upgrade tests in `tests/boot-profile-btrfs-vm.sh`, build a second
variant into a new output directory with `CPS_KERNEL_VARIANT=next`. Both
variants share the same verified upstream archive with distinct manifests and
configs:

- Base variant: release `6.12.115-cps-vm`
- `next` variant (`CPS_KERNEL_VARIANT=next`): package revision `6.12.115-2`,
  release `6.12.115-cps-vm-next`, with `CONFIG_HZ_1000=y`

In VM tests, pass `CPS_VM_KERNEL_FIXTURE` (and `CPS_VM_NEXT_KERNEL_FIXTURE` for
`boot-profile-btrfs-vm.sh`). Because this kernel has built-in virtio, Btrfs,
and VFAT support, the signed trial boots QEMU without an initrd while the
previous root keeps its original kernel and initrd.

## Testing source-built systemd and systemd-boot

On an x86-64 Arch worker, install Meson, Ninja, Python, Jinja2, `pyelftools`,
`gperf`, and `patchelf` (standalone builds without a `util-linux` fixture also
use the worker's `libmount` and `libblkid` headers). Save the
[systemd v262.1 release](https://github.com/systemd/systemd/releases/tag/v262.1)
archive as `systemd-262.1.tar.gz`, then build against your CPS fixture:

```sh
CPS_SYSTEMD_SOURCE_DIR=/path/to/verified-sources \
CPS_SYSTEMD_CPS_FIXTURE=target/cps-fixture \
tests/build-systemd.sh target/systemd-fixture
```

Set `CPS_VM_SYSTEMD_FIXTURE` in signed-profile rollback tests so the VM
installs `systemd` from the signed repository, copies its EFI loader to the
ESP, and checks the packaged PID 1 on every boot. Combine it with
`CPS_VM_KERNEL_FIXTURE` to test the source-built kernel too; signed
`util-linux` and BusyBox fixtures supply the guest's mount and module-loading
tools, while offline staging still uses host systemd helpers.

<details markdown="1">
<summary>Revisions and optional build overrides</summary>

`build-systemd.sh` pins the source archive and signed worker toolchain, builds
the VM's `systemd` components twice offline, and publishes with signed build
evidence. The published package revision depends on your inputs:

- Standalone (without `CPS_SYSTEMD_UTIL_LINUX_FIXTURE`): revision `262.1.0-3`,
  plus a separate seed for the worker's prebuilt `libmount` and `libblkid`.
- With `CPS_SYSTEMD_UTIL_LINUX_FIXTURE`: revision `262.1.0-4`, or `262.1.0-5`
  when built against `util-linux` `2.42.4-1`.

Two extra overrides are available:

- `CPS_SYSTEMD_LIBSECCOMP_VERSION`: choose the `libseccomp` version from the
  CPS fixture (`2.6.1-1` by default).
- `CPS_SYSTEMD_TOOLS_ROOT`: point at a trusted extracted Arch package tree if
  `gperf`, `patchelf`, Jinja2, and `pyelftools` are staged there instead of
  installed on the worker.

</details>

## Testing a merged `/usr` image

Build the merged `/usr` base from the CPS fixture's signed runtime catalog,
then build BusyBox for canonical paths under `/usr/bin`:

```sh
tests/build-usr-base.sh target/usr-base-fixture target/cps-fixture
CPS_BUSYBOX_MERGED_USR=1 tests/build-busybox.sh target/busybox-usr-fixture
```

In this layout, `system/filesystem` owns the compatibility symlinks and the ELF
runtime places the x86-64 interpreter under `/usr/lib`. Binaries still start
through `/lib64` and scripts via `/bin/sh`, while package manifests record only
canonical paths; CPS rejects file actions beneath compatibility links and
checks their targets with `verify --pristine` (see the
[systemd filesystem hierarchy requirements](https://systemd.io/SYSTEMD_FILE_HIERARCHY_REQUIREMENTS/)).

To test it in a VM, set `CPS_VM_USR_BASE_FIXTURE=target/usr-base-fixture`
alongside your signed `systemd` fixture and point the BusyBox repo and trust
root at `target/busybox-usr-fixture`. The VM test checks the aliases, shell,
and interpreter across trial and rollback boots and fails if `systemd` reports
an unmerged `/usr`.

## Building util-linux for the boot image

On an x86-64 Arch worker, verify the `util-linux` 2.42.4 release signature
([util-linux release archive and signature](https://www.kernel.org/pub/linux/utils/util-linux/v2.42/)),
place `util-linux-2.42.4.tar.xz` in your source directory, and run:

```sh
CPS_UTIL_LINUX_SOURCE_DIR=/path/to/verified-sources \
tests/build-util-linux.sh target/util-linux-fixture target/usr-base-fixture
```

Wire the output into `systemd` and VM tests in two steps:

1. Pass `CPS_SYSTEMD_UTIL_LINUX_FIXTURE=target/util-linux-fixture` when running
   `tests/build-systemd.sh`. That build pulls `util-linux`, `libseccomp`
   (headers, `pkg-config` metadata, and library from the same signed package),
   and the ELF runtime from their pinned catalogs, supplying the GPT tools
   needed for native boot activation.
2. In signed-profile rollback, set `CPS_VM_UTIL_LINUX_FIXTURE`, the matching
   `CPS_VM_SYSTEMD_FIXTURE`, and `CPS_VM_USR_BASE_FIXTURE`. The release profile
   pins `util-linux` with `devel` disabled, and the guest mounts the ESP with
   the packaged `mount` and probes it with `blkid` across trial, default
   reboot, and rollback.

<details markdown="1">
<summary>What <code>build-util-linux.sh</code> packages and checks</summary>

The builder configures `mount`, `umount`, `blkid`, `fdisk`, `sfdisk`, and their
shared libraries, runs `make install`, and compiles twice offline. Its template
collects the installed tree instead of enumerating every file, and the recipe
discards libtool archives. Headers and linker inputs ship under `devel`, man
pages under `doc.man`, and split debug info under `debug.symbols`. After
publishing with signed build evidence, it installs the package into the signed
merged base and runs the tools with the base's loader.

</details>

## Building GNU tools for boot preparation

Download `coreutils-9.12.tar.xz` and `grep-3.12.tar.xz` into a local source
directory and verify their detached signatures against the GNU keyring:

- `coreutils-9.12.tar.xz`: key `6C37DC12121A5006BC1DB804DF6FD971306037D9`
  ([Coreutils sources and signature](https://ftp.gnu.org/gnu/coreutils/))
- `grep-3.12.tar.xz`: key `155D3FC500C834486D1EEA677FD9FCCB000BEEEE`
  ([Grep release announcement](https://lists.gnu.org/archive/html/info-gnu/2025-04/msg00008.html))

Build the fixture against your merged `/usr` base:

```sh
CPS_GNU_SOURCE_DIR=/path/to/verified-sources \
tests/build-gnu-tools.sh target/gnu-tools-fixture target/usr-base-fixture
```

Pass the output directory as `CPS_VM_UTILITIES_FIXTURE` to
`tests/boot-profile-btrfs-vm.sh`.

<details markdown="1">
<summary>Recipe details and verification checks</summary>

The KDL recipes pin each archive's size and SHA-256 digest, build GNU coreutils
as a single binary with command symlinks, and build GNU grep separately. The
coreutils template collects the binary and symlinks (`usr/bin/*`),
`libstdbuf.so` (`usr/libexec/coreutils/*`), and licenses
(`usr/share/licenses/**`) using three patterns. Both builds run twice in the
isolated CPS sandbox before publishing with manifest-bound builder evidence.

The installation check resolves libraries from the signed merged base and tests
`install`, file modes, and the GNU `grep -G` behavior required by systemd's
`kernel-install` plugin. Package dependencies require the ELF runtime, and the
boot profile selects these utility packages explicitly.

</details>

## Testing a source-built BusyBox

On an x86-64 Arch Linux worker with a native GCC toolchain, build into a fresh
output directory:

```sh
tests/build-busybox.sh target/busybox-fixture
```

> **Tip:** To run completely offline, place the pinned BusyBox 1.38.0 archive
> in a local directory and set `CPS_BUSYBOX_SOURCE_DIR=/path/to/sources`.

Point VM tests at the repository with
`CPS_VM_BUSYBOX_REPO=target/busybox-fixture/repo` and
`CPS_VM_BUSYBOX_TRUST_ROOT=target/busybox-fixture/release.trust.json`. The
systemd guest loads prepared modules with the packaged `insmod` applet, checks
`sysfs`, and logs the BusyBox version and loaded modules on each boot (the host
still prepares module files for kernels with modular FAT support).

<details markdown="1">
<summary>Seed catalog and pinned BusyBox patches</summary>

The script signs a seed catalog holding the worker's prebuilt compiler and
utilities so the build records which compiler produced the binary. The recipe
pins that catalog, the upstream BusyBox 1.38.0 archive, and two `ash` fixes for
CVE-2026-38754 and CVE-2026-38755, then compiles the static binary twice in
fresh sandboxes and publishes to an attestation-required repository:
[BusyBox release archives](https://busybox.net/downloads/) ·
[IFS cleanup patch](https://lists.busybox.net/pipermail/busybox/2026-June/092360.html) ·
[Function recursion patch](https://lists.busybox.net/pipermail/busybox/2026-June/092354.html)

</details>
