# Canopa Package System

[Project README](../README.md) · [Quickstart](quickstart.md) ·
[Concepts](concepts.md) · [CLI reference](reference/README.md)

The Canopa Package System (CPS) is a transactional Linux package manager. It
keeps your system consistent through upgrades, protects every package with
cryptographic signatures, and uses Btrfs snapshots so risky updates can be
tested on reboot and rolled back if anything goes wrong.

Four ideas define how CPS works in practice:

- **Safe, recoverable transactions.** Every install, upgrade, or removal is
  planned and checked before a single file changes. If power fails or a service
  refuses to start, you can finish the change with `cps resume` or cleanly undo
  it with `cps abort`.
- **Automatic boot environments and rollback.** Ordinary updates apply live
  (after saving a snapshot backup). Changes that touch the kernel, initramfs,
  or core boot paths stage into a fresh Btrfs snapshot and boot as a trial. If
  the new boot fails its health check, the machine falls back to your previous
  working system on its own.
- **No package scripts.** Instead of running arbitrary shell scripts as root
  during installation, packages declare files, systemd units, accounts, and
  sandboxed triggers. Every managed file can be verified offline with
  `cps verify`.
- **Signed end to end.** Publishers sign sharded package catalogs under a
  trust root that handles key rotation automatically, and packages can be built
  reproducibly in offline sandboxes with verifiable attestations.

If you are new to CPS, start with the [Quickstart](quickstart.md) to see how
installing software, upgrading, and rolling back work in everyday use, or read
[Concepts](concepts.md) for a plain-English tour of the terminology.

## Choose your guide

- [Using CPS (Clients)](client/README.md) — Install packages, update a running system, inspect what is installed, manage configuration, and roll back when needed.
- [Packaging software (Maintainers)](maintainer/README.md) — Write declarative manifests, sandboxed build recipes, systemd actions, and triggers.
- [Running a repository (Publishers)](publisher/README.md) — Manage signing keys and trust roots, validate release profiles, archive rebuild inputs, and serve mirrors.
- [Contributing to CPS (Developers)](developer/README.md) — Build CPS from source, navigate the Rust codebase, and run unit, shell, and QEMU boot tests.

## Installation and reference

- [Setup guides](setups/README.md) — Provision a new Btrfs root, configure systemd-boot or direct UEFI UKIs, or build offline disk images.
- [CLI reference and formats](reference/README.md) — Command lookup, section-1 man pages, `--json` output shapes, exit statuses, and exact format specs.
