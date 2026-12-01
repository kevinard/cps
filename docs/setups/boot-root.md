# Assemble a bootable base root

[Documentation](../README.md) · [Setup guides](README.md)

Before you can boot a machine or write a disk image, you need a verified base
root containing your filesystem layout, kernel and initramfs, userspace, and
CPS boot health service. This guide walks you through assembling that root from
a signed release profile or local repository.

> **Note:** The single-file image from
> [Try CPS in a disposable directory](../quickstart.md#try-cps-in-a-disposable-directory)
> is great for testing packages, but it is not bootable. Follow this guide when
> provisioning a real host or VM disk.

## Assemble the package composition

### 1. Prepare your configuration and target directory

Start with an `image.kdl` naming your signed release profile, publishers,
architecture, and facets. If your publishers are on mirrors, sync them first
(see [Synchronizing a signed profile](../client/mirrors.md#synchronizing-a-signed-profile))
and keep the configuration, trust roots, and repository caches accessible while
you assemble and verify the image.

Where you create the root depends on your installation method:

- **On a live installer / mounted Btrfs volume:** Create a fresh, empty named
  root subvolume beneath the mounted Btrfs top level (for example `/cps/@`),
  keeping the CPS image state and managed files inside that subvolume. Create a
  sibling `/var` subvolume beside it (see
  [Share /var between boot environments](btrfs.md#share-var-between-boot-environments))
  and add its entry to the root's `/etc/fstab`. `cps image create` creates an
  empty `var` mount point — or accepts an empty `/var` subvolume already
  mounted there — and your packages' `tmpfiles.d` rules populate it on first
  boot.
- **For an offline disk image:** Create an empty root directory beside an empty
  environments directory inside a staging volume directory representing the
  Btrfs top level; see [Build an offline Btrfs disk image](disk-image.md).

### 2. Create, populate, and verify the root

Run these commands with root privileges (so CPS can write the exact file
owners, modes, and capabilities declared in the base manifests), with `root`
set to the absolute path of your target subvolume or directory:

```sh
cps image create --root "$root" --config image.kdl
cps install --root "$root" -y --profile
cps verify --root "$root" --pristine
```

> **Building from a local repository without a profile?** Replace
> `cps install --root "$root" -y --profile` with
> `cps install --root "$root" PACKAGE...`, listing the packages that supply
> your bootable system. For a manifest-managed kernel, include the kernel
> package (see [Kernel packages](../maintainer/systemd.md#kernel-packages))
> plus a package providing an
> [initramfs trigger](../maintainer/triggers.md#generate-an-initramfs) if the
> kernel package does not ship its own `initrd`. CPS invokes the host's
> `kernel-install` during apply and verifies the prepared artifacts.

A clean `cps verify --pristine` confirms that every managed file matches its
signed manifest and no unmanaged paths leaked into the root.

## Configure and register the root

Before activating the root for boot, add the machine-specific configuration it
needs at runtime:

1. **Mounts (`/etc/fstab`):** Configure `/`, the shared `/var` subvolume, the
   Btrfs top-level mount, and the ESP. Omit `subvol=` and `subvolid=` on the
   `/` line so each boot entry selects its own snapshot.
2. **System CPS config (`/etc/cps/image.kdl`):** Write `/etc/cps/image.kdl`
   inside the new root with the publishers, mirrors, and
   [`boot-btrfs`](btrfs.md#configure-live-system-commands) settings that
   resolve on the booted system. Keep repository caches at stable paths outside
   the root subvolumes (such as `/var/lib/cps/NAME` on the shared `/var`).
3. **Boot health & activation units:** Make sure the CPS package and its boot
   health units are installed, as described in
   [Set up Btrfs boot environments](btrfs.md#configure-live-system-commands).

Once configured, register your initial known-good root using the guide for your
target layout:

- [A mounted Btrfs volume with systemd-boot or direct UEFI](btrfs.md#activating-btrfs-roots)
- [An offline Btrfs disk image](disk-image.md)
