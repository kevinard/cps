# Build signed packages for tests

[Documentation](../README.md) · [Developers](README.md)

The scripts under `tests/build-*.sh` build reproducible, signed packages in
offline sandboxes for the
[VM tests](boot-tests.md#signed-fixtures-and-release-profiles). Every script
writes into a **new** output directory using `CPS_TEST_BINARY` (default
`target/debug/cps`); source builders compile twice offline and publish only if
both builds match.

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
| [CPS itself](#building-cps-itself) | `tests/build-cps.sh` | SQLite + `libseccomp` sources, crates.io cache, TUF root | `CPS_VM_CPS_FIXTURE` |
| [Linux kernel](#testing-a-source-built-linux-kernel) | `tests/build-kernel.sh` | Verified Linux 6.12.115 archive | `CPS_VM_KERNEL_FIXTURE`, `CPS_VM_NEXT_KERNEL_FIXTURE` |
| [Merged `/usr` base](#testing-a-merged-usr-image) | `tests/build-usr-base.sh` | `target/cps-fixture` | `CPS_VM_USR_BASE_FIXTURE` |
| [`util-linux`](#building-util-linux-for-the-boot-image) | `tests/build-util-linux.sh` | `target/usr-base-fixture`, `util-linux` 2.42.4 archive | `CPS_VM_UTIL_LINUX_FIXTURE` |
| [`systemd` and `systemd-boot`](#testing-source-built-systemd-and-systemd-boot) | `tests/build-systemd.sh` | `target/cps-fixture`, `systemd` 262.1 archive *(optional: `util-linux` fixture)* | `CPS_VM_SYSTEMD_FIXTURE` |
| [GNU tools](#building-gnu-tools-for-boot-preparation) | `tests/build-gnu-tools.sh` | `target/usr-base-fixture`, `coreutils` + `grep` archives | `CPS_VM_UTILITIES_FIXTURE` |
| [BusyBox](#testing-a-source-built-busybox) | `tests/build-busybox.sh` | BusyBox 1.38.0 archive *(cached or fetched)* | `CPS_VM_BUSYBOX_REPO` + `_TRUST_ROOT` *(or `CPS_VM_BUSYBOX_FIXTURE`)* |

> **Warning:** Recipes under [`packaging/`](../../packaging) pin manifests by
> digest. After editing `packaging/`, rebuild the affected fixture into a new
> directory so VM tests pick it up (see
> [Rebuild the VM fixtures after packaging changes](boot-tests.md#rebuild-the-vm-fixtures-after-packaging-changes)).

> **Tip:** Plain `make` recipes inherit `MAKEFLAGS`, while Ninja and Cargo read
> `CPS_BUILD_JOBS`. ELF outputs are stripped with split debug info under
> `debug.symbols` ([parallel jobs](../maintainer/builds.md#parallel-jobs),
> [stripping](../maintainer/builds.md#stripping-and-debug-information)).

## Building CPS itself

Requires an x86-64 Arch Linux worker with Rust, GCC, `jq`, `zstd`, and Python
3.11+. Prepare a populated Cargo cache (`cargo fetch --locked`), the reviewed
public TUF root (`CPS_MIRROR_TUF_ROOT`), and a local directory holding the
verified SQLite 3.54.1 autoconf archive
([SQLite downloads](https://www.sqlite.org/download.html)) and `libseccomp`
2.6.1 archive
([libseccomp release](https://github.com/seccomp/libseccomp/releases/tag/v2.6.1)):

```sh
cargo fetch --locked
CPS_MIRROR_TUF_ROOT=/path/to/reviewed-public-root.json \
  CPS_RUNTIME_SOURCE_DIR=/path/to/runtime-sources tests/build-cps.sh target/cps-fixture HEAD
```

This builds and publishes SQLite, `libseccomp`, x86-64 CPS,
`system/canopa-trust`, and `system/git-build` (override BusyBox with
`CPS_GIT_BUILD_BUSYBOX`, default `/usr/lib/initcpio/busybox`). Point VM tests
at `CPS_VM_CPS_FIXTURE=target/cps-fixture`, and optionally set
`CPS_BIN=target/cps-fixture/image/usr/bin/cps` to test with the freshly built
binary.

## Testing a source-built Linux kernel

On an x86-64 Arch Linux worker, install GCC, binutils, `libelf` headers, `bc`
(or point `CPS_KERNEL_BC` at a trusted `bc`), Bison, Flex, M4, and XZ. Verify
`linux-6.12.115.tar.xz`
([Linux release signatures](https://www.kernel.org/signature.html)) and build:

```sh
CPS_KERNEL_SOURCE_DIR=/path/to/verified-sources tests/build-kernel.sh target/kernel-fixture
```

This builds the EFI kernel `system/kernel-qemu` (`6.12.115-cps-vm`) with
built-in virtio, Btrfs, and VFAT support so VM trials boot without an initrd.
For kernel upgrade tests in `tests/boot-profile-btrfs-vm.sh`, build a second
variant into a new directory with `CPS_KERNEL_VARIANT=next`
(`6.12.115-cps-vm-next`, `CONFIG_HZ_1000=y`). Pass `CPS_VM_KERNEL_FIXTURE`
(and `CPS_VM_NEXT_KERNEL_FIXTURE`) to VM runs.

## Testing source-built systemd and systemd-boot

On an x86-64 Arch Linux worker, install Meson, Ninja, Python, Jinja2,
`pyelftools`, `gperf`, and `patchelf` (or stage the extra tools under
`CPS_SYSTEMD_TOOLS_ROOT`). Save the
[systemd v262.1 release](https://github.com/systemd/systemd/releases/tag/v262.1)
archive as `systemd-262.1.tar.gz` and build against your CPS fixture:

```sh
CPS_SYSTEMD_SOURCE_DIR=/path/to/verified-sources \
CPS_SYSTEMD_CPS_FIXTURE=target/cps-fixture \
tests/build-systemd.sh target/systemd-fixture
```

Pass `CPS_VM_SYSTEMD_FIXTURE` to signed-profile VM tests. Optional overrides:
`CPS_SYSTEMD_UTIL_LINUX_FIXTURE` (links against your signed `util-linux`
instead of host `libmount`/`libblkid` headers) and
`CPS_SYSTEMD_LIBSECCOMP_VERSION` (default `2.6.1-1`).

## Testing a merged `/usr` image

Build the signed merged `/usr` runtime base from `target/cps-fixture`, then
build BusyBox for canonical `/usr/bin` paths:

```sh
tests/build-usr-base.sh target/usr-base-fixture target/cps-fixture
CPS_BUSYBOX_MERGED_USR=1 tests/build-busybox.sh target/busybox-usr-fixture
```

`system/filesystem` owns the compatibility symlinks while manifests record only
canonical paths under `/usr`
([systemd filesystem hierarchy requirements](https://systemd.io/SYSTEMD_FILE_HIERARCHY_REQUIREMENTS/)).
Pass `CPS_VM_USR_BASE_FIXTURE=target/usr-base-fixture` with your signed
`systemd` fixture and merged BusyBox repo/trust root.

## Building util-linux for the boot image

Verify `util-linux-2.42.4.tar.xz`
([util-linux release archive and signature](https://www.kernel.org/pub/linux/utils/util-linux/v2.42/))
on an x86-64 Arch worker and build against your merged `/usr` base:

```sh
CPS_UTIL_LINUX_SOURCE_DIR=/path/to/verified-sources \
tests/build-util-linux.sh target/util-linux-fixture target/usr-base-fixture
```

Pass `CPS_SYSTEMD_UTIL_LINUX_FIXTURE=target/util-linux-fixture` when building
`systemd`, then pass `CPS_VM_UTIL_LINUX_FIXTURE` alongside
`CPS_VM_SYSTEMD_FIXTURE` and `CPS_VM_USR_BASE_FIXTURE` to VM runs so the guest
uses packaged `mount`, `blkid`, and GPT tools.

## Building GNU tools for boot preparation

Verify `coreutils-9.12.tar.xz` and `grep-3.12.tar.xz` against the GNU keyring:

- `coreutils-9.12.tar.xz`: key `6C37DC12121A5006BC1DB804DF6FD971306037D9`
  ([Coreutils sources](https://ftp.gnu.org/gnu/coreutils/))
- `grep-3.12.tar.xz`: key `155D3FC500C834486D1EEA677FD9FCCB000BEEEE`
  ([Grep release](https://lists.gnu.org/archive/html/info-gnu/2025-04/msg00008.html))

Build against your merged `/usr` base and pass the output as
`CPS_VM_UTILITIES_FIXTURE` to `tests/boot-profile-btrfs-vm.sh`:

```sh
CPS_GNU_SOURCE_DIR=/path/to/verified-sources \
tests/build-gnu-tools.sh target/gnu-tools-fixture target/usr-base-fixture
```

## Testing a source-built BusyBox

On an x86-64 Arch Linux worker with GCC, build into a fresh directory (to stay
offline, place BusyBox 1.38.0 from
[BusyBox downloads](https://busybox.net/downloads/) in a local directory and
set `CPS_BUSYBOX_SOURCE_DIR`):

```sh
tests/build-busybox.sh target/busybox-fixture
```

Pass `CPS_VM_BUSYBOX_REPO=target/busybox-fixture/repo` and
`CPS_VM_BUSYBOX_TRUST_ROOT=target/busybox-fixture/release.trust.json` to
`systemd-boot-vm.sh`, or `CPS_VM_BUSYBOX_FIXTURE=target/busybox-fixture` to
`boot-profile-btrfs-vm.sh`.
