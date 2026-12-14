# Setup guides

[Documentation](../README.md) · [Concepts](../concepts.md)

A bootable Canopa machine keeps its root on Btrfs (with `/var` on a shared
sibling subvolume) and boots over UEFI with systemd-boot or direct UEFI UKIs.
Every reboot-requiring update stages into a snapshot and boots as a trial first.

> **Tip:** Just testing a package? You don't need Btrfs or UEFI — use the
> [disposable directory walkthrough](../quickstart.md#try-cps-in-a-disposable-directory).

## Choose your setup

- [Assemble a bootable base root](boot-root.md) — Install and verify a base system into a Btrfs subvolume or staging directory, and add its first login account.
- [Set up Btrfs boot environments](btrfs.md) — Configure `/etc/cps/image.kdl`, systemd-boot or direct UEFI UKIs, shared `/var`, backups, and pruning.
- [Build an offline Btrfs disk image](disk-image.md) — Create a bootable GPT disk file for installers or VMs without root or loop devices.
- [Inspect and roll back boot environments](boot-operations.md) — List, name, compare, activate, roll back, and clean up environments.

## Where packages come from

- [Local repositories & mirrors](../client/publishers.md) — Pin publisher trust roots and configure mirror lists.
- [Signed release profiles](../client/profiles.md) — Sync and install a coordinated distribution release, or export an offline bundle.
- [Host your own mirror](../publisher/mirrors.md#quick-setup) — Deploy an HTTPS origin, replicas, and LAN caches.
- [Isolated build workers](../maintainer/builds.md) — Configure pinned toolchains, source caches, and worker sizing.
