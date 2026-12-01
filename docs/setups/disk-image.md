# Build an offline Btrfs disk image

[Documentation](../README.md) · [Setup guides](README.md)

`cps image disk` turns an inactive CPS root directory into a bootable GPT disk
file — **without root privileges, mounts, or loop devices**. Installers, CI
pipelines, and VM tests use it to produce the exact same Btrfs + systemd-boot
layout as an installed [Btrfs system](btrfs.md).

## On this page

- [Assemble the volume directory](#assemble-the-volume-directory)
- [Prepare the disk template](#prepare-the-disk-template)
- [Write the image](#write-the-image)
- [Checks and failure cleanup](#checks-and-failure-cleanup)
- [Reproducible images](#reproducible-images)
- [Boot the image](#boot-the-image)

## Assemble the volume directory

Create a directory representing the Btrfs top level with just three entries:
your root (`@`), an empty environments directory (`@environments`), and an empty
`/var` directory (`@var`). Install and verify the root inside it (see
[Assemble a bootable base root](boot-root.md)):

```sh
mkdir -p volume/@environments volume/@var
cps image create --root volume/@ --config image.kdl
cps install --root volume/@ -y --profile
cps verify --root volume/@ --pristine
```

Leave `volume/@var` empty — your packages' `tmpfiles.d` and `sysusers.d` rules
populate it on first boot.

Next, configure the root before writing the disk:

1. Add a [`boot-btrfs`](btrfs.md#configure-live-system-commands) block to
   `volume/@/etc/cps/image.kdl` (for example `volume="/cps"`,
   `environments="/cps/@environments"`, `esp="/efi"`, and `root-partuuid`).
2. Write `volume/@/etc/fstab` without `subvol=` or `subvolid=` on `/`:

```text
PARTUUID=ROOT-PARTUUID  /     btrfs  defaults          0 0
PARTUUID=ROOT-PARTUUID  /var  btrfs  subvol=/@var      0 0
PARTUUID=ROOT-PARTUUID  /cps  btrfs  subvolid=5        0 0
PARTUUID=ESP-PARTUUID   /efi  vfat   umask=0077        0 2
```

> **Note (building without root):** Run as root for production disks so files
> keep their declared owners. If you build unprivileged (like the VM tests do),
> every file belongs to your user; on first boot, root must adopt the image
> once with `sudo cps image adopt --root /`
> ([Who may use an image](../client/images.md#who-may-use-an-image)). Keep the
> environments directory root-owned and writable only by root on the installed
> system.

<details markdown="1">
<summary><code>/var</code> fstab validation rules when passing <code>--var</code></summary>

When `--var` is passed, `/etc/fstab` must have **exactly one** `/var` entry of
type `btrfs`, with **exactly one** `subvol=` option matching that subvolume.
Its source must name the filesystem `image disk` creates: either
`PARTUUID=ROOT-PARTUUID` / `/dev/disk/by-partuuid/ROOT-PARTUUID`, or
`UUID=IMAGE-ID` / `/dev/disk/by-uuid/IMAGE-ID` (where `IMAGE-ID` is the root's
image UUID, which becomes the Btrfs filesystem UUID). `subvolid=` and `noauto`
are rejected.

</details>

## Prepare the disk template

`cps image disk` writes into a copy of a GPT disk template with 512-byte
sectors, one FAT32 ESP (at most 1 GiB) holding **systemd-boot 262 or newer**,
and one Linux partition sized for your root plus future staged environments:

```sh
truncate -s 8G template.raw
sfdisk template.raw <<PARTITIONS
label: gpt
start=1MiB, size=512MiB, type=uefi
start=513MiB, type=linux, uuid=$root_partuuid
PARTITIONS
truncate -s 512M esp.fat
mkfs.fat -F 32 esp.fat
mmd -i esp.fat ::/EFI ::/EFI/BOOT
mcopy -i esp.fat /usr/lib/systemd/boot/efi/systemd-bootx64.efi ::/EFI/BOOT/BOOTX64.EFI
dd if=esp.fat of=template.raw bs=1M seek=1 conv=notrunc
```

The template ESP can contain unrelated files (such as firmware updates), but no
existing CPS boot entries or boot files.

## Write the image

```sh
cps image disk --btrfs-volume volume --root volume/@ \
    --environments volume/@environments --var volume/@var --disk template.raw \
    --root-partuuid "$root_partuuid" --output disk.raw --options rw
```

CPS prints the new boot entry ID (`cps-IMAGE-REVISION`) and writes `disk.raw`,
leaving `template.raw` and `volume/` unchanged.

- The Btrfs filesystem UUID becomes the root's image identity, top-level ID 5
  stays the default subvolume, and the root carries `user.cps.boot-environment`
  (set briefly on the source while `mkfs.btrfs` copies it, then removed).
  Omit `--var` if you want `/var` inside the root subvolume instead.
- The ESP receives `EFI/cps/ID` boot files, a known-good entry booting via
  `root=PARTUUID=` and `rootflags=subvolid=…`, and `loader/loader.conf`.
- Managed kernels supply prepared artifacts automatically; for manual boot
  files pass `--kernel` and `--initrd`. Use `--options` for extra kernel
  arguments (CPS adds `root=`, `rootfstype=`, and `rootflags=`).

Because the disk boots by `PARTUUID`, the kernel needs no initramfs just to
find the root. For filesystem-UUID boot or encrypted roots, register the root
on the installed system with `cps boot activate`.

## Checks and failure cleanup

`cps image disk` checks everything before publishing `disk.raw`: the root must
be inactive, clean, verified, and not a staged trial (held under lock and
fingerprinted before and after formatting to catch concurrent edits); primary
and backup GPT tables must match; the ESP copy is checked with `fsck.fat` and
read back; the Btrfs filesystem is checked with `btrfs check --readonly` and
`btrfs inspect-internal`, and its written SHA-256 is verified. Output is staged
in a private `.cps-disk-*` directory and renamed into place without overwriting
existing files (cleaning up on failure).

Required host tools on `PATH`: `mkfs.btrfs` and `btrfs` (`btrfs-progs` with
`--rootdir` and `--subvol`), `sfdisk`, GNU `cp`, `dosfstools`, and `mtools`.
Unprivileged callers can set `CPS_DISK_TOOLS_DIR` to the absolute path of a
trusted directory holding `btrfs-progs`, `dosfstools`, and `mtools`.

## Reproducible images

Set `SOURCE_DATE_EPOCH` to repeat an image from the same root, template, and
tools. CPS passes the epoch and `DETERMINISTIC_SEED=1` to `mkfs.btrfs` and
clamps FAT timestamps to UTC (2-second granularity, floor Jan 1, 1980).

> **Note:** `btrfs-progs` 7.3 still assigns newly created subvolumes random
> UUIDs and current creation times, so two runs differ only in those root
> items, the UUID tree, `# cps-btrfs-uuid`, and covering checksums; file data
> and inodes match identically
> ([`mkfs.btrfs`](https://btrfs.readthedocs.io/en/latest/mkfs.btrfs.html)).

## Boot the image

Write `disk.raw` to disk or boot it under UEFI in QEMU. The first boot starts
your known-good root; from there, use everyday
[system commands](../client/system.md#stage-changes-for-the-next-boot) and
[boot operations](boot-operations.md). The
[VM tests](../developer/boot-tests.md) build their disks this way.
