# Clients

[Documentation](../README.md) · [Quickstart](../quickstart.md) ·
[CLI reference](../reference/README.md)

Day-to-day commands for installing, updating, inspecting, and recovering CPS
systems and images.

If you are working on a **running Btrfs machine**, run commands directly with
`sudo`. If you are working on an **offline directory or staging root**, pass
`--root PATH` to the same commands. Both paths use the same journaled
transactions, so an interrupted change can always be resumed or aborted.

## Everyday guides

- [Manage a running system](system.md) — Search, install, upgrade, stage reboots, livepatch, and recover a live host.
- [Manage an inactive image](images.md) — Modify directory roots, save and apply plans, verify files, and adopt rootless images.
- [Find and inspect packages](queries.md) — Search by name or file, check file ownership, and trace why a package is installed.
- [Configure an image](configuration.md) — Freeze versions, toggle facets and variants, review `/etc` diffs, set mediators, and restore debug symbols.

## Publishers, profiles, and mirrors

- [Configure trusted publishers](publishers.md) — Add HTTPS mirrors, rank mirrors, handle key rotations, and require build attestations.
- [Profiles and image locks](profiles.md) — Follow signed release profiles, handle phased rollouts, or replicate an image offline.
- [Sync mirrors and caches](mirrors.md) — Sync local TUF caches, tune transfer limits, recover old payloads, and prune disk space.

> **Tip:** New to CPS? Read the [Quickstart](../quickstart.md) for the core
> everyday commands, or try the
> [disposable directory walkthrough](../quickstart.md#try-cps-in-a-disposable-directory)
> if you are testing from a source checkout.
