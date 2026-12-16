# Build an offline Btrfs disk image

[Documentation](../README.md) · [Setup guides](README.md)

`cps image disk` turns an inactive CPS root directory into a bootable GPT disk
file without root privileges, mounts, or loop devices. Installers, CI
pipelines, and VM tests use it to create the exact same Btrfs + systemd-boot
layout as an installed [Btrfs system](btrfs.md).

## On this page

- [Assemble the volume directory](#assemble-the-volume-directory)
- [Prepare the disk template](#prepare-the-disk-template)
- [Write the image](#write-the-image)
- [Checks and failure cleanup](#checks-and-failure-cleanup)
- [Reproducible images](#reproducible-images)
- [Boot the image](#boot-the-image)

## Assemble the volume directory

Create a staging directory representing the Btrfs top level with just three
entries — your root (`@`), an empty `@environments`, and an empty `@var` — and
populate the root (see [Assemble a bootable base root](boot-root.md)):

```sh
mkdir -p volume/@environments volume/@var
cps image create --root volume/@ --config image.kdl
cps install --root volume/@ -y --profile
cps verify --root volume/@ --pristine
```

Leave `@var` empty so packages' `tmpfiles.d` and `sysusers.d` rules populate it
on first boot. Before writing the disk, add a
[`boot-btrfs`](btrfs.md#configure-live-system-commands) block to
`volume/@/etc/cps/image.kdl`, [add the first login account](boot-root.md#add-the-first-login-account),
and configure `volume/@/etc/fstab` (omitting `subvol=` and `subvolid=` on `/`):

```text
PARTUUID=ROOT-PARTUUID  /     btrfs  defaults          0 0
PARTUUID=ROOT-PARTUUID  /var  btrfs  subvol=/@var      0 0
PARTUUID=ROOT-PARTUUID  /cps  btrfs  subvolid=5        0 0
PARTUUID=ESP-PARTUUID   /efi  vfat   umask=0077        0 2
```

When passing `--var`, `/etc/fstab` must have one `btrfs` `/var` entry whose
source names the root partition (`PARTUUID=`) or the root's image UUID
(`UUID=`) with `subvol=/@var` (no `subvolid=` or `noauto`).

To isolate additional directories with stricter mount options (for example,
`/home`, `/var/tmp`, `/var/log`, and `/var/log/audit` with `nodev,nosuid,noexec`),
create empty sibling directories under `volume/` and pass repeatable
`--subvol DIR:MOUNTPOINT` arguments alongside matching `/etc/fstab` entries:

```sh
mkdir -p volume/@home volume/@var-log volume/@var-log-audit volume/@var-tmp
cps image disk --btrfs-volume volume --root volume/@ \
    --environments volume/@environments --var volume/@var \
    --subvol volume/@home:/home \
    --subvol volume/@var-log:/var/log \
    --subvol volume/@var-log-audit:/var/log/audit \
    --subvol volume/@var-tmp:/var/tmp \
    --disk template.raw --root-partuuid "$root_partuuid" \
    --output disk.raw --options rw
```

> **Note (building without root):** Run as root for production images so files
> carry their manifest owners. If you build unprivileged (like the VM tests),
> root must adopt the image once on first boot with
> `sudo cps image adopt --root /`
> ([Who may use an image](../client/images.md#who-may-use-an-image)).

## Prepare the disk template

Prepare a GPT disk template with 512-byte sectors, one FAT32 ESP (at most
1 GiB) holding **systemd-boot 262 or newer** (and no existing CPS entries), and
one Linux partition sized for the root plus future staged environments:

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

## Write the image

```sh
cps image disk --btrfs-volume volume --root volume/@ \
    --environments volume/@environments --var volume/@var --disk template.raw \
    --root-partuuid "$root_partuuid" --output disk.raw --options rw
```

CPS prints the new boot entry ID (`cps-IMAGE-REVISION`) and writes `disk.raw`,
leaving `template.raw` and `volume/` untouched. The Btrfs filesystem UUID
becomes the root's image identity, top-level ID 5 stays the default subvolume,
and the ESP gets `EFI/cps/ID`, a known-good entry booting by `PARTUUID`, and
`loader/loader.conf`. Managed kernels supply prepared artifacts automatically
(pass `--kernel` / `--initrd` for manual boot files; see
[cps-image(1)](../reference/man/cps-image.1)).

Because the disk boots by `PARTUUID`, no initramfs is needed just to find the
root. For filesystem-UUID boot or encrypted roots, register the root on the
installed system with `cps boot activate`.

## Checks and failure cleanup

Before publishing `disk.raw` atomically (never overwriting an existing file),
CPS verifies that the root is clean and unchanged, checks primary and backup
GPT tables, validates the ESP with `fsck.fat`, checks the Btrfs filesystem with
`btrfs check --readonly` and `btrfs inspect-internal`, and verifies the written
partition digest, cleaning up temporary staging files on failure.

Required host tools on `PATH`: `btrfs-progs` (`--rootdir` and `--subvol`
support), `sfdisk`, GNU `cp`, `dosfstools`, and `mtools`. Unprivileged callers
can point `CPS_DISK_TOOLS_DIR` at a trusted directory holding `btrfs-progs`,
`dosfstools`, and `mtools`.

## Reproducible images

Export `SOURCE_DATE_EPOCH` to repeat an image from identical inputs. CPS passes
the epoch and `DETERMINISTIC_SEED=1` to `mkfs.btrfs` and normalizes FAT
timestamps. Note that `btrfs-progs` 7.3 still assigns newly created subvolumes
random UUIDs and creation times, so two runs match in all file data and inodes
while differing only in subvolume UUID metadata.

## Boot the image

Write `disk.raw` to disk or boot it under UEFI in QEMU. From the first boot
onward, manage the system with everyday
[system commands](../client/system.md#stage-changes-for-the-next-boot) and
[boot operations](boot-operations.md).
