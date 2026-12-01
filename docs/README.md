# Canopa Package System

[Project README](../README.md) · [Quickstart](quickstart.md) ·
[Features](features.md) · [Concepts](concepts.md) ·
[CLI reference](reference/README.md)

The Canopa Package System (CPS) is a transactional Linux package manager with
cryptographically signed catalogs, Btrfs boot environments, and reproducible
builds.

- **Recoverable transactions.** Changes are planned and checked before any file
  moves, and an interrupted update can always be resumed or aborted cleanly.
- **Automatic boot rollback.** Ordinary updates apply live after saving a
  snapshot backup; kernel and core system updates stage into a fresh Btrfs
  snapshot and fall back automatically if the trial boot fails.
- **No package scripts.** Packages declare files, systemd units, accounts, and
  sandboxed triggers instead of running shell scripts as root.
- **Signed end to end.** Publishers sign catalogs under a rotating trust root,
  and packages can be built reproducibly in offline sandboxes with verifiable
  attestations.

Start with the [Quickstart](quickstart.md) for everyday commands, browse the
complete [Features](features.md) list, or read [Concepts](concepts.md) for a
plain-English tour of the terminology.

## Choose your guide

- [Using CPS (Clients)](client/README.md) — Install packages, update a running system, inspect what is installed, manage configuration, and roll back when needed.
- [Packaging software (Maintainers)](maintainer/README.md) — Write declarative manifests, sandboxed build recipes, systemd actions, and triggers.
- [Running a repository (Publishers)](publisher/README.md) — Manage signing keys and trust roots, validate release profiles, archive rebuild inputs, and serve mirrors.
- [Contributing to CPS (Developers)](developer/README.md) — Build CPS from source, navigate the Rust codebase, and run unit, shell, and QEMU boot tests.

## Installation and reference

- [Setup guides](setups/README.md) — Provision a new Btrfs root, configure systemd-boot or direct UEFI UKIs, or build offline disk images.
- [CLI reference and formats](reference/README.md) — Command lookup, section-1 man pages, `--json` output shapes, exit statuses, and exact format specs.
