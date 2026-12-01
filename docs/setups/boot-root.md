# Assemble a bootable base root

[Documentation](../README.md) · [Setup guides](README.md)

Before booting a machine or writing a disk image, assemble a verified base root
containing your filesystem layout, kernel and initramfs, userspace, and CPS boot
health service. (For a quick non-bootable test image, use the
[disposable directory walkthrough](../quickstart.md#try-cps-in-a-disposable-directory)
instead.)

## Assemble the package composition

### 1. Prepare your configuration and target directory

Prepare an `image.kdl` naming your signed release profile, publishers,
architecture, and facets. Sync any remote mirrors first (see
[Synchronizing a signed profile](../client/mirrors.md#synchronizing-a-signed-profile)).

- **Mounted Btrfs volume:** Create an empty root subvolume beneath the mounted
  Btrfs top level (for example `/cps/@`) and a sibling `/var` subvolume beside
  it (see [Share /var between boot environments](btrfs.md#share-var-between-boot-environments)).
  `cps image create` leaves `var` as an empty mount point that `tmpfiles.d`
  populates on first boot.
- **Offline disk image:** Create empty root and environments directories inside
  a staging directory; see [Build an offline Btrfs disk image](disk-image.md).

### 2. Create, populate, and verify the root

Run as root so CPS preserves exact file owners, modes, and capabilities, with
`root` set to the absolute path of your target subvolume or directory:

```sh
cps image create --root "$root" --config image.kdl
cps install --root "$root" -y --profile
cps verify --root "$root" --pristine
```

Without a release profile, replace `--profile` with the package list for your
base system (including your [kernel package](../maintainer/systemd.md#kernel-packages)
and, if needed, an [initramfs trigger](../maintainer/triggers.md#generate-an-initramfs)).
A clean `cps verify --pristine` confirms every managed file matches its signed
manifest and no unmanaged paths leaked into the root.

## Configure and register the root

Add the machine-specific configuration before activating the root:

1. **`/etc/fstab`:** Mount `/`, the shared `/var` subvolume, the Btrfs top-level
   mount, and the ESP. Omit `subvol=` and `subvolid=` on `/` so each boot entry
   selects its own snapshot.
2. **`/etc/cps/image.kdl`:** Configure publishers, mirrors, and
   [`boot-btrfs`](btrfs.md#configure-live-system-commands) paths as seen from
   the booted system, keeping repository caches on shared `/var` (such as
   `/var/lib/cps/NAME`).
3. **Boot health units:** Ensure the CPS package and its boot health units are
   installed (see [Configure live system commands](btrfs.md#configure-live-system-commands)).

Then register the root using the guide for your target layout:

- [A mounted Btrfs volume with systemd-boot or direct UEFI](btrfs.md#activating-btrfs-roots)
- [An offline Btrfs disk image](disk-image.md)
